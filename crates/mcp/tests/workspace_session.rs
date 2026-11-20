#![cfg(unix)]

#[test]
fn a_home_grant_hides_host_credentials_but_retains_project_claude_files() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("fixture-home");
    for dir in [".ssh", ".claude", "custom-state/private", "project/.claude"] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
        std::fs::write(home.join(dir).join("CLAUDE.md"), format!("needle {dir}")).unwrap();
    }
    std::fs::hard_link(home.join(".ssh/CLAUDE.md"), home.join("project/innocent")).unwrap();
    let mut process = Command::new(env!("CARGO_BIN_EXE_blazar-mcp"))
        .env_clear()
        .env("HOME", &home)
        .args(["__mcp-workspace", "--root"])
        .arg(&home)
        .args(["--writable", "--protect-path"])
        .arg(home.join("custom-state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = process.stdin.take().unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap());
    let mut call = |name: &str, args: Value| {
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].clone()
    };
    let list = call("List", json!({"path":"."}));
    let list: Value = serde_json::from_str(list["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        list["entries"],
        json!([{"kind":"directory","name":"project"}])
    );
    assert_eq!(
        call("Glob", json!({"pattern":"**/CLAUDE.md"}))["content"][0]["text"],
        "project/.claude/CLAUDE.md"
    );
    let grep = call("Grep", json!({"pattern":"needle","output_mode":"content"}));
    assert_eq!(
        grep["content"][0]["text"],
        "project/.claude/CLAUDE.md:1:needle project/.claude"
    );
    for path in [
        ".ssh/CLAUDE.md",
        ".claude/CLAUDE.md",
        "custom-state/private/CLAUDE.md",
        "project/innocent",
    ] {
        assert_eq!(call("Read", json!({"file_path":path}))["isError"], true);
        assert_eq!(
            call("Write", json!({"file_path":path,"content":"x"}))["isError"],
            true
        );
    }
    drop(input);
    assert!(process.wait().unwrap().success());
}
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::process::{Command, Stdio};

use base64::Engine;
use serde_json::{Value, json};

#[test]
fn workspace_session_reads_only_its_pinned_directory_and_ends_on_eof() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("selected");
    let other = tmp.path().join("other");
    for (dir, text) in [(&root, "one\ntwo\n"), (&other, "other workspace\n")] {
        std::fs::create_dir(dir).unwrap();
        std::fs::write(dir.join("notes"), text).unwrap();
    }
    let picture = image::RgbImage::from_pixel(3, 2, image::Rgb([15, 35, 55]));
    picture.save(root.join("fixture.png")).unwrap();
    let png = std::fs::read(root.join("fixture.png")).unwrap();
    std::fs::write(other.join("outside.png"), &png).unwrap();
    symlink(other.join("outside.png"), root.join("link.png")).unwrap();
    std::fs::write(root.join("broken.png"), b"not a picture").unwrap();
    std::fs::File::create(root.join("large.png"))
        .unwrap()
        .set_len(blazar_mcp::picture::MAX_IMAGE_BYTES + 1)
        .unwrap();
    symlink(&other, root.join("elsewhere")).unwrap();
    symlink(other.join("notes"), root.join("alias")).unwrap();
    let mut process = Command::new(env!("CARGO_BIN_EXE_blazar-mcp"))
        .env_clear()
        .env("HOME", tmp.path())
        .args(["__mcp-workspace", "--root"])
        .arg(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = process.stdin.take().unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap());
    let mut request = |method, params: Value| {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
        )
        .unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].clone()
    };
    assert_eq!(
        request("initialize", json!({}))["serverInfo"]["name"],
        "blazar-workspace"
    );
    let tools = request("tools/list", json!({}))["tools"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["Read", "List", "Glob", "Grep"]
    );

    let found = request(
        "tools/call",
        json!({"name":"Glob","arguments":{"pattern":"**/notes"}}),
    );
    assert_eq!(found["content"][0]["text"], "notes");
    let found = request(
        "tools/call",
        json!({"name":"Grep","arguments":{"pattern":"one|other","path":"notes","output_mode":"content"}}),
    );
    assert_eq!(found["content"][0]["text"], "notes:1:one");
    for tool in ["Grep", "Glob"] {
        for path in ["elsewhere", "../other", ".git", ".blazar-write-fixture"] {
            let answer = request(
                "tools/call",
                json!({"name":tool,"arguments":{"pattern":"x","path":path}}),
            );
            assert_eq!(answer["isError"], true, "{tool} {path}");
        }
    }
    let list = |dir: &str| json!({"name":"List","arguments":{"path":dir}});
    let listed = request("tools/call", list("."));
    let contents: Value =
        serde_json::from_str(listed["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(contents["truncated"], false);
    let entries = contents["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry["name"] == "fixture.png" && entry["kind"] == "file")
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["name"] == "elsewhere" && entry["kind"] == "symlink")
    );
    assert!(!entries.iter().any(|entry| entry["name"] == "outside.png"));
    for path in ["elsewhere", "../other"] {
        assert_eq!(request("tools/call", list(path))["isError"], true);
    }
    let read =
        |path: &str| json!({"name":"Read","arguments":{"file_path":path,"offset":2,"limit":1}});
    let result = request("tools/call", read("notes"));
    assert_eq!(result["content"][0]["text"], "2\ttwo\n");
    let image = request("tools/call", read("fixture.png"));
    assert_eq!(image["isError"], false);
    let content = &image["content"];
    assert!(content[0]["text"].as_str().unwrap().contains("3×2"));
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(content[1]["data"].as_str().unwrap())
            .unwrap(),
        png
    );
    for path in [
        "../other/notes",
        "../other/outside.png",
        "link.png",
        "broken.png",
        "large.png",
        "elsewhere/notes",
        "alias",
        other.join("notes").to_str().unwrap(),
    ] {
        assert_eq!(request("tools/call", read(path))["isError"], true, "{path}");
    }
    assert_eq!(
        request(
            "tools/call",
            json!({"name":"Read","arguments":{"file_path":"notes","root":other}})
        )["isError"],
        true
    );
    assert_eq!(
        request("tools/call", json!({"name":"Bash","arguments":{}}))["isError"],
        true
    );
    let denied = request(
        "tools/call",
        json!({"name":"Write","arguments":{"file_path":"notes","content":"unauthorized"}}),
    );
    assert_eq!(denied["isError"], true);
    assert_eq!(
        std::fs::read_to_string(root.join("notes")).unwrap(),
        "one\ntwo\n"
    );
    // A relocated or redirected grant must be renewed before serving further files.
    std::fs::rename(&root, tmp.path().join("moved")).unwrap();
    symlink(&other, &root).unwrap();
    assert_eq!(request("tools/call", list("."))["isError"], true);
    drop(input);
    assert!(process.wait().unwrap().success());
}

