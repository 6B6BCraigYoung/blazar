use leptos::html;
use leptos::prelude::*;
use serde_json::json;

use crate::components::status::EmptyState;
use crate::components::toast::toast;

use super::super::state::{ACC_RUNTIMES, AUTO_AGENT, Chat, ModelSel};
use super::presentation::{editor_url, eff_label, icon};
use super::{Pop, SlashItem};

fn row_btn(
    title: String,
    sub: Option<String>,
    right: Option<String>,
    on: bool,
    click: impl Fn() + 'static,
) -> impl IntoView {
    view! {
        <button class="cp-row" data-sel=on.to_string() on:click=move |_| click()>
            <span class="cp-t">
                <b>{title}</b>
                {sub.map(|s| view! { <span>{s}</span> })}
            </span>
            {right.map(|r| view! { <span class="cp-r">{r}</span> })}
            {on.then(|| view! { <span class="cp-ok">"✓"</span> })}
        </button>
    }
}

pub(super) fn slash_pop(
    items: Vec<SlashItem>,
    sel: RwSignal<usize>,
    run: impl Fn(usize) + Copy + 'static,
) -> impl IntoView {
    if items.is_empty() {
        return view! { <EmptyState title="No matching commands" class="cp-none" /> }.into_any();
    }
    items
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            view! {
                <button
                    class="cp-row cp-cmd"
                    data-sel=move || (sel.get() == i).to_string()
                    on:click=move |_| run(i)
                >
                    <span class="cp-l">
                        {format!("/{}", c.name)}
                        {(!c.hint.is_empty())
                            .then(|| {
                                view! {
                                    " "
                                    <span class="hint">{c.hint.clone()}</span>
                                }
                            })}
                    </span>
                    <span class="cp-d">{c.desc.clone()}</span>
                </button>
            }
        })
        .collect_view()
        .into_any()
}

#[component]
pub(super) fn FilesPop(
    chat: Chat,
    tree_files: Signal<Vec<String>>,
    insert_ref: Callback<String>,
    insert_at_caret: Callback<String>,
    pop: RwSignal<Option<Pop>>,
) -> impl IntoView {
    let q = RwSignal::new(String::new());
    let input = NodeRef::<html::Input>::new();
    Effect::new(move |_| {
        if let Some(i) = input.get() {
            let _ = i.focus();
        }
    });
    let snippets = move || {
        let k = q.get().to_lowercase();
        chat.snippets
            .get()
            .into_iter()
            .filter(|s| {
                k.is_empty()
                    || s.name.to_lowercase().contains(&k)
                    || s.body.to_lowercase().contains(&k)
            })
            .take(8)
            .collect::<Vec<_>>()
    };
    let files = move || {
        let k = q.get().to_lowercase();
        tree_files
            .get()
            .into_iter()
            .filter(|f| k.is_empty() || f.to_lowercase().contains(&k))
            .take(40)
            .collect::<Vec<_>>()
    };
    let insert_snip = move |body: String| {
        let pre_nl = chat
            .prompt
            .with_untracked(|v| !v.is_empty() && !v.ends_with(char::is_whitespace));
        insert_at_caret.run(format!("{}{body}\n", if pre_nl { "\n" } else { "" }));
    };
    view! {
        <div class="cp-h">"Add context"</div>
        <input
            class="cp-q mono"
            aria-label="Search files and snippets"
            node_ref=input
            placeholder="Search files or snippets…"
            prop:value=move || q.get()
            on:input=move |e| q.set(event_target_value(&e))
            on:keydown=move |e| {
                if e.key() == "Enter" && !e.is_composing() {
                    e.prevent_default();
                    if let Some(s) = snippets().into_iter().next() {
                        insert_snip(s.body);
                    } else if let Some(f) = files().into_iter().next() {
                        insert_ref.run(f);
                    }
                }
                if e.key() == "Escape" {
                    pop.set(None);
                }
            }
        />
        <div class="cp-list">
            {move || {
                snippets()
                    .into_iter()
                    .map(|s| {
                        let body = s.body.clone();
                        let preview: String = s
                            .body
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(70)
                            .collect();
                        view! {
                            <button class="cp-row" on:click=move |_| insert_snip(body.clone())>
                                <span class="cp-t">
                                    <b>{format!("@{}", s.name)}</b>
                                    <span>{preview}</span>
                                </span>
                                <span class="cp-r">"snippet"</span>
                            </button>
                        }
                    })
                    .collect_view()
            }}
            {move || {
                files()
                    .into_iter()
                    .map(|f| {
                        let f2 = f.clone();
                        view! {
                            <button
                                class="cp-row cp-file"
                                on:click=move |_| insert_ref.run(f2.clone())
                            >
                                {f}
                            </button>
                        }
                    })
                    .collect_view()
            }}
            {move || {
                (snippets().is_empty() && files().is_empty())
                    .then(|| {
                        view! {
                            <EmptyState title="No matching files or snippets" class="cp-none" />
                        }
                    })
            }}
        </div>
    }
}

