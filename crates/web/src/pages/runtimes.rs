use leptos::prelude::*;
use leptos::task::spawn_local;
use leptos_router::hooks::{use_params_map, use_query_map};
use serde_json::{Value, json};

use crate::api::{self, Account, Accounts, Runtime, Runtimes};
use crate::components::page_head::PageHead;
use crate::components::status::{EmptyState, InlineError, LoadingState, Tone};
use crate::components::term_dialog::{self, TermLogin};
use crate::components::toast::{toast, toast_error};
use crate::realtime::use_bus;

use super::agents;

mod account_form;
pub(crate) mod accounts;
mod detail;
pub(crate) mod freshness;
mod global_sync;
mod listing;
mod overview;
mod quota_line;
mod routing;
pub(crate) mod verify_view;

use account_form::AccountForm;
use accounts::AccountRow;
use detail::RuntimeDetail;
use global_sync::GlobalSync;
use overview::RuntimeCard;
use routing::RoutingCard;

pub const WITH_ACCOUNTS: [(&str, &str); 2] = [("claude", "Claude Code"), ("codex", "Codex")];

pub const CLI_QUOTA: [&str; 2] = ["devin", "droid"];

const CHECK_FRESH_SECS: f64 = 3600.0;

pub fn check_is_stale(a: &Account) -> bool {
    a.stale
        || a.checked_at
            .as_deref()
            .is_none_or(|t| crate::fmt::older_than(t, CHECK_FRESH_SECS))
}

/// The last 「重新验证」 failed, is not superseded, and is recent enough to
/// still describe the account. A refused credential stays until replaced.
fn shown_verdict(a: &Account) -> Option<&api::Verdict> {
    a.failed_verdict()
        .filter(|v| v.outcome == "auth_failed" || !crate::fmt::older_than(&v.at, CHECK_FRESH_SECS))
}

pub fn account_status(a: &Account) -> (&'static str, Tone) {
    let endpoint = a.kind == "endpoint";
    if a.disabled {
        ("已停用", Tone::Other)
    } else if a.registration_needed().is_some() {
        ("已导入 · 待登记", Tone::Attention)
    } else if let Some(label) = shown_verdict(a).and_then(|v| verify_view::status_label(&v.outcome))
    {
        (label, Tone::Attention)
    } else if a.status != "logged_out" && recent_ok_secs(a).is_some() {
        ("正常", Tone::Other)
    } else if a.native_claude() && a.status == "unknown" {
        ("已登记", Tone::Other)
    } else if a.kind == "token" && a.status == "unknown" {
        ("已导入", Tone::Other)
    } else if endpoint && a.status == "logged_out" {
        ("密钥无效", Tone::Attention)
    } else if endpoint && a.status == "ok" && !check_is_stale(a) {
        ("可用", Tone::Other)
    } else if a.status == "logged_out" && a.checked_at.is_some() {
        ("登录已失效", Tone::Attention)
    } else if a.status == "logged_out" {
        ("未登录", Tone::Attention)
    } else if a.status == "ok" && !check_is_stale(a) {
        ("已登录", Tone::Other)
    } else {
        ("未检查", Tone::Other)
    }
}

/// Seconds since a request on this account last succeeded, if recent.
pub fn recent_ok_secs(a: &Account) -> Option<i64> {
    if a.disabled {
        return None;
    }
    freshness::recent_ok(
        a.last_ok_at.as_deref(),
        freshness::now_from_ms(js_sys::Date::now()),
    )
}

pub fn account_status_hint(a: &Account) -> String {
    if let Some(hint) = a.registration_needed() {
        return hint.to_owned();
    }
    if let Some(v) = shown_verdict(a) {
        return verify_view::status_hint(&v.outcome, &v.detail, &crate::fmt::ago(&v.at));
    }
    if a.status != "logged_out"
        && let Some(secs) = recent_ok_secs(a)
    {
        return format!(
            "{}有成功的请求（依据：会话收到了模型输出）。超过 10 分钟没有请求时，改按登录检查结果显示",
            freshness::short_ago(secs)
        );
    }
    if a.native_claude() {
        return "已登记原 AMA 上的 CLI 配置目录和邮箱。每次启动会话时核对登录身份。".into();
    }
    let checked = a
        .checked_at
        .as_deref()
        .map(|t| format!("上次检查：{}", crate::fmt::ago(t)));
    match (a.status.as_str(), check_is_stale(a), checked) {
        ("logged_out", _, Some(c)) if a.kind == "endpoint" && a.can_verify => {
            format!("上次请求被当作密钥无效。在 AMA 上确认或换好令牌后，点「重新验证」。{c}")
        }
        ("logged_out", _, Some(c)) if a.kind == "endpoint" => {
            format!("接口不认这个密钥，更换密钥后才能用。{c}")
        }
        ("ok", false, Some(c)) if a.kind == "endpoint" => {
            format!("{c}。按量计费，不参与自动分摊")
        }
        ("logged_out", _, Some(c)) => format!("凭据已经失效，重新登录后才会进入轮换。{c}"),
        ("ok", true, Some(c)) => format!("{c}，超过 1 小时的结果不再当真，用之前会重新检查"),
        ("ok", false, Some(c)) if a.kind == "token" => format!("{c}。token 失效后会提示重新配置"),
        (_, _, Some(c)) => c,
        _ => "还没有检查过登录状态".to_owned(),
    }
}

