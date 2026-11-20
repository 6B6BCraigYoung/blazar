use super::*;

#[derive(Debug, Deserialize)]
pub struct DescribeBody {
    pub kind: String,
    pub account: Option<String>,
    pub source_thread: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Source {
    id: String,
    account_id: String,
    claude_credential_tag: Option<String>,
    claude_execution_node: Option<String>,
}

struct Target {
    account: crate::accounts::Account,
    tag: String,
    source: Option<String>,
    proxy_grant: Option<String>,
}

async fn target_for(
    st: &Shared,
    ws: &str,
    location: &str,
    requested: Option<&str>,
    thread: Option<&str>,
) -> Result<Target, String> {
    const SOURCE_ERROR: &str = "无法确认当前对话的账号或工作区，请为此草稿单独选择账号";
    let valid_location: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=? AND archived_at IS NULL AND claude_location_grant=?)")
        .bind(ws).bind(location).fetch_one(st.db.pool()).await.map_err(|_|SOURCE_ERROR)?;
    if !valid_location {
        return Err(SOURCE_ERROR.into());
    }
    let source = if let Some(thread) = thread {
        // Choose the latest turn first. Filtering stale turns before ordering would silently
        // send the diff using an older identity in the same conversation.
        let source = sqlx::query_as::<_, Source>(
            "WITH latest AS (SELECT id FROM sessions
                WHERE workspace_id = ? AND COALESCE(thread_id,id) = ?
                ORDER BY created_at DESC,id DESC LIMIT 1)
             SELECT s.id,s.account_id,s.claude_credential_tag,s.claude_execution_node
             FROM latest JOIN sessions_at_current_location s ON latest.id=s.id
             WHERE s.runtime_kind IN ('claude','claude_cli') AND s.account_id IS NOT NULL
               AND s.claude_location_grant = ?",
        )
        .bind(ws)
        .bind(thread)
        .bind(location)
        .fetch_optional(st.db.pool())
        .await
        .map_err(|_| SOURCE_ERROR)?
        .ok_or(SOURCE_ERROR)?;
        let requested_id = requested
            .filter(|id| !matches!(*id, "" | "auto"))
            .map(|id| {
                if id == "default" {
                    "claude-default"
                } else {
                    id
                }
            });
        if requested_id.is_some_and(|id| id != source.account_id) {
            return Err(SOURCE_ERROR.into());
        }
        Some(source)
    } else {
        None
    };
    let pinned = source.as_ref().map(|s| s.account_id.as_str()).or(requested);
    let chosen = crate::accounts::resolve(st, "claude", "local", pinned, None, None, &[])
        .await?
        .ok_or(SOURCE_ERROR)?;
    let account = crate::accounts::get(st, &chosen.id)
        .await
        .filter(|a| a.provider == "claude" && a.usable())
        .ok_or(SOURCE_ERROR)?;
    let (tag, grant) = if account.native_config_dir.is_some() {
        (account.native_binding_tag().ok_or(SOURCE_ERROR)?, None)
    } else if account.kind == "endpoint" && account.endpoint.is_some() {
        let grant = crate::proxy::secret(st, &account.id).await?;
        (crate::proxy::session_credential_tag(&grant), Some(grant))
    } else {
        return Err("起草前请在所选订阅账号登记原 AMA 的 Claude CLI 身份".into());
    };
    if let Some(source) = &source {
        let expected = (account.kind == "token").then_some(tag.as_str());
        let expected_node = account
            .native_login_email
            .as_ref()
            .and(account.egress_node.as_deref());
        if source.account_id != account.id
            || source.claude_credential_tag.as_deref() != expected
            || source.claude_execution_node.as_deref() != expected_node
        {
            return Err(SOURCE_ERROR.into());
        }
    }
    Ok(Target {
        account,
        tag,
        proxy_grant: grant,
        source: source.map(|s| s.id),
    })
}

