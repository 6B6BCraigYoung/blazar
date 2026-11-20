#!/usr/bin/python3
"""Stand-in for the two CLI invocations; every file accessed is a test fixture."""
import json
import os
from pathlib import Path
import pwd
import select
import subprocess
import sys
import time


def edit_notebook(server, replacement):
    # The model receives only the relative filename. Get the original text
    # exclusively through the MCP command supplied to the simulated AMA CLI.
    assert all(name not in os.environ for name in ("ANTHROPIC_BASE_URL", "HTTPS_PROXY", "ALL_PROXY"))
    with subprocess.Popen(
        [server["command"], *server["args"]],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    ) as peer:
        def call(request_id, name, **arguments):
            frame = {"jsonrpc": "2.0", "id": request_id, "method": "tools/call",
                     "params": {"name": name, "arguments": arguments}}
            peer.stdin.write(json.dumps(frame) + "\n")
            peer.stdin.flush()
            assert select.select([peer.stdout], [], [], 5)[0], "workspace tool timed out"
            reply = json.loads(peer.stdout.readline())
            assert reply["id"] == request_id
            return reply["result"]

        def read_note(request_id):
            result = call(request_id, "Read", file_path="notes.txt")
            assert not result["isError"]
            line = result["content"][0]["text"]
            assert line.startswith("1\t") and line.endswith("\n")
            return line[2:-1]

        try:
            before = read_note(1)
            edit = call(2, "Edit", file_path="notes.txt", old_string=before, new_string=replacement)
            after = read_note(3)
            outside = call(4, "Read", file_path="../outside.txt")
            return {"before": before, "after": after, "edit_denied": edit["isError"],
                    "outside_denied": outside["isError"]}
        finally:
            peer.stdin.close()
            try:
                peer.wait(timeout=5)
            except subprocess.TimeoutExpired:
                peer.kill()
                peer.wait()
                raise


config = Path(os.environ["CLAUDE_CONFIG_DIR"])
args = sys.argv[1:]
assert "ANTHROPIC_API_KEY" not in os.environ and "CLAUDE_CODE_OAUTH_TOKEN" not in os.environ
assert "HTTP_PROXY" not in os.environ and "PYTHONPATH" not in os.environ
assert os.environ["HOME"] == pwd.getpwuid(os.geteuid()).pw_dir

if args == ["--restricted", "auth", "status"]:
    (config / "auth-started").touch()
    while (config / "hold-auth").exists():
        time.sleep(0.02)
    print("DO-NOT-EXPOSE-STATUS-STDERR", file=sys.stderr)
    print((config / "status.json").read_text(), flush=True)
    sys.exit(0)

assert args[0] == "--restricted" and "--strict-mcp-config" in args
assert args[args.index("--tools") + 1] == ""
assert args[args.index("--input-format") + 1] == args[args.index("--output-format") + 1] == "stream-json"
assert args[args.index("--permission-prompt-tool") + 1] == "stdio"
assert set(os.listdir(".")) == set()
servers = json.loads(args[args.index("--mcp-config") + 1])["mcpServers"]
description_only = "--no-session-persistence" in args
if description_only:
    assert not servers and "--disable-slash-commands" in args and "--resume" not in args and "--session-id" not in args
    assert args[args.index("--model") + 1] == "haiku"
else:
    server = servers["blazar"]
if "--append-system-prompt-file" in args:
    text = Path(args[args.index("--append-system-prompt-file") + 1]).read_text()
    (config / "received-instructions").write_text(text)
(config / "model-started").write_text(json.dumps(dict(args=args, cwd=os.getcwd(), pid=os.getpid())))
if (config / "spawn-child").exists():
    child = subprocess.Popen([sys.executable, "-I", "-S", "-c", "import signal,time;signal.signal(signal.SIGTERM,signal.SIG_IGN);time.sleep(90)"])
    (config / "child-pid").write_text(str(child.pid))
for line in sys.stdin.buffer:
    value = json.loads(line)
    if value.get("type") == "control_request" and value["request"]["subtype"] in ("initialize", "mcp_status"):
        if value["request"]["subtype"] == "initialize":
            email = json.loads((config / "status.json").read_text())["email"]
            response = {"account": {"email": email}, "models": []}
        else:
            reported = [] if description_only else [{"name": "blazar", "status": "connected",
                "source": "dynamic", "serverInfo": {"name": "blazar-workspace"}, "config": server}]
            response = {"mcpServers": reported}
        override = config / ("override-" + value["request"]["subtype"])
        if override.exists():
            response = json.loads(override.read_text())
        print(json.dumps({"type":"control_response","response":{"subtype":"success",
              "request_id":value["request_id"],"response":response}}), flush=True)
        continue
    (config / "model-received-input").touch()
    if description_only:
        assert value["type"] == "user" and isinstance(value["message"]["content"], str)
        print(json.dumps({"type":"result","subtype":"success","is_error":False,"result":"fixture description"}), flush=True)
        continue
    if value == {"finish": True}:
        sys.exit(0)
    if value.get("type") == "fixture-image-lengths":
        print(json.dumps([len(image) for image in value["images"]]), flush=True)
        continue
    content = value["message"]["content"] if value.get("type") == "user" else None
    if content == "list-fixture-tools":
        peer = subprocess.Popen([server["command"], *server["args"]], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        output, _ = peer.communicate(b'{"jsonrpc":"2.0","id":1,"method":"tools/list"}\n', timeout=4)
        tools = [t["name"] for t in json.loads(output)["result"]["tools"]]
        print(json.dumps({"fixture_tools": tools}), flush=True)
    elif isinstance(content, str) and content.startswith("edit-notebook-fixture:"):
        replacement = content.split(":", 1)[1]
        print(json.dumps({"fixture_edit": edit_notebook(server, replacement)}), flush=True)
    else:
        print(json.dumps({"echo": value}), flush=True)

