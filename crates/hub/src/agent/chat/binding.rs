use super::queue_payload::{option, pin_profile_account};
use anyhow::{Context, Result, ensure};
use blazar_core_types::SessionId;
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use std::collections::BTreeMap;

#[derive(sqlx::FromRow)]
struct Source {
    id: String,
    thread: String,
    account_id: Option<String>,
    tag: Option<String>,
    current_location: bool,
    current_node: bool,
    subscription: bool,
}

/// Freeze any subscription identity before a retry rewinds its source or a queue releases its lock.
/// A deliberate switch to another account or runtime is an ordinary new destination.
#[derive(Default)]
pub(super) struct Binding {
    pub tag: Option<String>,
    pub source: Option<SessionId>,
    pub candidates: Option<BTreeMap<String, String>>,
}

async fn candidates(db: &mut SqliteConnection) -> Result<BTreeMap<String, String>> {
    let rows = sqlx::query("SELECT * FROM accounts WHERE provider='claude' AND auth_mode='token' AND disabled=0 AND status<>'logged_out' AND native_config_dir IS NOT NULL")
        .fetch_all(db).await?;
    Ok(tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::task::spawn_blocking(move || {
            rows.iter()
                .map(crate::accounts::from_row)
                .filter_map(|account| {
                    let tag = account.native_binding_tag()?;
                    Some((account.id, tag))
                })
                .collect()
        }),
    )
    .await
    .context("核验自动分派的订阅账号超时")??)
}

pub(super) async fn capture(
    db: &mut SqliteConnection,
    workspace: &str,
    request: &mut Value,
    thread: Option<&str>,
    retry_sid: Option<&str>,
) -> Result<Binding> {
    if let (None, Some(envelope), Some(requested)) =
        (retry_sid, thread, option(request, "resume_session"))
    {
        ensure!(envelope == requested, "排队消息的会话与目标线程不一致");
    }
    pin_profile_account(request, db).await?;
    let runtime = if let Some(profile) = option(request, "profile") {
        let name: String =
            sqlx::query_scalar("SELECT runtime FROM agents WHERE id=? AND archived_at IS NULL")
                .bind(profile)
                .fetch_optional(&mut *db)
                .await?
                .context("找不到所选 Agent")?;
        Some(name)
    } else {
        option(request, "agent").map(str::to_owned)
    };
    let selected = option(request, "account")
        .filter(|a| *a != "auto")
        .map(str::to_owned);
    let mut source = None;
    if (retry_sid.is_some() || request["resume"] == true)
        && runtime
            .as_deref()
            .is_none_or(|r| matches!(r, "claude" | "claude_cli" | "auto"))
    {
        let resume = option(request, "resume_session").or(thread);
        let head: Option<Source> = sqlx::query_as(
            "SELECT s.id,COALESCE(s.thread_id,s.id) AS thread,s.account_id,s.claude_credential_tag AS tag,
                 (w.archived_at IS NULL AND s.claude_location_grant IS NOT NULL AND s.claude_location_grant=w.claude_location_grant) AS current_location,
                 (s.claude_execution_node IS NOT NULL AND s.claude_execution_node IS a.egress_node) AS current_node,
                 (s.runtime_kind IN ('claude','claude_cli') AND (s.claude_execution_node IS NOT NULL OR s.claude_credential_tag IS NOT NULL OR
                    (a.provider IS 'claude' AND a.auth_mode IS 'token'))) AS subscription
             FROM sessions s JOIN workspaces w ON w.id=s.workspace_id LEFT JOIN accounts a ON a.id=s.account_id
             WHERE s.workspace_id=?1 AND (s.rewound_at IS NULL OR (?2 IS NULL AND ?3 IS NOT NULL)) AND ((?2 IS NOT NULL AND s.id=?2) OR
                 (?2 IS NULL AND (?3 IS NULL OR COALESCE(s.thread_id,s.id)=?3)))
             ORDER BY (s.rewound_at IS NULL) DESC,s.created_at DESC,s.rowid DESC LIMIT 1",
        ).bind(workspace).bind(retry_sid).bind(resume).fetch_optional(&mut *db).await?;
        ensure!(
            retry_sid.is_none() || head.is_some(),
            "原会话已变化，请重新确认消息"
        );
        if let Some(head) = head.filter(|s| {
            s.subscription
                && selected
                    .as_ref()
                    .is_none_or(|a| Some(a) == s.account_id.as_ref())
        }) {
            ensure!(
                head.current_location,
                "原工作区的位置已变化，请重新确认消息"
            );
            let id = head
                .account_id
                .context("原 Claude 账号已删除，请重新选择账号")?;
            ensure!(
                head.current_node,
                "原会话的订阅账号执行位置已变化，请重新确认消息"
            );
            request["account"] = json!(id);
            request["agent"] = json!("claude");
            request["resume_session"] = json!(head.thread);
            source = Some((
                head.id.parse().map(SessionId)?,
                head.tag.context("原会话缺少订阅账号授权，请重新确认消息")?,
            ));
        }
    }
    // A fresh queue can also target the concrete Claude account selected in notebook settings.
    // Resolve only a declared Claude destination here: automatic cross-provider routing is separate.
    let mut account_id = option(request, "account").map(str::to_owned);
    if retry_sid.is_none() && matches!(runtime.as_deref(), None | Some("claude")) {
        if account_id.is_none() {
            let mode: Option<String> = sqlx::query_scalar(
                "SELECT value FROM kv_settings WHERE key='accounts.mode.claude'",
            )
            .fetch_optional(&mut *db)
            .await?;
            account_id = Some(match mode {
                None => String::from("default"),
                Some(mode) => serde_json::from_str::<String>(&mode)?,
            });
        }
        if account_id
            .as_deref()
            .is_some_and(|a| matches!(a, "" | "default"))
        {
            account_id = Some("claude-default".to_owned());
        }
    }
    if account_id.as_deref() == Some("default")
        && runtime
            .as_deref()
            .is_none_or(|r| matches!(r, "auto" | "claude" | "claude_cli"))
    {
        account_id = Some("claude-default".to_owned());
    }
    let Some(id) = account_id
        .as_deref()
        .filter(|a| !matches!(*a, "auto" | "default"))
    else {
        let auto = retry_sid.is_none()
            && (runtime.as_deref() == Some("auto")
                || (runtime.as_deref().is_none_or(|r| r == "claude")
                    && account_id.as_deref() == Some("auto")));
        return Ok(Binding {
            candidates: if auto {
                Some(candidates(db).await?)
            } else {
                None
            },
            ..Default::default()
        });
    };
    let row = sqlx::query("SELECT * FROM accounts WHERE id=?")
        .bind(id)
        .fetch_optional(&mut *db)
        .await?
        .context("找不到所选账号，请重新选择")?;
    let account = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::task::spawn_blocking(move || crate::accounts::from_row(&row)),
    )
    .await
    .context("核验账号元数据超时")??;
    if account.provider != "claude" || account.kind != "token" {
        ensure!(source.is_none(), "原会话的订阅账号已变化，请重新确认消息");
        return Ok(Binding::default());
    }
    ensure!(
        runtime
            .as_deref()
            .is_none_or(|r| matches!(r, "claude" | "claude_cli" | "auto")),
        "所选 Claude 账号与运行时不匹配"
    );
    ensure!(
        account.usable(),
        "所选 Claude 订阅账号当前不可用，请在笔记本账号页核对登记"
    );
    let tag = account
        .native_binding_tag()
        .context("无法核验 Claude 账号授权")?;
    if let Some((_, saved)) = &source {
        ensure!(saved == &tag, "原会话的订阅账号授权已变化，请重新确认消息");
    }
    request["account"] = json!(id);
    request["agent"] = json!("claude");
    Ok(Binding {
        tag: Some(tag),
        source: source.map(|s| s.0),
        candidates: None,
    })
}

