use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use blazar_core_types::keymap;
use blazar_hub::accounts::MenuProvider;
use tauri::image::Image;
use tauri::menu::{
    AboutMetadata, CheckMenuItem, Menu, MenuItem, MenuItemKind, PredefinedMenuItem, Submenu,
};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Wry};

use crate::backend::Hub;

const TRAY_ICON: &[u8] = include_bytes!("../icons/tray-36.rgba");

const LOCAL_HUB: &str = "hub-local";

pub const TRAY_ID: &str = "blazar";

const TRAY_ACCOUNT: &str = "tray-account";

const REPO: &str = "https://github.com/6B6BCraigYoung/blazar";

struct AccountMenu(Mutex<Vec<Submenu<Wry>>>);

fn account_menus(app: &AppHandle) -> Vec<Submenu<Wry>> {
    app.try_state::<AccountMenu>()
        .map(|m| m.0.lock().unwrap_or_else(PoisonError::into_inner).clone())
        .unwrap_or_default()
}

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

pub fn install(
    app: &AppHandle,
    hub: Arc<Hub>,
    rt: tokio::runtime::Handle,
    with_tray: bool,
) -> tauri::Result<()> {
    let account = Submenu::with_id(app, "account", "账号", true)?;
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
                &account,
                &window_menu(app)?,
                &help_menu(app)?,
            ],
        )?;
        app.set_menu(menu)?;
    }
    app.manage(AccountMenu(Mutex::new(vec![account])));
    if with_tray {
        match show_tray(app) {
            Ok(()) => tracing::info!(
                present = app.tray_by_id(TRAY_ID).is_some(),
                "菜单栏图标已创建"
            ),
            Err(e) => tracing::warn!("菜单栏图标创建失败：{e}"),
        }
    }

    let handle = app.clone();
    let watched = hub.clone();
    rt.spawn(async move {
        let mut watch = watched.watch_accounts();
        loop {
            match watched.account_menu().await {
                Ok((global, providers)) => {
                    tracing::debug!(providers = providers.len(), global, "账号菜单已刷新");
                    let h = handle.clone();
                    let _ = handle.run_on_main_thread(move || {
                        if let Err(e) = fill_accounts(&h, &global, &providers) {
                            tracing::warn!("账号菜单刷新失败：{e}");
                        }
                    });
                }
                Err(e) => tracing::debug!("账号菜单这次没刷新：{e}"),
            }
            if !watch.next().await {
                return;
            }
        }
    });

    app.on_menu_event(move |app, event| {
        let id = event.id().as_ref().to_owned();
        if let Some(rest) = id.strip_prefix("acct:") {
            let (provider, mode) = rest.split_once(':').unwrap_or((rest, ""));
            let (provider, mode) = (provider.to_owned(), mode.to_owned());
            let (hub, app) = (hub.clone(), app.clone());
            rt.spawn(async move {
                if let Err(e) = hub.choose(&provider, &mode).await {
                    toast(&app, &format!("切换账号失败：{e}"));
                }
                hub.accounts_changed();
            });
        } else if id == "acct-global" {
            let (hub, app) = (hub.clone(), app.clone());
            rt.spawn(async move {
                let result = match hub.account_menu().await {
                    Ok((enabled, _)) => hub.set_global(!enabled).await,
                    Err(e) => Err(e),
                };
                if let Err(e) = result {
                    toast(&app, &format!("同步全局登录失败：{e}"));
                }
                hub.accounts_changed();
            });
        } else if id == LOCAL_HUB {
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
    let account = Submenu::with_id(app, TRAY_ACCOUNT, "账号", true)?;
    crate::menubar::trying();
    crate::watchdog::tray_begins();
    if let Err(e) = tray(app, &account) {
        crate::watchdog::tray_dropped();
        crate::menubar::settled();
        return Err(e);
    }
    crate::watchdog::tray_built();
    if let Some(menus) = app.try_state::<AccountMenu>() {
        menus
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(account);
    }
    Ok(())
}

pub fn hide_tray(app: &AppHandle) {
    crate::watchdog::tray_dropped();
    drop(app.remove_tray_by_id(TRAY_ID));
    if let Some(menus) = app.try_state::<AccountMenu>() {
        menus
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|m| m.id().as_ref() != TRAY_ACCOUNT);
    }
}

fn tray(app: &AppHandle, account: &Submenu<Wry>) -> tauri::Result<()> {
    let menu = Menu::with_items(
        app,
        &[
            &item(app, "show", "打开 Blazar", None)?,
            &PredefinedMenuItem::separator(app)?,
            &item(app, "new-workspace", "新建工作区…", None)?,
            &item(app, "act:newchat", "新对话", None)?,
            &item(app, "act:palette", "命令面板", None)?,
            &PredefinedMenuItem::separator(app)?,
            &item(app, "go:/", "中控台", None)?,
            &item(app, "go:/nodes", "机器", None)?,
            &item(app, "go:/usage", "用量", None)?,
            &PredefinedMenuItem::separator(app)?,
            account,
            &PredefinedMenuItem::separator(app)?,
            &item(app, "go:/settings", "设置…", None)?,
            &item(app, "quit", "退出 Blazar", Some("CmdOrCtrl+Q"))?,
        ],
    )?;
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

fn runtime_name(provider: &str) -> &str {
    match provider {
        "claude" => "Claude Code",
        "codex" => "Codex",
        p => p,
    }
}

fn fill_accounts(app: &AppHandle, global: &bool, providers: &[MenuProvider]) -> tauri::Result<()> {
    let _stage = crate::watchdog::mark(crate::watchdog::Stage::AccountMenu);
    for menu in account_menus(app) {
        fill_account_menu(app, &menu, *global, providers)?;
    }
    Ok(())
}

fn fill_account_menu(
    app: &AppHandle,
    menu: &Submenu<Wry>,
    global: bool,
    providers: &[MenuProvider],
) -> tauri::Result<()> {
    for old in menu.items()? {
        match old {
            MenuItemKind::MenuItem(i) => menu.remove(&i)?,
            MenuItemKind::Check(i) => menu.remove(&i)?,
            MenuItemKind::Submenu(i) => menu.remove(&i)?,
            MenuItemKind::Predefined(i) => menu.remove(&i)?,
            MenuItemKind::Icon(i) => menu.remove(&i)?,
        }
    }
    for p in providers {
        let sub = Submenu::new(app, runtime_name(p.provider), true)?;
        for c in &p.choices {
            sub.append(&CheckMenuItem::with_id(
                app,
                format!("acct:{}:{}", p.provider, c.mode),
                &c.label,
                true,
                c.mode == p.current,
                None::<&str>,
            )?)?;
        }
        menu.append(&sub)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&CheckMenuItem::with_id(
        app,
        "acct-global",
        "同步 Codex 终端账号",
        true,
        global,
        None::<&str>,
    )?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&item(app, "go:/runtimes", "管理账号…", None)?)?;
    menu.append(&item(app, "go:/usage", "用量…", None)?)?;
    Ok(())
}
