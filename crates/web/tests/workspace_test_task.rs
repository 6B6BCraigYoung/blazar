// The native test target exercises the wire model without mounting its browser view.
#[allow(dead_code)]
#[path = "../src/pages/workspace/test_task/model.rs"]
mod model;

#[test]
fn ssh_sources_require_explicit_vm_support_and_keep_approvals_bound_to_the_source() {
    let image = format!("vm-sha256:{}", "c".repeat(64));
    let mut payload = serde_json::json!({
        "workspace_id":"workspace","name":"Repo","node":"ssh-source","path":"/srv/project",
        "location_grant":"location","task_grant":"task","next_run":"run","session_id":"s",
        "shell_writeback":true,
        "profile":{"image":image,"argv":["/bin/true"],"files":["src/existing"]},
        "notebook_vm":{"supported":true,"environments":[{"image":image,"label":"Offline fixtures"}]}
    });
    let old: model::Registration = serde_json::from_value(payload.clone()).unwrap();
    let draft = model::Draft::saved(old.profile.as_ref());
    assert!(old.vm_environments().is_none() && old.review(&draft).is_none());
    payload["notebook_vm"]["ssh_source"] = true.into();
    let new: model::Registration = serde_json::from_value(payload.clone()).unwrap();
    let original = new.review(&draft).unwrap();
    let preview = serde_json::from_value(serde_json::json!({
        "session_id":"s","task_grant":"task","next_run":"shell","review_changes":true,
        "profile":{"image":image,"argv":["/bin/sh","-c","test -f src/existing"],"files":["src/existing"]},
    })).unwrap();
    let shown = original
        .shell_review(preview, "test -f src/existing", true)
        .unwrap();
    for (key, changed) in [
        ("node", "another-source"),
        ("path", "/srv/other"),
        ("location_grant", "new-location"),
    ] {
        let mut other = payload.clone();
        other[key] = changed.into();
        let reg: model::Registration = serde_json::from_value(other).unwrap();
        assert!(
            !reg.review(&draft)
                .unwrap()
                .matches_shell(&shown, "test -f src/existing", true)
        );
    }
    payload["notebook_vm"]["supported"] = false.into();
    let unsupported: model::Registration = serde_json::from_value(payload).unwrap();
    assert!(unsupported.vm_environments().is_none() && unsupported.review(&draft).is_none());
}
