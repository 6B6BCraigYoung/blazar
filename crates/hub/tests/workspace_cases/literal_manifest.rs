use super::{call, fixture};
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::STANDARD};
use blazar_mcp::workspace::{test_task::TestTask, vm_source};
use blazar_vfs::WorkspaceDir;
use serde_json::{Value, json};
use std::{fs, sync::Arc};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufStream, DuplexStream};

async fn receive(peer: &mut BufStream<DuplexStream>) -> Value {
    let mut line = String::new();
    peer.read_line(&mut line).await.unwrap();
    serde_json::from_str(&line).unwrap()
}

async fn request(peer: &mut BufStream<DuplexStream>, command: Value) -> Value {
    peer.write_all(format!("{command}\n").as_bytes())
        .await
        .unwrap();
    peer.flush().await.unwrap();
    receive(peer).await
}

#[tokio::test]
async fn registered_bracket_path_is_literal_in_snapshot_and_reviewed_writeback() {
    let (temp, _st, router) = fixture().await;
    let project = temp.path().canonicalize().unwrap().join("project");
    let selected = "app/articles/[slug]/page.tsx";
    let neighbor = "app/articles/s/page.tsx";
    for (rel, contents) in [(selected, "old route"), (neighbor, "other route")] {
        let file = project.join(rel);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, contents).unwrap();
    }
    let local = Some("127.0.0.1:4100");
    let (status, workspace) = call(
        &router,
        "POST",
        "/api/workspaces",
        json!({"node":"local","name":"fixture","path":project}),
        local,
    )
    .await;
    assert!(status.is_success(), "{workspace}");
    let uri = format!(
        "/api/workspaces/{}/test-task",
        workspace["id"].as_str().unwrap()
    );
    let (status, grant) = call(&router, "GET", &uri, Value::Null, local).await;
    assert_eq!(status, StatusCode::OK);
    let profile = json!({"image":format!("sha256:{}", "a".repeat(64)),
        "argv":["/bin/true"],"files":[selected]});
    let (status, response) = call(
        &router,
        "PUT",
        &uri,
        json!({"location_grant":grant["location_grant"],"task_grant":null,"profile":profile}),
        local,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{response}");
    let (status, saved) = call(&router, "GET", &uri, Value::Null, local).await;
    assert_eq!(status, StatusCode::OK);
    let task: TestTask = serde_json::from_value(saved["profile"].clone()).unwrap();
    assert_eq!(task.files, [selected]);
    let scope = Arc::new(WorkspaceDir::open_scoped(&project, &[]).unwrap());
    let snapshot = task.snapshot(&scope).unwrap();
    assert_eq!(
        fs::read(snapshot.path().join(selected)).unwrap(),
        b"old route"
    );
    assert!(!snapshot.path().join(neighbor).exists());

    let (client, server) = tokio::io::duplex(8192);
    let (input, output) = tokio::io::split(server);
    let source = tokio::spawn(vm_source::serve_io(
        scope.clone(),
        BufReader::new(input),
        output,
    ));
    let mut peer = BufStream::new(client);
    let mut hello = String::new();
    peer.read_line(&mut hello).await.unwrap();
    assert_eq!(hello.trim_end(), vm_source::HELLO);
    assert_eq!(
        request(&mut peer, json!({"prepare":task.files,"writable":true})).await,
        json!({"ready":true})
    );
    assert_eq!(
        request(&mut peer, json!({"snapshot":true})).await,
        json!({"index":0,"executable":false,"data":STANDARD.encode(b"old route")})
    );
    assert_eq!(receive(&mut peer).await, json!({"complete":true}));
    assert_eq!(
        request(
            &mut peer,
            json!({"stage":0,"before":"old route","after":"reviewed route"})
        )
        .await,
        json!({"staged":true})
    );
    assert_eq!(fs::read(project.join(selected)).unwrap(), b"old route");
    assert_eq!(
        request(&mut peer, json!({"publish":true})).await,
        json!({"applied":true})
    );
    drop(peer);
    source.await.unwrap().unwrap();
    assert_eq!(fs::read(project.join(selected)).unwrap(), b"reviewed route");
    assert_eq!(fs::read(project.join(neighbor)).unwrap(), b"other route");
    fs::remove_file(project.join(selected)).unwrap();
    assert!(task.snapshot(&scope).is_err());
}
