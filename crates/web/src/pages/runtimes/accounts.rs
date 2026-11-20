use leptos::prelude::*;
use leptos::task::spawn_local;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;

use crate::api::{self, Account};
use crate::components::dialog::{self, Choice};
use crate::components::menu::menu_keydown;
use crate::components::toast::{toast, toast_error};
use crate::fmt;

use super::{Form, WITH_ACCOUNTS, account_status, account_status_hint, login, patch};

pub(crate) fn provider_label(p: &str) -> &str {
    match p {
        "devin" => "Devin",
        "droid" => "Factory Droid",
        _ => WITH_ACCOUNTS.iter().find(|x| x.0 == p).map_or(p, |x| x.1),
    }
}

pub(crate) fn plan_label(p: &str) -> &str {
    match p {
        "pro" => "Pro",
        "max" => "Max",
        "max5x" => "Max 5x",
        "max20x" => "Max 20x",
        "team" => "Team",
        "enterprise" => "Enterprise",
        "plus" => "Plus",
        "free" => "Free",
        "business" => "Business",
        "edu" => "Edu",
        other => other,
    }
}

fn model_label(m: &str) -> String {
    let x: Vec<&str> = m.trim_start_matches("claude-").split('-').collect();
    match x.split_first() {
        Some((first, rest)) if !first.is_empty() => {
            let mut c = first.chars();
            let head: String = c
                .next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default();
            if rest.is_empty() {
                head
            } else {
                format!("{head} {}", rest.join("."))
            }
        }
        _ => m.to_owned(),
    }
}

fn status(a: &Account) -> impl IntoView + use<> {
    let (text, tone) = account_status(a);
    let title = account_status_hint(a);
    view! {
        <span class="status" data-tone=tone.key() title=title>
            {text}
        </span>
    }
}

pub(crate) fn quota(a: &Account) -> AnyView {
    if a.kind == "endpoint" && !a.mirrors_quota() {
        return match &a.balance {
            Some(b) if b.short() => view! {
                <span
                    class="status"
                    data-tone="attention"
                    title=format!("{}查询，充值后才能继续用", fmt::ago(&b.checked_at))
                >
                    {format!("余额不足 · {}", b.money())}
                </span>
            }
            .into_any(),
            Some(b) => view! {
                <span
                    class="muted small"
                    title=format!(
                        "账户余额，{}查询；按量计费，不参与自动分摊",
                        fmt::ago(&b.checked_at),
                    )
                >
                    {format!("余额 {}", b.money())}
                </span>
            }
            .into_any(),
            None => view! {
                <span
                    class="muted small"
                    title="自定义接口按用量计费，不参与自动分摊"
                >
                    "按量计费"
                </span>
            }
            .into_any(),
        };
    }
    let mirrored = a.mirrors_quota();
    let from_sessions = a.provider == "claude" && (a.kind == "token" || mirrored);
    if a.windows.is_empty() {
        let hint = if mirrored {
            "对端 hub 还没有这个订阅的额度记录 —— 「⋯」里点「刷新额度」"
        } else if super::CLI_QUOTA.contains(&a.provider.as_str()) {
            "还没查到 —— 点右边的「刷新额度」"
        } else if from_sessions {
            "Claude 会话上报额度后会在这里显示。"
        } else if a.provider == "codex" {
            "还没查过 —— 「⋯」里点「刷新额度」"
        } else {
            "还没有数据 —— 用它跑一次对话就有了"
        };
        return view! {
            <span class="muted small" title=hint>
                {if from_sessions && !mirrored { "待会话上报" } else { "暂无数据" }}
            </span>
        }
        .into_any();
    }
    let now = super::freshness::now_from_ms(js_sys::Date::now());
    let expired = |w: &api::QuotaWindow| {
        from_sessions
            && super::freshness::window_expired(
                &w.name,
                w.observed_at.as_deref(),
                w.resets_at.as_deref(),
                now,
            )
    };
    let all_expired = a.windows.iter().all(expired);
    let bars = a
        .windows
        .iter()
        .map(|w| {
            let old = expired(w);
            let pct = (w.utilization * 100.0).round().clamp(0.0, 100.0);
            let lvl = if old {
                "stale"
            } else if pct >= 100.0 {
                "bad"
            } else if pct >= 90.0 {
                "warn"
            } else {
                "ok"
            };
            let recorded = w.observed_at.as_deref().filter(|_| from_sessions).map(|at| {
                if old {
                    format!("{}记录（{at}），已超过这个窗口的时长，现在的用量未知", fmt::ago(at))
                } else {
                    format!("{}记录（{at}）", fmt::ago(at))
                }
            });
            view! {
                <div class="qbar" data-lvl=lvl title=recorded>
                    <span class="l">{fmt::window_label(&w.name)}</span>
                    <span class="t">
                        <i style=format!("width:{pct}%")></i>
                    </span>
                    <span class="v">{format!("{pct}%")}</span>
                    <span class="r">
                        {if old { "已过期".to_owned() } else { fmt::resets(w.resets_at.as_deref()) }}
                    </span>
                </div>
            }
        })
        .collect_view();
    // Newest record across windows, so the caption tells how fresh the bars are.
    let newest = a
        .windows
        .iter()
        .filter_map(|w| w.observed_at.as_deref())
        .max()
        .map(str::to_owned);
    let caption = newest.filter(|_| from_sessions).map(|at| {
        let when = fmt::ago(&at);
        let text = if all_expired {
            format!("记录已过期 · {when}")
        } else if when == "刚刚" {
            "刚刚更新".to_owned()
        } else {
            format!("{when}更新")
        };
        view! {
            <span class="muted small" style="grid-column: 1 / -1" title=format!("最近一次额度记录：{at}")>
                {text}
            </span>
        }
    });
    view! {
        <div class="runtime-quota-bars">
            {caption}
            {bars}
        </div>
    }.into_any()
}

