#![cfg(unix)]

use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use blazar_mcp::workspace::vm_source::HELLO;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::process::{Child, Command};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(3);

fn source(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_blazar-mcp"));
    cmd.env_clear()
        .env("HOME", root.parent().unwrap())
        .arg("__mcp-workspace")
        .arg("--root")
        .arg(root)
        .arg("--vm-source")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd
}

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a"), "fixture").unwrap();
    symlink("a", root.join("alias")).unwrap();
    (dir, root)
}

async fn line(out: &mut (impl AsyncBufRead + Unpin)) -> String {
    let mut line = String::new();
    timeout(DEADLINE, out.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    line.trim_end_matches('\n').to_owned()
}

async fn rejected(child: &mut Child) {
    match timeout(DEADLINE, child.wait()).await {
        Ok(status) => assert!(!status.unwrap().success()),
        Err(_) => {
            child.kill().await.unwrap();
            panic!("source did not exit while the owner kept its side of the stream open");
        }
    }
}

async fn held_input(
    child: &mut Child,
    mut input: impl AsyncWrite + Unpin,
    mut output: impl AsyncBufRead + Unpin,
    manifest: &str,
) {
    assert_eq!(line(&mut output).await, HELLO);
    input.write_all(manifest.as_bytes()).await.unwrap();
    rejected(child).await;
    assert_eq!(line(&mut output).await, "");
    drop(input);
}

#[tokio::test]
async fn denied_manifest_exits_with_its_pipe_owner_still_connected() {
    let (_dir, root) = workspace();
    let mut child = source(&root).spawn().unwrap();
    let input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    held_input(
        &mut child,
        input,
        output,
        "{\"prepare\":[\".blazar-oauth-token\"],\"writable\":false}\n",
    )
    .await;
}

fn socket_source(root: &Path) -> (Child, tokio::net::UnixStream) {
    let (owner, channel) = UnixStream::pair().unwrap();
    let child = source(root)
        .stdin(Stdio::from(OwnedFd::from(channel.try_clone().unwrap())))
        .stdout(Stdio::from(OwnedFd::from(channel)))
        .spawn()
        .unwrap();
    owner.set_nonblocking(true).unwrap();
    (child, tokio::net::UnixStream::from_std(owner).unwrap())
}

#[tokio::test]
async fn denied_symlink_exits_with_its_ssh_socketpair_owner_still_connected() {
    let (_dir, root) = workspace();
    let (mut child, owner) = socket_source(&root);
    let (read, write) = owner.into_split();
    held_input(
        &mut child,
        write,
        BufReader::new(read),
        "{\"prepare\":[\"alias\"],\"writable\":false}\n",
    )
    .await;
}

#[tokio::test]
async fn an_authorized_ssh_socketpair_snapshot_completes_and_exits_on_eof() {
    let (_dir, root) = workspace();
    let (mut child, owner) = socket_source(&root);
    let (read, mut write) = owner.into_split();
    let mut output = BufReader::new(read);
    assert_eq!(line(&mut output).await, HELLO);
    write
        .write_all(b"{\"prepare\":[\"a\"],\"writable\":false}\n")
        .await
        .unwrap();
    assert_eq!(line(&mut output).await, r#"{"ready":true}"#);
    write.write_all(b"{\"snapshot\":true}\n").await.unwrap();
    let file: serde_json::Value = serde_json::from_str(&line(&mut output).await).unwrap();
    assert_eq!(
        file,
        serde_json::json!({"index":0,"data":"Zml4dHVyZQ==","executable":false})
    );
    assert_eq!(line(&mut output).await, r#"{"complete":true}"#);
    write.shutdown().await.unwrap();
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert_eq!(line(&mut output).await, "");
}

#[tokio::test]
async fn a_closed_owner_cancels_a_blocked_snapshot_write() {
    let (_dir, root) = workspace();
    std::fs::write(root.join("a"), vec![b'a'; 1024 * 1024]).unwrap();
    let mut child = source(&root).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    assert_eq!(line(&mut output).await, HELLO);
    input
        .write_all(b"{\"prepare\":[\"a\"],\"writable\":false}\n")
        .await
        .unwrap();
    assert_eq!(line(&mut output).await, r#"{"ready":true}"#);
    input.write_all(b"{\"snapshot\":true}\n").await.unwrap();
    assert_eq!(
        timeout(DEADLINE, output.read_u8()).await.unwrap().unwrap(),
        b'{'
    );
    drop(input);
    rejected(&mut child).await;
    drop(output);
}

#[tokio::test]
async fn regular_file_stdio_retains_the_hello_and_protocol_error() -> io::Result<()> {
    let (dir, root) = workspace();
    let request = dir.path().join("input");
    let response = dir.path().join("output");
    std::fs::write(&request, b"invalid frame\n")?;
    let mut child = source(&root)
        .stdin(File::open(request)?)
        .stdout(File::create(&response)?)
        .spawn()?;
    rejected(&mut child).await;
    assert_eq!(std::fs::read_to_string(response)?, format!("{HELLO}\n"));
    Ok(())
}
