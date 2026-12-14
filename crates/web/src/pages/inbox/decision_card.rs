use super::Item;
use crate::app_state::{AppData, use_app};
use crate::components::toast::{toast, toast_error};
use crate::pages::work_shared::refresh;
use crate::{api, decision};
use blazar_core_types::api::DEFAULT_ASK_OPTIONS;
use leptos::{ev, prelude::*, task::spawn_local};
use serde_json::{Value, json};

pub(super) fn heading(it: &Item) -> String {
    decision::question(it.ask.as_ref().map(|a| a.question.as_str()), &it.title).to_owned()
}

// Both actions and all surfaces use the same lock. Marking a decision handled never
// sends an answer. Delivery errors release the lock and leave the draft in place.
fn submit(app: AppData, rev: Option<RwSignal<u32>>, id: String, answer: Option<String>) {
    let answer = answer.map(|a| a.trim().to_owned());
    if answer.as_ref().is_some_and(String::is_empty)
        || !app.ask_gate.try_write().is_some_and(|mut g| g.begin(&id))
    {
        return;
    }
    spawn_local(async move {
        let (path, payload, error) = match &answer {
            Some(text) => (
                format!("/api/asks/{id}/answer"),
                json!({"text": text}),
                "没能回复",
            ),
            None => (
                format!("/api/inbox/{id}/resolve"),
                json!({}),
                "没能标为已处理",
            ),
        };
        let result = api::send::<Value>("POST", &path, &payload).await;
        app.ask_gate.try_update(|g| {
            g.complete(&id, false);
        });
        match result {
            Ok(r) if r["delivered"] == json!(false) => toast(
                r["reason"]
                    .as_str()
                    .unwrap_or("这个对话正在忙，稍后再回")
                    .to_owned(),
            ),
            Ok(r) => {
                if answer.is_some() {
                    toast(if r["queued"] == json!(true) {
                        "已回复，这一轮做完后送达"
                    } else {
                        "已回复"
                    });
                }
                if let Some(rev) = rev {
                    refresh(rev);
                }
                app.load_inbox();
            }
            Err(e) => toast_error(error, &e),
        }
    });
}

fn bullets(body: &str) -> AnyView {
    let points = decision::points(body);
    if points.is_empty() {
        return ().into_any();
    }
    let list = |lines: &[&str]| {
        view! {
            <ul class="decision-points">
                {lines.iter().map(|line| view! { <li>{line.to_string()}</li> }).collect_view()}
            </ul>
        }
    };
    let (first, rest) = points.split_at(points.len().min(3));
    view! {
        <div class="decision-context">
            {list(first)}
            {(!rest.is_empty())
                .then(|| {
                    view! {
                        <details class="decision-more">
                            <summary>{format!("其余 {} 条要点", rest.len())}</summary>
                            {list(rest)}
                        </details>
                    }
                })}
        </div>
    }
    .into_any()
}

pub(super) fn panel(it: &Item, rev: Option<RwSignal<u32>>) -> AnyView {
    let app = use_app();
    let options = it
        .ask
        .as_ref()
        .map(|a| a.options.clone())
        .filter(|o| !o.is_empty())
        .unwrap_or_else(|| DEFAULT_ASK_OPTIONS.map(str::to_owned).to_vec());
    let reply = RwSignal::new(String::new());
    let id = StoredValue::new(it.id.clone());
    let busy = move || app.ask_gate.with(|g| id.with_value(|id| g.busy(id)));
    let send = move |answer| submit(app, rev, id.get_value(), answer);
    let send_draft = move || send(Some(reply.get_untracked()));
    view! {
        <div class="decision-panel" data-ui-guard="">
            {bullets(&it.body)}
            <div class="decision-caption">
                <span>"可选方案"</span>
                <span>"点击选项即回复"</span>
            </div>
            <ol class="decision-options" aria-label="可选方案">
                {options
                    .into_iter()
                    .enumerate()
                    .map(|(i, label)| {
                        let (title, note, recommended) = decision::option(&label);
                        let title = title.to_owned();
                        let note = (!note.is_empty()).then(|| note.to_owned());
                        view! {
                            <li>
                                <button
                                    type="button"
                                    class="decision-choice"
                                    data-recommended=recommended.to_string()
                                    disabled=busy
                                    on:click=move |_| send(Some(label.clone()))
                                >
                                    <span class="decision-index" aria-hidden="true">
                                        {i + 1}
                                    </span>
                                    <span class="decision-copy">
                                        <span class="decision-answer">
                                            {title}
                                            {recommended
                                                .then(|| {
                                                    view! { <span class="decision-tag">"推荐"</span> }
                                                })}
                                        </span>
                                        {note
                                            .map(|text| {
                                                view! { <span class="decision-note">{text}</span> }
                                            })}
                                    </span>
                                </button>
                            </li>
                        }
                    })
                    .collect_view()}
            </ol>
            <div class="decision-reply">
                <input
                    class="inbox-reply"
                    aria-label="自定义回复"
                    placeholder="或输入你的回复…"
                    disabled=busy
                    prop:value=move || reply.get()
                    on:input=move |e| reply.set(event_target_value(&e))
                    on:keydown=move |e: ev::KeyboardEvent| {
                        if e.key() == "Enter" && !e.is_composing() && e.key_code() != 229 {
                            e.prevent_default();
                            e.stop_propagation();
                            send_draft();
                        }
                    }
                />
                <button
                    type="button"
                    disabled=move || busy() || reply.with(|s| s.trim().is_empty())
                    on:click=move |_| send_draft()
                >
                    "发送"
                </button>
            </div>
            <button
                type="button"
                class="decision-resolve"
                title="只标记处理状态，不发送回复"
                disabled=busy
                on:click=move |_| send(None)
            >
                "标为已处理"
            </button>
        </div>
    }.into_any()
}

/// The conversation dock otherwise only knows about approval requests. A Blazar
/// decision is an inbox item and has no corresponding AskUserQuestion in the log.
#[component]
pub fn ThreadDecisions(thread: Signal<Option<String>>) -> impl IntoView {
    let app = use_app();
    let items = Memo::new(move |_| {
        let Some(t) = thread.get().filter(|t| !t.is_empty()) else {
            return Vec::new();
        };
        app.inbox.with(|all| {
            all.iter()
                .filter(|it| {
                    it["thread_id"].as_str() == Some(t.as_str())
                        && it["ref_id"]
                            .as_str()
                            .is_some_and(|id| id.starts_with("ask:"))
                })
                .map(|it| super::item_of(it, None))
                .filter(Item::asking)
                .collect::<Vec<_>>()
        })
    });
    view! {
        <Show when=move || items.with(|rows| !rows.is_empty())>
            <section class="thread-asks" aria-label="本对话待决定">
                <For
                    each=move || items.get()
                    key=|it| (
                        it.id.clone(),
                        heading(it),
                        it.body.clone(),
                        it.ask.as_ref().map(|a| a.options.clone()),
                    )
                    children=move |it| {
                        view! {
                            <details class="thread-decisions" data-ui-guard="">
                                <summary>
                                    <span class="decision-kind">"待决定"</span>
                                    <span class="thread-question">{heading(&it)}</span>
                                    <span class="thread-expand">"查看选项"</span>
                                    <span class="thread-close">"收起"</span>
                                </summary>
                                {panel(&it, None)}
                            </details>
                        }
                    }
                />
            </section>
        </Show>
    }
}
