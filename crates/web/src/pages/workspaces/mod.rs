mod archived;
mod inspector;
mod project;
mod start;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use leptos_router::hooks::use_params_map;
use serde_json::Value;
use wasm_bindgen::JsCast;

use crate::action_gate::ActionGate;
use crate::api;
use crate::app_state::{AppData, use_app};
use crate::components::empty::{self, Blank};
use crate::components::group::ListGroup;
use crate::components::icon;
use crate::components::page_head::PageHead;
use crate::components::rows::{MenuAt, RowAction, RowMenu};
use crate::components::status::{InlineError, LoadingState};
use crate::components::undo;
use crate::failure::{self, Failure};
use crate::fmt;
use crate::home_rows::{self, Filter, Move, Row, StepText};

use super::work_shared::{
    allow_always, approval_key_hint, approval_line, approval_summary, decide_approval,
    list_keys_apply,
};
pub use inspector::{
    Inspector, InspectorHost, archive_workspace, remove_workspace, rename_workspace,
    restore_workspace, retry_workspace,
};
use project::ProjectDetail;
pub use start::HomePage;
use start::Start;

pub fn diff_badge(w: &blazar_core_types::api::WorkspaceView) -> AnyView {
    match w.diff {
        None => view! { <span class="muted">"—"</span> }.into_any(),
        Some(d) if d.files == 0 => view! { <span class="muted">"无改动"</span> }.into_any(),
        Some(d) => view! {
            <span class="diffst" title=format!("{} 个文件", d.files)>
                <i class="ok">{format!("+{}", d.added)}</i>
                " "
                <i class="bad">{format!("−{}", d.removed)}</i>
            </span>
        }
        .into_any(),
    }
}

#[component]
pub fn WorkspacesPage() -> impl IntoView {
    view! { <Home /> }
}

#[component]
pub fn ProjectPage() -> impl IntoView {
    let params = use_params_map();
    let project = Signal::derive(move || {
        params
            .read()
            .get("name")
            .map(|n| {
                js_sys::decode_uri_component(&n)
                    .map(String::from)
                    .unwrap_or(n)
            })
            .filter(|n| !n.is_empty())
    });
    view! { <ProjectDetail project /> }
}

#[derive(Clone, Copy)]
struct Ctx {
    sel: RwSignal<Option<String>>,
    menu: RwSignal<Option<MenuAt>>,
    gate: RwSignal<ActionGate>,
    appr_rev: RwSignal<u32>,
}

fn decide(ctx: Ctx, id: String, allow: bool) {
    decide_approval(ctx.gate, id, allow, None, move || {
        let _ = ctx.appr_rev.try_update(|n| *n += 1);
    });
}

fn always(ctx: Ctx, a: &Value, workspace: String) {
    allow_always(
        ctx.gate,
        a["id"].as_str().unwrap_or("").to_owned(),
        a["request"].clone(),
        workspace,
        move || {
            let _ = ctx.appr_rev.try_update(|n| *n += 1);
        },
    );
}

fn pick_approval(ctx: Ctx, key: &str, a: &Value, workspace: String) {
    let id = a["id"].as_str().unwrap_or("").to_owned();
    match key {
        "1" => decide(ctx, id, true),
        "2" => always(ctx, a, workspace),
        _ => decide(ctx, id, false),
    }
}

fn is_question(a: &Value) -> bool {
    crate::chat_model::tool_name(a["request"]["tool_name"].as_str().unwrap_or(""))
        == "AskUserQuestion"
}

fn new_keys() -> Option<AnyView> {
    crate::desktop::available().then(|| {
        view! { <kbd>{crate::shortcuts::label(&crate::shortcuts::current("newws"))}</kbd> }
            .into_any()
    })
}

const HOME_BY: &str = "blazar.home.by";