fn open_in_editor(chat: Chat) {
    let root = chat.root.get_value();
    let target = chat.files.current.get_untracked().map_or_else(
        || root.clone(),
        |f| format!("{}/{f}", root.trim_end_matches('/')),
    );
    let (_, url) = editor_url(&chat.node.get_value(), &target, None);
    let _ = window().location().set_href(&url);
}

pub(super) fn plus_pop(
    chat: Chat,
    pop: RwSignal<Option<Pop>>,
    file_in: NodeRef<html::Input>,
    test_target: Memo<crate::pages::workspace::test_task::TestTarget>,
    test_open: RwSignal<bool>,
) -> impl IntoView {
    let cur = chat.files.current.get_untracked();
    let blocked = untrack(move || chat.image_block());
    let off = blocked.is_some();
    view! {
        <button
            class="cp-row"
            disabled=off
            on:click=move |_| {
                pop.set(None);
                if let Some(i) = file_in.get_untracked() {
                    i.click();
                }
            }
        >
            <span class="cp-ico" inner_html=icon("up")></span>
            <span class="cp-t">
                <b>"Attach file…"</b>
            </span>
            <span class="cp-r">{blocked.unwrap_or_else(|| "or paste / drop".to_owned())}</span>
        </button>
        <button
            class="cp-row"
            on:click=move |_| {
                chat.load_snippets();
                pop.set(Some(Pop::Files));
            }
        >
            <span class="cp-ico" inner_html=icon("file")></span>
            <span class="cp-t">
                <b>"Mention file from this project…"</b>
            </span>
            <span class="cp-r">"@"</span>
        </button>
        <Show when=move || test_target.with(|t| t.has_session())>
            <button
                type="button"
                class="cp-row"
                on:click=move |_| {
                    pop.set(None);
                    test_open.set(true);
                }
            >
                <span class="cp-t">
                    <b>"核对本会话的隔离测试…"</b>
                </span>
            </button>
        </Show>
        <button
            class="cp-row"
            on:click=move |_| {
                pop.set(None);
                open_in_editor(chat);
            }
        >
            <span class="cp-ico" inner_html=icon("file")></span>
            <span class="cp-t">
                <b>{format!("Open in {}", editor_url("local", "", None).0)}</b>
            </span>
        </button>
        {cur
            .map(|f| {
                let on = chat.ctx_on.get_untracked().as_deref() == Some(f.as_str());
                let f2 = f.clone();
                view! {
                    <button
                        class="cp-row"
                        on:click=move |_| {
                            chat.ctx_on.set(if on { None } else { Some(f2.clone()) });
                            pop.set(None);
                        }
                    >
                        <span class="cp-ico" inner_html=icon("file")></span>
                        <span class="cp-t">
                            <b>{if on { "Remove current file" } else { "Add current file" }}</b>
                            <span>{f}</span>
                        </span>
                    </button>
                }
            })}
    }
}