#[component]
pub(super) fn AccountRow(
    a: Account,
    active: bool,
    menu: RwSignal<Option<String>>,
    form: RwSignal<Option<Form>>,
) -> impl IntoView {
    let busy = RwSignal::new(false);
    let menu_root = NodeRef::<leptos::html::Div>::new();
    let menu_button = NodeRef::<leptos::html::Button>::new();
    let close_menu = Callback::new(move |_| {
        menu.set(None);
        if let Some(button) = menu_button.get_untracked() {
            let _ = button.focus();
        }
    });
    let usable = a.usable();
    let tok = a.kind == "token";
    let ep = a.kind == "endpoint";
    let pending = a.registration_needed();
    let route = a.claude_ama().map(|node| {
        if a.native_claude() {
            format!("原生 CLI · {node}")
        } else {
            format!("签发环境 · {node}")
        }
    });
    let title = [
        a.email.clone().unwrap_or_else(|| {
            if a.builtin {
                if a.provider == "claude" {
                    "~/.claude".into()
                } else {
                    "~/.codex".into()
                }
            } else {
                String::new()
            }
        }),
        a.plan
            .clone()
            .map(|p| plan_label(&p).to_owned())
            .unwrap_or_default(),
        if ep {
            "自定义接口".into()
        } else if a.linked.is_some() {
            "引用别处的长期 token".into()
        } else if a.native_claude() {
            "AMA 上的原生 CLI 登录".into()
        } else if tok {
            "长期 token".into()
        } else {
            "浏览器登录".into()
        },
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let a_use = a.clone();
    let on_use = move |_| {
        if busy.get_untracked() {
            return;
        }
        let a = a_use.clone();
        busy.set(true);
        spawn_local(async move {
            match api::use_account(&a).await {
                Ok(r) => toast(match (r["global"].as_bool(), r["global_error"].as_str()) {
                    (_, Some(e)) => {
                        crate::vocab::lead(
                            &format!("Blazar 已换成「{}」，但终端没跟上", a.label),
                            crate::vocab::explain(e, None),
                        )
                        .0
                    }
                    (Some(true), _) => format!(
                        "{} 现在用「{}」，终端里的 Codex 已同步",
                        provider_label(&a.provider),
                        a.label
                    ),
                    _ => format!("{} 现在用「{}」", provider_label(&a.provider), a.label),
                }),
                Err(e) => toast_error("换不过去", &e),
            }
            let _ = busy.try_set(false);
        });
    };
    let open_menu = {
        let id = a.id.clone();
        move |_| {
            menu.update(|m| {
                *m = if m.as_deref() == Some(id.as_str()) {
                    None
                } else {
                    Some(id.clone())
                }
            })
        }
    };
    let mine = {
        let id = a.id.clone();
        move || menu.get().as_deref() == Some(id.as_str())
    };
    let a_menu = StoredValue::new(a.clone());
    let item = move |label: &'static str, danger: bool, act: &'static str| {
        view! {
            <button
                role="menuitem"
                class:danger=danger
                disabled=move || busy.get()
                on:click=move |_| {
                    if busy.get_untracked() {
                        return;
                    }
                    close_menu.run(());
                    let a = a_menu.get_value();
                    match act {
                        "login" => login(&a),
                        "token" | "key" => form.set(Some(Form::Token(a))),
                        "plan" => form.set(Some(Form::Plan(a))),
                        _ => {
                            busy.set(true);
                            spawn_local(async move {
                                let r: Result<(), api::ApiError> = async {
                                    match act {
                                        "quota" => {
                                            api::refresh_quota(&a.id).await?;
                                        }
                                        "check" => {
                                            let r = api::send::<
                                                Account,
                                            >(
                                                    "POST",
                                                    &format!("/api/accounts/{}/check", api::enc(&a.id)),
                                                    &json!({}),
                                                )
                                                .await?;
                                            toast(
                                                match r.status.as_str() {
                                                    "ok" => format!("「{}」能连上", r.label),
                                                    "logged_out" => {
                                                        format!("「{}」的密钥被拒绝了", r.label)
                                                    }
                                                    _ => format!("「{}」暂时连不上接口", r.label),
                                                },
                                            );
                                        }
                                        "rename" => {
                                            let Some(n) = dialog::prompt(
                                                    "重命名账号",
                                                    "新的名字",
                                                    &a.label,
                                                )
                                                .await else { return Ok(()) };
                                            patch(&a, json!({ "label": n })).await?;
                                        }
                                        "toggle" => {
                                            patch(&a, json!({ "disabled": !a.disabled })).await?;
                                        }
                                        "delete" => {
                                            let how = if a.kind == "endpoint" {
                                                "会删掉保存的密钥和它的配置目录。密钥本身在服务商那边仍然有效，不用了请到服务商后台删除。"
                                            } else if a.kind == "token" {
                                                "会删掉保存的 token 和它的配置目录。token 本身在 Anthropic 那边仍然有效，不用了请到 claude.ai 的设置里吊销。"
                                            } else {
                                                "会先让 CLI 退出登录，再删掉它的配置目录。"
                                            };
                                            if dialog::ask(
                                                    "删除账号",
                                                    &format!(
                                                        "删除账号「{}」？\n{how}共享的设置和对话历史不受影响。",
                                                        a.label,
                                                    ),
                                                    vec![Choice::plain("取消"), Choice::danger("删除")],
                                                )
                                                .await != Some(1)
                                            {
                                                return Ok(());
                                            }
                                            api::send::<
                                                Value,
                                            >(
                                                    "DELETE",
                                                    &format!("/api/accounts/{}", api::enc(&a.id)),
                                                    &json!({}),
                                                )
                                                .await?;
                                            toast("已删除");
                                        }
                                        _ => {}
                                    }
                                    Ok(())
                                }
                                    .await;
                                if let Err(e) = r {
                                    toast_error("账号操作失败", &e);
                                }
                                let _ = busy.try_set(false);
                            });
                        }
                    }
                }
            >
                {label}
            </button>
        }
    };
    let blocks = a.model_blocks.clone();
    let aid = a.id.clone();
    // Endpoint accounts show the path a request takes and the model a session
    // gets when nothing more specific was chosen. The raw base URL (often a
    // loopback tunnel) only goes in the hover text.
    let (email, email_title) = match a.endpoint.as_ref() {
        Some(e) => {
            let route = a.route.clone().unwrap_or_else(|| e.host());
            (
                Some(format!("{route} · 账号默认模型 {}", model_label(&e.default_model))),
                Some(format!(
                    "接口地址 {}\n没有指定模型的会话用 {}（会话、工作区或全局里选了模型时以那里为准）",
                    e.base_url, e.default_model
                )),
            )
        }
        None => (a.email.clone().filter(|e| !e.is_empty()), None),
    };
    let off = a.disabled;
    let signed_out = !a.disabled && pending.is_none() && a.status == "logged_out";
    let expired = signed_out && a.checked_at.is_some();
    let enroll_account = a.clone();
    let a_login = a.clone();
    let sign_in = move |_| {
        if busy.get_untracked() {
            return;
        }
        if a_login.native_claude() {
            let a = a_login.clone();
            busy.set(true);
            spawn_local(async move {
                let message = format!(
                    "请先在 {} 确认 CLI 使用 {}。恢复后，这个账号可以接收新任务，启动时会再次核对身份。此前的待发消息需手动处理。",
                    a.egress_node.as_deref().unwrap_or_default(),
                    a.native_login_email.as_deref().unwrap_or_default()
                );
                if dialog::ask(
                    &format!("恢复使用「{}」？", a.label),
                    &message,
                    vec![Choice::plain("取消"), Choice::plain("已核实，恢复使用")],
                )
                .await
                    == Some(1)
                {
                    match api::send::<Value>(
                        "POST",
                        &format!("/api/accounts/{}/native-recovery", api::enc(&a.id)),
                        &json!({"workspace_grant_revision": a.workspace_grant_revision, "checked_at": a.checked_at}),
                    ).await {
                        Ok(_) => toast("已恢复使用，新会话将核对此账号"),
                        Err(e) => toast_error("未能恢复使用", &e),
                    }
                }
                let _ = busy.try_set(false);
            });
        } else if a_login.provider == "claude" {
            form.set(Some(Form::Token(a_login.clone())));
        } else {
            login(&a_login);
        }
    };
    view! {
        <div class="acc-row" class:on=active class:off=off>
            <span class="acc-check">
                {active
                    .then(|| {
                        view! {
                            <span role="img" aria-label="当前使用">
                                "✓"
                            </span>
                        }
                    })}
            </span>
            <span class="name">
                <b title=title>{a.label.clone()}</b>
                {email.map(|e| view! { <div class="acc-sub" title=email_title>{e}</div> })}
                {a.native_config_dir.clone().map(|path| {
                    let label = format!("CLI 配置目录 · {path}");
                    view! { <div class="acc-sub" title=label.clone()>{label.clone()}</div> }
                })}
                {a.native_login_email.clone().map(|email| view! {
                    <div class="acc-sub">{format!("原生 CLI 登录邮箱 · {email}")}</div>
                })}
                {(!blocks.is_empty())
                    .then(|| {
                        view! {
                            <div class="acc-mb">
                                "用不了："
                                {blocks
                                    .into_iter()
                                    .map(|b| {
                                        let id = aid.clone();
                                        let m = b.model.clone();
                                        view! {
                                            <span
                                                class="gchip warn"
                                                title=format!(
                                                    "{}被拒，7 天后自动重试",
                                                    fmt::ago(&b.observed_at),
                                                )
                                            >
                                                {model_label(&b.model)}
                                                <button
                                                    class="x"
                                                    title="清除，下次照常尝试"
                                                    aria-label=format!("重新尝试 {}", model_label(&b.model))
                                                    on:click=move |_| {
                                                        let (id, m) = (id.clone(), m.clone());
                                                        spawn_local(async move {
                                                            if let Err(e) = api::send::<
                                                                Value,
                                                            >(
                                                                    "DELETE",
                                                                    &format!(
                                                                        "/api/accounts/{}/models/{}",
                                                                        api::enc(&id),
                                                                        api::enc(&m),
                                                                    ),
                                                                    &json!({}),
                                                                )
                                                                .await
                                                            {
                                                                toast_error("没清除成", &e);
                                                            }
                                                        });
                                                    }
                                                >
                                                    "×"
                                                </button>
                                            </span>
                                        }
                                    })
                                    .collect_view()}
                            </div>
                        }
                    })}
            </span>
            <span class="acc-state">
                {status(&a)}
                {route.map(|text| view! { <span class="muted small">{text}</span> })}
                {pending.map(|hint| view! {
                    <span class="muted small">{hint}</span>
                    <button type="button" class="btn small" aria-haspopup="dialog"
                        disabled=move || busy.get() on:click=move |_| form.set(Some(Form::NativeEnrollment(enroll_account.clone())))>
                        "登记原 AMA 账号…"
                    </button>
                })}
                {signed_out
                    .then(|| {
                        view! {
                            <button class="btn small" disabled=move || busy.get() on:click=sign_in>
                                {if ep {
                                    "更换密钥"
                                } else if a.native_claude() {
                                    "恢复使用…"
                                } else if a.provider == "claude" { "导入 token" } else if expired {
                                    "重新登录"
                                } else {
                                    "登录…"
                                }}
                            </button>
                        }
                    })}
            </span>
            <div class="quota">{(!off).then(|| quota(&a))}</div>
            <span class="last">
                {(!off).then(|| a.last_used_at.as_deref().map_or_else(|| "—".to_owned(), fmt::ago))}
            </span>
            <span class="act">
                {(!active)
                    .then(|| {
                        view! {
                            <button
                                class="btn small"
                                on:click=on_use
                                disabled=move || busy.get() || !usable
                                title=(!usable).then_some(pending.unwrap_or("请先核对账号状态"))
                            >
                                {move || if busy.get() { "切换中…" } else { "使用" }}
                            </button>
                        }
                    })} <span class="more">
                    <button
                        class="btn ghost"
                        node_ref=menu_button
                        aria-label=format!("{}的更多操作", a.label)
                        aria-haspopup="menu"
                        aria-expanded=mine.clone()
                        disabled=move || busy.get()
                        on:click=open_menu
                    >
                        "⋯"
                    </button>
                    <Show when=mine.clone()>
                        <div
                            class="menu"
                            node_ref=menu_root
                            role="menu"
                            aria-label="账号操作"
                            on:keydown=move |event| {
                                if let Some(root) = menu_root.get_untracked() {
                                    menu_keydown(&event, root.unchecked_ref(), close_menu);
                                }
                            }
                        >
                            {(a.provider != "claude" && !tok && !ep)
                                .then(|| item(
                                    if a.status == "ok" { "重新登录" } else { "登录" },
                                    false,
                                    "login",
                                ))}
                            {(a.provider == "codex" || a.mirrors_quota())
                                .then(|| item("刷新额度", false, "quota"))}
                            {tok.then(|| item("订阅类型", false, "plan"))}
                            {item("重命名", false, "rename")}
                            {item(if a.disabled { "启用" } else { "停用" }, false, "toggle")}
                            {(!a.builtin).then(|| view! { <div class="menu-sep"></div> })}
                            {(!a.builtin).then(|| item("删除账号", true, "delete"))}
                        </div>
                    </Show>
                </span>
            </span>
        </div>
    }
}
