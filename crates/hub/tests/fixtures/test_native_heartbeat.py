"""Exercise the heartbeat relay with private process pipes and a real Unix socket."""
import os
from pathlib import Path
import secrets
import select
import socket
import stat
import subprocess
import sys
import unittest


RELAY = Path(__file__).resolve().parents[2] / "src/workspace_bridge/native_heartbeat.py"


class NativeHeartbeat(unittest.TestCase):
    def setUp(self):
        self.directory = Path("/tmp") / ("blazar-ws." + secrets.token_hex(5))
        self.directory.mkdir(mode=0o700)
        self.addCleanup(self.directory.rmdir)
        self.endpoint = self.directory / "heartbeat"
        self.addCleanup(self.endpoint.unlink, missing_ok=True)

    def launch(self):
        process = subprocess.Popen(
            [sys.executable, "-I", "-S", "-B", str(RELAY), str(self.directory)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env={"HOME": str(self.directory), "PATH": "/usr/bin:/bin"},
        )

        def cleanup():
            if process.poll() is None:
                process.kill()
            process.wait(timeout=5)
            for pipe in (process.stdin, process.stdout, process.stderr):
                pipe.close()

        self.addCleanup(cleanup)
        return process

    def ready(self, process):
        self.assertTrue(select.select([process.stdout], [], [], 5)[0])
        self.assertEqual(process.stdout.readline(), b"ready\n")
        mode = self.endpoint.lstat().st_mode
        self.assertTrue(stat.S_ISSOCK(mode))
        self.assertEqual(mode & 0o077, 0)

    def connect(self):
        peer = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.addCleanup(peer.close)
        peer.settimeout(5)
        peer.connect(str(self.endpoint))
        return peer

    def test_only_notebook_pulses_renew_and_notebook_eof_revokes(self):
        process = self.launch()
        self.ready(process)
        peer = self.connect()
        self.assertFalse(select.select([peer], [], [], 0.2)[0])
        os.write(process.stdin.fileno(), b".")
        self.assertEqual(peer.recv(16), b".")
        process.stdin.close()
        self.assertEqual(peer.recv(16), b"")
        self.assertEqual(process.wait(timeout=5), 0)
        self.assertFalse(self.endpoint.exists())

    def test_pulse_before_supervisor_connect_and_supervisor_exit_first(self):
        process = self.launch()
        self.ready(process)
        os.write(process.stdin.fileno(), b".")
        peer = self.connect()
        self.assertEqual(peer.recv(16), b".")
        peer.close()
        os.write(process.stdin.fileno(), b".")
        self.assertFalse(select.select([process.stdout], [], [], 0.2)[0])
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as other:
            with self.assertRaises(ConnectionRefusedError):
                other.connect(str(self.endpoint))
        process.stdin.close()
        self.assertEqual(process.wait(timeout=5), 0)

    def test_invalid_pulse_revokes_and_never_reaches_supervisor(self):
        process = self.launch()
        self.ready(process)
        peer = self.connect()
        os.write(process.stdin.fileno(), b".")
        self.assertEqual(peer.recv(1), b".")
        os.write(process.stdin.fileno(), b".X.")
        self.assertEqual(peer.recv(16), b"")
        self.assertNotEqual(process.wait(timeout=5), 0)
        self.assertFalse(self.endpoint.exists())

    def test_requires_private_session_directory(self):
        self.directory.chmod(0o750)
        process = self.launch()
        self.assertNotEqual(process.wait(timeout=5), 0)
        self.assertEqual(process.stdout.read(), b"")
        self.assertFalse(self.endpoint.exists())


if __name__ == "__main__":
    unittest.main()