/// A later switch of a thread's head must not reclassify an older, unmarked subscription message.
pub(super) async fn legacy_subscription(db: &mut SqliteConnection, qid: &str) -> Result<bool> {
    let owned: bool = sqlx::query_scalar(
        "WITH entry AS (SELECT q.*, COALESCE(NULLIF(TRIM(json_extract(q.request,'$.account')),''),p.account) AS chosen,
              COALESCE(p.runtime,NULLIF(json_extract(q.request,'$.agent'),''),'claude') AS runtime,
              COALESCE(NULLIF(json_extract(q.request,'$.resume_session'),''),q.thread_id) AS thread
           FROM queued_messages q LEFT JOIN agents p ON p.id=json_extract(q.request,'$.profile')
           WHERE q.id=? AND q.claude_credential_tag IS NULL AND q.claude_auto_credentials IS NULL),
         source AS (SELECT s.*, a.auth_mode AS account_kind FROM sessions s JOIN entry e ON e.workspace_id=s.workspace_id
           LEFT JOIN accounts a ON a.id=s.account_id WHERE json_extract(e.request,'$.resume')=1 AND s.created_at<=e.created_at
             AND (e.thread IS NULL OR e.thread=COALESCE(s.thread_id,s.id))
           ORDER BY (s.rewound_at IS NULL OR s.rewound_at>e.created_at) DESC,s.created_at DESC,s.rowid DESC LIMIT 1)
         SELECT EXISTS(SELECT 1 FROM entry e LEFT JOIN accounts selected ON selected.id=e.chosen WHERE e.runtime IN ('claude','claude_cli','auto')
           AND ((e.chosen IS NOT NULL AND e.chosen NOT IN ('','auto','default') AND selected.provider='claude' AND selected.auth_mode='token')
             OR (COALESCE(e.chosen,'') IN ('','auto') AND EXISTS (SELECT 1 FROM source WHERE runtime_kind IN ('claude','claude_cli')
                 AND (claude_execution_node IS NOT NULL OR claude_credential_tag IS NOT NULL OR account_kind='token')))))",
    ).bind(qid).fetch_one(db).await?;
    Ok(owned)
}
