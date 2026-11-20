use std::sync::Arc;

use blazar_hub::accounts::{self, LocalSubscriptionImport};
use serde::Serialize;
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use url::Url;

use crate::backend::Hub;

const PAGE: &str = "account-import.html";
const CREATE: &str = "account-import-create";
const REPLACE: &str = "account-import-replace-";
const LOCAL_ONLY: &str = "请在笔记本的 Blazar 切换到本机 Hub 后导入。";

fn trusted_page(url: &Url) -> bool {
    let origin = match (url.scheme(), url.host_str()) {
        ("tauri", Some("localhost")) => true,
        #[cfg(any(target_os = "windows", target_os = "android"))]
        ("http" | "https", Some("tauri.localhost")) => true,
        _ => false,
    };
    origin
        && url.path() == "/account-import.html"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

fn target<'a>(label: &'a str, url: &Url) -> Result<Option<&'a str>, String> {
    if !trusted_page(url) {
        return Err(LOCAL_ONLY.into());
    }
    if label == CREATE {
        return Ok(None);
    }
    label
        .strip_prefix(REPLACE)
        .filter(|id| valid_id(id))
        .map(Some)
        .ok_or_else(|| LOCAL_ONLY.to_owned())
}

fn current_target(window: &WebviewWindow) -> Result<Option<&str>, String> {
    target(
        window.label(),
        &window.url().map_err(|_| LOCAL_ONLY.to_owned())?,
    )
}

pub(crate) fn open(app: &AppHandle, account_id: Option<&str>) -> Result<(), String> {
    if app.state::<Arc<Hub>>().remote().is_some() {
        return Err(LOCAL_ONLY.into());
    }
    let label = match account_id {
        Some(id) if valid_id(id) => format!("{REPLACE}{id}"),
        None => CREATE.to_owned(),
        Some(_) => return Err("账号 ID 无效".into()),
    };
    if let Some(window) = app.get_webview_window(&label) {
        window
            .unminimize()
            .and_then(|()| window.show())
            .and_then(|()| window.set_focus())
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    WebviewWindowBuilder::new(app, label, WebviewUrl::App(PAGE.into()))
        .title("Blazar · 笔记本账号导入")
        .inner_size(480.0, 540.0)
        .min_inner_size(420.0, 460.0)
        .disable_drag_drop_handler()
        .on_navigation(trusted_page)
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .on_download(|_, _| false)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn open_account_import(app: AppHandle, account_id: Option<String>) -> Result<(), String> {
    open(&app, account_id.as_deref())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportContext {
    mode: &'static str,
    label: String,
    egress_node: Option<String>,
    email: Option<String>,
}

#[tauri::command]
pub async fn account_import_context(
    window: WebviewWindow,
    hub: State<'_, Arc<Hub>>,
) -> Result<ImportContext, String> {
    let Hub::Embedded { state, .. } = hub.inner().as_ref() else {
        return Err(LOCAL_ONLY.into());
    };
    match current_target(&window)? {
        None => Ok(ImportContext {
            mode: "create",
            label: String::new(),
            egress_node: None,
            email: None,
        }),
        Some(id) => {
            let a = accounts::get(state, id)
                .await
                .filter(|a| a.provider == "claude" && a.kind != "endpoint" && a.linked.is_none())
                .ok_or_else(|| "笔记本中找不到可替换的 Claude 订阅账号".to_owned())?;
            Ok(ImportContext {
                mode: "replace",
                label: a.label,
                egress_node: a.egress_node,
                email: a.native_login_email,
            })
        }
    }
}

#[tauri::command]
pub async fn save_account_import(
    window: WebviewWindow,
    hub: State<'_, Arc<Hub>>,
    token: String,
    label: Option<String>,
    egress_node: Option<String>,
) -> Result<(), String> {
    let Hub::Embedded { state, .. } = hub.inner().as_ref() else {
        return Err(LOCAL_ONLY.into());
    };
    if token.trim() == "sk-ant-oat" {
        return Err("请粘贴完整的 setup-token。".into());
    }
    let request = match current_target(&window)? {
        Some(id) => LocalSubscriptionImport::Replace {
            account_id: id.to_owned(),
        },
        None => LocalSubscriptionImport::Create {
            label: label.ok_or_else(|| "请填写账号名称".to_owned())?,
            egress_node: egress_node.ok_or_else(|| "请选择原签发 AMA".to_owned())?,
        },
    };
    accounts::import_subscription(state, request, token)
        .await
        .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_bundled_input_page_can_select_a_local_import_target() {
        let page = Url::parse("tauri://localhost/account-import.html").unwrap();
        assert_eq!(target(CREATE, &page), Ok(None));
        assert_eq!(
            target("account-import-replace-claude-default", &page),
            Ok(Some("claude-default"))
        );
        for other in [
            "main",
            "account-import-replace-",
            "account-import-replace-../else",
        ] {
            assert!(target(other, &page).is_err());
        }
        for other in [
            "http://127.0.0.1/account-import.html",
            "http://localhost/account-import.html",
            "https://example.test/account-import.html",
            "tauri://localhost/index.html",
            "tauri://localhost:9912/account-import.html",
            "tauri://localhost/account-import.html?id=other",
            "tauri://localhost/account-import.html#other",
            "tauri://other/account-import.html",
        ] {
            assert!(
                target(CREATE, &Url::parse(other).unwrap()).is_err(),
                "{other}"
            );
        }
    }
}
