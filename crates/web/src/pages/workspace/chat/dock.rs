use std::collections::BTreeSet;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;

use crate::chat_model::{self, ApprovalKey, Extra, Pending};
use crate::components::toast::toast;

use super::log::{Md, diff_rows, diff_style, file_head, file_rows, more_row, ws_chip};
use super::state::Chat;

const CHEVRON: &str = r#"<svg viewBox="0 0 16 16"><path d="M6 4l4 4-4 4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;

fn focused_is_text() -> bool {
    document().active_element().is_some_and(|a| {
        a.closest("input, textarea, [contenteditable]")
            .ok()
            .flatten()
            .is_some()
    })
}

fn focus_first_later(root: NodeRef<html::Div>, sel: &'static str) {
    gloo_timers::callback::Timeout::new(500, move || {
        if focused_is_text() {
            return;
        }
        if let Some(r) = root.try_get_untracked().flatten()
            && let Ok(Some(b)) = r.query_selector(sel)
            && let Ok(b) = b.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = b.focus();
        }
    })
    .forget();
}

fn opts_of(root: &web_sys::HtmlElement, sel: &str) -> Vec<web_sys::HtmlElement> {
    let Ok(list) = root.query_selector_all(sel) else {
        return Vec::new();
    };
    (0..list.length())
        .filter_map(|i| list.item(i)?.dyn_into::<web_sys::HtmlElement>().ok())
        .collect()
}

fn ime(e: &ev::KeyboardEvent) -> bool {
    e.is_composing() || e.key_code() == 229
}

#[component]
pub fn Dock(chat: Chat) -> impl IntoView {
    let top = Memo::new(move |_| {
        chat.transcript.with(|t| {
            chat.decided
                .with(|d| chat_model::first_open(&t.pending, |id| d.contains(id)).cloned())
        })
    });
    move || {
        top.get().map(|p| {
            if p.ask {
                view! { <AskCard chat p /> }.into_any()
            } else {
                view! { <ApprovalCard chat p /> }.into_any()
            }
        })
    }
}

