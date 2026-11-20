use super::*;

const HELPER: &str = r#"
import json, os, socket, sys, time
from pathlib import Path
lease, mode = sys.argv[1:]
assert os.environ["PATH"] == "/usr/bin:/bin"
assert not any(k.startswith(("CLAUDE_", "ANTHROPIC_", "BLAZAR_")) for k in os.environ)
s = socket.socket(socket.AF_UNIX)
s.connect(lease)
assert json.loads(s.makefile("rb").readline()) == {"description_only": True}
assert json.loads(sys.stdin.buffer.readline()) == {"type":"user","message":{"role":"user","content":"fixture prompt"}}
Path("pid").write_text(str(os.getpid()))
if mode == "ok":
    print(json.dumps({"type":"system","email":"fixture-private"}), flush=True)
    print(json.dumps({"type":"result","subtype":"success","is_error":False,"result":"  Git text\nbody  "}), flush=True)
elif mode == "bad":
    print(json.dumps({"type":"result","subtype":"success","is_error":True,"result":"fixture-private"}), flush=True)
elif mode == "permission":
    print(json.dumps({"type":"control_request","request":{"subtype":"can_use_tool"}}), flush=True)
elif mode == "oversize":
    print("x"*1100000, flush=True)
assert not s.recv(1)
"#;

fn fake(mode: &str) -> (blazar_transport::ExecSpec, OwnerLease) {
    let owner = OwnerLease::bind(b"{\"description_only\":true}\n".to_vec()).unwrap();
    let spec = blazar_transport::ExecSpec::new("/usr/bin/python3").args([
        "-I",
        "-S",
        "-c",
        HELPER,
        owner.path().to_str().unwrap(),
        mode,
    ]);
    (spec, owner)
}

#[tokio::test]
async fn returns_only_the_result_and_discards_failed_private_output() {
    let cwd = tempfile::tempdir().unwrap();
    for mode in ["ok", "bad", "permission", "oversize", "stall"] {
        let (spec, owner) = fake(mode);
        let limit = if mode == "stall" {
            Duration::from_millis(350)
        } else {
            Duration::from_secs(5)
        };
        let result = run_helper(&spec, cwd.path(), owner, "fixture prompt", limit).await;
        if mode == "ok" {
            assert_eq!(result.unwrap(), "Git text\nbody");
        } else {
            assert!(
                !result.unwrap_err().to_string().contains("fixture-private"),
                "{mode}"
            );
        }
    }
}

#[tokio::test]
async fn cancelling_the_request_closes_the_owner_and_reaps_the_helper() {
    let cwd = tempfile::tempdir().unwrap();
    let path = cwd.path().to_owned();
    let (spec, owner) = fake("stall");
    let task = tokio::spawn(async move {
        run_helper(
            &spec,
            &path,
            owner,
            "fixture prompt",
            Duration::from_secs(60),
        )
        .await
    });
    let pid = tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(cwd.path().join("pid"))
                && let Ok(pid) = pid.parse::<i32>()
            {
                break nix::unistd::Pid::from_raw(pid);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(4), async {
        while nix::sys::signal::kill(pid, None).is_ok() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("fixture helper survived cancellation");
}

#[tokio::test]
async fn isolated_service_rejects_before_allocating_a_lease_or_launching_a_program() {
    let dir = tempfile::tempdir().unwrap();
    let st = crate::state::AppState::with_services(
        blazar_db::Db::open_in_memory().await.unwrap(),
        "local".into(),
        None,
        crate::mesh::MeshCtx::new(None, dir.path().join("mesh")),
        crate::services::Services::Isolated,
    );
    let account = crate::accounts::get(&st, "claude-default").await.unwrap();
    assert!(
        describe(&st, &account, WorkspaceId::new(), "fixture", "fixture")
            .await
            .unwrap_err()
            .to_string()
            .contains("隔离模式")
    );
}
