use std::collections::HashSet;

use super::*;

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct FileChange {
    path: String,
    before: String,
    after: String,
}

pub(super) struct Approved {
    target: delivery::Target,
    change: FileChange,
}

pub(super) struct Review {
    files: Vec<FileChange>,
    notice: Option<String>,
}

/// Remove the file material before the console output can be serialized for Claude.
pub(super) fn extract(report: &mut Value, profile: Option<&TestTask>) -> Result<Option<Review>> {
    let invalid = || error(StatusCode::CONFLICT, "隔离 Shell 的文件修改预览无效");
    let object = report.as_object_mut().ok_or_else(invalid)?;
    let files = object.remove("changes");
    let notice = object.remove("changes_notice");
    let Some(profile) = profile else {
        return if files.is_none() && notice.is_none() {
            Ok(None)
        } else {
            Err(invalid())
        };
    };
    let files: Vec<FileChange> =
        serde_json::from_value(files.ok_or_else(invalid)?).map_err(|_| invalid())?;
    let notice: Option<String> = notice
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| invalid())?;
    if files.len() > 8
        || notice
            .as_ref()
            .is_some_and(|s| s.is_empty() || s.len() > 1024 || !files.is_empty())
    {
        return Err(invalid());
    }
    let mut seen = HashSet::new();
    let mut before = 0;
    let mut after = 0;
    for file in &files {
        if !profile.files.contains(&file.path)
            || !seen.insert(&file.path)
            || file.before == file.after
            || file.before.contains('\0')
            || file.after.contains('\0')
            || file.before.len() > 16 * 1024
            || file.after.len() > 16 * 1024
        {
            return Err(invalid());
        }
        before += file.before.len();
        after += file.after.len();
    }
    if before > 64 * 1024 || after > 64 * 1024 {
        return Err(invalid());
    }
    Ok(Some(Review { files, notice }))
}

impl Review {
    pub(super) fn attach(
        self,
        runs: &RunningTests,
        ws: WorkspaceId,
        sid: SessionId,
        grant: &str,
        target: &delivery::Target,
        response: &mut Value,
    ) -> Result<()> {
        let mut state = runs.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows = Vec::with_capacity(self.files.len());
        for change in self.files {
            let mut row = json!(&change);
            let receipt = state.changes.put(
                ws,
                sid,
                grant,
                Approved {
                    target: target.clone(),
                    change,
                },
            )?;
            row["receipt"] = json!(receipt);
            rows.push(row);
        }
        runs.schedule_cleanup(&mut state);
        response["changes"] = Value::Array(rows);
        if let Some(notice) = self.notice {
            response["changes_notice"] = Value::String(notice);
        }
        Ok(())
    }
}

