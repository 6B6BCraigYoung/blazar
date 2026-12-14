//! 「重新验证」: check an account's credential again without touching it.
//!
//! A subscription account bound to an AMA is checked by one `GET /v1/models`
//! sent through that AMA, where the agent supplies the stored credential
//! exactly as it does for model traffic. A local endpoint that mirrors such an
//! account from another hub asks that hub to run the same check. Nothing is
//! written to any credential; the outcome only updates the account's status
//! and is kept so the accounts page can say what happened.
//!
//! Three failure kinds are kept apart because they call for different
//! actions: the credential was refused (replace it), the account is rate
//! limited (wait), or the check never reached Anthropic (fix the route).

use axum::Extension;
use axum::Json;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::SocketAddr;

use crate::api::Shared;
use crate::state::ServerEvent;

use super::{Account, fail, get};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Anthropic accepted the credential.
    Ok,
    /// The credential was refused, or there is none to send.
    AuthFailed,
    /// Anthropic answered 429: the credential is fine, the account is busy.
    RateLimited,
    /// The check did not get an answer from Anthropic.
    Unreachable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    pub outcome: Outcome,
    pub detail: String,
    /// HTTP status behind the outcome, when there was one.
    pub http_status: Option<u16>,
    pub at: String,
}

impl Verdict {
    fn new(outcome: Outcome, detail: impl Into<String>, http_status: Option<u16>) -> Self {
        Self {
            outcome,
            detail: detail.into(),
            http_status,
            at: Utc::now().to_rfc3339(),
        }
    }
}

fn message_of(body: &Value) -> Option<String> {
    body["error"]["message"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .filter(|m| !m.is_empty())
        .map(|m| m.chars().take(200).collect())
}

/// Judge one probe answer. `upstream` is whether Anthropic itself answered;
/// otherwise the AMA agent answered for itself.
#[must_use]
pub fn judge(status: u16, upstream: bool, body: &Value) -> (Outcome, String) {
    let said = message_of(body)
        .map(|m| format!("：{m}"))
        .unwrap_or_default();
    match (status, upstream) {
        (200..=299, true) => (Outcome::Ok, "Anthropic 接受了这个令牌".into()),
        (401 | 403, true) => (
            Outcome::AuthFailed,
            format!("Anthropic 拒绝了这个令牌（{status}）{said}"),
        ),
        (429, _) => (
            Outcome::RateLimited,
            format!("令牌有效，但账号正在限流（429）{said}"),
        ),
        (401, false) => (
            Outcome::AuthFailed,
            format!("AMA 上没有可用的凭据（{status}）{said}"),
        ),
        (500..=599, true) => (
            Outcome::Unreachable,
            format!("Anthropic 暂时出错（{status}），没能确认令牌"),
        ),
        (_, true) => (
            Outcome::Unreachable,
            format!("Anthropic 返回 {status}，没能确认令牌{said}"),
        ),
        (_, false) => (
            Outcome::Unreachable,
            format!("AMA 没能把请求送到 Anthropic（{status}）{said}"),
        ),
    }
}

/// The endpoint check's result, read as a verdict.
fn from_reach(r: &super::endpoint::Reach) -> Verdict {
    let detail = r.error.clone().unwrap_or_default();
    match (r.status.as_str(), r.code) {
        (_, Some(429)) => Verdict::new(Outcome::RateLimited, detail, Some(429)),
        ("ok", code) => Verdict::new(
            Outcome::Ok,
            if detail.is_empty() {
                "接口接受了这个密钥".into()
            } else {
                detail
            },
            code,
        ),
        ("logged_out", code) => Verdict::new(Outcome::AuthFailed, detail, code),
        (_, code) => Verdict::new(Outcome::Unreachable, detail, code),
    }
}

fn ama_bound(a: &Account) -> Option<&str> {
    (a.provider == "claude" && a.kind == "token" && a.linked.is_none())
        .then_some(a.egress_node.as_deref())
        .flatten()
        .filter(|n| crate::link::is_ama(n))
}

/// Whether 「重新验证」 applies to this account.
#[must_use]
pub fn can_verify(a: &Account) -> bool {
    ama_bound(a).is_some() || (a.provider == "claude" && a.kind == "endpoint")
}

/// Run the check for `a`. Never changes a credential.
pub async fn verify(st: &Shared, a: &Account) -> Verdict {
    if let Some(node) = ama_bound(a) {
        if st.services == crate::services::Services::Isolated {
            return Verdict::new(Outcome::Unreachable, "隔离模式下不连 AMA", None);
        }
        return match crate::agent::ama_egress::probe_credential(st, &a.id, node).await {
            Ok(p) => {
                let (outcome, detail) = judge(p.status, p.upstream, &p.body);
                Verdict::new(outcome, format!("经 {node}：{detail}"), Some(p.status))
            }
            Err(e) => Verdict::new(Outcome::Unreachable, format!("连不上 {node}：{e}"), None),
        };
    }
    if a.kind == "endpoint"
        && let Some(src) = a.endpoint.as_ref().and_then(|e| e.quota.as_ref())
    {
        return verify_on_peer(st, &src.node, &src.account).await;
    }
    if a.kind == "endpoint" {
        return from_reach(&super::endpoint::probe(a).await);
    }
    Verdict::new(Outcome::Unreachable, "这个账号不支持重新验证", None)
}

const PEER_VERIFY: &str = r#"
id=$1
for f in "$HOME/Library/Application Support/ai.blazar.Blazar/hub/hub.session" \
         "$HOME/Library/Application Support/ai.blazar.Blazar/profiles"/*/hub.session \
         "${XDG_DATA_HOME:-$HOME/.local/share}/blazar/hub/hub.session" \
         "${XDG_DATA_HOME:-$HOME/.local/share}/blazar/profiles"/*/hub.session; do
  [ -f "$f" ] || continue
  u=$(sed -n 's/.*"url":"\([^"]*\)".*/\1/p' "$f" | head -1)
  t=$(sed -n 's/.*"token":"\([0-9a-f]\{64\}\)".*/\1/p' "$f" | head -1)
  [ -n "$u" ] && [ -n "$t" ] || continue
  out=$(printf 'header = "Authorization: Bearer %s"\n' "$t" |
    curl -sS -m 90 -K - -X POST -H 'Content-Type: application/json' --data '{}' "$u/api/accounts/$id/verify") || continue
  case "$out" in *'"outcome"'*) printf '%s\n' "$out"; exit 0 ;; esac
