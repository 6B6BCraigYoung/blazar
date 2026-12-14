//! The Hub refused to start in a workspace whose folder is gone
//! (`code: "workspace_missing"`). Say so and offer its recovery choices
//! instead of a bare error; the message stays in the composer either way.

use serde_json::Value;
#[cfg(test)]
use serde_json::json;
#[cfg(target_arch = "wasm32")]
use serde_json::json;

#[cfg(target_arch = "wasm32")]
use crate::api;
#[cfg(target_arch = "wasm32")]
use crate::components::dialog::{self, Choice};
#[cfg(target_arch = "wasm32")]
use crate::components::toast::{toast, toast_error_en};

/// The choices to show, in the Hub's order, as `(action, label)`.
#[must_use]
pub fn choices(body: &Value) -> Vec<(String, String)> {
    body["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| {
            Some((
                o["action"].as_str()?.to_owned(),
                o["label"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

#[cfg(target_arch = "wasm32")]
pub async fn offer(ws: &str, body: &Value) {
    let options = choices(body);
    let mut buttons: Vec<Choice> = options
        .iter()
        .map(|(_, l)| Choice::plain(l.clone()))
        .collect();
    if buttons.is_empty() {
        buttons.push(Choice::plain("知道了"));
    }
    let text = body["error"].as_str().unwrap_or("工作区目录不存在");
    let Some(i) = dialog::ask("工作区目录不存在", text, buttons).await else {
        return;
    };
    let Some((action, _)) = options.get(i) else {
        return;
    };
    let done = match action.as_str() {
        "rebuild_worktree" => {
            api::send::<Value>("POST", &format!("/api/workspaces/{ws}/resume"), &json!({}))
                .await
                .map(|_| "已从分支重建 worktree，可以重新发送")
        }
        "recreate" => api::send::<Value>(
            "POST",
            &format!("/api/workspaces/{ws}/relocate"),
            &json!({"action": "recreate"}),
        )
        .await
        .map(|_| "已重新建好空目录"),
        "move" => {
            let current = body["path"].as_str().unwrap_or_default();
            let Some(path) = dialog::prompt("改到新路径", "新的绝对路径", current).await
            else {
                return;
            };
            api::send::<Value>(
                "POST",
                &format!("/api/workspaces/{ws}/relocate"),
                &json!({"action": "move", "path": path}),
            )
            .await
            .map(|_| "工作区已改到新路径")
        }
        "archive" => api::send::<Value>(
            "PATCH",
            &format!("/api/workspaces/{ws}"),
            &json!({"archived": true}),
        )
        .await
        .map(|_| "已归档"),
        "open_main_repo" => {
            if let Some(main) = options_workspace(body, "open_main_repo") {
                let _ = leptos::prelude::window()
                    .location()
                    .set_href(&format!("/w/{main}"));
            }
            return;
        }
        _ => return, // view_only: the history stays as it is.
    };
    match done {
        Ok(msg) => toast(msg),
        Err(e) => toast_error_en("Couldn't recover the workspace", &e),
    }
}

fn options_workspace(body: &Value, action: &str) -> Option<String> {
    body["options"]
        .as_array()?
        .iter()
        .find(|o| o["action"] == action)?["workspace_id"]
        .as_str()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_follow_the_hub_and_skip_malformed_entries() {
        let body = json!({"code": "workspace_missing", "options": [
            {"action": "rebuild_worktree", "label": "从分支重建 worktree"},
            {"action": "open_main_repo", "label": "打开主仓", "workspace_id": "w-main"},
            {"label": "no action"},
            {"action": "view_only", "label": "只看记录"},
        ]});
        assert_eq!(
            choices(&body)
                .iter()
                .map(|(a, _)| a.as_str())
                .collect::<Vec<_>>(),
            ["rebuild_worktree", "open_main_repo", "view_only"]
        );
        assert_eq!(
            options_workspace(&body, "open_main_repo").as_deref(),
            Some("w-main")
        );
        assert!(choices(&json!({})).is_empty());
    }
}
