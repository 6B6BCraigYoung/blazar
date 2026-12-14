use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State, WebSocketUpgrade, ws};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use blazar_core_types::{NormalizedEntry, ProviderSessionId, SessionId, WorkspaceId};
use blazar_runtime::{CliRuntime, SessionSpec};
use blazar_vfs::Vfs;
use chrono::Utc;
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::state::{AppState, ServerEvent};

pub type Shared = Arc<AppState>;

pub struct ApiError(anyhow::Error);

#[derive(Debug)]
struct InvalidRequest(String, Option<String>);

impl std::fmt::Display for InvalidRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for InvalidRequest {}

#[derive(Debug)]
pub(crate) struct NotFound(pub(crate) String);

impl std::fmt::Display for NotFound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for NotFound {}

/// 工作区所在机器已被判离线：不再去等 SSH 超时，直接告诉页面。
#[derive(Debug)]
pub(crate) struct NodeOffline(pub(crate) String);

impl std::fmt::Display for NodeOffline {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "机器连不上：{} 现在离线，连回来后会自动恢复",
            self.0
        )
    }
}

impl std::error::Error for NodeOffline {}

/// The workspace's folder is gone (merged and removed worktree, moved repo).
/// Said plainly, with what can be done about it, instead of an exit code.
#[derive(Debug)]
pub(crate) struct WorkspaceMissing {
    pub(crate) workspace: String,
    pub(crate) node: String,
    pub(crate) path: String,
    pub(crate) options: serde_json::Value,
}

impl std::fmt::Display for WorkspaceMissing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}",
            workspace_missing_message(&self.node, &self.path)
        )
    }
}

impl std::error::Error for WorkspaceMissing {}

pub(crate) fn workspace_missing_message(node: &str, path: &str) -> String {
    let at = if node == "local" {
        "这台电脑".to_owned()
    } else {
        node.to_owned()
    };
    format!(
        "工作区目录不存在：{at} 上的 {path} 已经没了（可能是 worktree 合并后被删除，或目录被移走）。\
         可以重新建一个空目录、把工作区改到新的路径，或者归档这个工作区"
    )
}

/// What can be done about a missing folder. The session history stays
/// readable whatever is chosen; nothing falls back to the main repository on
/// its own.
/// - `rebuild_worktree`: an isolated workspace whose branch is known is put
///   back from that branch (`POST /api/workspaces/{id}/resume`);
/// - `open_main_repo`: the workspace on the main repository, when there is one;
/// - `recreate` / `move`: `POST /api/workspaces/{id}/relocate`;
/// - `view_only`: just read the history; `archive`: archive the workspace.
pub(crate) fn workspace_missing_options(
    isolated: bool,
    main_repo: Option<&str>,
) -> serde_json::Value {
    let mut out = Vec::new();
    if isolated {
        out.push(serde_json::json!({"action": "rebuild_worktree", "label": "从分支重建 worktree"}));
    }
    if let Some(main) = main_repo {
        out.push(serde_json::json!({"action": "open_main_repo", "label": "打开主仓", "workspace_id": main}));
    }
    out.push(serde_json::json!({"action": "recreate", "label": "重新建空目录"}));
    out.push(serde_json::json!({"action": "move", "label": "改到新路径"}));
    out.push(serde_json::json!({"action": "view_only", "label": "只看记录"}));
    out.push(serde_json::json!({"action": "archive", "label": "归档"}));
    serde_json::Value::Array(out)
}

impl ApiError {
    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self(anyhow::Error::new(InvalidRequest(message.into(), None)))
    }

    /// 给用户看一句话，原文放进 `detail`，界面折在「详情」里。
    pub(crate) fn bad_request_with_detail(
        message: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        let detail = detail.into();
        Self(anyhow::Error::new(InvalidRequest(
            message.into(),
            Some(detail).filter(|d| !d.trim().is_empty()),
        )))
    }

    #[must_use]
    pub fn message(&self) -> String {
        format!("{:#}", self.0)
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Some(missing) = self.0.downcast_ref::<NotFound>() {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": missing.0 })),
            )
                .into_response();
        }
        if let Some(offline) = self.0.downcast_ref::<NodeOffline>() {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "error": offline.to_string() })),
            )
                .into_response();
        }
        if let Some(gone) = self.0.downcast_ref::<WorkspaceMissing>() {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": gone.to_string(),
                    "code": "workspace_missing",
                    "workspace_id": gone.workspace,
                    "node": gone.node,
                    "path": gone.path,
                    "options": gone.options,
                })),
            )
                .into_response();
        }
        if matches!(
            self.0.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::RowNotFound)
        ) {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({ "error": "要找的内容不存在，可能已被删除" })),
            )
                .into_response();
        }
        if self.0.is::<InvalidRequest>()
            || matches!(
                self.0.downcast_ref::<blazar_vfs::VfsError>(),
                Some(blazar_vfs::VfsError::PathEscape(_))
            )
        {
            let mut body = serde_json::json!({ "error": self.0.to_string() });
            if let Some(detail) = self
                .0
                .downcast_ref::<InvalidRequest>()
                .and_then(|bad| bad.1.clone())
            {
                body["detail"] = detail.into();
            }
            return (StatusCode::BAD_REQUEST, Json(body)).into_response();
        }
        tracing::error!("API 错误: {:#}", self.0);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": self.0.to_string() })),
        )
            .into_response()
    }
}