done
echo '{"error":"那台机器上的 hub 没有给出验证结果：可能还没升级到带「重新验证」的版本，或者不管这个账号"}'
"#;

/// Ask the hub on `node` that owns `account` to verify it. That hub reaches
/// the AMA; this one only reads the verdict.
async fn verify_on_peer(st: &Shared, node: &str, account: &str) -> Verdict {
    use blazar_transport::ExecSpec;
    if !account
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        || account.is_empty()
    {
        return Verdict::new(Outcome::Unreachable, "对端账号 id 不合法", None);
    }
    let transport = st.transport(node);
    let spec = ExecSpec::new("bash")
        .arg("-c")
        .arg(PEER_VERIFY)
        .arg("blazar-verify")
        .arg(account);
    let out = match tokio::time::timeout(std::time::Duration::from_secs(120), transport.exec(spec))
        .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            return Verdict::new(Outcome::Unreachable, format!("连不上 {node}：{e}"), None);
        }
        Err(_) => {
            return Verdict::new(
                Outcome::Unreachable,
                format!("{node} 120 秒内没有回应"),
                None,
            );
        }
    };
    let reply: Value = serde_json::from_str(out.stdout.trim()).unwrap_or_default();
    match serde_json::from_value::<Verdict>(reply["verdict"].clone()) {
        Ok(mut v) => {
            v.detail = format!("{node} 上的 hub 核对：{}", v.detail);
            v
        }
        Err(_) => Verdict::new(
            Outcome::Unreachable,
            reply["error"].as_str().map_or_else(
                || format!("{node} 上的 hub 没有给出验证结果"),
                str::to_owned,
            ),
            None,
        ),
    }
}

fn verdict_key(id: &str) -> String {
    format!("accounts.verify.{id}")
}

/// The last verdict kept for `id`, if any.
pub(super) async fn last_verdict(st: &Shared, id: &str) -> Option<Verdict> {
    serde_json::from_value(crate::office::kv_get(st, &verdict_key(id)).await).ok()
}

