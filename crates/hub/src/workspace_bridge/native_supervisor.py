"""Run on the verified AMA SSH master with python3 -I -S -c <source> <MCP-client SHA256>."""
import ctypes
import fcntl
import hashlib
import json
import os
import pwd
import queue
import re
import select
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import uuid


HEARTBEAT_TIMEOUT = 12
AUTH_TIMEOUT = 20
INPUT_LIMIT = 64 * 1024 * 1024
DIR_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY
EMAIL_CASE = str.maketrans("ABCDEFGHIJKLMNOPQRSTUVWXYZ", "abcdefghijklmnopqrstuvwxyz")


class Refused(Exception):
    """Only these fixed diagnostics may be returned to the caller."""


def require(check, reason):
    if not check:
        raise Refused(reason)


def private_dir(parent, name):
    try:
        os.mkdir(name, 0o700, dir_fd=parent)
    except FileExistsError:
        pass
    fd = os.open(name, DIR_FLAGS, dir_fd=parent)
    info = os.fstat(fd)
    require(info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o700,
            "Unsafe native session directory")
    return fd


def session_uuid(value):
    require(isinstance(value, str) and str(uuid.UUID(value)) == value and uuid.UUID(value).int != 0,
            "Invalid native session UUID")
    return value


def path_identity(path, directory=False):
    require(os.path.isabs(path) and os.path.realpath(path) == path, "Native path changed")
    info = os.stat(path, follow_symlinks=False)
    if directory:
        require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid()
                and not info.st_mode & 0o022, "Unsafe Claude configuration directory")
        return info.st_dev, info.st_ino
    require(stat.S_ISREG(info.st_mode) and info.st_uid in (0, os.geteuid())
            and not info.st_mode & 0o6022 and os.access(path, os.X_OK), "Unsafe Claude executable")
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns


def validate_mcp(spec, session_dir, client_hash, description_only):
    require(isinstance(session_dir, str) and re.fullmatch(r"/tmp/blazar-ws\.[A-Za-z0-9]{10}", session_dir),
            "Unexpected workspace socket directory")
    info = os.stat(session_dir, follow_symlinks=False)
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.geteuid()
            and stat.S_IMODE(info.st_mode) == 0o700, "Unsafe workspace socket directory")
    if description_only:
        require(spec == {"mcpServers": {}}, "Git descriptions cannot load tools")
        return '{"mcpServers":{}}'
    socket = session_dir + "/mcp"
    info = os.stat(socket, follow_symlinks=False)
    require(stat.S_ISSOCK(info.st_mode) and info.st_uid == os.geteuid(), "Invalid workspace socket")
    require(isinstance(spec, dict) and set(spec) == {"mcpServers"}
            and set(spec["mcpServers"]) == {"blazar"}, "Unexpected workspace tools")
    server = spec["mcpServers"]["blazar"]
    require(isinstance(server, dict) and set(server) == {"command", "args"}, "Unexpected MCP configuration")
    args = server["args"]
    require(os.path.isabs(server["command"]) and os.path.realpath(server["command"]) == os.path.realpath(sys.executable)
            and isinstance(args, list) and len(args) == 5 and args[:3] == ["-I", "-S", "-c"]
            and isinstance(args[3], str) and hashlib.sha256(args[3].encode()).hexdigest() == client_hash
            and args[4] == socket, "Unexpected MCP client")
    return json.dumps(spec, separators=(",", ":"))