pub(crate) type ApiResult<T> = std::result::Result<T, ApiError>;

pub(crate) mod agent_config;
mod asks;
pub(crate) mod assistant;
mod board;
mod browse;
mod client;
mod context;
mod denials;
mod hooks;
mod lifecycle;
pub(crate) mod model_choice;
pub(crate) mod node_hubs;
mod nodes;
mod profiles;
mod raw;
mod search;
mod sessions;
mod shell;
mod ssh_hosts;
mod terminal;
mod tidy;
mod usage;
mod view;
mod websocket;
#[cfg(unix)]
pub(crate) mod workspace_test_delivery;
#[cfg(unix)]
pub(crate) mod workspace_tests;
mod workspaces;
pub use agent_config::*;
pub(crate) use asks::post as post_ask;
pub use asks::{answer_ask, close_ask, create_ask, create_report};
pub use assistant::{get_assistant, open_assistant};
pub use board::project_board;
pub use browse::*;
pub use client::*;
pub use context::*;
pub use denials::*;
pub use hooks::*;
pub use lifecycle::*;
pub use model_choice::{
    get_model_choices, get_model_defaults, put_model_choice, put_model_default,
};
pub use node_hubs::*;
pub use nodes::*;
pub use profiles::*;
pub use raw::workspace_raw;
pub use search::*;
pub use sessions::*;
pub use shell::*;
pub use ssh_hosts::*;
pub use terminal::*;
pub use tidy::{tidy_apply, tidy_preview};
pub use usage::*;
pub use view::*;
pub use websocket::*;
pub use workspaces::*;

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(node: Option<&str>) -> AgentConfigView {
        AgentConfigView {
            id: "x".into(),
            node: node.map(str::to_owned),
            agent_id: "claude".into(),
            display_name: None,
            program_path: None,
            model: None,
            permission_mode: None,
            custom_args: Vec::new(),
            custom_env: Default::default(),
            max_concurrent: 2,
            enabled: true,
        }
    }

    #[test]
    fn node_config_overrides_by_key_not_wholesale() {
        let mut global = cfg(None);
        global.model = Some("sonnet".into());
        global
            .custom_env
            .insert("HTTPS_PROXY".into(), "http://proxy.internal:7890".into());
        global.custom_args = vec!["--fallback-model".into(), "haiku".into()];

        let mut node = cfg(Some("gpu-1"));
        node.model = Some("opus".into());
        node.custom_env
            .insert("CUDA_VISIBLE_DEVICES".into(), "0".into());

        let m = merge_agent_config(global, node);
        assert_eq!(m.model.as_deref(), Some("opus"), "节点级的标量要覆盖全局");
        assert_eq!(
            m.custom_env.get("HTTPS_PROXY").map(String::as_str),
            Some("http://proxy.internal:7890"),
            "全局的出口代理不能因为节点有自己的配置就丢了"
        );
        assert!(m.custom_env.contains_key("CUDA_VISIBLE_DEVICES"));
        assert_eq!(
            m.custom_args,
            vec!["--fallback-model", "haiku"],
            "全局参数要保留"
        );
    }

    #[test]
    fn unset_node_fields_fall_back_to_global() {
        let mut global = cfg(None);
        global.permission_mode = Some("acceptEdits".into());
        let m = merge_agent_config(global, cfg(Some("gpu1")));
        assert_eq!(m.permission_mode.as_deref(), Some("acceptEdits"));
    }
}

#[cfg(test)]
mod control_tests {
    use super::*;

    #[test]
    fn invalid_requests_do_not_reclassify_internal_errors() {
        assert_eq!(
            ApiError::bad_request("环境变量名无效")
                .into_response()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            ApiError(anyhow::anyhow!("internal failure"))
                .into_response()
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn editor_context_is_appended_but_not_to_commands() {
        let t = with_editor_context("修一下", Some("src/main.rs"));
        assert!(t.starts_with("修一下") && t.contains("`src/main.rs`"));
        assert_eq!(with_editor_context("/context", Some("a.rs")), "/context");
        assert_eq!(with_editor_context("hi", Some("a\nb")), "hi");
        assert_eq!(with_editor_context("hi", None), "hi");
    }

    #[test]
    fn control_requests_map_and_validate() {
        let r = control_requests(ControlRequest {
            output_style: Some("Learning".into()),
            fast_mode: Some(true),
            thinking: Some(false),
            mcp_reconnect: Some("github".into()),
            ..Default::default()
        })
        .unwrap();
        let kinds: Vec<_> = r.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, ["settings", "thinking", "mcp_reconnect"]);
        assert_eq!(r[0].1["settings"]["outputStyle"], "Learning");
        assert_eq!(r[0].1["settings"]["fastMode"], true);
        assert_eq!(r[1].1["max_thinking_tokens"], 0);
        let on = control_requests(ControlRequest {
            thinking: Some(true),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(on[0].1["settings"]["alwaysThinkingEnabled"], true);
        assert!(on[1].1["max_thinking_tokens"].is_null());
        assert!(
            control_requests(ControlRequest {
                output_style: Some("a\u{7}b".into()),
                ..Default::default()
            })
            .is_err()
        );
        assert!(
            control_requests(ControlRequest {
                mcp_toggle: Some(McpToggle {
                    name: String::new(),
                    enabled: false
                }),
                ..Default::default()
            })
            .is_err()
        );
    }
}