pub fn runtime_status(rt: &Runtime, active: Option<&Account>) -> (&'static str, Tone) {
    if rt.id == "claude"
        && let Some(a) = active.filter(|a| a.registration_needed().is_some())
    {
        return account_status(a);
    }
    if !rt.installed && !(rt.id == "claude" && active.is_some_and(Account::native_claude)) {
        return ("本机未安装", Tone::Attention);
    }
    if WITH_ACCOUNTS.iter().any(|x| x.0 == rt.id) {
        return match active {
            Some(a) => account_status(a),
            None => ("未选择账号", Tone::Attention),
        };
    }
    match rt.authed {
        Some(true) => ("已登录", Tone::Other),
        Some(false) => ("未登录", Tone::Attention),
        None => ("待检查", Tone::Other),
    }
}

pub fn active_account(a: &Accounts, provider: &str) -> Option<Account> {
    let on = a.active(provider)?;
    a.accounts.iter().find(|x| x.id == on).cloned()
}

#[component]
pub fn RuntimesPage() -> impl IntoView {
    let bus = use_bus();
    let rescan = RwSignal::new(0u32);
    crate::refocus::on_refocus(move || rescan.update(|n| *n += 1));
    let runtimes = LocalResource::new(move || {
        rescan.track();
        api::get::<Runtimes>("/api/runtimes")
    });
    let accounts = LocalResource::new(move || {
        bus.accounts.track();
        rescan.track();
        api::get::<Accounts>("/api/accounts")
    });
    spawn_local(async move {
        let _ = api::send::<Value>("POST", "/api/accounts/check", &json!({})).await;
    });

    view! {
        <div class="page runtimes-page">
            <PageHead
                title="账号与额度"
                nav=|| crate::components::section::agents("/runtimes")
            />
            {move || match runtimes.get() {
                None => {
                    view! { <LoadingState text="正在查找 Claude Code / Codex…" /> }.into_any()
                }
                Some(Err(e)) => {
                    view! {
                        <InlineError
                            lead="无法检查 Claude Code / Codex"
                            error=e
                            retry=Callback::new(move |_| rescan.update(|n| *n += 1))
                        />
                    }
                        .into_any()
                }
                Some(Ok(r)) => {
                    let (available, missing): (Vec<Runtime>, Vec<Runtime>) = r
                        .runtimes
                        .into_iter()
                        .partition(|x| x.installed || x.id == "claude");
                    let brains = available
                        .iter()
                        .any(|x| x.installed && x.remote_hands && x.authed != Some(false))
                        || accounts
                            .get()
                            .and_then(Result::ok)
                            .is_some_and(|list| {
                                list.accounts.iter().any(|a| a.native_claude() && a.usable())
                            });
                    let empty = available.is_empty();
                    // The notebook hosts the import form even before the first AMA is enrolled.
                    view! {
                        {empty
                            .then(|| {
                                view! {
                                    <EmptyState
                                        title="还没装 Claude Code 或 Codex"
                                        detail="请重新扫描软件清单。"
                                    />
                                }
                            })}
                        {available
                            .into_iter()
                            .map(|rt| view! { <RuntimeCard rt accounts /> })
                            .collect_view()}
                        {(!empty).then(|| view! { <RoutingCard /> })}
                        {(!brains && !empty)
                            .then(|| {
                                view! {
                                    <div class="card notice">
                                        "在 Claude Code 的账号页添加账号，登记原 AMA、远端配置目录和登录邮箱。"
                                    </div>
                                }
                            })}
                        {(!missing.is_empty())
                            .then(|| {
                                view! {
                                    <details class="runtime-details">
                                        <summary>"其他支持的软件"</summary>
                                        <p class="muted small">
                                            {format!(
                                                "尚未安装：{}",
                                                missing
                                                    .iter()
                                                    .map(|x| x.label.as_str())
                                                    .collect::<Vec<_>>()
                                                    .join("、"),
                                            )}
                                        </p>
                                    </details>
                                }
                            })}
                        <details class="runtime-details">
                            <summary>"本机信息"</summary>
                            <p class="muted small">
                                {format!(
                                    "{} · Blazar v{} · {} {}",
                                    r.machine.hostname,
                                    r.machine.blazar_version,
                                    r.machine.os,
                                    r.machine.arch,
                                )}
                            </p>
                        </details>
                    }
                        .into_any()
                }
            }}
            <GlobalSync accounts />
        </div>
    }
}