#[component]
fn ApprovalCard(chat: Chat, p: Pending) -> impl IntoView {
    let root = NodeRef::<html::Div>::new();
    let folded = RwSignal::new(false);
    let reject = RwSignal::new(String::new());
    let r = p.request.clone();
    let input = r.get("input").cloned().unwrap_or(Value::Null);
    let tn = chat_model::tool_name(r["tool_name"].as_str().unwrap_or(""));
    let plan = tn == "ExitPlanMode";
    let root_path = chat.root.get_value();
    let remote = chat.remote().then(|| chat.node.get_value());
    let app = crate::app_state::use_app();
    let fleet = chat_model::fleet_ask(&r, None).and_then(|first| {
        let name = first
            .ws
            .as_deref()
            .and_then(|id| untrack(|| app.workspace(id)))
            .map(|w| crate::fmt::ws_title(&w.name, &w.node));
        chat_model::fleet_ask(&r, name.as_deref())
    });
    let title = if plan {
        "Would you like to proceed with this plan?".to_owned()
    } else if let Some(f) = &fleet {
        f.title.clone()
    } else {
        chat_model::approval_title(&r, &root_path, remote.as_deref())
    };
    let ws = chat.ws_id();

    let id = p.id.clone();
    let id_no = p.id.clone();
    let no = move || {
        chat.decide(
            id_no.clone(),
            false,
            reject.get_untracked().trim().to_owned(),
            None,
        )
    };
    let id_dismiss = p.id.clone();
    let dismiss =
        move || chat.dismiss(id_dismiss.clone(), reject.get_untracked().trim().to_owned());
    let no2 = no.clone();
    let yes = {
        let id = id.clone();
        move |mode: Option<&'static str>| {
            if let Some(m) = mode {
                chat.set_mode(m);
            }
            chat.decide(id.clone(), true, String::new(), None);
        }
    };
    let (mut labels, ph) = chat_model::approval_choices(plan);
    let manual_only = r["manual_only"] == true;
    let session = r["codex_mcp_session"] == true;
    if manual_only {
        labels[1] = "Allow this tool for this Codex session…";
    }
    let labels: Vec<_> = labels
        .into_iter()
        .enumerate()
        .filter_map(|(i, label)| (i != 1 || !manual_only || session).then_some(label))
        .collect();
    let n_opts = labels.len();
    let pick = {
        let yes = yes.clone();
        let req = r.clone();
        let id = id.clone();
        move |i: usize| match (plan, i) {
            (true, 0) => yes(Some("acceptEdits")),
            (true, 1) => yes(Some("default")),
            (false, 0) => yes(None),
            (false, 1) if !manual_only || session => chat.allow_always(id.clone(), req.clone()),
            _ => no(),
        }
    };
    let pick2 = pick.clone();
    let sel = RwSignal::new(0usize);

    let keys = move |e: ev::KeyboardEvent| {
        let Some(card) = root.try_get_untracked().flatten() else {
            return;
        };
        let card: web_sys::HtmlElement = card.unchecked_into();
        let opts = opts_of(&card, ".aopts > .aopt");
        let inp: Option<web_sys::HtmlElement> = card
            .query_selector(".areject")
            .ok()
            .flatten()
            .and_then(|x| x.dyn_into().ok());
        let mut items = opts.clone();
        if let Some(i) = &inp {
            items.push(i.clone());
        }
        let active = document().active_element();
        let in_text = inp
            .as_ref()
            .is_some_and(|i| active.as_ref().is_some_and(|a| i.is_same_node(Some(a))));
        let step = |d: i32| {
            let n = items.len() as i32;
            let i = (sel.get_untracked() as i32 + d).rem_euclid(n) as usize;
            sel.set(i);
            let _ = items[i].focus();
        };
        if in_text {
            match e.key().as_str() {
                "Enter" if !e.shift_key() && !ime(&e) => {
                    e.prevent_default();
                    no2();
                }
                "Escape" => {
                    e.prevent_default();
                    e.stop_propagation();
                    dismiss();
                }
                "ArrowUp" | "ArrowDown" if !reject.get_untracked().contains('\n') => {
                    e.prevent_default();
                    step(if e.key() == "ArrowDown" { 1 } else { -1 });
                }
                _ => {}
            }
            return;
        }
        if e.meta_key() || e.ctrl_key() || e.alt_key() || ime(&e) {
            return;
        }
        match chat_model::approval_key(&e.key(), opts.len()) {
            Some(ApprovalKey::Pick(i)) => {
                e.prevent_default();
                pick2(i);
            }
            Some(ApprovalKey::Reject) => {
                e.prevent_default();
                e.stop_propagation();
                dismiss();
            }
            Some(ApprovalKey::Move(d)) => {
                e.prevent_default();
                step(d);
            }
            Some(ApprovalKey::Confirm) => {
                let i = sel.get_untracked();
                if i < opts.len() {
                    e.prevent_default();
                    pick2(i);
                }
            }
            None => {}
        }
    };
    let keys = StoredValue::new_local(keys);
    let stray = window_event_listener(ev::keydown, move |e| {
        if !e.is_trusted() || e.default_prevented() || focused_is_text() {
            return;
        }
        let inside = document().active_element().is_some_and(|a| {
            root.try_get_untracked()
                .flatten()
                .is_some_and(|r| r.contains(Some(&a)))
        });
        let blocked = document()
            .query_selector("dialog[open], [role=\"dialog\"], .menu, .ctx-menu")
            .ok()
            .flatten()
            .is_some();
        if !inside && !blocked {
            keys.with_value(|k| k(e));
        }
    });
    on_cleanup(move || stray.remove());
    focus_first_later(root, ".aopt");

    let body = if plan {
        let plan_text = input["plan"].as_str().unwrap_or("").to_owned();
        view! {
            <div class="aplan">
                <Md text=plan_text ws />
            </div>
        }
        .into_any()
    } else if let Some(f) = fleet {
        let raw = chat_model::raw_input(&input);
        view! {
            {(!f.quote.is_empty())
                .then(|| view! { <blockquote class="aquote">{f.quote.clone()}</blockquote> })}
            {f.ws.clone().map(ws_chip)}
            <details class="ui-detail">
                <summary>"Details"</summary>
                <pre>{raw}</pre>
            </details>
        }
        .into_any()
    } else {
        let what = chat_model::approval_what(&r, &root_path);
        let diff = match tn.as_str() {
            "Edit" | "MultiEdit" => chat_model::edit_diff(&input, &root_path),
            "Write" => chat_model::write_preview(&input),
            _ => Extra::None,
        };
        let desc = r["description"]
            .as_str()
            .filter(|d| !d.is_empty() && *d != what && chat_model::rel_path(d, &root_path) != what)
            .map(str::to_owned);
        let blocked = r["blocked_path"]
            .as_str()
            .filter(|d| !d.is_empty())
            .map(str::to_owned);
        view! {
            <pre class="acmd">{what}</pre>
            {match diff {
                Extra::Diff { rows, more, added, start, .. } if tn == "Write" => {
                    Some(
                        view! {
                            <div class="cc-new" style=diff_style(&rows, start)>
                                {file_head(added)}
                                {file_rows(&rows)}
                                {more_row(more)}
                            </div>
                        }
                            .into_any(),
                    )
                }
                Extra::Diff { rows, more, start, .. } => {
                    Some(
                        view! {
                            <div
                                class="cc-diff"
                                style=diff_style(&rows, start)
                                data-ln=start.is_some().to_string()
                            >
                                {diff_rows(&rows, start)}
                                {more_row(more)}
                            </div>
                        }
                            .into_any(),
                    )
                }
                _ => None,
            }}
            {desc.map(|d| view! { <div class="adesc">{d}</div> })}
            {blocked.map(|b| view! { <div class="adesc">{format!("Path: {b}")}</div> })}
        }
        .into_any()
    };

    view! {
        <div
            class="cc-appr"
            data-ui-guard=""
            node_ref=root
            tabindex="0"
            data-folded=move || folded.get().to_string()
            on:keydown=move |e| keys.with_value(|k| k(e))
        >
            <div class="ahd">
                <span class="ah">{title}</span>
                <button
                    class="afold"
                    aria-label="Collapse or expand"
                    aria-expanded=move || (!folded.get()).to_string()
                    title="Collapse or expand"
                    inner_html=CHEVRON
                    on:click=move |_| folded.update(|f| *f = !*f)
                ></button>
            </div>
            <div class="abody">{body}</div>
            <div class="aopts">
                {labels
                    .into_iter()
                    .enumerate()
                    .map(|(i, l)| {
                        let pick = pick.clone();
                        view! {
                            <button
                                class="aopt"
                                data-sel=move || (sel.get() == i).to_string()
                                on:focus=move |_| sel.set(i)
                                on:mouseenter=move |_| sel.set(i)
                                on:click=move |_| pick(i)
                            >
                                <span class="ak">{format!("{}.", i + 1)}</span>
                                {l}
                            </button>
                        }
                    })
                    .collect_view()}
                <input
                    class="areject"
                    aria-label="Tell Claude what to do differently"
                    placeholder=ph
                    on:focus=move |_| sel.set(n_opts)
                    prop:value=move || reject.get()
                    on:input=move |e| reject.set(event_target_value(&e))
                />
            </div>
            <div class="ahint">
                "1–3 to select · ↑↓ to move · ↩ to confirm · Esc to cancel"
            </div>
        </div>
    }
}

