//! A hub that reaches every machine directly has no EasyTier to ask. Its
//! periodic mesh refresh must skip quietly instead of running `easytier-cli`
//! and failing every time.
#![cfg(unix)]

use axum::Json;
use axum::extract::State;
use blazar_hub::{HubConfig, build_state_with_services, services::Services};

async fn state(via: &str) -> std::sync::Arc<blazar_hub::AppState> {
    let dir = tempfile::tempdir().unwrap();
    let cfg = HubConfig {
        db_path: dir.keep().join("blazar.sqlite"),
        bind: ([127, 0, 0, 1], 0).into(),
        mesh_via: via.into(),
        mesh_container: None,
        mesh_discovery: true,
        engine_dir: None,
    };
    build_state_with_services(&cfg, Services::Isolated)
        .await
        .unwrap()
}

#[tokio::test]
async fn no_easytier_cli_means_no_mesh_to_refresh() {
    let st = state("local").await;
    let empty = tempfile::tempdir().unwrap();
    assert!(!st.mesh_available_in(Some(empty.path().as_os_str())));
    assert!(!st.mesh_available_in(None));

    let with_cli = tempfile::tempdir().unwrap();
    std::fs::write(with_cli.path().join("easytier-cli"), "").unwrap();
    assert!(st.mesh_available_in(Some(with_cli.path().as_os_str())));
}

#[tokio::test]
async fn remote_via_always_counts_as_configured() {
    let st = state("ali").await;
    assert!(st.mesh_available_in(None));
}

#[tokio::test]
async fn refresh_reports_skip_instead_of_failing() {
    let st = state("local").await;
    let empty = tempfile::tempdir().unwrap();
    if st.mesh_available_in(Some(empty.path().as_os_str())) {
        return;
    }
    // Only meaningful where the machine really has no easytier-cli.
    if st.mesh_available() {
        return;
    }
    let Ok(Json(v)) = blazar_hub::api::refresh_mesh(State(st)).await else {
        panic!("refresh failed");
    };
    assert_eq!(v["skipped"], "no_mesh");
}