#[derive(Clone, PartialEq)]
pub enum Form {
    Add,
    NativeEnrollment(Account),
    Token(Account),
    Plan(Account),
}

#[component]
pub fn AccountsSection(
    provider: String,
    accounts: LocalResource<Result<Accounts, api::ApiError>>,
    #[prop(optional)] form: Option<RwSignal<Option<Form>>>,
    #[prop(default = true)] head: bool,
) -> impl IntoView {
    let form = form.unwrap_or_else(|| RwSignal::new(None));
    let menu = RwSignal::new(None::<String>);
    let params = use_params_map();
    let query = use_query_map();
    let p2 = provider.clone();
    let p3 = provider.clone();
    view! {
        {head
            .then(|| {
                view! {
                    <div class="acc-row head">
                        <span>"账号"</span>
                        <span>"状态"</span>
                        <span>"额度"</span>
                        <span>"最近使用"</span>
                        <span></span>
                    </div>
                }
            })}
        {move || {
            let a = match accounts.get() {
                None => return view! { <LoadingState text="正在加载账号…" /> }.into_any(),
                Some(Err(error)) => {
                    return view! {
                        <InlineError
                            lead="无法加载账号"
                            error=error
                            retry=Callback::new(move |_| accounts.refetch())
                        />
                    }
                        .into_any();
                }
                Some(Ok(a)) => a,
            };
            let original = if p2 == "claude"
                && params.with(|p| p.get("id")).as_deref() == Some("claude")
            {
                query.with(|q| q.get("account")).filter(|id| !id.is_empty())
            } else {
                None
            };
            let list = a
                .accounts
                .into_iter()
                .filter(|x| x.provider == p2 && original.as_ref().is_none_or(|id| x.id == *id))
                .collect::<Vec<_>>();
            let (list, off) = listing::split_disabled(list, |x| x.disabled, original.is_some());
            if list.is_empty() && !off.is_empty() {
                return // Disabled accounts stay out of the list; the footer menu re-enables them.
                view! {
                    <EmptyState
                        title="账号都已停用"
                        detail="在下方「⋯」里重新启用。"
                    />
                }
                    .into_any();
            }
            if list.is_empty() && original.is_some() {
                return view! {
                    <EmptyState
                        title="找不到这次对话的原账号"
                        detail="请在笔记本的账号记录中核对此对话使用的 Claude 账号。"
                    />
                }
                    .into_any();
            }
            if list.is_empty() {
                return view! {
                    <EmptyState
                        title="还没有账号"
                        detail="添加账号后，可在这里切换使用。"
                    />
                }
                    .into_any();
            }
            list.into_iter()
                .map(|x| view! { <AccountRow a=x menu form /> })
                .collect_view()
                .into_any()
        }}
        {move || {
            let off = disabled_of(accounts, &p3);
            (head || !off.is_empty())
                .then(|| {
                    view! {
                        <div class="pref-bar">
                            {head
                                .then(|| {
                                    view! {
                                        <button
                                            type="button"
                                            class="pref-bar-btn"
                                            aria-label="添加账号"
                                            title="添加账号"
                                            aria-haspopup="dialog"
                                            on:click=move |_| form.set(Some(Form::Add))
                                        >
                                            "+"
                                        </button>
                                    }
                                })} {(!off.is_empty()).then(|| view! { <DisabledMenu off /> })}
                        </div>
                    }
                })
        }}
        {move || {
            form.get()
                .map(|f| {
                    view! {
                        <AccountForm
                            f
                            provider=provider.clone()
                            presets=accounts
                                .get_untracked()
                                .and_then(Result::ok)
                                .map(|a| a.endpoint_presets)
                                .unwrap_or_default()
                            ama_nodes=accounts
                                .get_untracked()
                                .and_then(Result::ok)
                                .map_or_else(api::default_ama_nodes, |a| a.ama_nodes)
                            on_close=move || form.set(None)
                            on_saved=Callback::new(move |_| accounts.refetch())
                        />
                    }
                })
        }}
    }
}

