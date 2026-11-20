#![cfg(target_os = "macos")]
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn desktop_git_helper_dispatches_before_any_gui_or_path_initialization() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let repo = root.join("repo");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&repo).unwrap();
    let shell = root.join("fixture-shell");
    std::fs::write(&shell, "#!/bin/sh\n: > \"$HOME/shell-executed\"\nexit 1\n").unwrap();
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    let git = Command::new("/usr/bin/git")
        .current_dir(&repo)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(git.status.success());
    std::fs::write(repo.join("fixture.rs"), "fn synthetic_only() {}\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_blazar-desktop"))
        .current_dir(&root)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", &shell)
        .args([blazar_mcp::workspace::git::SUBCOMMAND, "--root"])
        .arg(&repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"collect\nrelease\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = std::str::from_utf8(&output.stdout).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some(blazar_mcp::workspace::git::READY));
    assert_eq!(lines.next(), Some(blazar_mcp::workspace::git::PREPARED));
    let material: String = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert!(material.contains("+fn synthetic_only() {}"));
    assert_eq!(lines.next(), None);
    assert!(
        std::fs::read_dir(home).unwrap().next().is_none(),
        "helper created GUI or shell state in the fixture home"
    );
}