fn effort_row(chat: Chat) -> impl IntoView {
    move || {
        let rt = chat.runtime();
        let s = chat.model_sel(&rt);
        let list = chat.models_for(&rt);
        let m = list
            .iter()
            .find(|x| x.id == s.model.clone().unwrap_or_default())
            .or_else(|| list.first())
            .cloned();
        let effs = m.map(|m| m.efforts).unwrap_or_default();
        (!effs.is_empty()).then(|| {
            let cur_i = s
                .effort
                .as_ref()
                .and_then(|e| effs.iter().position(|x| x == e));
            let label = s
                .effort
                .as_deref()
                .filter(|e| !e.is_empty())
                .map_or_else(|| "Default".to_owned(), eff_label);
            view! {
                <div class="cp-eff">
                    <span>"Effort "<span class="muted">{format!("({label})")}</span></span>
                    <span class="eff-track">
                        {effs
                            .iter()
                            .enumerate()
                            .map(|(i, e)| {
                                let e = e.clone();
                                let rt = rt.clone();
                                let title = eff_label(&e);
                                view! {
                                    <button
                                        class="eff-dot"
                                        title=title
                                        data-on=cur_i.is_some_and(|c| c >= i).to_string()
                                        data-cur=(cur_i == Some(i)).to_string()
                                        on:click=move |ev| {
                                            ev.stop_propagation();
                                            let mut s = chat.model_sel(&rt);
                                            s.effort = Some(
                                                if s.effort.as_deref() == Some(e.as_str()) {
                                                    String::new()
                                                } else {
                                                    e.clone()
                                                },
                                            );
                                            chat.set_model_sel(&rt, &s);
                                        }
                                    ></button>
                                }
                            })
                            .collect_view()}
                    </span>
                </div>
            }
        })
    }
}

pub(super) fn mode_pop(chat: Chat, pop: RwSignal<Option<Pop>>) -> impl IntoView {
    let cur = chat.effective_mode().map(|m| m.0);
    view! {
        <div class="cp-sec flex">
            "Modes"<span class="cp-hk">
                <kbd>"⇧"</kbd>
                " + "
                <kbd>"tab"</kbd>
                " to switch"
            </span>
        </div>
        <div class="cp-none">{chat.mode_scope_hint()}</div>
        {super::super::state::modes_for(&chat.runtime())
            .iter()
            .map(|&(v, t, d, ic)| {
                let allowed = chat.mode_allowed(v);
                view! {
                    <button
                        class="cp-row"
                        data-ui-guard=""
                        data-sel=(Some(v) == cur).to_string()
                        disabled=!allowed
                        on:click=move |_| {
                            chat.set_mode(v);
                            pop.set(None);
                        }
                    >
                        <span class="cp-ico" inner_html=icon(ic)></span>
                        <span class="cp-t">
                            <b>{t}</b>
                            <span>
                                {if allowed {
                                    format!("{t} · {d}")
                                } else {
                                    "Unavailable for the selected AMA account".to_owned()
                                }}
                            </span>
                        </span>
                        {(Some(v) == cur).then(|| view! { <span class="cp-ok">"✓"</span> })}
                    </button>
                }
            })
            .collect_view()}
        {effort_row(chat)}
    }
}

fn model_source(chat: Chat) -> Option<String> {
    let rt = chat.runtime();
    let list = chat.model_list(&rt)?;
    if let Some(note) =
        super::super::model_source::note(list.source.as_deref(), list.endpoint.is_some())
    {
        return Some(note.to_owned());
    }
    if list.source.as_deref() == Some("builtin") {
        return list
            .node
            .map(|node| format!(" · {node} · Built-in model aliases"));
    }
    let version = list.cli_version?;
    let program = chat.runtime_label(&rt);
    Some(match list.node.filter(|n| n != "local") {
        Some(node) => format!(" · {node} · {program} {version}"),
        None => format!(" · {program} {version}"),
    })
}