fn disabled_of(
    accounts: LocalResource<Result<Accounts, api::ApiError>>,
    provider: &str,
) -> Vec<Account> {
    accounts.with(|r| {
        r.as_ref()
            .and_then(|r| r.as_ref().ok())
            .map(|a| {
                a.accounts
                    .iter()
                    .filter(|x| x.provider == provider && x.disabled)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// 「⋯」menu in the list footer that brings a disabled account back.
#[component]
fn DisabledMenu(off: Vec<Account>) -> impl IntoView {
    let open = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let root = NodeRef::<leptos::html::Div>::new();
    let button = NodeRef::<leptos::html::Button>::new();
    let close = Callback::new(move |_| {
        open.set(false);
        if let Some(b) = button.get_untracked() {
            let _ = b.focus();
        }
    });
    let n = off.len();
    let off = StoredValue::new(off);
    let items = move || {
        off.get_value()
            .into_iter()
            .map(|a| {
                let label = format!("启用「{}」", a.label);
                view! {
                    <button
                        role="menuitem"
                        disabled=move || busy.get()
                        on:click=move |_| {
                            close.run(());
                            let a = a.clone();
                            busy.set(true);
                            spawn_local(async move {
                                if let Err(e) = patch(&a, json!({ "disabled": false })).await {
                                    toast_error("没启用成", &e);
                                }
                                let _ = busy.try_set(false);
                            });
                        }
                    >
                        {label}
                    </button>
                }
            })
            .collect_view()
    };
    view! {
        <span class="more">
            <button
                type="button"
                class="pref-bar-btn"
                node_ref=button
                aria-label=format!("已停用的账号（{n} 个）")
                title=format!("已停用的账号（{n} 个）")
                aria-haspopup="menu"
                aria-expanded=move || open.get()
                on:click=move |_| open.update(|o| *o = !*o)
            >
                "⋯"
            </button>
            <Show when=move || open.get()>
                <div
                    class="menu"
                    node_ref=root
                    role="menu"
                    aria-label="已停用的账号"
                    on:keydown=move |event| {
                        if let Some(r) = root.get_untracked() {
                            crate::components::menu::menu_keydown(
                                &event,
                                wasm_bindgen::JsCast::unchecked_ref(&*r),
                                close,
                            );
                        }
                    }
                >
                    {items}
                </div>
            </Show>
        </span>
    }
}

async fn patch(a: &Account, body: Value) -> Result<Value, api::ApiError> {
    api::send::<Value>("PUT", &format!("/api/accounts/{}", api::enc(&a.id)), &body).await
}

/// 用给远端装 CLI 的同一套流程把 Claude Code 或 Codex 装到本机的 ~/.blazar。
pub async fn install_here(id: &str) -> Result<Value, api::ApiError> {
    api::send::<Value>(
        "POST",
        &format!("/api/runtimes/{}/install", api::enc(id)),
        &json!({}),
    )
    .await
}

pub fn login(a: &Account) {
    let id = a.id.clone();
    if a.provider != "codex" {
        return;
    }
    let cmd = "codex login";
    let product = crate::vocab::term(&a.provider);
    term_dialog::open(TermLogin {
        title: match &a.config_dir {
            Some(_) => format!("登录 {product}（{}）", a.label),
            None => format!("登录 {product}"),
        },
        hint: "在浏览器里完成登录。".into(),
        detail: Some(format!(
            "浏览器没自动打开的话，复制下面终端里的链接去登录。\n运行的命令：{cmd}\n配置目录：{}",
            a.config_dir.as_deref().unwrap_or("默认")
        )),
        path: format!("/api/accounts/{}/login/ws", api::enc(&a.id)),
        verify_node: None,
        after: std::rc::Rc::new(move |_| {
            let id = id.clone();
            spawn_local(async move {
                match api::send::<Value>(
                    "POST",
                    &format!("/api/accounts/{}/check", api::enc(&id)),
                    &json!({}),
                )
                .await
                {
                    Ok(r) => {
                        let label = r["label"].as_str().unwrap_or("");
                        toast(if r["status"] == "ok" {
                            format!(
                                "「{label}」已登录{}",
                                r["email"]
                                    .as_str()
                                    .map(|e| format!("：{e}"))
                                    .unwrap_or_default()
                            )
                        } else {
                            format!("「{label}」还没有登录成功")
                        });
                    }
                    Err(e) => toast_error("检查登录失败", &e),
                }
            });
        }),
    });
}

pub fn node_login(node: String, after: impl Fn(bool) + 'static) {
    let shown = crate::fmt::machine(&node);
    term_dialog::open(TermLogin {
        title: format!("在 {shown} 上登录 Codex"),
        hint: format!(
            "在 {shown} 上运行 codex login --device-auth（没装 Codex 会先装进 ~/.blazar）。在本地浏览器打开下面的链接、输入验证码即可，凭据只保存在 {shown} 上。"
        ),
        detail: None,
        path: format!("/api/nodes/{}/login/codex/ws", api::enc(&node)),
        verify_node: Some(node.clone()),
        after: std::rc::Rc::new(after),
    });
}

#[component]
pub fn RuntimeDetailPage() -> impl IntoView {
    let params = use_params_map();
    let id = move || params.read().get("id").unwrap_or_default();
    move || {
        let id = id();
        view! { <RuntimeDetail id /> }
    }
}