pub(super) async fn apply(
    State(st): State<Shared>,
    Path(sid): Path<SessionId>,
    Json(req): Json<ShareRequest>,
) -> Result<StatusCode> {
    let (approved, guard) = {
        let runs = &st.workspace_tests;
        let mut state = runs.0.lock().unwrap_or_else(|e| e.into_inner());
        let item = state.changes.take(sid, &req)?;
        let guard = runs.hold(&mut state, sid, &req.receipt)?;
        (item.payload, guard)
    };
    // A confirmed request owns this operation even if its browser disconnects.
    tokio::spawn(async move {
        let _guard = guard;
        let change = approved.change;
        let apply = approved
            .target
            .apply_change(&st, &change.path, &change.before, &change.after);
        tokio::time::timeout(DELIVERY_TIMEOUT, apply)
            .await
            .map_err(|_| error(StatusCode::CONFLICT, "写入超时，确认已用完，请查看项目文件"))?
            .map_err(|e| error(StatusCode::CONFLICT, e.to_string()))?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|_| error(StatusCode::CONFLICT, "写入结果尚未确认，请查看项目文件"))?
}

#[cfg(test)]
pub(crate) async fn verify_review_router(
    st: &Shared,
    sid: SessionId,
    ws: WorkspaceId,
    grant: &str,
) {
    use axum::body::Body;
    let send = fixture_http(st);
    let apply_uri = format!("/api/sessions/{sid}/workspace-test/apply");
    let share_uri = format!("/api/sessions/{sid}/workspace-test/share");
    let post =
        |uri: &str, body: Value| send(axum::http::Request::post(uri), Body::from(body.to_string()));
    let shell = ShellRequest {
        task_grant: grant.into(),
        command: "printf 'new text' > unit.txt".into(),
        review_changes: true,
    };
    let target = delivery::capture_for_review(st, sid, grant).await.unwrap();
    let profile: TestTask = serde_json::from_str(target.registered_profile()).unwrap();
    let profile = profile.with_shell_command(&shell.command).unwrap();
    // Substitute only VM inventory and output. The real guest has separate offline acceptance.
    let Json(preview) =
        issue_shell_ticket(&st.workspace_tests, sid, &shell, profile, target.clone()).unwrap();
    assert_eq!(preview["review_changes"], true);
    let request = RunRequest {
        task_grant: grant.into(),
        attempt: preview["next_run"].as_str().unwrap().into(),
    };
    let (guard, _cancel) = st.workspace_tests.start(ws, sid, &request).unwrap();
    let Json(report) = guard
        .finish(
            sid,
            grant,
            Some(target.clone()),
            json!({
                "exit_code":0, "stdout":"", "stderr":"", "truncated":false,
                "changes":[{"path":"unit.txt","before":"old text","after":"new text"},
                           {"path":"second.txt","before":"original","after":"unused proposal"}]
            }),
        )
        .unwrap();
    drop(guard);
    let shared = report["share_preview"].as_str().unwrap();
    assert!(shared.starts_with(SHELL_SHARE_PREFIX));
    assert!(
        !shared.contains("text") && !shared.contains("unit.txt") && !shared.contains("changes")
    );
    let files = report["changes"].as_array().unwrap();
    let first = json!({"receipt":files[0]["receipt"],"task_grant":grant});
    let second = json!({"receipt":files[1]["receipt"],"task_grant":grant});
    assert_ne!(first, second);
    let scope = target.local_root().unwrap();
    assert_eq!(scope.read("unit.txt").unwrap().content, "old text");
    assert_eq!(
        post(&share_uri, first.clone()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(
            &apply_uri,
            json!({"receipt":report["receipt"],"task_grant":grant})
        )
        .await
        .unwrap()
        .status(),
        StatusCode::CONFLICT
    );
    let mut tampered = first.clone();
    tampered["after"] = json!("unreviewed");
    assert_eq!(
        post(&apply_uri, tampered).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (a, b) = tokio::join!(post(&apply_uri, first.clone()), post(&apply_uri, first));
    let statuses = [a.unwrap().status(), b.unwrap().status()];
    assert!(statuses.contains(&StatusCode::NO_CONTENT) && statuses.contains(&StatusCode::CONFLICT));
    assert_eq!(scope.read("unit.txt").unwrap().content, "new text");
    assert_eq!(scope.read("second.txt").unwrap().content, "original");
    scope
        .write_text("second.txt", "my later edit", None)
        .unwrap();
    assert_eq!(
        post(&apply_uri, second).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(scope.read("second.txt").unwrap().content, "my later edit");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_change_material_requires_opt_in_and_exact_registered_paths() {
        let profile = TestTask {
            image: format!("vm-sha256:{}", "a".repeat(64)),
            argv: vec!["/bin/true".into()],
            files: vec!["file".into()],
        };
        let change = json!({"path":"file","before":"old","after":"new"});
        assert!(extract(&mut json!({"changes":[change]}), None).is_err());
        assert!(extract(&mut json!({}), Some(&profile)).is_err());
        for invalid in [
            json!({"changes":[change, change]}),
            json!({"changes":[{"path":"not-in-manifest","before":"a","after":"b"}]}),
            json!({"changes":[{"path":"file","before":"a","after":"a"}]}),
            json!({"changes":[{"path":"file","before":"a","after":"x".repeat(16*1024 + 1)}]}),
            json!({"changes":[{"path":"file","before":"a","after":"b","receipt":"supplied"}]}),
            json!({"changes":[change],"changes_notice":"incomplete"}),
        ] {
            assert!(extract(&mut invalid.clone(), Some(&profile)).is_err());
        }
        let mut good = json!({"exit_code":0,"changes":[change]});
        let review = extract(&mut good, Some(&profile)).unwrap().unwrap();
        assert_eq!(review.files.len(), 1);
        assert_eq!(good, json!({"exit_code":0}));
    }
}