#[derive(Clone)]
struct Question {
    header: String,
    question: String,
    multi: bool,
    options: Vec<(String, String)>,
}

#[component]
fn AskCard(chat: Chat, p: Pending) -> impl IntoView {
    let qs: Vec<Question> = p.request["input"]["questions"]
        .as_array()
        .map(|a| {
            a.iter()
                .enumerate()
                .map(|(i, q)| Question {
                    header: q["header"]
                        .as_str()
                        .filter(|h| !h.is_empty())
                        .map_or_else(|| format!("Question {}", i + 1), str::to_owned),
                    question: q["question"].as_str().unwrap_or("").to_owned(),
                    multi: q["multiSelect"].as_bool().unwrap_or(false),
                    options: q["options"]
                        .as_array()
                        .map(|o| {
                            o.iter()
                                .map(|x| {
                                    (
                                        x["label"].as_str().unwrap_or("").to_owned(),
                                        x["description"].as_str().unwrap_or("").to_owned(),
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    let n = qs.len();
    let qs = StoredValue::new(qs);
    let cur = RwSignal::new(0usize);
    let picked = RwSignal::new(vec![BTreeSet::<usize>::new(); n]);
    let other = RwSignal::new(vec![String::new(); n]);
    let folded = RwSignal::new(false);
    let root = NodeRef::<html::Div>::new();
    let id = p.id.clone();

    let go = move |i: usize| {
        if i < n {
            cur.set(i)
        }
    };
    let focus_other = move || {
        request_animation_frame(move || {
            if let Some(r) = root.try_get_untracked().flatten()
                && let Ok(Some(i)) = r.query_selector(".askq:not([hidden]) .askother")
                && let Ok(i) = i.dyn_into::<web_sys::HtmlElement>()
            {
                let _ = i.focus();
            }
        });
    };
    let focus_submit = move || {
        if let Some(r) = root.try_get_untracked().flatten()
            && let Ok(Some(b)) = r.query_selector("[data-ask-ok]")
            && let Ok(b) = b.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = b.focus();
        }
    };
    let pick = move |qi: usize, oi: usize| {
        let (multi, n_opts) = qs.with_value(|q| (q[qi].multi, q[qi].options.len()));
        picked.update(|p| {
            let s = &mut p[qi];
            if multi {
                if !s.remove(&oi) {
                    s.insert(oi);
                }
            } else {
                s.clear();
                s.insert(oi);
            }
        });
        if oi == n_opts && picked.with_untracked(|p| p[qi].contains(&oi)) {
            focus_other();
            return;
        }
        if !multi {
            if qi + 1 < n {
                gloo_timers::callback::Timeout::new(300, move || {
                    let _ = cur.try_set(qi + 1);
                })
                .forget();
            } else {
                focus_submit();
            }
        }
    };
    let id_submit = id.clone();
    let submit = move || {
        let mut answers = serde_json::Map::new();
        let mut summary = Vec::new();
        for qi in 0..n {
            let q = qs.with_value(|q| q[qi].clone());
            let mut labels: Vec<String> = picked.with_untracked(|p| {
                p[qi]
                    .iter()
                    .filter_map(|&o| q.options.get(o).map(|x| x.0.clone()))
                    .collect()
            });
            let other_on = picked.with_untracked(|p| p[qi].contains(&q.options.len()));
            let o = other.with_untracked(|o| o[qi].trim().to_owned());
            if other_on && !o.is_empty() {
                labels.push(o);
            }
            if labels.is_empty() {
                go(qi);
                toast(format!(
                    "Please answer: {}",
                    if q.header.is_empty() {
                        &q.question
                    } else {
                        &q.header
                    }
                ));
                return;
            }
            let joined = labels.join(", ");
            summary.push(joined.clone());
            answers.insert(q.question.clone(), json!(joined));
        }
        chat.decide(
            id_submit.clone(),
            true,
            String::new(),
            Some(Value::Object(answers)),
        );
    };
    let submit2 = submit.clone();
    let submit3 = submit.clone();
    let id_skip = id.clone();
    let skip = move || chat.decide(id_skip.clone(), false, String::new(), None);
    let skip2 = skip.clone();

    let keys = move |e: ev::KeyboardEvent| {
        let qi = cur.get_untracked();
        let target_other = e
            .target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
            .is_some_and(|t| t.class_list().contains("askother"));
        if target_other {
            if e.key() == "Enter" && !e.shift_key() && !ime(&e) {
                e.prevent_default();
                if qi + 1 < n {
                    go(qi + 1);
                } else {
                    submit2();
                }
            } else if e.key() == "Escape" {
                e.prevent_default();
                e.stop_propagation();
                if let Some(r) = root.try_get_untracked().flatten() {
                    let _ = r.focus();
                }
            }
            return;
        }
        let Some(card) = root.try_get_untracked().flatten() else {
            return;
        };
        let card: web_sys::HtmlElement = card.unchecked_into();
        let opts = opts_of(&card, ".askq:not([hidden]) .askopt");
        let k = e.key();
        let active = document().active_element();
        let pos = active
            .as_ref()
            .and_then(|a| opts.iter().position(|x| x.is_same_node(Some(a))));
        if let Ok(d) = k.parse::<usize>()
            && (1..=opts.len()).contains(&d)
        {
            e.prevent_default();
            pick(qi, d - 1);
        } else if k == "ArrowRight" || k == "ArrowLeft" {
            e.prevent_default();
            if k == "ArrowRight" {
                go(qi + 1);
            } else if qi > 0 {
                go(qi - 1);
            }
        } else if (k == "ArrowDown" || k == "ArrowUp") && !opts.is_empty() {
            e.prevent_default();
            let len = opts.len() as i32;
            let i = pos.map_or(0, |i| {
                (i as i32 + if k == "ArrowDown" { 1 } else { -1 }).rem_euclid(len)
            });
            let _ = opts[i as usize].focus();
        } else if k == "Enter" {
            e.prevent_default();
            match pos {
                Some(i) => pick(qi, i),
                None => submit3(),
            }
        } else if k == "Escape" {
            e.prevent_default();
            e.stop_propagation();
            skip2();
        }
    };
    focus_first_later(root, ".askopt");

    view! {
        <div
            class="cc-appr cc-ask"
            node_ref=root
            tabindex="0"
            data-folded=move || folded.get().to_string()
            on:keydown=keys
        >
            <div class="anav">
                {(0..n)
                    .map(|qi| {
                        let h = qs.with_value(|q| q[qi].header.clone());
                        view! {
                            <button
                                class="atab"
                                data-on=move || (cur.get() == qi).to_string()
                                data-done=move || picked.with(|p| !p[qi].is_empty()).to_string()
                                on:click=move |_| {
                                    folded.set(false);
                                    go(qi);
                                }
                            >
                                {h}
                            </button>
                        }
                    })
                    .collect_view()} <span class="grow"></span>
                <button
                    class="afold"
                    aria-label="Collapse or expand"
                    aria-expanded=move || (!folded.get()).to_string()
                    title="Collapse or expand"
                    inner_html=CHEVRON
                    on:click=move |_| folded.update(|f| *f = !*f)
                ></button>
                <button class="afold" aria-label="Skip" title="Skip (Esc)" on:click=move |_| skip()>
                    "×"
                </button>
            </div>
            {(0..n)
                .map(|qi| {
                    let q = qs.with_value(|q| q[qi].clone());
                    let n_opts = q.options.len();
                    view! {
                        <div class="askq" hidden=move || cur.get() != qi>
                            <div class="askh">
                                {q.question.clone()}
                                {q
                                    .multi
                                    .then(|| {
                                        view! {
                                            <span class="muted">" (select all that apply)"</span>
                                        }
                                    })}
                            </div>
                            <div class="askopts">
                                {q
                                    .options
                                    .iter()
                                    .cloned()
                                    .enumerate()
                                    .map(|(oi, (label, desc))| {
                                        view! {
                                            <button
                                                class="askopt"
                                                aria-pressed=move || {
                                                    picked.with(|p| p[qi].contains(&oi)).to_string()
                                                }
                                                on:click=move |_| pick(qi, oi)
                                            >
                                                <span class="ak">{oi + 1}</span>
                                                <span class="ck"></span>
                                                <span class="at">
                                                    <b>{label}</b>
                                                    {(!desc.is_empty()).then(|| view! { <span>{desc}</span> })}
                                                </span>
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                                <button
                                    class="askopt"
                                    aria-pressed=move || {
                                        picked.with(|p| p[qi].contains(&n_opts)).to_string()
                                    }
                                    on:click=move |_| pick(qi, n_opts)
                                >
                                    <span class="ak">{n_opts + 1}</span>
                                    <span class="ck"></span>
                                    <span class="at">
                                        <b>"Other"</b>
                                    </span>
                                </button>
                                <input
                                    class="askother"
                                    aria-label="Other answer"
                                    placeholder="Type your answer…"
                                    hidden=move || !picked.with(|p| p[qi].contains(&n_opts))
                                    prop:value=move || other.with(|o| o[qi].clone())
                                    on:input=move |e| {
                                        let v = event_target_value(&e);
                                        other.update(|o| o[qi] = v);
                                    }
                                />
                            </div>
                        </div>
                    }
                })
                .collect_view()}
            <div class="aopts">
                <button class="aopt primary" data-ask-ok on:click=move |_| submit()>
                    <span class="ak">"⏎"</span>
                    "Submit"
                </button>
            </div>
            <div class="ahint">
                "←→ switch question · number to pick · ↩ to submit · Esc to skip"
            </div>
        </div>
    }
}
