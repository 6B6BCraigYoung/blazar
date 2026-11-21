"""Run with python3 -I -B test_native_supervisor.py. Uses only temporary fixture accounts."""
import hashlib
import json
import os
from pathlib import Path
import secrets
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import Mock, patch
import uuid


HERE = Path(__file__).resolve().parent
SUPERVISOR = (HERE.parents[1] / "src/workspace_bridge/native_supervisor.py").read_text()
CLIENT = "fixture-only MCP client"
DIGEST = hashlib.sha256(CLIENT.encode()).hexdigest()
EMAIL = "registered@example.test"
PNG = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAAAAABX3VL4AAAADklEQVR4nGP4z8DA8B8ABgAB/3hctoEAAAAASUVORK5CYII="
IMAGE_MESSAGE = {"type": "user", "message": {"role": "user", "content": [
    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}}
]}}


class NativeSupervisor(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name).resolve()
        self.config = self.root / "config"
        self.config.mkdir(mode=0o700)
        self.exe = self.root / "fixture-cli"
        shutil.copyfile(HERE / "native_cli.py", self.exe)
        self.exe.chmod(0o700)
        self.session = Path("/tmp/blazar-ws." + secrets.token_hex(5))
        self.session.mkdir(mode=0o700)
        self.addCleanup(shutil.rmtree, self.session)
        self.sock = socket.socket(socket.AF_UNIX)
        self.addCleanup(self.sock.close)
        self.sock.bind(str(self.session / "mcp"))
        self.heartbeat = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.addCleanup(self.heartbeat.close)
        path = self.session / "heartbeat"
        self.heartbeat.bind(str(path))
        path.chmod(0o600)
        self.heartbeat.listen()
        self.status = dict(email=EMAIL, loggedIn=True, authMethod="claude.ai",
                           configDirectory=str(self.config), apiProvider="firstParty")
        self.write_status(self.status)
        self.sid = str(uuid.uuid4())
        self.key = hashlib.sha256(b"fixture workspace").hexdigest()
        self.header = dict(executable=str(self.exe), config_dir=str(self.config),
                           cwd=str(self.session), session_id=self.sid, workspace_key=self.key, mcp_config={
                               "mcpServers": {"blazar": {"command": sys.executable, "args": [
                                   "-I", "-S", "-c", CLIENT, str(self.session / "mcp")]}}})

    def write_status(self, status):
        (self.config / "status.json").write_text(json.dumps(status))

    def launch(self, first_pulse=b".", **overrides):
        proc = subprocess.Popen([sys.executable, "-I", "-S", "-c", SUPERVISOR, DIGEST],
                                env={"ANTHROPIC_API_KEY": "FAKE-DONOTEXPOSE", "HTTP_PROXY": "fixture"},
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        def cleanup():
            if not proc.stdin.closed:
                proc.stdin.close()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            proc.stdout.close()
            proc.stderr.close()
        self.addCleanup(cleanup)
        self.send(proc, dict(self.header, **overrides))
        ready, _, _ = select.select([self.heartbeat, proc.stdout], [], [], 5)
        self.assertTrue(ready, "fixture neither connected to the control socket nor rejected the launch")
        if self.heartbeat in ready:
            proc.control, _ = self.heartbeat.accept()
            self.addCleanup(proc.control.close)
            if first_pulse is not None:
                proc.control.sendall(first_pulse)
        return proc

    def send(self, proc, value):
        proc.stdin.write(json.dumps(value).encode() + b"\n")
        proc.stdin.flush()

    def read(self, proc):
        self.assertTrue(select.select([proc.stdout], [], [], 5)[0], "fixture handshake timed out")
        line = proc.stdout.readline()
        if not line:
            self.fail("Fixture exited before output: " + proc.stderr.read().decode())
        return json.loads(line)

    def wait_file(self, name):
        path = self.config / name
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            if path.exists() and path.stat().st_size:
                return path.read_text()
            time.sleep(0.02)
        self.fail("fixture did not produce " + name)

    def stream_image(self, proc, *, renew):
        # One complete JSON line takes 16 seconds. Progress on stdin must not
        # affect the 12-second lease. Writes leave the newline for the last piece.
        frame = json.dumps(IMAGE_MESSAGE).encode() + b"\n"
        start = time.monotonic()
        for i in range(65):
            time.sleep(max(0, start + i * 0.25 - time.monotonic()))
            try:
                if renew and i % 8 == 0:
                    proc.control.sendall(b".")
                chunk = frame[len(frame) * i // 65:len(frame) * (i + 1) // 65]
                self.assertEqual(os.write(proc.stdin.fileno(), chunk), len(chunk))
            except BrokenPipeError:
                return False
        return True

    def test_first_control_pulse_required_before_auth_even_with_stdin_heartbeat(self):
        proc = self.launch(first_pulse=None)
        self.send(proc, {"blazar_heartbeat": True})
        self.send(proc, IMAGE_MESSAGE)
        self.assertFalse(select.select([proc.stdout], [], [], 0.2)[0])
        self.assertFalse((self.config / "auth-started").exists())
        proc.control.sendall(b".x")
        self.assertNotEqual(proc.wait(timeout=4), 0)
        self.assertEqual(proc.stdout.read(), b"")
        self.assertFalse((self.config / "auth-started").exists())
        self.assertFalse((self.config / "model-received-input").exists())

    def test_control_eof_cancels_partial_image_with_data_pipe_still_open(self):
        proc = self.launch()
        self.assertEqual(self.read(proc), {"ready": True})
        proc.stdin.write(json.dumps(IMAGE_MESSAGE).encode()[:-5])
        proc.stdin.flush()
        proc.control.close()
        self.assertNotEqual(proc.wait(timeout=4), 0)
        self.assertFalse(proc.stdin.closed)
        self.assertEqual(proc.stdout.read(), b"")
        self.assertFalse((self.config / "model-received-input").exists())

    def test_slow_image_reaches_the_model_exactly_once_with_separate_heartbeat(self):
        proc = self.launch()
        self.assertEqual(self.read(proc), {"ready": True})
        self.assertTrue(self.stream_image(proc, renew=True))
        self.assertEqual(self.read(proc), {"echo": IMAGE_MESSAGE})
        self.send(proc, {"finish": True})
        self.assertEqual(proc.wait(timeout=4), 0)
        self.assertEqual(proc.stdout.read(), b"")

    def test_status_rejection_never_starts_model_or_releases_raw_status(self):
        for patch in [{"loggedIn": False}, {"authMethod": "apiKey"},
                      {"configDirectory": None}, {"apiProvider": "bedrock"}]:
            with self.subTest(keys=list(patch)):
                self.write_status(dict(self.status, sensitive="FAKE-DONOTEXPOSE", **patch))
                proc = self.launch()
                self.send(proc, {"type":"user", "message":{"role":"user", "content":"private input"}})
                self.assertNotEqual(proc.wait(timeout=4), 0)
                self.assertFalse((self.config / "model-started").exists())
                self.assertEqual(proc.stdout.read(), b"")
                self.assertEqual(proc.stderr.read(), b"Remote Claude CLI is not authenticated in the configured directory\n")

    def test_chat_process_must_confirm_account_and_scoped_tools_before_first_input(self):
        for kind, reply in [
            ("initialize", {"account": {"apiProvider":"bedrock"}}),
            ("mcp_status", {"mcpServers": [{"name": "unexpected", "status": "connected"}]}),
            ("mcp_status", {"mcpServers": [{"name": "blazar", "status": "connected",
                    "source": "managed", "serverInfo": {"name":"blazar-workspace"}, "config": self.header["mcp_config"]["mcpServers"]["blazar"]}]}),
        ]:
            with self.subTest(kind=kind):
                path = self.config / ("override-" + kind)
                path.write_text(json.dumps(reply))
                proc = self.launch()
                self.send(proc, {"type":"user", "message":{"role":"user","content":"first private prompt"}})
                self.assertNotEqual(proc.wait(timeout=5), 0)
                self.assertEqual(proc.stdout.read(), b"")
                self.assertFalse((self.config / "model-received-input").exists())
                path.unlink()

    def test_the_cli_model_list_is_passed_on_as_is_before_its_output(self):
        models = [{"value": "default", "displayName": "Default (recommended)", "description": "Opus 5.5"},
                  {"value": "sonnet", "displayName": "Sonnet", "description": "Sonnet 5.5"},
                  {"displayName": "no value"}, "junk"]
        path = self.config / "override-initialize"
        path.write_text(json.dumps({"account": {"apiProvider": "firstParty"}, "models": models}))
        self.addCleanup(lambda: path.exists() and path.unlink())
        proc = self.launch()
        self.assertEqual(self.read(proc), {"ready": True})
        self.assertEqual(self.read(proc), {"type": "blazar_models", "models": models[:2]})
        self.send(proc, {"check": "after"})
        self.assertEqual(self.read(proc), {"echo": {"check": "after"}})
        self.send(proc, {"finish": True})
        self.assertEqual(proc.wait(timeout=4), 0)

    def test_resume_session_lock_safe_settings_and_scoped_cwd(self):
        self.write_status(dict(self.status, email=None, authMethod="oauth_token"))
        first = self.launch()
        self.assertEqual(self.read(first), {"ready": True})
        self.send(first, {"blazar_heartbeat": True})
        nested = {"content":{"blazar_heartbeat":True}}
        self.send(first, nested)
        self.assertEqual(self.read(first), {"echo":nested})
        expected_cwd = str(self.config / "blazar-workspaces" / self.key)
        self.assertEqual(json.loads(self.wait_file("model-started"))["cwd"],expected_cwd)
        dup = self.launch(resume=True)
        self.assertNotEqual(dup.wait(timeout=4), 0)
        self.assertIn(b"already running", dup.stderr.read())
        self.send(first, {"finish":True})
        self.assertEqual(first.wait(timeout=4), 0)
        at = str(uuid.uuid4())
        resumed = self.launch(resume=True, resume_at=at, permission_mode="plan", effort="high", model="sonnet")
        self.assertEqual(self.read(resumed), {"ready": True})
        self.send(resumed, {"check":"resumed"})
        self.assertEqual(self.read(resumed), {"echo":{"check":"resumed"}})
        received = json.loads(self.wait_file("model-started"))
        self.assertEqual(received["cwd"],expected_cwd)
        self.assertIn("--resume", received["args"])
        self.assertNotIn("--session-id", received["args"])
        self.assertIn(at, received["args"])
        self.assertEqual(received["args"][-4:], ["--effort","high","--permission-mode","plan"])
        resumed.stdin.close()
        self.assertNotEqual(resumed.wait(timeout=4), 0)

    def test_heartbeat_expiry_kills_entire_process_group_and_releases_lock(self):
        (self.config / "spawn-child").touch()
        proc = self.launch()
        self.assertEqual(self.read(proc), {"ready":True})
        orphan = int(self.wait_file("child-pid"))
        self.assertFalse(self.stream_image(proc, renew=False))
        self.assertNotEqual(proc.wait(timeout=4), 0)
        self.assertIn(b"heartbeat expired", proc.stderr.read())
        self.assertFalse((self.config / "model-received-input").exists())
        with self.assertRaises(ProcessLookupError):
            os.kill(orphan, 0)
        (self.config / "spawn-child").unlink()
        resumed = self.launch(resume=True)
        self.assertEqual(self.read(resumed), {"ready": True})

    def test_one_frame_carries_eight_full_size_base64_images(self):
        proc = self.launch()
        self.assertEqual(self.read(proc), {"ready": True})
        size = 4 * ((5 * 1024 * 1024 + 2) // 3)
        image = b'"' + b"A" * size + b'"'
        proc.stdin.write(b'{"type":"fixture-image-lengths","images":[')
        for index in range(8):
            if index:
                proc.stdin.write(b",")
            proc.stdin.write(image)
        proc.stdin.write(b"]}\n")
        proc.stdin.flush()
        self.assertEqual(self.read(proc), [size] * 8)

    def test_non_private_cwd_symlink_or_untrusted_mcp_cannot_start_either_process(self):
        altered = {"mcpServers":{"blazar":{"command":sys.executable,
                   "args":["-I","-S","-c","wrong",str(self.session / "mcp")]}}}
        for patch in [{"mcp_config":altered},{"permission_mode":"bypassPermissions"},{"session_id":"bad"}]:
            proc = self.launch(**patch)
            self.assertNotEqual(proc.wait(timeout=4),0)
            self.assertFalse((self.config / "auth-started").exists())
        space = self.config / "blazar-workspaces" / self.key
        space.rmdir()
        space.symlink_to(self.root)
        proc = self.launch()
        self.assertNotEqual(proc.wait(timeout=4),0)
        self.assertFalse((self.config / "auth-started").exists())


class HeartbeatDeadline(unittest.TestCase):
    def setUp(self):
        namespace = {"__name__": "fixture"}
        exec(compile(SUPERVISOR, "fixture-supervisor", "exec"), namespace)
        self.parent = namespace["Parent"]()
        self.start = self.parent.last_heartbeat
        self.timeout = namespace["HEARTBEAT_TIMEOUT"]
        self.refused = namespace["Refused"]

    def test_only_a_timely_heartbeat_can_extend_the_session(self):
        renewed = self.start + self.timeout - 1
        with patch.object(time, "monotonic", return_value=renewed) as now:
            self.parent.check(renew=True)
            now.return_value = self.start + self.timeout + 1
            self.parent.check()
            now.return_value = renewed + self.timeout
            with self.assertRaisesRegex(self.refused, "heartbeat expired"):
                self.parent.check(renew=True)
        self.assertEqual(self.parent.last_heartbeat, renewed)

    def test_even_a_complete_heartbeat_on_model_stdin_cannot_renew(self):
        pulse = b'{"blazar_heartbeat":true}\n'
        user = b'{"type":"user","message":{"role":"user","content":"fixture"}}\n'
        with patch.object(time, "monotonic", return_value=self.start + self.timeout - 1), \
             patch.object(os, "read", return_value=b""):
            self.parent.read(pulse + user)
        self.assertEqual(self.parent.last_heartbeat, self.start)
        self.assertEqual(self.parent.frames.get_nowait(), user)
        self.assertTrue(self.parent.frames.empty())

    def test_queued_input_cannot_start_writing_after_the_deadline(self):
        sink = Mock()
        with patch.object(time, "monotonic", return_value=self.start + self.timeout), \
             patch.object(self.parent.frames, "get", side_effect=[b"queued\n", OSError()]):
            self.parent.feed(sink)
        sink.write.assert_not_called()


class GroupTermination(unittest.TestCase):
    def test_transient_signal_denial_is_retried_until_the_group_is_gone(self):
        namespace = {"__name__": "fixture"}
        exec(compile(SUPERVISOR, "fixture-supervisor", "exec"), namespace)
        proc = Mock(pid=10_000_000)
        with patch.object(os, "killpg", side_effect=[PermissionError(), ProcessLookupError()]) as signal_group:
            namespace["terminate_group"](proc)
        self.assertEqual(signal_group.call_count, 2)
        proc.poll.assert_called_once()
        proc.wait.assert_called_once()


if __name__ == "__main__":
    unittest.main()