/// Record the verdict and let it move the status: a working credential (also
/// when rate limited) clears 「密钥无效」, a refused one sets it, and a check
/// that never reached Anthropic leaves the status alone.
///
/// A native subscription account that had been signed out gets the same
/// treatment as 「恢复使用」: its workspace grant revision moves on, so runs
/// and queued messages from before keep the old grant.
async fn apply(st: &Shared, a: &Account, v: &Verdict) {
    let _ = crate::office::kv_put(st, &verdict_key(&a.id), &json!(v)).await;
    // checked_at is the verdict's own time, so the page can tell whether a
    // later check (or a failed session) has superseded it.
    let now = v.at.clone();
    let pool = st.db.pool();
    match v.outcome {
        Outcome::Ok | Outcome::RateLimited => {
            let bump = i64::from(a.status == "logged_out" && a.native_binding_tag().is_some());
            let _ = sqlx::query(
                "UPDATE accounts SET status = 'ok', checked_at = ?2,
                        workspace_grant_revision = workspace_grant_revision + ?3
                 WHERE id = ?1",
            )
            .bind(&a.id)
            .bind(&now)
            .bind(bump)
            .execute(pool)
            .await;
        }
        Outcome::AuthFailed => {
            let _ = sqlx::query(
                "UPDATE accounts SET status = 'logged_out', checked_at = ?2 WHERE id = ?1",
            )
            .bind(&a.id)
            .bind(&now)
            .execute(pool)
            .await;
        }
        Outcome::Unreachable => {}
    }
    st.emit(ServerEvent::AccountsChanged);
}

type Peer = Option<Extension<ConnectInfo<SocketAddr>>>;