class Parent:
    def __init__(self):
        self.stopped = threading.Event()
        self.last_heartbeat = time.monotonic()
        self.frames = queue.Queue(maxsize=256)
        self.mutex = threading.Lock()
        self.pending_bytes = 0

    def connect_heartbeat(self, directory):
        path = os.path.join(directory, "heartbeat")
        info = os.stat(path, follow_symlinks=False)
        require(stat.S_ISSOCK(info.st_mode) and info.st_uid == os.geteuid() and not info.st_mode & 0o077,
                "Unsafe native heartbeat socket")
        ready = threading.Event()

        def listen():
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as control:
                    control.settimeout(HEARTBEAT_TIMEOUT)
                    control.connect(path)
                    while not self.stopped.is_set():
                        pulse = control.recv(256)
                        if not pulse or pulse.strip(b"."):
                            break
                        self.check(renew=True)
                        ready.set()
            except (OSError, Refused):
                pass
            finally:
                self.stopped.set()
                ready.set()

        daemon(listen)
        while not ready.wait(0.05):
            self.check()
        self.check()

    def read(self, initial):
        pending = bytearray(initial)
        scanned = 0
        try:
            while not self.stopped.is_set():
                start = 0
                while True:
                    end = pending.find(b"\n", max(start, scanned))
                    if end < 0:
                        break
                    frame = bytes(pending[start:end + 1])
                    start = end + 1
                    if len(frame) <= 256 and b"blazar_heartbeat" in frame:
                        packet = json.loads(frame)
                        if isinstance(packet, dict) and set(packet) == {"blazar_heartbeat"} and packet["blazar_heartbeat"] is True:
                            # This legacy management frame carries no lease on the data channel.
                            continue
                    with self.mutex:
                        self.pending_bytes += len(frame)
                        require(self.pending_bytes <= INPUT_LIMIT, "Native input exceeds limit")
                    self.frames.put_nowait(frame)
                del pending[:start]
                scanned = len(pending)
                require(len(pending) <= INPUT_LIMIT, "Native input exceeds limit")
                block = os.read(0, 65536)
                if not block:
                    break
                pending.extend(block)
        except (OSError, ValueError, queue.Full, Refused):
            pass
        finally:
            self.stopped.set()

    def feed(self, sink):
        try:
            while not self.stopped.is_set():
                frame = self.frames.get()
                self.check()
                sink.write(frame)
                sink.flush()
                with self.mutex:
                    self.pending_bytes -= len(frame)
        except (OSError, ValueError, Refused):
            pass

    def check(self, *, renew=False):
        with self.mutex:
            now = time.monotonic()
            require(now - self.last_heartbeat < HEARTBEAT_TIMEOUT, "Native supervisor heartbeat expired")
            require(not self.stopped.is_set(), "Native supervisor disconnected")
            if renew:
                self.last_heartbeat = now


def read_header():
    data = bytearray()
    deadline = time.monotonic() + AUTH_TIMEOUT
    while len(data) <= 65536:
        remaining = deadline - time.monotonic()
        require(remaining > 0 and select.select([0], [], [], remaining)[0], "Native launch header timed out")
        block = os.read(0, 8192)
        require(block, "Missing native launch header")
        data.extend(block)
        if b"\n" in data:
            header, rest = data.split(b"\n", 1)
            require(len(header) <= 65536, "Native launch header exceeds limit")
            return json.loads(header), rest
    raise Refused("Native launch header exceeds limit")


def daemon(fn, *args):
    thread = threading.Thread(target=fn, args=args, daemon=True)
    thread.start()
    return thread


def terminate_group(process):
    def send(sig):
        while True:
            try:
                os.killpg(process.pid, sig)
                return True
            except ProcessLookupError:
                return False
            except PermissionError:
                # A Darwin process group can transiently refuse a signal as
                # its last member is reaped. An EPERM is not proof of exit.
                process.poll()
                time.sleep(0.05)
    if send(signal.SIGTERM):
        deadline = time.monotonic() + 1
        while time.monotonic() < deadline and send(0):
            process.poll()
            time.sleep(0.025)
        if send(signal.SIGKILL):
            process.wait()
            # Linux subreaper adopts the CLI's orphans even when container PID 1
            # never collects zombies. Keep the lock until the group is gone.
            while send(0):
                if sys.platform.startswith("linux"):
                    try:
                        while os.waitpid(-process.pid, os.WNOHANG)[0] > 0:
                            pass
                    except ChildProcessError:
                        pass
                time.sleep(0.025)
    process.wait()


def verify_status(process, config, check):
    captured = []
    def read_status():
        try:
            data = process.stdout.read(65537)
            if len(data) <= 65536:
                captured.append(data)
        except OSError:
            pass
    reader = daemon(read_status)
    deadline = time.monotonic() + AUTH_TIMEOUT
    while process.poll() is None or reader.is_alive():
        check()
        require(reader.is_alive() or captured, "Claude identity check failed")
        require(time.monotonic() < deadline, "Claude identity check timed out")
        time.sleep(0.025)
    require(process.returncode == 0 and captured, "Claude identity check failed")
    status = json.loads(captured[0])
    require(isinstance(status, dict) and status.get("loggedIn") is True
            and status.get("authMethod") in ("oauth_token", "claude.ai")
            and status.get("apiProvider") == "firstParty" and status.get("configDirectory") == config,
            "Remote Claude CLI is not authenticated in the configured directory")