fn list_note(chat: Chat) -> Option<impl IntoView> {
    let rt = chat.runtime();
    let list = chat.model_list(&rt);
    let (title, detail) = match list {
        None if chat.models_loading(&rt) => ("Loading models…".to_owned(), None),
        None => return None,
        Some(l) if l.models.is_empty() => ("Couldn't load models".to_owned(), l.error),
        Some(l) if l.stale => (
            "Couldn't refresh the model list".to_owned(),
            l.error
                .map(|e| format!("{e}. Showing the last list it gave")),
        ),
        Some(_) => return None,
    };
    Some(view! {
        <div class="cp-row cp-note">
            <span class="cp-t">
                <b>{title}</b>
                {detail.map(|d| view! { <span>{d}</span> })}
            </span>
        </div>
    })
}

pub(super) fn model_pop(chat: Chat, pop: RwSignal<Option<Pop>>) -> impl IntoView {
    let rt = chat.runtime();
    chat.load_models(&rt, true);
    view! {
        <div class="cp-h">
            "Switch model" <span class="muted">{move || model_source(chat)}</span>
        </div>
        {move || list_note(chat)}
        {move || {
            let rt = chat.runtime();
            let sel = chat.model_sel(&rt);
            let now = chat.default_model_now(&rt)?;
            let running = chat
                .running_model()
                .filter(|m| {
                    !m.is_empty() && sel.model.as_deref().is_none_or(str::is_empty)
                        && !chat.fresh.get()
                })
                .map(|m| {
                    chat.listed_model(&rt, &m)
                        .unwrap_or_else(|| super::presentation::model_name(&m))
                })
                .filter(|m| !m.starts_with(now.as_str()) && !now.starts_with(m.as_str()))?;
            Some(
                view! {
                    <button
                        class="cp-row cp-stale"
                        data-ui-guard=""
                        on:click=move |_| {
                            chat.use_default_model();
                            pop.set(None);
                        }
                    >
                        <span class="cp-t">
                            <b>{format!("Running {running} · default is now {now}")}</b>
                            <span>{format!("Switch this session to {now}")}</span>
                        </span>
                    </button>
                },
            )
        }}
        {move || {
            let rt = rt.clone();
            let s = chat.model_sel(&rt);
            let cur = s.model.clone().unwrap_or_default();
            chat.models_for(&rt)
                .into_iter()
                .map(|m| {
                    let rt = rt.clone();
                    let id = m.id.clone();
                    let on = m.id == cur;
                    let desc = crate::model_pick::plain_desc(&m.desc);
                    row_btn(
                        m.label.clone(),
                        (!desc.is_empty()).then_some(desc),
                        None,
                        on,
                        move || {
                            let mut next = chat.model_sel(&rt);
                            next.model = Some(id.clone());
                            let effs = chat
                                .models_for(&rt)
                                .into_iter()
                                .find(|x| x.id == id)
                                .map(|x| x.efforts)
                                .unwrap_or_default();
                            if next
                                .effort
                                .as_ref()
                                .is_some_and(|e| !e.is_empty() && !effs.contains(e))
                            {
                                next.effort = Some(String::new());
                            }
                            chat.set_model_sel(
                                &rt,
                                &ModelSel {
                                    model: next.model,
                                    effort: next.effort,
                                },
                            );
                            pop.set(None);
                        },
                    )
                })
                .collect_view()
        }}
        {effort_row(chat)}
        {workspace_default_row(chat, pop)}
        {(chat.runtime() == "claude")
            .then(|| {
                view! {
                    <button class="cp-row" on:click=move |_| toggle_thinking(chat)>
                        <span class="cp-t">
                            <b>"Thinking"</b>
                            <span>"Extended thinking for the next messages"</span>
                        </span>
                        <span class="cp-r">
                            {move || if chat.prefs.get().thinking { "On" } else { "Off" }}
                        </span>
                    </button>
                }
            })}
    }
}

