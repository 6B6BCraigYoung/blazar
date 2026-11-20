use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

// This synthetic SSH executable acts as the source itself; no SSH process or
// external connection is ever started. Requests and control flags stay in a tempdir.
pub(crate) fn test_peer(dir: &Path, mode: &str) -> PathBuf {
    let script = dir.join("fixture-ssh");
    fs::write(dir.join("mode"), mode).unwrap();
    fs::write(&script, r#"#!/usr/bin/python3 -I
import json, os, sys, time
from pathlib import Path
base=Path(__file__).parent
def log(name,data):
    with (base/name).open("a") as f:
        f.write(json.dumps(data)+"\n")
def reply(obj):
    print(json.dumps(obj),flush=True)
log("launch",sys.argv[1:])
mode=(base/"mode").read_text()
if mode=="no-marker": sys.exit()
print("old" if mode=="old" else "blazar-vm-source/1",flush=True)
for line in sys.stdin:
    req=json.loads(line)
    log("commands",req)
    if "prepare" in req:
        manifest=req["prepare"]
        reply({"ready":True})
    elif "snapshot" in req:
        if mode=="partial":
            print('{"index":0,"data":"',end="",flush=True)
            sys.exit()
        if mode=="freeze":
            (base/"entered").touch()
            time.sleep(20)
        reply({"index":1 if mode=="wrong-index" else 0,"data":"%%%!" if mode=="bad-data" else "b2xk","executable":True})
        if len(manifest)==2:
            reply({"index":1,"data":"b2xk","executable":False})
        if mode=="extra-file":
            reply({"index":1,"data":"","executable":False})
        reply({"complete":True})
    elif "stage" in req:
        index=req["stage"]
        if mode=="stage-conflict" and index==1:
            reply({"conflict":1})
            continue
        if mode=="bad-conflict":
            reply({"conflict":index+1})
            continue
        if mode=="wait-stage":
            (base/"stage-open").touch()
            for n in range(1200):
                if (base/"release").exists():
                    break
                time.sleep(0.01)
        if mode=="drop-stage":sys.exit()
        reply({"staged":True})
    elif "publish" in req:
        if mode=="publish-conflict" and index==1:
            reply({"conflict":1})
            continue
        if mode=="drop-publish":sys.exit()
        reply({"applied":True})
    elif "check" in req:
        reply({"current":True})
"#).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    script
}

fn profile() -> TestTask {
    TestTask {
        image: format!("vm-sha256:{}", "a".repeat(64)),
        argv: vec!["/bin/private".into()],
        files: vec!["src/code".into()],
    }
}

async fn peer(dir: &Path, mode: &str, writable: bool) -> Result<Arc<VmSource>> {
    VmSource::open_with(
        test_peer(dir, mode).as_os_str(),
        "workspace-fixture",
        Path::new("/srv/project"),
        &["/source/private".into()],
        &profile(),
        writable,
    )
    .await
}
pub(crate) fn commands(dir: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(dir.join("commands"))
        .unwrap_or_default()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}
#[tokio::test]
async fn one_pinned_ssh_process_handles_snapshot_check_stage_and_publication() {
    let dir = tempfile::tempdir().unwrap();
    let source = peer(dir.path(), "happy", true).await.unwrap();
    let files = source.snapshot().await.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(
        (
            &*files[0].path,
            files[0].bytes.as_slice(),
            files[0].executable
        ),
        ("src/code", b"old".as_slice(), true)
    );
    source.check().await.unwrap();
    assert!(
        source
            .stage("not-in-the-manifest", "old", "new")
            .await
            .is_err()
    );
    source
        .stage("src/code", "old", "new")
        .await
        .unwrap()
        .publish()
        .await
        .unwrap();
    let cmds = commands(dir.path());
    assert_eq!(
        cmds[0],
        serde_json::json!({"prepare":["src/code"],"writable":true})
    );
    assert_eq!(cmds.last().unwrap(), &serde_json::json!({"publish":true}));
    let flags = fs::read_to_string(dir.path().join("launch")).unwrap();
    assert_eq!(flags.lines().count(), 1);
    for required in [
        "--vm-source",
        "StrictHostKeyChecking=yes",
        "ForwardAgent=no",
        "ClearAllForwardings=yes",
        "/srv/project",
        "/source/private",
        "workspace-fixture",
    ] {
        assert!(flags.contains(required), "{required}");
    }
    for private in ["/bin/private", "vm-sha256:", "src/code"] {
        assert!(!flags.contains(private));
    }
}
#[tokio::test]
async fn an_old_or_malformed_workspace_source_never_reopens_or_receives_write_authority() {
    for mode in [
        "old",
        "no-marker",
        "partial",
        "wrong-index",
        "bad-data",
        "extra-file",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let result = peer(dir.path(), mode, false).await;
        if matches!(mode, "old" | "no-marker") {
            assert!(result.err().unwrap().to_string().contains("更新来源主机"));
            assert!(commands(dir.path()).is_empty());
        } else {
            let source = result.unwrap();
            assert!(source.snapshot().await.is_err(), "{mode}");
            assert!(!source.active());
            assert!(source.check().await.is_err());
            assert!(source.stage("src/code", "old", "new").await.is_err());
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("launch"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
#[tokio::test]
async fn aborting_a_snapshot_or_losing_a_publish_ack_closes_the_original_lease() {
    for mode in ["freeze", "drop-publish"] {
        let dir = tempfile::tempdir().unwrap();
        let source = peer(dir.path(), mode, true).await.unwrap();
        if mode == "freeze" {
            let other = source.clone();
            let task = tokio::spawn(async move { other.snapshot().await.map(|_| ()) });
            timeout(Duration::from_secs(3), async {
                while !dir.path().join("entered").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            source.snapshot().await.unwrap();
            let pending = source.stage("src/code", "old", "new").await.unwrap();
            assert!(
                pending
                    .publish()
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("未自动重试")
            );
            assert_eq!(
                commands(dir.path())
                    .iter()
                    .filter(|v| v.get("publish").is_some())
                    .count(),
                1
            );
        }
        assert!(!source.active());
        assert!(source.check().await.is_err());
    }
}

#[tokio::test]
async fn definite_conflicts_return_the_same_ssh_exchange_for_other_approved_files() {
    for mode in ["stage-conflict", "publish-conflict", "bad-conflict"] {
        let dir = tempfile::tempdir().unwrap();
        let mut profile = profile();
        profile.files = vec!["a".into(), "b".into()];
        let source = VmSource::open_with(
            test_peer(dir.path(), mode).as_os_str(),
            "workspace-fixture",
            Path::new("/srv/project"),
            &[],
            &profile,
            true,
        )
        .await
        .unwrap();
        source.snapshot().await.unwrap();
        let error = match source.stage("b", "old", "new b").await {
            Ok(staged) => staged.publish().await.unwrap_err(),
            Err(error) => error,
        };
        if mode == "bad-conflict" {
            assert!(!source.active());
            assert!(source.check().await.is_err());
        } else {
            assert!(error.to_string().contains("本次未写入"));
            source.check().await.unwrap();
            source
                .stage("a", "old", "new a")
                .await
                .unwrap()
                .publish()
                .await
                .unwrap();
            assert_eq!(
                fs::read_to_string(dir.path().join("launch"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
            assert_eq!(
                commands(dir.path())
                    .iter()
                    .filter(|r| r["stage"] == 1)
                    .count(),
                1
            );
        }
    }
}