#[cfg(unix)]
pub async fn describe(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(b): Json<DescribeBody>,
) -> Response {
    let c = match ctx(&st, &id).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let Some(location) = c.location_grant.as_deref() else {
        return fail(StatusCode::CONFLICT, "工作区已归档或缺少位置绑定");
    };
    let target = match target_for(
        &st,
        &id,
        location,
        b.account.as_deref(),
        b.source_thread.as_deref(),
    )
    .await
    {
        Ok(target) => target,
        Err(message) => return fail(StatusCode::CONFLICT, message),
    };
    let pr = b.kind == "pr";
    let (material, source_grant) = match crate::workspace_bridge::git_context(
        st.db.pool(),
        &id,
        location,
        &c.node,
        &c.path,
        pr,
        c.target.as_deref(),
    )
    .await
    {
        Ok((material, grant)) if !material.is_empty() => (material, grant),
        Ok(_) => return fail(StatusCode::CONFLICT, "没有改动可写"),
        Err(_) => {
            return fail(
                StatusCode::CONFLICT,
                "无法安全读取这次差异，请确认工作区节点使用新版 Blazar，且变更不含私有路径。",
            );
        }
    };
    let prompt = if pr {
        format!(
            "下面是一条分支（工作区「{}」）相对目标分支的代码差异。为它写一个 Pull Request。\n\
             第一行是标题（不超过 70 个字符，不要前缀和句号），空一行，后面是 Markdown 描述：\
             先用一两句话说清楚改了什么、为什么，再用要点列出主要改动，最后如有需要列出验证方式。\n\
             用代码注释和已有内容里的主要语言。只输出标题和描述，不要解释，不要代码围栏。\n\n{material}",
            c.name
        )
    } else {
        format!(
            "下面是一个 git 仓库里还没提交的改动。写一条提交信息：第一行是不超过 70 个字符的概括\
             （祈使语气，不要句号），如果改动不止一处，空一行后用要点列出。\n\
             用代码注释和已有内容里的主要语言。只输出提交信息本身，不要解释，不要代码围栏。\n\n{material}"
        )
    };
    let checked = match target_for(
        &st,
        &id,
        location,
        Some(&target.account.id),
        b.source_thread.as_deref(),
    )
    .await
    {
        Ok(checked) if checked.tag == target.tag && checked.source == target.source => checked,
        _ => return fail(StatusCode::CONFLICT, "账号或工作区已变更，请重新选择并起草"),
    };
    let generate = async {
        let text = if let Some((grant, endpoint)) =
            checked.proxy_grant.zip(checked.account.endpoint.as_ref())
        {
            if st.services == crate::services::Services::Isolated {
                return fail(StatusCode::CONFLICT, "此环境无法调用所选账号");
            }
            let Some(brain) = crate::titles::endpoint_brain(&st, grant, endpoint).await else {
                return fail(StatusCode::BAD_GATEWAY, "所选账号的代理不可用");
            };
            let Some(text) = crate::titles::ask_haiku(&brain, &prompt, 60).await else {
                return fail(StatusCode::BAD_GATEWAY, "所选 Claude 账号没有返回草稿");
            };
            text
        } else {
            let Ok(ws) = id.parse::<uuid::Uuid>() else {
                return fail(StatusCode::BAD_REQUEST, "工作区 ID 无效");
            };
            match crate::agent::native_chat::describe(
                &st,
                &checked.account,
                ws.into(),
                location,
                &prompt,
            )
            .await
            {
                Ok(text) => text,
                Err(_) => {
                    return fail(
                        StatusCode::BAD_GATEWAY,
                        "所选 AMA 账号未能完成草稿，请检查账号绑定和连接",
                    );
                }
            }
        };
        let text = text.trim().trim_matches('`').trim();
        let (title, body) = match text.split_once('\n') {
            Some((t, rest)) => (t.trim(), rest.trim()),
            None => (text, ""),
        };
        Json(json!({
            "title": title.trim_start_matches('#').trim(),
            "body": body,
            "text": text,
        }))
        .into_response()
    };
    match source_grant.during(generate).await {
        Ok(reply) => reply,
        Err(_) => fail(StatusCode::CONFLICT, "工作区授权已变更，请重新起草"),
    }
}

