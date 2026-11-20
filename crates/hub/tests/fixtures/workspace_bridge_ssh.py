#!/usr/bin/python3
"""A fixture SSH multiplexer with real UNIX socket forwarding and no network access."""
import json
import os
from pathlib import Path
import select
import shlex
import socket
import subprocess
import sys
import threading
import time


def ssh_options(argv):
    """Extract actual -o arguments without treating the ProxyCommand body as outer options."""
    options = {}
    it = iter(argv)
    for arg in it:
        if arg == "--":
            break
        if arg == "-o":
            value = next(it)
        elif arg.startswith("-o"):
            value = arg[2:]
        else:
            continue
        key, sep, value = value.partition("=")
        assert sep
        options.setdefault(key.lower(), []).append(value)
    return options


def check_ama_route(argv):
    outer = ssh_options(argv)
    routes = outer.get("proxycommand", [])
    assert len(routes) == 1
    jump = shlex.split(routes[0])
    if jump[:1] == ["exec"]:
        jump = jump[1:]
    assert jump[0] == "/usr/bin/ssh" and jump[-4:] == ["-W", "[%h]:%p", "--", "ali"]
    assert "-J" not in argv and "-J" not in jump
    assert jump[jump.index("-S") + 1] == "none"
    inner = ssh_options(jump[1:])
    assert inner.get("proxycommand") == ["none"]
    assert inner.get("clearallforwardings") == ["yes"] and inner.get("controlmaster") == ["no"]
    required = {
        "batchmode": "yes", "stricthostkeychecking": "yes",
        "checkhostip": "no", "updatehostkeys": "no",
        "forwardagent": "no", "forwardx11": "no", "permitlocalcommand": "no",
    }
    for options in (outer, inner):
        for key, expected in required.items():
            assert set(options.get(key, ())) == {expected}, key


args = sys.argv[1:]
bin_dir = Path(__file__).parent
host = args[args.index("--") + 1]
assert host in ("src-fixture", "ama-0", "ama-1")
source_host = host in ("src-fixture", "ama-0")
assert "CLAUDE_CODE_OAUTH_TOKEN" not in os.environ
control = Path(args[args.index("-S") + 1])
assert control.parent.stat().st_mode & 0o777 == 0o700
marker = bin_dir / (host + ".master")
request = control.with_name("request")
ack = control.with_name("ack")

if "-M" not in args:
    assert "-J" not in args
    assert args[args.index("-F") + 1] == "/dev/null"
    assert marker.read_text() == str(control)
    if "-O" not in args:
        assert ssh_options(args).get("proxycommand") == ["/usr/bin/false"]
        assert host == "ama-1" and all(x in args for x in (
            "ControlMaster=no", "ProxyCommand=/usr/bin/false", "BatchMode=yes", "StrictHostKeyChecking=yes",
            "ForwardAgent=no", "ForwardX11=no", "ClearAllForwardings=yes", "PermitLocalCommand=no"))
        (bin_dir / "native-exec").touch()
        os.execv("/bin/sh", ["/bin/sh", "-c", args[-1]])
    assert args[args.index("-O") + 1] == "forward"
    assert all(value == "/usr/bin/false" for value in ssh_options(args).get("proxycommand", ()))
    direction = "-L" if source_host else "-R"
    (bin_dir / (host + ".forward")).touch()
    listen, target = args[args.index(direction) + 1].split(":")
    assert listen.startswith("/tmp/blazar-") and target.startswith("/tmp/blazar-")
    if (bin_dir / ("reject" + direction)).exists():
        sys.exit(1)
    pending = request.with_suffix(".new")
    pending.write_text(json.dumps([listen, target]))
    pending.rename(request)
    for _ in range(500):
        if ack.exists():
            sys.exit(0)
        time.sleep(0.01)
    sys.exit(1)

assert all(option in args for option in (
    "-T", "ControlPersist=no", "BatchMode=yes", "StrictHostKeyChecking=yes",
    "ForwardAgent=no", "ForwardX11=no", "ClearAllForwardings=yes", "PermitLocalCommand=no",
))
if host in ("ama-0", "ama-1"):
    check_ama_route(args)
else:
    assert "-J" not in args
    assert all(p == "none" for p in ssh_options(args).get("proxycommand", ()))
marker.write_text(str(control))


def relay(client, target):
    with client, socket.socket(socket.AF_UNIX) as peer:
        peer.connect(target)
        streams = {client: peer, peer: client}
        try:
            while streams:
                for source in select.select(list(streams), [], [])[0]:
                    data = source.recv(65536)
                    if data:
                        streams[source].sendall(data)
                    else:
                        streams.pop(source).shutdown(socket.SHUT_WR)
        except OSError:
            pass


child = None
directory = None
listener = None
listen = None
try:
    if source_host:
        if (bin_dir / "bad-socket").exists():
            print(json.dumps({"socket": "/tmp/blazar-workspace-AAAAAA/../other/mcp","protected_paths_version":1}), flush=True)
        elif (bin_dir / "old-helper").exists():
            print(json.dumps({"socket":"/tmp/blazar-workspace-AAAAAA/mcp"}),flush=True)
        else:
            launch = shlex.split(args[-1])
            assert launch[:3] == ["exec", "/bin/sh", "-c"] and launch[4] == "sh"
            assert "/usr/bin/python3 -I -B -S" in launch[3] and "command -v" not in launch[3]
            assert "os.execve(fd" in launch[5] and "SOURCE_BIN_DIRS = " in launch[5]
            assert launch[6] == "__mcp-workspace"
            # Simulate only the remote machine and its installed binary. Never run
            # the production installer lookup against the real test host's home.
            helper = next((bin_dir / name for name in ("blazar-mcp", "blazar-hub")
                           if (bin_dir / name).is_file()), None)
            if helper is None:
                sys.exit(1)
            with (bin_dir / "mock-source.log").open("ab") as log:
                child = subprocess.Popen([str(helper), *launch[6:]], stdin=subprocess.PIPE,
                                         stdout=subprocess.PIPE, stderr=log)
            ready = child.stdout.readline()
            if not ready:
                sys.exit(1)
            (bin_dir / "source.socket").write_text(json.loads(ready)["socket"])
            sys.stdout.buffer.write(ready)
            sys.stdout.buffer.flush()
    else:
        import secrets
        if (bin_dir / "hold-account-handshake").exists():
            os.read(0, 1)
            sys.exit(0)
        directory = Path("/tmp/blazar-ws." + secrets.token_hex(5))
        directory.mkdir(mode=0o700)
        print(directory, flush=True)
        print(sys.executable, flush=True)
        location = bin_dir / "fixture-native-location.json"
        if location.exists():
            print(location.read_text(), flush=True)
    while not (bin_dir / ("disconnect-" + host)).exists():
        if child and child.poll() is not None:
            break
        if not listener and request.exists():
            listen, target = json.loads(request.read_text())
            listener = socket.socket(socket.AF_UNIX)
            listener.bind(listen)
            listener.listen()
            ack.touch()
        ready = select.select([0, listener] if listener else [0], [], [], 0.02)[0]
        if 0 in ready and not os.read(0, 1):
            break
        if listener in ready:
            conn, _ = listener.accept()
            threading.Thread(target=relay, args=(conn, target), daemon=True).start()
finally:
    if child:
        child.stdin.close()
        child.wait(timeout=5)
    if listener:
        listener.close()
        Path(listen).unlink(missing_ok=True)
    if directory:
        directory.rmdir()