/// `POST /api/accounts/{id}/verify`. Only a caller on this machine may start
/// a check (the notebook UI, or another hub reaching in over SSH), because a
/// passing check can lift 「密钥无效」.
pub async fn verify_one(State(st): State<Shared>, Path(id): Path<String>, peer: Peer) -> Response {
    if !peer.is_some_and(|Extension(ConnectInfo(addr))| addr.ip().is_loopback()) {
        return fail(StatusCode::FORBIDDEN, "请在本机发起重新验证");
    }
    let Some(a) = get(&st, &id).await else {
        return fail(StatusCode::NOT_FOUND, "没有这个账号");
    };
    if a.disabled {
        return fail(StatusCode::CONFLICT, "账号已停用");
    }
    if !can_verify(&a) {
        return fail(
            StatusCode::CONFLICT,
            "只有 AMA 上的 Claude 账号和 Claude 接口账号可以重新验证",
        );
    }
    let v = verify(&st, &a).await;
    apply(&st, &a, &v).await;
    let account = get(&st, &id).await;
    Json(json!({ "verdict": v, "account": account })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_answers_split_into_three_failure_kinds() {
        let rejected = json!({"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}});
        assert_eq!(judge(200, true, &json!({"data": []})).0, Outcome::Ok);
        assert_eq!(judge(401, true, &rejected).0, Outcome::AuthFailed);
        assert!(judge(401, true, &rejected).1.contains("invalid x-api-key"));
        assert_eq!(judge(403, true, &json!({})).0, Outcome::AuthFailed);
        let limited =
            json!({"type":"error","error":{"type":"rate_limit_error","message":"slow down"}});
        assert_eq!(judge(429, true, &limited).0, Outcome::RateLimited);
        assert_eq!(judge(529, true, &json!({})).0, Outcome::Unreachable);
        assert_eq!(judge(500, true, &json!({})).0, Outcome::Unreachable);
        assert_eq!(judge(404, true, &json!({})).0, Outcome::Unreachable);
    }

    #[test]
    fn the_agents_own_answers_are_not_read_as_anthropics() {
        let none = json!({"error": "no credential is stored for this account"});
        assert_eq!(judge(401, false, &none).0, Outcome::AuthFailed);
        // A rate-limited OAuth refresh is a rate limit, not a dead login.
        let refresh = json!({"error": "login refresh is rate limited (429); try again later"});
        assert_eq!(judge(429, false, &refresh).0, Outcome::RateLimited);
        let down = json!({"error": "upstream is unreachable: TimeoutError"});
        assert_eq!(judge(502, false, &down).0, Outcome::Unreachable);
        // The agent answering 200 for itself never counts as a pass.
        assert_eq!(judge(200, false, &json!({})).0, Outcome::Unreachable);
        assert_eq!(
            judge(400, false, &json!({"error":"unsupported request path"})).0,
            Outcome::Unreachable
        );
    }

    #[test]
    fn endpoint_checks_map_onto_the_same_outcomes() {
        use super::super::endpoint::judge as reach;
        assert_eq!(from_reach(&reach(200, &json!({}))).outcome, Outcome::Ok);
        assert_eq!(
            from_reach(&reach(401, &json!({}))).outcome,
            Outcome::AuthFailed
        );
        assert_eq!(
            from_reach(&reach(429, &json!({}))).outcome,
            Outcome::RateLimited
        );
        assert_eq!(
            from_reach(&reach(502, &json!({}))).outcome,
            Outcome::Unreachable
        );
    }

    #[test]
    fn verdicts_round_trip_between_hubs() {
        let v = Verdict::new(Outcome::RateLimited, "x", Some(429));
        let text = serde_json::to_string(&json!({ "verdict": v })).unwrap();
        assert!(text.contains("\"outcome\":\"rate_limited\""));
        let back: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            serde_json::from_value::<Verdict>(back["verdict"].clone()).unwrap(),
            v
        );
    }

    #[test]
    fn the_peer_script_is_valid_shell_and_takes_the_id_as_an_argument() {
        let out = std::process::Command::new("bash")
            .args(["-n", "-c", PEER_VERIFY])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(PEER_VERIFY.contains("/api/accounts/$id/verify"));
        assert!(!PEER_VERIFY.contains("{account}"));
    }

    async fn state() -> (tempfile::TempDir, Shared) {
        let tmp = tempfile::tempdir().unwrap();
        let st = crate::AppState::with_services(
            blazar_db::Db::open_in_memory().await.unwrap(),
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, tmp.path().join("mesh")),
            crate::services::Services::Isolated,
        );
        (tmp, st)
    }

    async fn status_of(st: &Shared, id: &str) -> (String, i64) {
        sqlx::query_as("SELECT status, workspace_grant_revision FROM accounts WHERE id = ?1")
            .bind(id)
            .fetch_one(st.db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn verdicts_move_the_status_and_are_kept() {
        let (_tmp, st) = state().await;
        sqlx::query(
            "INSERT INTO accounts (id, provider, display_name, auth_mode, status, created_at)
             VALUES ('ep', 'claude', 'AMA', 'endpoint', 'logged_out', '0')",
        )
        .execute(st.db.pool())
        .await
        .unwrap();
        let a = get(&st, "ep").await.unwrap();

        apply(&st, &a, &Verdict::new(Outcome::Unreachable, "down", None)).await;
        assert_eq!(status_of(&st, "ep").await.0, "logged_out", "连不上不改状态");

        apply(
            &st,
            &a,
            &Verdict::new(Outcome::RateLimited, "busy", Some(429)),
        )
        .await;
        assert_eq!(
            status_of(&st, "ep").await.0,
            "ok",
            "限流说明令牌有效，解除密钥无效"
        );
        assert_eq!(
            last_verdict(&st, "ep").await.unwrap().outcome,
            Outcome::RateLimited
        );

        let a = get(&st, "ep").await.unwrap();
        apply(
            &st,
            &a,
            &Verdict::new(Outcome::AuthFailed, "refused", Some(401)),
        )
        .await;
        assert_eq!(status_of(&st, "ep").await.0, "logged_out");

        let a = get(&st, "ep").await.unwrap();
        apply(&st, &a, &Verdict::new(Outcome::Ok, "fine", Some(200))).await;
        assert_eq!(
            status_of(&st, "ep").await,
            ("ok".to_owned(), 0),
            "非原生账号不动授权版本"
        );
    }

    #[tokio::test]
    async fn a_passing_check_on_a_signed_out_native_account_moves_its_grant_on() {
        let (_tmp, st) = state().await;
        sqlx::query(
            "INSERT INTO accounts (id, provider, display_name, auth_mode, status, created_at,
                                   egress_node, native_config_dir)
             VALUES ('native', 'claude', 'B', 'token', 'logged_out', '0', 'ama-1', '/root/.claude')",
        )
        .execute(st.db.pool())
        .await
        .unwrap();
        let a = get(&st, "native").await.unwrap();
        assert!(a.native_binding_tag().is_some());
        assert!(can_verify(&a));
        apply(&st, &a, &Verdict::new(Outcome::Ok, "fine", Some(200))).await;
        assert_eq!(
            status_of(&st, "native").await,
            ("ok".to_owned(), 1),
            "同「恢复使用」：旧授权作废"
        );
        let a = get(&st, "native").await.unwrap();
        apply(&st, &a, &Verdict::new(Outcome::Ok, "fine", Some(200))).await;
        assert_eq!(
            status_of(&st, "native").await.1,
            1,
            "本来就正常时不再动授权版本"
        );
    }
}
