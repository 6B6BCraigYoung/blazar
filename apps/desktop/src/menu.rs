use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use blazar_core_types::keymap;
use tauri::image::Image;
use tauri::menu::{AboutMetadata, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};

use crate::backend::Hub;

const TRAY_ICON: &[u8] = include_bytes!("../icons/tray-36.rgba");

const LOCAL_HUB: &str = "hub-local";

pub const TRAY_ID: &str = "blazar";

const REPO: &str = "https://github.com/6B6BCraigYoung/blazar";

/// Menu items that carry a shortcut, by keymap action, so a changed binding can be put on
/// the item it belongs to.
#[derive(Default)]
pub struct MenuKeys(Mutex<HashMap<&'static str, MenuItem<Wry>>>);

impl MenuKeys {
    /// Put the combos the page is using on the menu. Actions the page didn't mention keep
    /// what they have.
    pub fn apply(&self, keys: &HashMap<String, String>) {
        let items = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (action, item) in items.iter() {
            let Some(combo) = keys.get(*action) else {
                continue;
            };
            if let Err(e) = item.set_accelerator(keymap::accelerator(combo)) {
                tracing::warn!(action, combo, "菜单快捷键没设上：{e}");
            }
        }
    }
}

/// Accounts are managed on the Accounts page; the menus only lead there. Which
/// account a chat uses is chosen per chat or spread automatically, never from
/// a menu.
const ACCOUNTS_PAGE: &str = "go:/runtimes";

/// 视图菜单里的「重新加载界面」（⌘R）。
const RELOAD: &str = "reload";

pub fn install(
    app: &AppHandle,
    hub: Arc<Hub>,
    rt: tokio::runtime::Handle,
    with_tray: bool,
) -> tauri::Result<()> {
    app.manage(MenuKeys::default());
    {
        let _stage = crate::watchdog::mark(crate::watchdog::Stage::Menu);
        let menu = Menu::with_items(
            app,
            &[
                &app_menu(app, hub.remote().is_some())?,
                &file_menu(app)?,
                &edit_menu(app)?,
                &view_menu(app)?,
                &go_menu(app)?,
                &window_menu(app)?,
                &help_menu(app)?,
            ],
        )?;
        app.set_menu(menu)?;
    }
    if with_tray {
        match show_tray(app) {
            Ok(()) => tracing::info!(
                present = app.tray_by_id(TRAY_ID).is_some(),
                "菜单栏图标已创建"
            ),
            Err(e) => tracing::warn!("菜单栏图标创建失败：{e}"),
        }
    }
    let _ = rt;

    app.on_menu_event(move |app, event| {
        let id = event.id().as_ref().to_owned();
        if id == LOCAL_HUB {
            if let Err(e) = crate::commands::switch(app, &crate::hub_mode::HubMode::Embedded) {
                toast(app, &format!("切换失败：{e}"));
            }
        } else if id == "quit" {
            crate::QUITTING.store(true, std::sync::atomic::Ordering::SeqCst);
            app.exit(0);
        } else if id == "show" {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        } else if id == RELOAD {
            // 只重载网页，不动 hub 和正在跑的会话；草稿存在 localStorage 里，重载后还在。
            if let Some(w) = app.get_webview_window("main")
                && let Err(e) = w.reload()
            {
                tracing::warn!("重新加载界面失败：{e}");
            }
        } else if id == "help-repo" {
            if let Ok(url) = REPO.parse() {
                crate::open_in_browser(&url);
            }
        } else {
            dispatch(app, &id);
        }
    });
    Ok(())
}

pub fn show_tray(app: &AppHandle) -> tauri::Result<()> {
    if app.tray_by_id(TRAY_ID).is_some() {
        return Ok(());
    }
    crate::menubar::trying();
    crate::watchdog::tray_begins();
    if let Err(e) = tray(app) {
        crate::watchdog::tray_dropped();
        crate::menubar::settled();
        return Err(e);
    }
    crate::watchdog::tray_built();
    Ok(())
}

pub fn hide_tray(app: &AppHandle) {
    crate::watchdog::tray_dropped();
    drop(app.remove_tray_by_id(TRAY_ID));
}

/// What the tray menu offers, by item id. Kept as data so a test can check
/// that no account switching sneaks back in.
const TRAY_ITEMS: &[(&str, &str)] = &[
    ("show", "打开 Blazar"),
    ("-", ""),
    ("new-workspace", "新建工作区…"),
    ("act:newchat", "新对话"),
    ("act:palette", "命令面板"),
    ("-", ""),
    ("go:/", "中控台"),
    ("go:/nodes", "机器"),
    ("go:/usage", "用量"),
    (ACCOUNTS_PAGE, "账号…"),
    ("-", ""),
    ("go:/settings", "设置…"),
    ("quit", "退出 Blazar"),
];

fn tray(app: &AppHandle) -> tauri::Result<()> {
    let menu = Menu::new(app)?;
    for (id, text) in TRAY_ITEMS {
        if *id == "-" {
            menu.append(&PredefinedMenuItem::separator(app)?)?;
        } else {
            let accel = (*id == "quit").then_some("CmdOrCtrl+Q");
            menu.append(&item(app, id, text, accel)?)?;
        }
    }
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(Image::new(TRAY_ICON, 36, 36))
        .icon_as_template(true)
        .tooltip("Blazar")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .build(app)?;
    Ok(())
}

fn dispatch(app: &AppHandle, id: &str) {
    if let Some(w) = app.get_webview_window("main") {
        let detail = serde_json::to_string(id).unwrap_or_default();
        let _ = w.eval(format!(
            "window.dispatchEvent(new CustomEvent('blazar-menu', {{ detail: {detail} }}))"
        ));
        if !w.is_focused().unwrap_or(false) {
            let _ = w.show();
            let _ = w.set_focus();
        }
    }
}

pub fn toast(app: &AppHandle, message: &str) {
    dispatch(app, &format!("toast:{message}"));
}

fn item(
    app: &AppHandle,
    id: &str,
    text: &str,
    accel: Option<&str>,
) -> tauri::Result<MenuItem<Wry>> {
    MenuItem::with_id(app, id, text, true, accel)
}

/// A menu item for a keymap action, starting out with the action's default shortcut.
fn bound(
    app: &AppHandle,
    action: &'static str,
    id: &str,
    text: &str,
) -> tauri::Result<MenuItem<Wry>> {
    let accel = keymap::accelerator(keymap::default_of(action));
    let made = item(app, id, text, accel.as_deref())?;
    if let Some(keys) = app.try_state::<MenuKeys>() {
        keys.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(action, made.clone());
    }
    Ok(made)
}

fn app_menu(app: &AppHandle, remote: bool) -> tauri::Result<Submenu<Wry>> {
    let about = AboutMetadata {
        name: Some("Blazar".into()),
        version: Some(app.package_info().version.to_string()),
        website: Some(REPO.into()),
        ..Default::default()
    };
    let menu = Submenu::with_items(
        app,
        "Blazar",
        true,
        &[
            &PredefinedMenuItem::about(app, Some("关于 Blazar"), Some(about))?,
            &PredefinedMenuItem::separator(app)?,
            &bound(app, "settings", "go:/settings", "设置…")?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::services(app, Some("服务"))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, Some("隐藏 Blazar"))?,
            &PredefinedMenuItem::hide_others(app, Some("隐藏其他"))?,
            &PredefinedMenuItem::show_all(app, Some("全部显示"))?,
            &PredefinedMenuItem::separator(app)?,
            &item(app, "quit", "退出 Blazar", None)?,
        ],
    )?;
    if remote {
        menu.insert(&item(app, LOCAL_HUB, "改用本机 hub 并重启", None)?, 3)?;
    }
    Ok(menu)
}