#[test]
fn closing_the_session_revokes_its_connected_socket() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("file"), "selected file").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_blazar-mcp"))
        .env_clear()
        .env("HOME", tmp.path())
        .args(["__mcp-workspace", "--root"])
        .arg(tmp.path())
        .args([
            "--socket",
            "--writable",
            "--deny-tool",
            "Edit",
            "--deny-tool",
            "Grep",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let endpoint = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .next()
        .expect("workspace server must announce its private socket")
        .unwrap();
    let metadata: Value = serde_json::from_str(&endpoint).unwrap();
    let path = Path::new(metadata["socket"].as_str().unwrap());
    assert_eq!(
        path.parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let attach = || {
        let socket = UnixStream::connect(path).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        BufReader::new(socket)
    };
    drop(attach());
    let mut client = attach();
    writeln!(
        client.get_mut(),
        "{}",
        json!({"jsonrpc":"2.0","id":0,"method":"tools/list"})
    )
    .unwrap();
    let mut reply = String::new();
    client.read_line(&mut reply).unwrap();
    let listed: Value = serde_json::from_str(&reply).unwrap();
    let names: Vec<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Read", "List", "Glob", "Write"]);
    writeln!(client.get_mut(), "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"Edit","arguments":{"file_path":"file","old_string":"selected file","new_string":"modified"}}})).unwrap();
    reply.clear();
    client.read_line(&mut reply).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["result"]["isError"],
        true
    );
    writeln!(
        client.get_mut(),
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"Read","arguments":{"file_path":"file"}}})
    )
    .unwrap();
    reply.clear();
    client.read_line(&mut reply).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["result"]["content"][0]["text"],
        "1\tselected file\n"
    );
    writeln!(client.get_mut(), "{}", json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"Write","arguments":{"file_path":"created","content":"saved before revocation"}}})).unwrap();
    reply.clear();
    client.read_line(&mut reply).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["result"]["isError"],
        false
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("created")).unwrap(),
        "saved before revocation"
    );
    drop(child.stdin.take());
    reply.clear();
    assert_eq!(client.read_line(&mut reply).unwrap(), 0);
    assert!(child.wait().unwrap().success());
    assert!(!path.exists());
    assert!(UnixStream::connect(path).is_err());
}

#[test]
fn writable_session_edits_only_regular_files_in_its_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let external = tmp.path().join("external");
    std::fs::write(&external, "private").unwrap();
    symlink(&external, root.join("link")).unwrap();
    symlink(tmp.path(), root.join("sibling")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_blazar-mcp"))
        .env_clear()
        .env("HOME", tmp.path())
        .args(["__mcp-workspace", "--writable", "--root"])
        .arg(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut rpc = |method, params: Value| {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":method,"params":params})
        )
        .unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].clone()
    };
    let tools = rpc("tools/list", json!({}));
    let names: Vec<_> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Read", "List", "Glob", "Grep", "Write", "Edit"]);
    let write =
        |path: &str| json!({"name":"Write","arguments":{"file_path":path,"content":"note note"}});
    assert_eq!(rpc("tools/call", write("src/log"))["isError"], false);
    let edit = |all| json!({"name":"Edit","arguments":{"file_path":"src/log","old_string":"note","new_string":"ok","replace_all":all}});
    assert_eq!(rpc("tools/call", edit(false))["isError"], true);
    assert_eq!(
        std::fs::read_to_string(root.join("src/log")).unwrap(),
        "note note"
    );
    assert_eq!(rpc("tools/call", edit(true))["isError"], false);
    assert_eq!(
        std::fs::read_to_string(root.join("src/log")).unwrap(),
        "ok ok"
    );
    for path in ["link", "sibling/external", "../external", ".git/config"] {
        assert_eq!(rpc("tools/call", write(path))["isError"], true, "{path}");
    }
    assert_eq!(std::fs::read_to_string(external).unwrap(), "private");
    drop(input);
    assert!(child.wait().unwrap().success());
}