fn band_stats(b: home_rows::Band) -> ViewFn {
    ViewFn::from(move || {
        let needs = (b.needs > 0).then(|| {
            view! { <span class="home-band-needs">{format!("待处理 {}", b.needs)}</span> }
        });
        let running = (b.running > 0).then(|| {
            view! { <span class="band-stats">{format!("运行中 {}", b.running)}</span> }
        });
        let bar = b.progress.map(|(done, total)| {
            let pct = (done.min(total) * 100).checked_div(total).unwrap_or(0);
            view! {
                <span class="band-progress" aria-hidden="true">
                    <i style=format!("width:{pct}%")></i>
                </span>
                <span class="band-pct">{format!("进度 {done}/{total} · {pct}%")}</span>
            }
        });
        view! {
            {needs}
            {running}
            {bar}
        }
    })
}

#[component]
fn Home() -> impl IntoView {
    let app = use_app();
    let ctx = Ctx {
        sel: RwSignal::new(None),
        menu: RwSignal::new(None),
        gate: RwSignal::new(ActionGate::default()),
        appr_rev: RwSignal::new(0),
    };
    let list_el = NodeRef::<html::Div>::new();
    let all_recent = RwSignal::new(false);
    let by_project = RwSignal::new(crate::storage::load_raw(HOME_BY).as_deref() == Some("project"));
    let filter = RwSignal::new(Filter::All);
    let query = RwSignal::new(String::new());
    let search = NodeRef::<html::Input>::new();
    let landing = RwSignal::new(None::<String>);
    let clear_selection = move || {
        ctx.sel.set(None);
        landing.set(None);
        ctx.menu.set(None);
        all_recent.set(false);
    };
    let reset = move || {
        clear_selection();
        filter.set(Filter::All);
        query.set(String::new());
    };
    // Keep tree traversal and approvals independent of each search keystroke.
    let source = Memo::new(move |_| {
        let all = app.workspaces();
        let top = app
            .top_workspaces()
            .into_iter()
            .filter(|w| undo::shows(&w.id))
            .collect();
        let rows = home_rows::group_rows(top, &all, |w| app.shown_activity(w));
        (rows, all)
    });
    let matches =
        Memo::new(move |_| source.with(|(r, _)| query.with(|q| home_rows::matching_rows(r, q))));
    let arranged = Memo::new(move |_| {
        let selected = filter.get();
        let rows = matches.with(|r| {
            r.iter()
                .filter(|row| selected.matches(row))
                .cloned()
                .collect()
        });
        if by_project.get() {
            source.with(|(_, all)| home_rows::by_project(rows, all, |w| app.shown_activity(w)))
        } else {
            home_rows::by_status(
                rows,
                all_recent.get() || query.with(|q| !q.trim().is_empty()),
            )
        }
    });
    let rows = Memo::new(move |_| arranged.with(|a| a.0.clone()));
    let bands = Memo::new(move |_| arranged.with(|a| a.1.clone()));
    let shown = Memo::new(move |_| bands.with(|b| b.iter().map(|b| b.count).collect::<Vec<_>>()));
    let approval_ids = Memo::new(move |_| {
        source.with(|(r, _)| {
            r.iter()
                .filter(|row| row.state == "awaiting_approval")
                .map(|r| r.subject().id.clone())
                .collect::<Vec<_>>()
        })
    });
    let approvals = LocalResource::new(move || {
        ctx.appr_rev.track();
        let need = approval_ids.with(|ids| !ids.is_empty());
        async move {
            if !need {
                return Vec::<Value>::new();
            }
            api::get::<Vec<Value>>("/api/approvals")
                .await
                .unwrap_or_default()
        }
    });
    let pending_of = move |row: &Row| -> Option<Value> {
        let id = row.subject().id.clone();
        approvals.get().and_then(|list| {
            list.iter()
                .find(|a| a["workspace_id"].as_str() == Some(id.as_str()))
                .cloned()
        })
    };
    Effect::new(move |_| {
        let id = ctx
            .sel
            .get()
            .filter(|id| rows.with(|r| r.iter().any(|row| row.ws.id == *id)));
        app.selected_ws.set(id);
    });
    on_cleanup(move || app.selected_ws.set(None));
    let mode = Memo::new(move |_| {
        if app.state.with(Option::is_none) {
            "loading"
        } else if app.top_workspaces().is_empty() {
            "start"
        } else {
            "list"
        }
    });
    let focus_card = move |i: usize| {
        if let Some(list) = list_el.try_get_untracked().flatten()
            && let Ok(Some(a)) = list.query_selector(&format!(".home-card[data-index=\"{i}\"]"))
            && let Ok(a) = a.dyn_into::<web_sys::HtmlElement>()
        {
            let _ = a.focus();
        }
    };
    // Keep selection by ID when live status changes reorder the list.
    Effect::new(move |_| {
        let Some(id) = landing.get() else {
            return;
        };
        let Some(i) = rows.with(|r| r.iter().position(|row| row.ws.id == id)) else {
            return;
        };
        ctx.sel.set(Some(id));
        let idle = document().active_element().is_none_or(|a| {
            a.tag_name() == "BODY" || a.closest(".home-card").ok().flatten().is_some()
        });
        if idle {
            request_animation_frame(move || focus_card(i));
        }
    });
    let keys = window_event_listener(ev::keydown, move |e| {
        if !list_keys_apply(&e) {
            return;
        }
        let groups = shown.try_get_untracked().unwrap_or_default();
        if groups.iter().sum::<usize>() == 0 {
            return;
        }
        let meta = e.meta_key() || e.ctrl_key();
        let key = e.key();
        let current = ctx.sel.try_get_untracked().flatten().and_then(|id| {
            rows.try_with_untracked(|r| r.iter().position(|row| row.ws.id == id))
                .flatten()
        });
        let selected =
            move || current.and_then(|i| rows.try_with_untracked(|r| r.get(i).cloned()).flatten());
        if let Some(dir) = Move::from_key(&key)
            && !meta
        {
            if let Some(next) = home_rows::grid_move(&groups, 1, current, dir) {
                e.prevent_default();
                landing.set(None);
                ctx.sel
                    .set(rows.with_untracked(|r| r.get(next).map(|row| row.ws.id.clone())));
                focus_card(next);
            }
            return;
        }
        match key.as_str() {
            "1" | "2" | "3" if !meta && !e.alt_key() && !e.shift_key() => {
                let Some(row) = selected() else {
                    return;
                };
                let Some(a) = pending_of(&row).filter(|a| !is_question(a)) else {
                    return;
                };
                e.prevent_default();
                pick_approval(ctx, &key, &a, row.subject().id.clone());
                if key == "2" {
                    // 「总是允许」 asks first; the selection stays put if the user backs out.
                    return;
                }
                let next = rows.try_with_untracked(|r| {
                    let needs: Vec<bool> = r
                        .iter()
                        .map(|row| home_rows::needs_you(&row.state))
                        .collect();
                    current
                        .and_then(|i| home_rows::next_need(&needs, i))
                        .and_then(|i| r.get(i).map(|row| row.ws.id.clone()))
                });
                landing.set(next.flatten());
            }
            "e" | "E" if !meta && !e.alt_key() && !e.shift_key() => {
                let Some(row) = selected().filter(|r| r.state == "errored") else {
                    return;
                };
                e.prevent_default();
                let subject = row.subject();
                failure::mark_handled(
                    app,
                    subject.id.clone(),
                    Failure::of_workspace(subject).map(|f| f.session),
                    false,
                );
            }
            _ => match crate::shortcuts::action(&e) {
                Some("inspect") => {
                    if let Some(row) = selected() {
                        e.prevent_default();
                        app.inspect_ws.set(Some(row.ws.id.clone()));
                    }
                }
                Some("delete") => {
                    if let Some(row) = selected() {
                        e.prevent_default();
                        remove_workspace(app, row.ws.id.clone());
                    }
                }
                _ => {}
            },
        }
    });
    on_cleanup(move || keys.remove());
    let groups = move || {
        let r = rows.get();
        if r.is_empty() {
            return view! {
                <Blank
                    icon=icon::SEARCH
                    title=empty::unmatched("工作区")
                    action=empty::Action::clear(reset)
                    inset=true
                />
            }
            .into_any();
        }
        let pulsed = std::cell::Cell::new(false);
        let mut listed = r.into_iter().enumerate();
        let project = by_project.get();
        bands
            .get()
            .into_iter()
            .map(|b| {
                let cards = listed
                    .by_ref()
                    .take(b.count)
                    .map(|(i, row)| {
                        let pending = pending_of(&row);
                        card_view(ctx, i, row, pending, &pulsed, project)
                    })
                    .collect_view();
                let count = b.total;
                let key = if project {
                    format!("project-{}", b.key)
                } else {
                    b.key.clone()
                };
                let actions = if project {
                    band_stats(b.clone())
                } else {
                    let folded = b.count < count;
                    ViewFn::from(move || {
                        folded.then(|| {
                            view! {
                                <button
                                    type="button"
                                    class="linkbtn home-more"
                                    on:click=move |_| all_recent.set(true)
                                >
                                    {format!("显示全部 {count} 个")}
                                </button>
                            }
                        })
                    })
                };
                view! {
                    <ListGroup title=b.title count=count key class="home-group" actions=actions>
                        {cards}
                    </ListGroup>
                }
            })
            .collect_view()
            .into_any()
    };
    view! {
        <div class="page home-page" class:home-start=move || mode.get() == "start">
            <Show when=move || mode.get() != "start">
                <PageHead title="工作区">
                    <NeedsLine />
                    <div class="seg home-by" role="group" aria-label="分组方式">
                        {[(false, "按状态"), (true, "按项目")]
                            .into_iter()
                            .map(|(p, label)| {
                                view! {
                                    <button
                                        type="button"
                                        aria-pressed=move || by_project.get() == p
                                        data-on=move || (by_project.get() == p).to_string()
                                        on:click=move |_| {
                                            crate::storage::save_raw(
                                                HOME_BY,
                                                if p { "project" } else { "status" },
                                            );
                                            clear_selection();
                                            by_project.set(p);
                                        }
                                    >
                                        {label}
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>
                    <button
                        type="button"
                        class="btn primary"
                        aria-haspopup="dialog"
                        on:click=move |_| app.new_ws.set(true)
                    >
                        "新建"
                        {new_keys()}
                    </button>
                </PageHead>
            </Show>
            {move || {
                app.state_error
                    .get()
                    .map(|message| {
                        view! {
                            <InlineError message retry=Callback::new(move |_| app.load_state()) />
                        }
                    })
            }}
            <Show when=move || mode.get() == "list">
                <div class="home-tools">
                    <div class="home-filters" role="group" aria-label="筛选工作区">
                        {Filter::OPTIONS
                            .into_iter()
                            .map(|(f, label)| {
                                let count = move || {
                                    matches.with(|r| r.iter().filter(|row| f.matches(row)).count())
                                };
                                view! {
                                    <button
                                        type="button"
                                        aria-pressed=move || (filter.get() == f).to_string()
                                        on:click=move |_| {
                                            clear_selection();
                                            filter.set(f);
                                        }
                                    >
                                        {label}
                                        <span>{count}</span>
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>
                    <div class="home-search">
                        <input
                            class="page-filter"
                            type="text"
                            node_ref=search
                            aria-label="搜索工作区、项目或机器"
                            placeholder="搜索工作区、项目或机器"
                            prop:value=move || query.get()
                            on:input=move |ev| {
                                clear_selection();
                                query.set(event_target_value(&ev));
                            }
                            on:keydown=move |ev: ev::KeyboardEvent| {
                                if ev.key() == "Escape" && !ev.is_composing() {
                                    ev.prevent_default();
                                    ev.stop_propagation();
                                    clear_selection();
                                    query.set(String::new());
                                }
                            }
                        />
                        <Show when=move || query.with(|q| !q.is_empty())>
                            <button
                                type="button"
                                aria-label="清空搜索"
                                on:click=move |_| {
                                    clear_selection();
                                    query.set(String::new());
                                    if let Some(input) = search.get_untracked() {
                                        let _ = input.focus();
                                    }
                                }
                            >
                                "×"
                            </button>
                        </Show>
                    </div>
                </div>
            </Show>
            <div class="home-list" node_ref=list_el>
                {move || match mode.get() {
                    "loading" => {
                        if app.state_error.with(Option::is_some) {
                            ().into_any()
                        } else {
                            view! { <LoadingState text="加载工作区…" /> }.into_any()
                        }
                    }
                    "start" => view! { <Start /> }.into_any(),
                    _ => groups(),
                }}
            </div>
            <Show when=move || mode.get() != "start">
                <archived::ArchivedShelf />
            </Show>
            {move || {
                ctx.menu
                    .get()
                    .and_then(|at| {
                        rows.with(|r| {
                                r.get(at.index)
                                    .filter(|row| ctx.sel.get().as_ref() == Some(&row.ws.id))
                                    .cloned()
                            })
                            .map(|row| {
                                let pending = pending_of(&row);
                                view! {
                                    <RowMenu
                                        at
                                        label=format!(
                                            "{} 的操作",
                                            fmt::ws_title(&row.ws.name, &row.ws.node),
                                        )
                                        groups=home_menu(ctx, &row, pending)
                                        on_close=Callback::new(move |()| ctx.menu.set(None))
                                    />
                                }
                            })
                    })
            }}
        </div>
    }
}

/// What waits on you is handled in the console's rail; here it is one quiet line pointing there,
/// counted the same way as the rail, and gone when nothing waits.
#[component]
fn NeedsLine() -> impl IntoView {
    let app = use_app();
    let count = Memo::new(move |_| app.pending_count());
    move || {
        let n = count.get();
        (n > 0).then(|| {
            view! {
                <a class="home-needs" href="/">
                    {format!("{n} 件事需要你处理")}
                    <span aria-hidden="true">"→"</span>
                    "中控台"
                </a>
            }
        })
    }
}

fn key_hint(ask: bool) -> AnyView {
    if ask {
        view! {
            <span class="home-keys">
                <kbd>"↩"</kbd>
                "回答"
            </span>
        }
        .into_any()
    } else {
        view! {
            <span class="home-keys">
                <kbd>{approval_key_hint(0)}</kbd>
                "允许"
                <kbd>{approval_key_hint(1)}</kbd>
                "授权选项…"
                <kbd>{approval_key_hint(2)}</kbd>
                "拒绝"
            </span>
        }
        .into_any()
    }
}

fn card_view(
    ctx: Ctx,
    i: usize,
    row: Row,
    pending: Option<Value>,
    pulsed: &std::cell::Cell<bool>,
    by_project: bool,
) -> impl IntoView + use<> {
    let app = use_app();
    let subject = row.subject().clone();
    let unseen = app.unseen(&row.ws) || row.child.as_ref().is_some_and(|c| app.unseen(c));
    let href = format!("/w/{}", subject.id);
    let title = fmt::ws_title(&row.ws.name, &row.ws.node);
    let child_title = row.child.as_ref().map(|c| fmt::ws_title(&c.name, &c.node));
    let kids = kid_links(app, &row.active, &subject.id);
    let tone = match Failure::of_workspace(&subject).filter(|_| row.state == "errored") {
        Some(f) => f.tone(),
        None => crate::vocab::state(&row.state).1,
    }
    .key();
    let still = (tone == "run" && pulsed.replace(true)).then_some("");
    let (step, ask) = match &pending {
        Some(a) if is_question(a) => {
            let (label, code) = approval_summary(&a["request"], &subject.path);
            (StepText { label, code }, Some(true))
        }
        Some(a) => (StepText::plain(approval_line(&a["request"])), Some(false)),
        None => (
            match Failure::of_workspace(&subject).filter(|_| row.state == "errored") {
                Some(f) => StepText::plain(f.line_or(subject.summary.as_deref())),
                None => home_rows::below_line(&row, &|w| app.shown_activity(w))
                    .unwrap_or_else(|| home_rows::card_line(&subject, &row.state, &subject.path)),
            },
            None,
        ),
    };
    let (status, _) = home_rows::status(&row.state, subject.step.as_ref());
    let mut summary = home_rows::summary_text(&step.label);
    if summary == title
        || summary == status
        || (status.starts_with("重试中") && summary.starts_with("重试中"))
    {
        summary.clear();
    }
    let project = row
        .ws
        .project
        .as_ref()
        .filter(|p| *p != &title && !p.is_empty())
        .cloned();
    let machine = fmt::machine(&subject.node);
    let diff = subject.diff.filter(|d| d.files > 0);
    let when = home_rows::latest_active(&row)
        .map(fmt::ago)
        .unwrap_or_default();
    let full = format!("{summary} {}", step.code).trim().to_owned();
    let location = format!("{}:{}", machine, subject.path);
    let id = StoredValue::new(row.ws.id.clone());
    let selected = move || {
        ctx.sel
            .with(|s| id.with_value(|key| s.as_ref() == Some(key)))
    };
    let failed = row.state == "errored" && ask.is_none();
    let trailing = move || match ask {
        Some(ask) if selected() => key_hint(ask),
        None if failed && selected() => view! {
            <span class="home-keys">
                <kbd>"E"</kbd>
                "标为已处理"
            </span>
        }
        .into_any(),
        _ => diff
            .map(|d| {
                view! {
                    <span class="home-diff" title=format!("{} 个文件", d.files)>
                        <i class="ok">{format!("+{}", d.added)}</i>
                        <i class="bad">{format!("−{}", d.removed)}</i>
                    </span>
                }
            })
            .into_any(),
    };
    view! {
        <a
            class="home-card"
            href=href
            title=location
            data-index=i.to_string()
            data-state=row.state.clone()
            data-sel=move || selected().to_string()
            data-menu=move || {
                ctx.menu.with(|m| m.as_ref().is_some_and(|m| m.index == i)).to_string()
            }
            data-unseen=unseen.to_string()
            on:focusin=move |_| ctx.sel.set(Some(id.get_value()))
            on:contextmenu=move |e| {
                e.prevent_default();
                ctx.sel.set(Some(id.get_value()));
                ctx.menu.set(Some(MenuAt::from(&e, i)));
            }
        >
            <span class="home-state" data-tone=tone>
                <span class="dot" data-tone=tone data-still=still aria-hidden="true"></span>
                {status}
            </span>
            <span class="home-body">
                <span class="home-name" title=title>
                    {title.clone()}
                    {child_title
                        .map(|c| view! { <span class="home-child">{format!(" ↳ {c}")}</span> })}
                </span>
                {(!full.is_empty())
                    .then(|| {
                        view! {
                            <span class="home-step" title=full>
                                {(!summary.is_empty())
                                    .then(|| {
                                        view! { <span class="home-step-label">{summary}</span> }
                                    })}
                                {(!step.code.is_empty())
                                    .then(|| view! { <code>{step.code}</code> })}
                            </span>
                        }
                    })}
                {kids}
            </span>
            <span class="home-trailing">{trailing}</span>
            <span class="home-machine" title=machine>
                <span>{machine.clone()}</span>
                {project
                    .filter(|_| !by_project)
                    .map(|p| {
                        view! {
                            <span class="home-project" title=p>
                                {p.clone()}
                            </span>
                        }
                    })}
            </span>
            <span class="home-time">{when}</span>
        </a>
    }
}

/// The workspaces running or waiting further down, each its own link. The card
/// is itself a link to the parent, so these are buttons that navigate and keep
/// the click from reaching the card.
fn kid_links(
    app: AppData,
    active: &[blazar_core_types::api::WorkspaceView],
    subject: &str,
) -> Option<AnyView> {
    if active.iter().all(|c| c.id == subject) {
        return None;
    }
    let navigate = StoredValue::new_local(leptos_router::hooks::use_navigate());
    let chips = active
        .iter()
        .filter(|c| c.id != subject)
        .map(|c| {
            let href = format!("/w/{}", c.id);
            let name = fmt::ws_title(&c.name, &c.node);
            let state = app.shown_activity(c);
            let tone = crate::vocab::state(&state).1.key();
            let label = format!("{name}：{}", crate::vocab::state(&state).0);
            view! {
                <button
                    type="button"
                    class="home-kid"
                    data-tone=tone
                    title=label.clone()
                    aria-label=format!("打开子工作区 {label}")
                    on:click=move |e: ev::MouseEvent| {
                        e.prevent_default();
                        e.stop_propagation();
                        navigate.with_value(|go| go(&href, Default::default()));
                    }
                >
                    <span class="dot" data-tone=tone aria-hidden="true"></span>
                    {name}
                </button>
            }
        })
        .collect_view();
    Some(view! { <span class="home-kids">{chips}</span> }.into_any())
}

fn failure_menu(app: AppData, row: &Row) -> Vec<Vec<RowAction>> {
    if row.state != "errored" {
        return Vec::new();
    }
    let subject = row.subject();
    let ws = subject.id.clone();
    let session = subject.session_id.clone().unwrap_or_default();
    let mut first = Vec::new();
    match Failure::of_workspace(subject) {
        Some(f) => {
            let (ws, session) = (ws.clone(), session.clone());
            let href = f.node_href();
            let label = f.primary();
            first.push(RowAction::new(label, move || {
                let (ws, session) = (ws.clone(), session.clone());
                failure::act(app, &f, move || retry_workspace(app, ws, session));
            }));
            if let Some(href) = href {
                first.push(RowAction {
                    label: "打开机器页".into(),
                    hint: None,
                    danger: false,
                    disabled: false,
                    href: Some(href),
                    run: None,
                });
            }
        }
        None if !session.is_empty() => {
            let (ws, session) = (ws.clone(), session.clone());
            first.push(RowAction::new("重试", move || {
                retry_workspace(app, ws.clone(), session.clone())
            }));
        }
        None => {}
    }
    let handled = RowAction::new("标为已处理", move || {
        failure::mark_handled(
            app,
            ws.clone(),
            Some(session.clone()).filter(|s| !s.is_empty()),
            false,
        );
    })
    .hint("E");
    vec![first, vec![handled]]
}

fn home_menu(ctx: Ctx, row: &Row, pending: Option<Value>) -> Vec<Vec<RowAction>> {
    let app = use_app();
    let id = row.ws.id.clone();
    let href = format!("/w/{}", row.subject().id);
    let approval = pending.filter(|a| !is_question(a));
    let subject = row.subject().id.clone();
    let (id_detail, id_rename, id_archive, id_remove) = (id.clone(), id.clone(), id.clone(), id);
    let mut groups = failure_menu(app, row);
    groups.extend([
        approval
            .map(|a| {
                let (a1, a2, a3) = (a.clone(), a.clone(), a);
                let (s1, s2, s3) = (subject.clone(), subject.clone(), subject);
                vec![
                    RowAction::new("允许", move || pick_approval(ctx, "1", &a1, s1.clone()))
                        .hint(approval_key_hint(0)),
                    RowAction::new("授权选项…", move || {
                        pick_approval(ctx, "2", &a2, s2.clone())
                    })
                    .hint(approval_key_hint(1)),
                    RowAction::new("拒绝", move || pick_approval(ctx, "3", &a3, s3.clone()))
                        .hint(approval_key_hint(2)),
                ]
            })
            .unwrap_or_default(),
        vec![
            RowAction::open(href),
            RowAction::inspect(move || app.inspect_ws.set(Some(id_detail.clone()))),
            RowAction::new("改名…", move || {
                rename_workspace(app, id_rename.clone())
            }),
            RowAction::new("归档", move || archive_workspace(app, id_archive.clone())),
        ],
        vec![RowAction::delete("移除…", move || {
            remove_workspace(app, id_remove.clone())
        })],
    ]);
    groups
}