#[cfg(not(unix))]
pub async fn describe(
    State(_st): State<Shared>,
    Path(_id): Path<String>,
    Json(_b): Json<DescribeBody>,
) -> Response {
    fail(StatusCode::CONFLICT, "该平台尚未支持工作区差异隔离")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn git_draft_binds_the_displayed_conversation_and_location_before_reading_the_diff() {
        let temp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, temp.path().join("mesh")),
            crate::services::Services::Isolated,
        );
        let db = st.db.pool();
        sqlx::query("UPDATE accounts SET auth_mode='token',egress_node='ama-0',status='unknown',config_dir=?,
            native_config_dir='/fixture/a',native_login_email='a@example.test' WHERE id='claude-default'").bind(temp.path().to_str().unwrap()).execute(db).await.unwrap();
        sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,status,config_dir,created_at,egress_node,native_config_dir,native_login_email)
            VALUES('second','claude','fixture','token','unknown',?,'0','ama-1','/fixture/b','b@example.test')").bind(temp.path().to_str().unwrap()).execute(db).await.unwrap();
        sqlx::query(
            "INSERT INTO nodes(id,name,transport,created_at) VALUES('n','local','local','0')",
        )
        .execute(db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO workspaces(id,node_id,name,path,created_at) VALUES('w','n','fixture','/absent-git-repo','0')").execute(db).await.unwrap();
        let location = ctx(&st, "w").await.unwrap().location_grant.unwrap();
        sqlx::query("INSERT INTO accounts(id,provider,display_name,auth_mode,status,config_dir,created_at,egress_node)
            VALUES('import-only','claude','fixture','token','unknown',?,'0','ama-0')").bind(temp.path().to_str().unwrap()).execute(db).await.unwrap();
        let rejected = describe(
            State(st.clone()),
            Path("w".into()),
            Json(DescribeBody {
                kind: "pr".into(),
                account: Some("import-only".into()),
                source_thread: None,
            }),
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::CONFLICT);
        let message = axum::body::to_bytes(rejected.into_body(), 4096)
            .await
            .unwrap();
        assert!(
            std::str::from_utf8(&message).unwrap().contains("AMA"),
            "must stop before Git material is read"
        );
        assert!(!temp.path().join("proxy.key").exists());
        let a = target_for(&st, "w", &location, Some("second"), None)
            .await
            .unwrap();
        assert!(a.proxy_grant.is_none());
        assert_eq!(a.account.id, "second");
        sqlx::query("INSERT INTO sessions(id,workspace_id,runtime_kind,created_at,account_id,claude_credential_tag,claude_execution_node,claude_location_grant)
            VALUES ('thread','w','claude','1','second',?,'ama-1',?)").bind(&a.tag).bind(&location).execute(db).await.unwrap();
        assert_eq!(
            target_for(&st, "w", &location, None, Some("thread"))
                .await
                .unwrap()
                .tag,
            a.tag
        );
        for requested in [Some("claude-default"), Some("default")] {
            assert!(
                target_for(&st, "w", &location, requested, Some("thread"))
                    .await
                    .is_err()
            );
        }
        assert!(
            target_for(&st, "w", &location, None, Some("other-thread"))
                .await
                .is_err()
        );
        sqlx::query("UPDATE accounts SET workspace_grant_revision=workspace_grant_revision+1 WHERE id='second'").execute(db).await.unwrap();
        let response = describe(
            State(st.clone()),
            Path("w".into()),
            Json(DescribeBody {
                kind: "commit".into(),
                account: None,
                source_thread: Some("thread".into()),
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let message = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(
            std::str::from_utf8(&message)
                .unwrap()
                .contains("无法确认当前对话的账号或工作区")
        );
        let new = target_for(&st, "w", &location, Some("second"), None)
            .await
            .unwrap();
        assert_ne!(new.tag, a.tag);
        sqlx::query("UPDATE sessions SET claude_credential_tag=? WHERE id='thread'")
            .bind(&new.tag)
            .execute(db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO sessions(id,thread_id,workspace_id,runtime_kind,created_at,account_id,claude_execution_node)
            VALUES('latest','thread','w','claude','2','second','ama-1')").execute(db).await.unwrap();
        assert!(
            target_for(&st, "w", &location, Some("second"), Some("thread"))
                .await
                .is_err()
        );
        sqlx::query("UPDATE workspaces SET path='/new-repo' WHERE id='w'")
            .execute(db)
            .await
            .unwrap();
        assert!(
            target_for(&st, "w", &location, Some("second"), None)
                .await
                .is_err()
        );
        let moved = ctx(&st, "w").await.unwrap().location_grant.unwrap();
        assert!(
            target_for(&st, "w", &moved, Some("second"), Some("thread"))
                .await
                .is_err()
        );
    }
}