/// Makes this conversation's model what new conversations in the workspace start with.
fn workspace_default_row(chat: Chat, pop: RwSignal<Option<Pop>>) -> impl IntoView {
    move || {
        let rt = chat.runtime();
        let sel = chat.model_sel(&rt);
        let name = |s: &ModelSel| {
            let list = chat.models_for(&rt);
            let id = s.model.clone().unwrap_or_default();
            let model = list
                .iter()
                .find(|m| m.id == id)
                .map(|m| crate::model_pick::short_name(&m.label, &m.desc))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "Default".to_owned());
            match s.effort.as_deref().filter(|e| !e.is_empty()) {
                Some(e) => format!("{model} · {}", eff_label(e)),
                None => model,
            }
        };
        let current = chat.workspace_default(&rt);
        let same = current.as_ref().is_some_and(|d| {
            d.model.clone().unwrap_or_default() == sel.model.clone().unwrap_or_default()
                && d.effort.clone().unwrap_or_default() == sel.effort.clone().unwrap_or_default()
        });
        let detail = match &current {
            Some(d) if same => format!("New conversations here start with {}", name(d)),
            Some(d) => format!(
                "Now {} · new conversations here will start with {}",
                name(d),
                name(&sel)
            ),
            None => format!("New conversations here will start with {}", name(&sel)),
        };
        view! {
            <button
                class="cp-row cp-default"
                disabled=same
                on:click=move |_| {
                    chat.set_workspace_default(&chat.runtime(), &chat.model_sel(&chat.runtime()));
                    pop.set(None);
                }
            >
                <span class="cp-t">
                    <b>{if same { "Workspace default" } else { "Set as workspace default" }}</b>
                    <span>{detail}</span>
                </span>
                {same.then(|| view! { <span class="cp-ok">"✓"</span> })}
            </button>
        }
    }
}

fn toggle_thinking(chat: Chat) {
    let on = !chat.prefs.get_untracked().thinking;
    chat.set_prefs(
        |p| p.thinking = on,
        Some((
            json!({ "thinking": on }),
            if on { "thinking on" } else { "thinking off" },
        )),
    );
    if !chat.running.get_untracked() {
        toast(if on {
            "Thinking on"
        } else {
            "Thinking off for next messages"
        });
    }
}