fn file_menu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    Submenu::with_items(
        app,
        "文件",
        true,
        &[
            &bound(app, "newchat", "act:newchat", "新对话")?,
            &bound(app, "newws", "new-workspace", "新建工作区…")?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::close_window(app, Some("关闭窗口"))?,
        ],
    )
}

fn edit_menu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    Submenu::with_items(
        app,
        "编辑",
        true,
        &[
            &PredefinedMenuItem::undo(app, Some("撤销"))?,
            &PredefinedMenuItem::redo(app, Some("重做"))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, Some("剪切"))?,
            &PredefinedMenuItem::copy(app, Some("拷贝"))?,
            &PredefinedMenuItem::paste(app, Some("粘贴"))?,
            &PredefinedMenuItem::select_all(app, Some("全选"))?,
        ],
    )
}

fn view_menu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    Submenu::with_items(
        app,
        "视图",
        true,
        &[
            &bound(app, "palette", "act:palette", "命令面板")?,
            &bound(app, "side", "act:side", "侧边栏")?,
            &PredefinedMenuItem::separator(app)?,
            &bound(app, "explorer", "act:explorer", "文件")?,
            &bound(app, "chat", "act:chat", "右侧面板")?,
            &bound(app, "panel", "act:panel", "终端")?,
            &PredefinedMenuItem::separator(app)?,
            &bound(app, "diff", "act:diff", "更改")?,
            &bound(app, "preview", "act:preview", "预览")?,
            &PredefinedMenuItem::separator(app)?,
            &item(app, RELOAD, "重新加载界面", Some("CmdOrCtrl+R"))?,
            &PredefinedMenuItem::fullscreen(app, Some("进入全屏幕"))?,
        ],
    )
}

fn go_menu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    Submenu::with_items(
        app,
        "前往",
        true,
        &[
            &bound(app, "console", "go:/", "中控台")?,
            &bound(app, "workspaces", "go:/workspaces", "工作区")?,
            &bound(app, "tasks", "go:/tasks", "任务")?,
            &item(app, "go:/bots", "bot", None)?,
            &PredefinedMenuItem::separator(app)?,
            &item(app, "go:/agents", "智能体", None)?,
            &item(app, "go:/apps", "接入的软件", None)?,
            &item(app, "go:/nodes", "机器", None)?,
            &item(app, ACCOUNTS_PAGE, "账号…", None)?,
        ],
    )
}

fn window_menu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let menu = Submenu::with_items(
        app,
        "窗口",
        true,
        &[
            &PredefinedMenuItem::minimize(app, Some("最小化"))?,
            &PredefinedMenuItem::maximize(app, Some("缩放"))?,
        ],
    )?;
    #[cfg(target_os = "macos")]
    menu.set_as_windows_menu_for_nsapp()?;
    Ok(menu)
}

fn help_menu(app: &AppHandle) -> tauri::Result<Submenu<Wry>> {
    let menu = Submenu::with_items(
        app,
        "帮助",
        true,
        &[
            &bound(app, "help", "act:help", "键盘快捷键")?,
            &item(app, "help-repo", "Blazar 项目主页", None)?,
        ],
    )?;
    #[cfg(target_os = "macos")]
    menu.set_as_help_menu_for_nsapp()?;
    Ok(menu)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tray_only_leads_to_the_accounts_page() {
        assert!(TRAY_ITEMS.iter().all(|(id, _)| !id.starts_with("acct")));
        assert!(TRAY_ITEMS.iter().any(|(id, _)| *id == ACCOUNTS_PAGE));
    }
}
