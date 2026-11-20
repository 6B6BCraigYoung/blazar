//! Re-enter this integration test executable as a subprocess with an explicit fake SSH.
//! Production binaries have no flag or environment override for their SSH client.
use std::path::{Path, PathBuf};
use tokio::process::Command;

pub fn command(bin: &Path) -> Command {
    // Keep libtest's banner off the bridge's stdout protocol. FD 3 carries that
    // protocol until the selected test takes ownership of it.
    const LAUNCHER: &str = r#"
import json, os, sys
test, ssh = sys.argv[1:3]
os.environ["BLAZAR_BRIDGE_FIXTURE"] = json.dumps([ssh, sys.argv[3:]])
os.dup2(1, 3, inheritable=True)
with open(os.devnull, "wb") as sink:
    os.dup2(sink.fileno(), 1)
os.execv(test, [test, "--ignored", "--exact", "bridge_driver::subprocess", "--nocapture"])
"#;
    let mut command = Command::new("/usr/bin/python3");
    command.args(["-I", "-S", "-c", LAUNCHER]);
    command.arg(std::env::current_exe().unwrap());
    command.arg(bin.canonicalize().unwrap().join("ssh"));
    command
}

#[tokio::test]
#[ignore = "subprocess entry for synthetic SSH fixtures"]
async fn subprocess() {
    let Ok(request) = std::env::var("BLAZAR_BRIDGE_FIXTURE") else {
        return;
    };
    let (ssh, argv): (PathBuf, Vec<String>) = serde_json::from_str(&request).unwrap();
    assert!(ssh.is_absolute() && ssh.is_file());
    nix::unistd::dup2(3, 1).unwrap();
    nix::unistd::close(3).unwrap();
    use blazar_hub::workspace_bridge as bridge;
    let (kind, args) = argv.split_first().unwrap();
    let result = match kind.as_str() {
        bridge::SUBCOMMAND => bridge::serve_with_ssh(args, ssh.as_os_str()).await,
        bridge::NATIVE_SUBCOMMAND => bridge::serve_native_with_ssh(args, ssh.as_os_str()).await,
        _ => panic!("unexpected test helper"),
    };
    if let Err(error) = result {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
    std::process::exit(0);
}