pub(super) fn agent_pop(chat: Chat, pop: RwSignal<Option<Pop>>) -> impl IntoView {
    let cur = chat.agent.get_untracked();
    let profiles = chat.profiles.get_untracked();
    let rts = untrack(move || chat.runtimes());
    let remote = chat.remote();
    let pick = move |v: String, acc: Option<String>| {
        pop.set(None);
        let bound = chat
            .view
            .get_untracked()
            .and_then(|id| untrack(move || chat.thread_agent(&id)));
        // Picking an account pins its provider even when the thread was
        // previously routed by Auto. A current profile of that provider keeps its instructions.
        let current = chat.agent.get_untracked();
        let target = if acc.is_some()
            && current.starts_with("p:")
            && untrack(|| {
                chat.profile()
                    .is_some_and(|p| p.runtime == chat.runtime_of(&v))
            }) {
            current.clone()
        } else {
            v
        };
        if target != current {
            let handover = target != AUTO_AGENT
                && bound.as_deref().is_some_and(|b| {
                    b != AUTO_AGENT && untrack(|| chat.runtime_of(b) != chat.runtime_of(&target))
                });
            if handover {
                toast(format!(
                    "The next message hands this conversation to {}; it gets the recent messages as text",
                    untrack(|| chat.runtime_label(&chat.runtime_of(&target)))
                ));
            }
            chat.set_agent(target);
        } else if acc.is_none() {
            chat.set_acc_sel("", chat.view.get_untracked().as_deref());
        }
        if let Some(a) = acc {
            chat.set_acc_sel(&a, chat.view.get_untracked().as_deref());
            if chat.running.get_untracked() {
                toast("The next message will use the new account after this turn.");
            }
        }
    };
    let acc_rows = move |rt: String, current: bool| -> AnyView {
        let claude = rt == "claude";
        let list: Vec<crate::api::Account> = chat.accounts.with_untracked(|a| {
            a.as_ref()
                .map(|a| {
                    a.accounts
                        .iter()
                        .filter(|x| x.provider == rt)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        });
        let spread_v = format!("r:{rt}");
        let on_id = if current && claude {
            untrack(move || chat.selected_claude_account()).map(|a| a.id)
        } else if current {
            untrack(move || chat.current_account(&rt))
        } else {
            None
        };
        let spread_on = current && on_id.is_none();
        let spread = (list
            .iter()
            .filter(|a| a.usable() && a.kind != "endpoint")
            .count()
            > 1)
        .then(|| {
            view! {
                <button
                    class="cp-row cp-sub"
                    on:click=move |_| pick(spread_v.clone(), Some("auto".into()))
                >
                    <span class="cp-t">
                        <b>"Auto-balance"</b>
                    </span>
                    <span class="cp-r">"Pick the account with the most usage left"</span>
                    {spread_on.then(|| view! { <span class="cp-ok">"✓"</span> })}
                </button>
            }
        });
        let rows = list
            .into_iter()
            .map(|a| {
                let away = remote && claude && a.kind != "token" && a.kind != "endpoint";
                let off = !a.usable() || away;
                if let Some(hint) = a.registration_needed() {
                    let route = a
                        .claude_ama()
                        .map(|n| format!(" · {n}"))
                        .unwrap_or_default();
                    return view! {
                        <a class="cp-row cp-sub" href=a.registration_url() title=hint>
                            <span class="cp-t">
                                <b>{a.label.clone()}</b>
                                <span>{format!("已导入 · 待登记{route}")}</span>
                            </span>
                            <span class="cp-r">"去登记 →"</span>
                        </a>
                    }
                    .into_any();
                }
                let note = if away {
                    "Remote needs a setup token".to_owned()
                } else if off {
                    if a.disabled {
                        "Disabled".to_owned()
                    } else if claude && a.kind == "token" && a.egress_node.is_none() {
                        "Issuing AMA not set".to_owned()
                    } else if a.native_claude() {
                        "Check the login on the account’s AMA".to_owned()
                    } else if a.kind == "token" {
                        "Token unavailable".to_owned()
                    } else if a.kind == "endpoint" {
                        "Key rejected".to_owned()
                    } else {
                        "Logged out".to_owned()
                    }
                } else if !a.windows.is_empty() {
                    // The bars below carry the usage.
                    String::new()
                } else if let Some(e) = &a.endpoint {
                    match &a.balance {
                        Some(b) => format!("{} · {} left", e.host(), b.money()),
                        None => e.host(),
                    }
                } else {
                    String::new()
                };
                // Same bars and staleness as the Accounts page.
                let bars = (!off)
                    .then(|| crate::pages::runtimes::accounts::quota_bars(&a))
                    .flatten();
                let route = a
                    .claude_ama()
                    .zip(a.native_login_email.as_ref())
                    .map(|(node, email)| format!("{email} · {node}"));
                let on = on_id.as_deref() == Some(a.id.as_str());
                let v = format!("r:{}", a.provider);
                let id = a.id.clone();
                view! {
                    <button
                        class="cp-row cp-sub"
                        disabled=off
                        on:click=move |_| pick(v.clone(), Some(id.clone()))
                    >
                        <span class="cp-t">
                            <b>{a.label.clone()}</b>
                            {route.map(|text| view! { <span>{text}</span> })}
                            {bars}
                        </span>
                        {(!note.is_empty()).then(|| view! { <span class="cp-r">{note}</span> })}
                        {on.then(|| view! { <span class="cp-ok">"✓"</span> })}
                    </button>
                }
                .into_any()
            })
            .collect_view();
        view! {
            {spread}
            {rows}
        }
        .into_any()
    };
    let none = profiles.is_empty() && rts.is_empty();
    let auto_on = cur == AUTO_AGENT;
    let routing = chat.routing.get_untracked() == Some(true);
    view! {
        {(!none && routing)
            .then(|| {
                view! {
                    <button class="cp-row" on:click=move |_| pick(AUTO_AGENT.to_owned(), None)>
                        <span class="rt-ic" inner_html=crate::rt_logo::glyph("auto")></span>
                        <span class="cp-t">
                            <b>"Auto"</b>
                        </span>
                        <span class="cp-r">"Picks the agent and model for each message"</span>
                        {auto_on.then(|| view! { <span class="cp-ok">"✓"</span> })}
                    </button>
                }
            })}
        {(!profiles.is_empty()).then(|| view! { <div class="cp-sec">"My agents"</div> })}
        {profiles
            .into_iter()
            .map(|p| {
                let v = format!("p:{}", p.id);
                let on = v == cur;
                let v2 = v.clone();
                view! {
                    <button class="cp-row" on:click=move |_| pick(v2.clone(), None)>
                        <span class="rt-ic" inner_html=crate::rt_logo::glyph(&p.runtime)></span>
                        <span class="cp-t">
                            <b>{format!("{} · {}", p.name, p.runtime_label)}</b>
                        </span>
                        {on.then(|| view! { <span class="cp-ok">"✓"</span> })}
                    </button>
                }
            })
            .collect_view()}
        {(!rts.is_empty()).then(|| view! { <div class="cp-sec">"Runtimes"</div> })}
        {rts
            .into_iter()
            .map(|r| {
                let v = format!("r:{}", r.id);
                let on = v == cur;
                let has_acc = ACC_RUNTIMES.contains(&r.id.as_str());
                let v2 = v.clone();
                view! {
                    <button class="cp-row" on:click=move |_| pick(v2.clone(), None)>
                        <span class="rt-ic" inner_html=crate::rt_logo::glyph(&r.id)></span>
                        <span class="cp-t">
                            <b>{r.label.clone()}</b>
                        </span>
                        {(on && !has_acc).then(|| view! { <span class="cp-ok">"✓"</span> })}
                    </button>
                    {has_acc
                        .then(|| acc_rows(
                            r.id.clone(),
                            on || chat.profile().is_some_and(|p| p.runtime == r.id),
                        ))}
                }
            })
            .collect_view()}
        {none
            .then(|| {
                view! {
                    <div class="cp-none">
                        {if remote {
                            "Set up Claude Code or Codex on the Runtimes page to use remote workspaces."
                        } else {
                            "Set up Claude Code or Codex on the Runtimes page first."
                        }}
                    </div>
                }
            })}
    }
}

pub(super) fn mcp_pop(chat: Chat, pop: RwSignal<Option<Pop>>) -> impl IntoView {
    move || {
        let live = chat.running.get();
        let mut list = chat.transcript.with(|t| t.mcp.clone());
        if list.is_empty() {
            list = chat.catalog.with(|c| {
                c.as_ref()
                    .map(|c| c.mcp_servers.clone())
                    .unwrap_or_default()
            });
        }
        // The init event said connected, but the tunnel has since broken.
        let view_id = chat.view.get();
        if chat.threads.with(|t| {
            t.iter()
                .any(|x| Some(&x.id) == view_id.as_ref() && x.fleet_down)
        }) {
            for m in &mut list {
                if m.name == "blazar-fleet" {
                    m.status = "failed".into();
                }
            }
        }
        let order = |s: &str| match s {
            "failed" => 0,
            "needs-auth" => 1,
            "pending" => 2,
            "connected" => 3,
            "disabled" => 4,
            _ => 5,
        };
        list.sort_by(|a, b| {
            order(&a.status)
                .cmp(&order(&b.status))
                .then_with(|| a.name.cmp(&b.name))
        });
        let ok = list.iter().filter(|m| m.status == "connected").count();
        let n = list.len();
        view! {
            <div class="cp-h">{format!("MCP servers · {ok}/{n} connected")}</div>
            {if list.is_empty() {
                view! { <EmptyState title="No MCP servers" class="cp-none" /> }.into_any()
            } else {
                list.into_iter()
                    .map(|m| {
                        let st = match m.status.as_str() {
                            "connected" => "connected",
                            "pending" => "connecting",
                            "failed" => "failed",
                            "needs-auth" => "needs auth",
                            "disabled" => "disabled",
                            s => s,
                        }
                            .to_owned();
                        let name = m.name.clone();
                        let name2 = m.name.clone();
                        let disabled = m.status == "disabled";
                        view! {
                            <div class="mcp-row">
                                <span class="mcp-dot" data-s=m.status.clone()></span>
                                <span class="nm" title=m.name.clone()>
                                    {m.name.clone()}
                                </span>
                                <span class="mcp-st">{st}</span>
                                {(live && m.status == "failed")
                                    .then(|| {
                                        view! {
                                            <button
                                                class="mcp-act"
                                                on:click=move |_| {
                                                    chat.live(
                                                        json!({ "mcp_reconnect": name }),
                                                        "MCP reconnect",
                                                    );
                                                    pop.set(None);
                                                }
                                            >
                                                "Reconnect"
                                            </button>
                                        }
                                    })}
                                {(live && (m.status == "connected" || disabled))
                                    .then(|| {
                                        view! {
                                            <button
                                                class="mcp-act"
                                                on:click=move |_| {
                                                    chat.live(
                                                        json!(
                                                            { "mcp_toggle": { "name": name2, "enabled": disabled } }
                                                        ),
                                                        if disabled { "MCP enable" } else { "MCP disable" },
                                                    );
                                                    pop.set(None);
                                                }
                                            >
                                                {if disabled { "Enable" } else { "Disable" }}
                                            </button>
                                        }
                                    })}
                            </div>
                        }
                    })
                    .collect_view()
                    .into_any()
            }}
            <div class="cp-none">
                "To authenticate, run claude in a terminal and use /mcp. Reconnect and disable \
                only affect the running session."
            </div>
        }
    }
}

pub(super) fn style_pop(chat: Chat, pop: RwSignal<Option<Pop>>) -> impl IntoView {
    move || {
        let mut styles = chat.catalog.with(|c| {
            c.as_ref()
                .map(|c| c.output_styles.clone())
                .unwrap_or_default()
        });
        if styles.is_empty() {
            styles = vec!["default".into(), "Explanatory".into(), "Learning".into()];
        }
        let cur = {
            let p = chat.prefs.get();
            if p.style.is_empty() {
                "default".to_owned()
            } else {
                p.style
            }
        };
        view! {
            <div class="cp-sec">"Output styles"</div>
            {styles
                .into_iter()
                .map(|x| {
                    let on = x == cur;
                    let label = if x == "default" { "Default".to_owned() } else { x.clone() };
                    row_btn(
                        label,
                        None,
                        None,
                        on,
                        move || {
                            let v = x.clone();
                            chat.set_prefs(
                                |p| {
                                    p.style = if v == "default" {
                                        String::new()
                                    } else {
                                        v.clone()
                                    };
                                },
                                Some((json!({ "output_style": v }), "output style")),
                            );
                            pop.set(None);
                        },
                    )
                })
                .collect_view()}
        }
    }
}