def verify_model(process, servers, denied, check):
    """Negotiate with the actual chat process before releasing its first user frame."""
    deadline = time.monotonic() + AUTH_TIMEOUT
    pending = bytearray()
    early = bytearray()
    total = 0

    def response(kind):
        nonlocal total
        rid = str(uuid.uuid4())
        request = {"type": "control_request", "request_id": rid, "request": {"subtype": kind}}
        process.stdin.write(json.dumps(request).encode() + b"\n")
        process.stdin.flush()
        while True:
            check()
            require(time.monotonic() < deadline, "Claude initialization timed out")
            end = pending.find(b"\n")
            if end < 0:
                if not select.select([process.stdout], [], [], 0.1)[0]:
                    continue
                chunk = os.read(process.stdout.fileno(), 65536)
                require(chunk, "Claude exited during initialization")
                total += len(chunk)
                require(total <= 4 * 1024 * 1024, "Claude initialization exceeded its output limit")
                pending.extend(chunk)
                continue
            frame = bytes(pending[:end + 1])
            del pending[:end + 1]
            msg = json.loads(frame)
            require(isinstance(msg, dict), "Unexpected Claude initialization response")
            if msg.get("type") == "system" and msg.get("subtype") == "init":
                early.extend(frame)
            if msg.get("type") != "control_response":
                continue
            reply = msg.get("response", {})
            require(reply.get("request_id") == rid and reply.get("subtype") == "success"
                    and isinstance(reply.get("response"), dict), "Claude rejected initialization")
            return reply["response"]

    init = response("initialize")
    account = init.get("account", {})
    require(isinstance(account, dict) and account.get("apiProvider", "firstParty") == "firstParty",
            "Invalid remote Claude provider")
    models = models_frame(init.get("models"))
    while True:
        active = response("mcp_status").get("mcpServers")
        require(isinstance(active, list), "Claude did not report its tool servers")
        if not servers:
            require(not active, "Git descriptions cannot use a tool server")
            break
        if not active:
            time.sleep(0.15)
            continue
        require(len(active) == 1 and isinstance(active[0], dict) and active[0].get("name") == "blazar",
                "Unexpected Claude tool server")
        server = active[0]
        if server.get("status") == "pending":
            time.sleep(0.15)
            continue
        reported = server.get("config")
        source = server.get("source", server.get("scope"))
        matches_config = (isinstance(reported, dict) and reported.get("type", "stdio") == "stdio"
                          and not reported.get("env") and all(reported.get(k) == v for k, v in servers["blazar"].items()))
        require(server.get("status") == "connected" and server.get("serverInfo", {}).get("name") == "blazar-workspace"
                and source in (None, "dynamic")
                and (matches_config or (reported is None and source == "dynamic")),
                "Claude did not connect to the registered workspace service")
        tools = server.get("tools")
        if tools is not None:
            allowed = {"Read", "List", "Glob", "Grep", "Write", "Edit"}.difference(denied)
            require(isinstance(tools, list) and all(isinstance(t, dict)
                    and isinstance(t.get("name"), str) and t["name"].removeprefix("mcp__blazar__") in allowed
                    for t in tools), "Claude reported unexpected workspace tools")
        break
    return models + bytes(early + pending)


MAX_MODELS = 64


def models_frame(models):
    """The CLI's own model list, passed on as-is ahead of its output, so the
    hub can show what this account's CLI offers without asking anywhere else."""
    if not isinstance(models, list):
        return b""
    kept = [m for m in models[:MAX_MODELS] if isinstance(m, dict) and isinstance(m.get("value"), str)]
    if not kept:
        return b""
    return json.dumps({"type": "blazar_models", "models": kept}, ensure_ascii=False).encode() + b"\n"


def send_output(source, parent, first):
    try:
        while True:
            data = first or os.read(source.fileno(), 65536)
            first = b""
            if not data:
                return
            view = memoryview(data)
            while view:
                view = view[os.write(1, view):]
    except OSError:
        parent.stopped.set()


