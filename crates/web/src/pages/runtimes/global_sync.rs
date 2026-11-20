use leptos::prelude::*;
use leptos::task::spawn_local;
use serde_json::{Value, json};

use crate::api::{self, Accounts};
use crate::components::dialog::{self, Choice};
use crate::components::status::{InlineError, LoadingState};
use crate::components::toast::{toast, toast_error};
use crate::realtime::use_bus;

#[component]
pub(super) fn GlobalSync(
    accounts: LocalResource<Result<Accounts, api::ApiError>>,
) -> impl IntoView {
    let bus = use_bus();
    let state = LocalResource::new(move || {
        bus.accounts.track();
        api::get::<Value>("/api/accounts/global")
    });
    let busy = RwSignal::new(false);
    let on = move || {
        state
            .get()
            .and_then(Result::ok)
            .is_some_and(|v| v["enabled"].as_bool() == Some(true))
    };
    let label_of = move |id: Option<&str>| -> String {
        match id {
            None => "原来的默认账号".into(),
            Some(id) => accounts
                .get()
                .and_then(Result::ok)
                .and_then(|a| a.accounts.into_iter().find(|x| x.id == id).map(|x| x.label))
                .unwrap_or_else(|| id.to_owned()),
        }
    };
    let toggle = move |_| {
        if busy.get_untracked() || !matches!(state.get_untracked(), Some(Ok(_))) {
            return;
        }
        busy.set(true);
        let enable = !on();
        spawn_local(async move {
            if enable {
                let body = "切换 Codex 账号时，Blazar 会先备份本机终端的登录，再更新 ~/.codex/auth.json。关闭同步可恢复原来的登录。";
                if dialog::ask(
                    "将 Codex 账号同步到终端",
                    body,
                    vec![Choice::plain("取消"), Choice::plain("打开")],
                )
                .await
                    != Some(1)
                {
                    let _ = busy.try_set(false);
                    return;
                }
            }
            match api::send::<Value>("PUT", "/api/accounts/global", &json!({ "enabled": enable }))
                .await
            {
                Ok(_) => toast(if enable {
                    "已开启 Codex 终端账号同步"
                } else {
                    "Codex 终端已恢复原来的登录"
                }),
                Err(e) => toast_error("没切成", &e),
            }
            let _ = busy.try_set(false);
        });
    };
    view! {
        <details class="runtime-details global-sync">
            <summary>
                "Codex 终端账号" <span class="status" data-tone="other">
                    {move || match state.get() {
                        None => "加载中",
                        Some(Err(_)) => "待重试",
                        Some(Ok(_)) if on() => "已同步",
                        Some(Ok(_)) => "未同步",
                    }}
                </span>
            </summary>
            {move || match state.get() {
                None => view! { <LoadingState text="正在加载同步设置…" /> }.into_any(),
                Some(Err(error)) => {
                    view! {
                        <InlineError
                            lead="无法加载同步设置"
                            error=error
                            retry=Callback::new(move |_| state.refetch())
                        />
                    }
                        .into_any()
                }
                Some(Ok(_)) => ().into_any(),
            }}
            <p class="muted small">
                {move || {
                    if on() {
                        let v = state.get().and_then(Result::ok).unwrap_or(Value::Null);
                        format!(
                            "终端里的 Codex 现在用「{}」。",
                            label_of(v["current"]["codex"].as_str()),
                        )
                    } else {
                        "打开后，终端里的 Codex 会使用你在 Blazar 中选择的 Codex 账号。"
                            .to_owned()
                    }
                }}
            </p>
            <div class="row-actions">
                <button
                    type="button"
                    class="btn small"
                    disabled=move || busy.get() || !matches!(state.get(), Some(Ok(_)))
                    on:click=toggle
                >
                    {move || {
                        if busy.get() {
                            "切换中…"
                        } else if on() {
                            "停止同步"
                        } else {
                            "开启同步"
                        }
                    }}
                </button>
            </div>
        </details>
    }
}