def run():
    parent = Parent()
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: parent.stopped.set())
    os.umask(0o077)
    if sys.platform.startswith("linux"):
        require(ctypes.CDLL(None).prctl(36, 1, 0, 0, 0) == 0, "Cannot supervise native process group")
    require(len(sys.argv) == 2 and re.fullmatch("[0-9a-f]{64}", sys.argv[1]), "Missing trusted MCP client digest")
    header, rest = read_header()
    required = {"executable", "config_dir", "cwd", "mcp_config", "session_id", "workspace_key"}
    optional = {"model", "effort", "permission_mode", "resume", "resume_at", "settings"}
    require(isinstance(header, dict) and required <= set(header) <= required | optional, "Invalid native launch header")
    executable, config = header["executable"], header["config_dir"]
    binary_identity = path_identity(executable)
    config_identity = path_identity(config, directory=True)
    config_fd = os.open(config, DIR_FLAGS)
    binary_fd = os.open(executable, os.O_RDONLY | os.O_NOFOLLOW)
    require((os.fstat(config_fd).st_dev, os.fstat(config_fd).st_ino) == config_identity
            and (os.fstat(binary_fd).st_dev, os.fstat(binary_fd).st_ino) == binary_identity[:2],
            "Native paths changed during startup")
    fd_prefix = "/proc/self/fd/" if sys.platform.startswith("linux") else "/dev/fd/"
    binary = fd_prefix + str(binary_fd)
    settings = header.get("settings", {})
    require(isinstance(settings, dict) and set(settings) <=
            {"instructions", "fast_mode", "thinking", "output_style", "allowed_tools", "disallowed_tools", "description_only"},
            "Invalid native session settings")
    description_only = settings.get("description_only", False)
    require(type(description_only) is bool, "Invalid native session mode")
    if description_only:
        require(all(header.get(key) is None for key in ("model", "effort", "permission_mode", "resume_at"))
                and header.get("resume", False) is False and not settings.get("disallowed_tools") and not settings.get("allowed_tools")
                and all(settings.get(key) is None for key in ("instructions", "fast_mode", "thinking", "output_style")),
                "Git descriptions cannot load session options")
    mcp = validate_mcp(header["mcp_config"], header["cwd"], sys.argv[1], description_only)
    # Darwin cannot exec /dev/fd/N. A private hard link to the already-open
    # inode provides the same pin; refuse if the filesystems do not permit it.
    if sys.platform == "darwin":
        pinned_dir = tempfile.TemporaryDirectory(dir=header["cwd"])
        binary = os.path.join(pinned_dir.name, "cli")
        os.link(executable, binary, follow_symlinks=False)
        require(os.path.samestat(os.stat(binary, follow_symlinks=False), os.fstat(binary_fd)),
                "Native executable changed during pinning")
    sid = session_uuid(header["session_id"])
    workspace_key = header["workspace_key"]
    require(isinstance(workspace_key, str) and re.fullmatch("[0-9a-f]{64}", workspace_key), "Invalid workspace identifier")
    state_fd = config_fd
    if description_only:
        temporary_state = tempfile.TemporaryDirectory(dir=header["cwd"])
        state_fd = os.open(temporary_state.name, DIR_FLAGS)
    workspaces = private_dir(state_fd, "blazar-workspaces")
    workdir = private_dir(workspaces, workspace_key)
    require(not os.listdir(workdir), "Native working directory must be empty")
    os.fchdir(workdir)
    locks = private_dir(state_fd, "blazar-session-locks")
    lock = os.open(sid, os.O_NOFOLLOW | os.O_CREAT | os.O_RDWR | os.O_NONBLOCK, 0o600, dir_fd=locks)
    info = os.fstat(lock)
    require(stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o600
            and info.st_nlink == 1, "Unsafe native session lock")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        raise Refused("Native session is already running")
    resume = header.get("resume", False)
    require(type(resume) is bool, "Invalid native resume option")
    args = ["--restricted", "--strict-mcp-config", "--tools", "", "--mcp-config", mcp, "-p",
            "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
            "--permission-prompt-tool", "stdio", "--replay-user-messages"]
    if description_only:
        args.extend(["--no-session-persistence", "--disable-slash-commands", "--model", "haiku"])
    else:
        args.extend(["--resume" if resume else "--session-id", sid])
    if header.get("resume_at") is not None:
        require(resume, "A resume anchor requires a resumed session")
        args.extend(["--resume-session-at", session_uuid(header["resume_at"])])
    if header.get("model") is not None:
        model = header["model"]
        require(isinstance(model, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:/\[\]-]{0,79}", model), "Invalid native model")
        args.extend(["--model", model])
    for key, flag, values in [
        ("effort", "--effort", ("low", "medium", "high", "xhigh", "max")),
        ("permission_mode", "--permission-mode", ("default", "plan", "acceptEdits")),
    ]:
        if header.get(key) is not None:
            require(header[key] in values, "Invalid native CLI option")
            args.extend([flag, header[key]])
    flags = {}
    for key, flag in [("fast_mode", "fastMode"), ("thinking", "alwaysThinkingEnabled")]:
        if settings.get(key) is not None:
            require(type(settings[key]) is bool, "Invalid native flag setting")
            flags[flag] = settings[key]
    style = settings.get("output_style")
    if style is not None:
        require(isinstance(style, str) and 0 < len(style) <= 60 and not re.search(r"[\x00-\x1f\x7f-\x9f]", style),
                "Invalid native output style")
        flags["outputStyle"] = style
    if flags:
        args.extend(["--settings", json.dumps(flags, separators=(",", ":"))])
    denied = settings.get("disallowed_tools", [])
    allowed = settings.get("allowed_tools", [])
    for tools in (denied, allowed):
        require(type(tools) is list and len(tools) <= 6 and len(set(tools)) == len(tools)
                and all(t in ("Read", "List", "Glob", "Grep", "Write", "Edit") for t in tools),
                "Invalid workspace tool restriction")
    if denied:
        args.extend(["--disallowedTools", *["mcp__blazar__" + t for t in denied]])
    auto_approved = ["mcp__blazar__" + name for name in allowed if name not in denied]
    if auto_approved:
        args.extend(["--allowedTools", *auto_approved])
    instructions = settings.get("instructions")
    prompt_file = None
    if instructions is not None:
        require(isinstance(instructions, str) and "\0" not in instructions and len(instructions.encode()) <= 32768,
                "Invalid native profile instructions")
        prompt_file = tempfile.TemporaryFile(dir=header["cwd"])
        prompt_file.write(instructions.encode())
        prompt_file.seek(0)
        args.extend(["--append-system-prompt-file", fd_prefix + str(prompt_file.fileno())])
    env = {"HOME": pwd.getpwuid(os.geteuid()).pw_dir, "PATH": "/usr/local/bin:/usr/bin:/bin",
           "CLAUDE_CONFIG_DIR": config, "CI": "1", "DISABLE_AUTOUPDATER": "1",
           "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "BROWSER": "/usr/bin/false"}
    # Provisioned on the AMA only. Never accept a credential in the launch header.
    try:
        token_fd = os.open("blazar-setup-token", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=config_fd)
    except FileNotFoundError:
        pass
    else:
        with os.fdopen(token_fd, "rb") as token_file:
            meta = os.fstat(token_file.fileno())
            require(stat.S_ISREG(meta.st_mode) and meta.st_uid == os.geteuid()
                    and meta.st_mode & 0o077 == 0 and meta.st_nlink == 1,
                    "Remote token file must be private")
            raw = token_file.read(4097)
            require(len(raw) <= 4096 and re.fullmatch(rb"sk-ant-oat[A-Za-z0-9_-]+\n?", raw),
                    "Invalid remote setup token")
            env["CLAUDE_CODE_OAUTH_TOKEN"] = raw.rstrip(b"\n").decode("ascii")
    def check():
        parent.check()
        require(path_identity(executable) == binary_identity and path_identity(config, directory=True) == config_identity,
                "Registered Claude environment changed")
        for base, name, fd in [(state_fd, "blazar-workspaces", workspaces), (workspaces, workspace_key, workdir),
                               (state_fd, "blazar-session-locks", locks), (locks, sid, lock)]:
            current = os.stat(name, dir_fd=base, follow_symlinks=False)
            pinned = os.fstat(fd)
            require(os.path.samestat(current, pinned) and current.st_uid == os.geteuid()
                    and stat.S_IMODE(current.st_mode) == (0o600 if fd == lock else 0o700),
                    "Native session directory or lock changed")
    def start(argv, stdin, extra_fds=()):
        check()
        return subprocess.Popen([executable, *argv], executable=binary, pass_fds=(binary_fd, lock, *extra_fds), start_new_session=True,
                                env=env, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    daemon(parent.read, rest)
    parent.connect_heartbeat(header["cwd"])
    auth = start(["--restricted", "auth", "status"], subprocess.DEVNULL)
    try:
        verify_status(auth, config, check)
    finally:
        terminate_group(auth)
    model = start(args, subprocess.PIPE, (prompt_file.fileno(),) if prompt_file is not None else ())
    try:
        first = verify_model(model, header["mcp_config"]["mcpServers"],
                             settings.get("disallowed_tools", []), check)
        os.write(1, b'{"ready":true}\n')
        daemon(parent.feed, model.stdin)
        output = daemon(send_output, model.stdout, parent, first)
        while model.poll() is None:
            check()
            time.sleep(0.05)
    finally:
        terminate_group(model)
    while output.is_alive():
        check()
        output.join(0.05)
    return model.returncode if model.returncode >= 0 else 1


if __name__ == "__main__":
    try:
        sys.exit(run())
    except Refused as error:
        print(str(error), file=sys.stderr)
        sys.exit(1)
    except OSError as error:
        # Numeric errno helps diagnose filesystem/process differences without
        # emitting filenames, credential content or subprocess diagnostics.
        print("Native Claude supervisor I/O error (errno %s)" % error.errno, file=sys.stderr)
        sys.exit(1)
    except Exception:
        # In particular, never print status JSON, subprocess output or exception payloads.
        print("Native Claude supervisor could not validate or run the session", file=sys.stderr)
        sys.exit(1)
