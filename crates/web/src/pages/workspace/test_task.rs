mod model;
use model::{ChangeStatus, Draft, Profile, Registration, Report, Review, ShellPreview, Ticket};

use gloo_net::http::Request;
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde_json::json;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;

use super::chat::Chat;
use super::files::Files;
use crate::api;
use crate::components::modal::Modal;

#[derive(Clone)]
pub(crate) struct ShellDraft {
    pub(crate) workspace: String,
    pub(crate) session: String,
    pub(crate) script: String,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct TestTarget {
    thread: Option<String>,
    session: Option<String>,
}

impl TestTarget {
    pub(super) fn selected(chat: Option<Chat>) -> Self {
        let Some((chat, thread)) = chat.and_then(|c| c.view.get().map(|t| (c, t))) else {
            return Self::default();
        };
        let session = chat.threads.with(|threads| {
            threads
                .iter()
                .find(|t| t.id == thread && matches!(t.runtime.as_str(), "claude" | "claude_cli"))
                .and_then(|t| t.latest.clone())
                .filter(|s| model::valid_session_id(s))
        });
        Self {
            thread: Some(thread),
            session,
        }
    }

    pub(super) fn has_session(&self) -> bool {
        self.session.is_some()
    }

    fn permits(&self, session: Option<&str>) -> bool {
        self.thread.is_none() || self.has_session() && self.session.as_deref() == session
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Loading,
    Idle,
    Saving,
    PreparingShell,
    Running,
    Cancelling,
    CancelFailed,
    Sharing,
    Applying,
}

#[derive(Clone)]
struct Owned {
    ticket: Ticket,
    abort: web_sys::AbortController,
}

#[derive(Clone)]
struct Finished {
    run: Review,
    report: Report,
    share: Share,
}

#[derive(Clone)]
enum Share {
    Local,
    Ready(String),
    Sending,
    Sent,
    Unconfirmed,
}

#[derive(Clone, Copy)]
struct Panel {
    files: Files,
    workspace: StoredValue<String>,
    target: StoredValue<TestTarget>,
    active_target: Memo<TestTarget>,
    registration: RwSignal<Option<Registration>>,
    draft: RwSignal<Draft>,
    shell: RwSignal<Option<String>>,
    review_changes: RwSignal<bool>,
    review: RwSignal<Option<Review>>,
    remove: RwSignal<bool>,
    phase: RwSignal<Phase>,
    stale: RwSignal<bool>,
    changed: RwSignal<bool>,
    message: RwSignal<String>,
    error: RwSignal<String>,
    result: RwSignal<Option<Finished>>,
    serial: RwSignal<u64>,
    owned: StoredValue<Option<Owned>, LocalStorage>,
}

impl Panel {
    fn new(workspace: String, active_target: Memo<TestTarget>, files: Files) -> Self {
        Self {
            files,
            workspace: StoredValue::new(workspace),
            target: StoredValue::new(active_target.get_untracked()),
            active_target,
            registration: RwSignal::new(None),
            draft: RwSignal::new(Draft::default()),
            shell: RwSignal::new(None),
            review_changes: RwSignal::new(false),
            review: RwSignal::new(None),
            remove: RwSignal::new(false),
            phase: RwSignal::new(Phase::Loading),
            stale: RwSignal::new(true),
            changed: RwSignal::new(false),
            message: RwSignal::new(String::new()),
            error: RwSignal::new(String::new()),
            result: RwSignal::new(None),
            serial: RwSignal::new(0),
            owned: StoredValue::new_local(None),
        }
    }
    fn begin(self, phase: Phase) -> u64 {
        let serial = self.serial.get_untracked().wrapping_add(1);
        self.serial.set(serial);
        self.phase.set(phase);
        self.error.set(String::new());
        serial
    }
    fn current(self, serial: u64) -> bool {
        self.serial.try_get_untracked() == Some(serial)
            && self.active_target.try_get_untracked() == self.target.try_get_value()
    }
    fn endpoint(self) -> String {
        format!(
            "/api/workspaces/{}/test-task?vm=1&ssh_vm=1",
            self.workspace.get_value()
        )
    }
    fn editable(self) -> bool {
        self.phase.get() == Phase::Idle && self.registration.with(Option::is_some)
    }
    fn dirty(self) -> bool {
        self.registration.with(|r| {
            r.as_ref()
                .is_some_and(|r| !self.draft.with(|d| r.matches_draft(d)))
        })
    }
    fn saved_run(self) -> Option<Review> {
        if self.phase.get() != Phase::Idle || self.stale.get() {
            return None;
        }
        self.registration.with(|r| {
            let r = r.as_ref()?;
            if !self
                .target
                .with_value(|target| target.permits(r.session_id.as_deref()))
            {
                return None;
            }
            self.draft.with(|d| r.review(d))
        })
    }
    fn shell_base(self) -> Option<Review> {
        let review = self.saved_run()?;
        self.target
            .with_value(|target| target.session.as_ref() == Some(&review.ticket.session_id))
            .then_some(review)
    }
    fn discard_review(self) {
        if let Some(shown) = self.review.try_update(Option::take).flatten()
            && shown.shell
        {
            discard_shell_ticket(&shown.ticket);
        }
    }
    fn offers_changes(self) -> bool {
        self.registration.with(|reg| {
            reg.as_ref().is_some_and(|r| {
                r.shell_writeback
                    && self
                        .target
                        .with_value(|t| t.has_session() && t.session == r.session_id)
                    && r.profile
                        .as_ref()
                        .is_some_and(|p| r.vm_environment(&p.image).is_some())
            })
        })
    }
    fn edit_shell(self, command: Option<String>) {
        if !matches!(
            self.phase.get_untracked(),
            Phase::Idle | Phase::PreparingShell
        ) {
            return;
        }
        if self.phase.get_untracked() == Phase::PreparingShell {
            self.begin(Phase::Idle);
        }
        self.discard_review();
        if self.shell.with_untracked(Option::is_none) || command.is_none() {
            self.review_changes.set(false);
        }
        self.result.set(None);
        self.message.set(String::new());
        self.error.set(String::new());
        self.shell.set(command);
    }
    fn prepare_shell(self) {
        let Some(base) = self.shell_base() else {
            return;
        };
        let Some(command) = self.shell.get_untracked().filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let mut path = format!("{}/shell-preview", run_path(&base.ticket));
        if base.vm_label.is_some() && base.node != "local" {
            path.push_str("?ssh_vm=1");
        }
        let review_changes = self.offers_changes() && self.review_changes.get_untracked();
        let mut body = json!({"task_grant":base.ticket.task_grant,"command":command});
        if review_changes {
            body["review_changes"] = true.into();
        }
        let serial = self.begin(Phase::PreparingShell);
        spawn_local(async move {
            let response = api::send::<ShellPreview>("POST", &path, &body)
                .await
                .map(|preview| base.shell_review(preview, &command, review_changes));
            if !self.current(serial) {
                if let Ok(Some(shown)) = response {
                    discard_shell_ticket(&shown.ticket);
                }
                return;
            }
            self.phase.set(Phase::Idle);
            if self.shell_base().as_ref() != Some(&base)
                || !self
                    .shell
                    .with_untracked(|s| s.as_deref() == Some(command.as_str()))
            {
                if let Ok(Some(shown)) = response {
                    discard_shell_ticket(&shown.ticket);
                }
                self.shell.set(None);
                return;
            }
            match response {
                Ok(Some(review)) => self.review.set(Some(review)),
                Ok(None) => {
                    self.shell.set(None);
                    self.stale.set(true);
                    self.error
                        .set("命令、会话或登记范围与预览不符，请刷新后重新核对。".into());
                }
                Err(e) => {
                    if matches!(e.status, Some(404 | 409 | 410 | 412)) {
                        self.shell.set(None);
                        self.stale.set(true);
                    }
                    self.error.set(format!("临时 Shell 未取得执行预览。{e}"));
                }
            }
        });
    }
    fn refresh(self, preserve_edits: bool) {
        let keep = preserve_edits && self.dirty();
        let prior = self.registration.get_untracked();
        self.shell.set(None);
        self.review_changes.set(false);
        let mut endpoint = self.endpoint();
        if let Some(session) = self.target.with_value(|t| t.session.clone()) {
            endpoint.push_str("&session_id=");
            endpoint.push_str(&session);
        }
        let ws = self.workspace.get_value();
        let serial = self.begin(Phase::Loading);
        self.discard_review();
        self.remove.set(false);
        self.stale.set(true);
        spawn_local(async move {
            let result = api::get::<Registration>(&endpoint).await;
            if !self.current(serial) {
                return;
            }
            self.phase.set(Phase::Idle);
            match result {
                Ok(reg)
                    if reg.workspace_id == ws
                        && !reg.location_grant.is_empty()
                        && !reg.node.is_empty()
                        && !reg.path.is_empty() =>
                {
                    let changed = keep
                        && prior.as_ref().is_some_and(|old| {
                            old.location_grant != reg.location_grant
                                || old.task_grant != reg.task_grant
                        });
                    self.changed.set(changed);
                    if changed {
                        self.message.set(
                            "后台登记已变更，输入已保留。请核对位置与当前配置后再保存。".into(),
                        );
                    }
                    if !keep {
                        self.draft.set(reg.saved_draft());
                    }
                    if self.result.with_untracked(|done| {
                        done.as_ref().is_some_and(|done| {
                            done.run.location != reg.location_grant
                                || done.run.node != reg.node
                                || done.run.path != reg.path
                                || reg.task_grant.as_ref() != Some(&done.run.ticket.task_grant)
                                || done.run.review_changes
                                    && (!reg.shell_writeback
                                        || reg.vm_environment(&done.run.profile.image).is_none()
                                        || reg.session_id.as_ref()
                                            != Some(&done.run.ticket.session_id))
                        })
                    }) {
                        self.result.set(None);
                    }
                    self.registration.set(Some(reg));
                    self.stale.set(false);
                }
                Ok(_) => self
                    .error
                    .set("后台返回了不同的工作区或缺少位置授权。".into()),
                Err(e) => self.error.set(e.to_string()),
            }
        });
    }
    fn save(self, profile: Option<Profile>) {
        if !self.editable() || self.stale.get_untracked() {
            return;
        }
        let Some(reg) = self.registration.get_untracked() else {
            return;
        };
        let endpoint = self.endpoint();
        let serial = self.begin(Phase::Saving);
        self.review.set(None);
        self.remove.set(false);
        self.message.set(String::new());
        spawn_local(async move {
            let body = json!({"location_grant":reg.location_grant,"task_grant":reg.task_grant,"profile":profile});
            let result = api::send::<()>("PUT", &endpoint, &body).await;
            if !self.current(serial) {
                return;
            }
            match result {
                Ok(()) => {
                    self.message.set(
                        if profile.is_some() {
                            "测试配置已保存。"
                        } else {
                            "测试登记已移除。"
                        }
                        .into(),
                    );
                    self.refresh(false);
                }
                Err(e) => {
                    self.phase.set(Phase::Idle);
                    self.stale
                        .set(matches!(e.status, Some(404 | 409 | 410 | 412)));
                    self.error.set(format!("保存失败，输入已保留。{e}"));
                }
            }
        });
    }
    fn confirm(self) {
        let Some(shown) = self.review.get_untracked() else {
            return;
        };
        let matches = if shown.shell {
            self.shell_base().is_some_and(|base| {
                self.shell.with_untracked(|command| {
                    command.as_deref().is_some_and(|command| {
                        base.matches_shell(
                            &shown,
                            command,
                            self.offers_changes() && self.review_changes.get_untracked(),
                        )
                    })
                })
            })
        } else {
            self.shell.with_untracked(Option::is_none) && self.saved_run().as_ref() == Some(&shown)
        };
        if self.active_target.get_untracked() != self.target.get_value()
            || !matches
            || self.owned.with_value(Option::is_some)
        {
            self.discard_review();
            self.shell.set(None);
            self.stale.set(true);
            self.error
                .set("登记或会话已变更，请刷新后重新核对。".into());
            return;
        }
        let Ok(abort) = web_sys::AbortController::new() else {
            self.error
                .set("浏览器无法中断测试请求，请更新浏览器后重试。".into());
            return;
        };
        let ticket = shown.ticket.clone();
        let signal = abort.signal();
        self.owned.set_value(Some(Owned {
            ticket: ticket.clone(),
            abort,
        }));
        self.review.set(None);
        self.shell.set(None);
        self.message.set(String::new());
        self.result.set(None);
        self.stale.set(true);
        let serial = self.begin(Phase::Running);
        spawn_local(async move {
            let path = run_path(&ticket);
            let body = json!({"task_grant":ticket.task_grant,"attempt":ticket.attempt});
            let response = async {
                api::session().await?;
                let request = Request::post(&path)
                    .abort_signal(Some(&signal))
                    .json(&body)
                    .map_err(|_| api::ApiError::new("无法发送测试请求"))?;
                api::read::<Report>("POST", &path, request.send().await).await
            }
            .await;
            if !self.current(serial) {
                return;
            }
            match response {
                Ok(mut report) => {
                    self.owned.set_value(None);
                    if !report.matches_operation(shown.shell) {
                        self.phase.set(Phase::Idle);
                        self.error
                            .set("返回的结果与本次执行类型不符，请刷新状态。".into());
                        return;
                    }
                    report.check_changes(&shown);
                    let receipt = report.take_share_receipt();
                    let share = if self
                        .target
                        .with_value(|t| t.session.as_ref() == Some(&ticket.session_id))
                    {
                        receipt.map_or(Share::Local, Share::Ready)
                    } else {
                        Share::Local
                    };
                    self.result.set(Some(Finished {
                        run: shown,
                        report,
                        share,
                    }));
                    self.refresh(false);
                }
                Err(e) if e.status.is_some_and(|code| code < 500) => {
                    self.owned.set_value(None);
                    self.phase.set(Phase::Idle);
                    self.error
                        .set(format!("测试未完成。{e} 请刷新状态后再核对。"));
                }
                Err(e) => {
                    self.message.set(format!("连接中断，未收到测试结果。{e}"));
                    self.stop(false);
                }
            }
        });
    }

    fn unsaved_file(self, path: &str, before: &str) -> bool {
        self.files.dirty.with(|dirty| dirty.contains(path))
            || self
                .files
                .draft_offer
                .with(|draft| draft.as_deref() == Some(path))
            || crate::drafts::offer(
                crate::storage::load(&crate::drafts::key(&self.files.ws(), path)).as_ref(),
                before,
            )
    }
    fn can_apply(self) -> bool {
        self.editable()
            && !self.stale.get()
            && !self.dirty()
            && self.offers_changes()
            && self.active_target.get() == self.target.get_value()
            && self.result.with(|done| {
                done.as_ref().is_some_and(|done| {
                    done.run.shell
                        && done.run.review_changes
                        && self.registration.with(|reg| {
                            reg.as_ref().is_some_and(|r| {
                                r.workspace_id == done.run.workspace_id
                                    && r.node == done.run.node
                                    && r.path == done.run.path
                                    && r.location_grant == done.run.location
                                    && r.task_grant.as_ref() == Some(&done.run.ticket.task_grant)
                                    && r.session_id.as_ref() == Some(&done.run.ticket.session_id)
                            })
                        })
                })
            })
    }
    fn apply(self, receipt: &str) {
        if !self.can_apply() {
            return;
        }
        let change = self
            .result
            .try_update(|done| {
                let done = done.as_mut()?;
                let change = done
                    .report
                    .changes
                    .iter_mut()
                    .find(|c| c.receipt == receipt)?;
                if !matches!(change.status, ChangeStatus::Ready)
                    || self.unsaved_file(&change.path, &change.before)
                    || self.files.readonly(&change.path)
                {
                    return None;
                }
                change.status = ChangeStatus::Applying;
                Some((
                    done.run.ticket.clone(),
                    change.path.clone(),
                    std::mem::take(&mut change.receipt),
                ))
            })
            .flatten();
        let Some((ticket, path, receipt)) = change else {
            return;
        };
        let serial = self.begin(Phase::Applying);
        spawn_local(async move {
            let body = json!({"task_grant":ticket.task_grant,"receipt":receipt});
            let result =
                api::send::<()>("POST", &format!("{}/apply", run_path(&ticket)), &body).await;
            if result.is_ok()
                && self
                    .files
                    .open_tabs
                    .try_with_untracked(|tabs| tabs.contains(&path))
                    == Some(true)
            {
                self.files.reload(path.clone(), false);
            }
            if !self.current(serial) {
                return;
            }
            self.phase.set(Phase::Idle);
            self.result.update(|done| {
                if let Some(change) = done
                    .as_mut()
                    .and_then(|d| d.report.changes.iter_mut().find(|c| c.path == path))
                {
                    change.status = match result {
                        Ok(()) => ChangeStatus::Applied,
                        Err(e) => {
                            ChangeStatus::Failed(format!("未收到应用确认。{e} 请核对工作区文件。"))
                        }
                    };
                }
            });
        });
    }
    fn share(self) {
        if !self.editable()
            || self.stale.get_untracked()
            || self.active_target.get_untracked() != self.target.get_value()
        {
            return;
        }
        let delivery = self
            .result
            .try_update(|done| {
                let done = done.as_mut()?;
                let sid = &done.run.ticket.session_id;
                if !matches!(done.share, Share::Ready(_))
                    || !self.target.with_value(|t| t.session.as_ref() == Some(sid))
                    || !self.registration.with_untracked(|r| {
                        r.as_ref().is_some_and(|r| {
                            r.session_id.as_ref() == Some(sid)
                                && r.location_grant == done.run.location
                                && r.task_grant.as_ref() == Some(&done.run.ticket.task_grant)
                        })
                    })
                {
                    return None;
                }
                let Share::Ready(receipt) = std::mem::replace(&mut done.share, Share::Sending)
                else {
                    return None;
                };
                Some((
                    format!("{}/share", run_path(&done.run.ticket)),
                    done.run.ticket.task_grant.clone(),
                    receipt,
                ))
            })
            .flatten();
        let Some((path, grant, receipt)) = delivery else {
            return;
        };
        self.message.set(String::new());
        let serial = self.begin(Phase::Sharing);
        spawn_local(async move {
            let response = api::send::<()>(
                "POST",
                &path,
                &json!({"task_grant":grant,"receipt":receipt}),
            )
            .await;
            if !self.current(serial) {
                return;
            }
            self.phase.set(Phase::Idle);
            self.result.update(|done| {
                if let Some(done) = done {
                    done.share = if response.is_ok() {
                        Share::Sent
                    } else {
                        Share::Unconfirmed
                    };
                }
            });
            if let Err(e) = response {
                self.error
                    .set(format!("未收到原会话的发送确认。{e} 请查看会话记录。"));
            }
        });
    }

    fn stop(self, leaving: bool) {
        // Only the POST issued by this dialog can install an ownership record.
        let Some(Some(owned)) = self.owned.try_get_value() else {
            return;
        };
        if self.phase.try_get_untracked() == Some(Phase::Cancelling) {
            return;
        }
        owned.abort.abort();
        let serial = if leaving {
            let _ = self
                .serial
                .try_update(|generation| *generation = generation.wrapping_add(1));
            let _ = self.phase.try_set(Phase::Cancelling);
            let _ = self.owned.try_update_value(Option::take);
            0
        } else {
            self.begin(Phase::Cancelling)
        };
        let _ = self.stale.try_set(true);
        let ack = cancel_fetch(&owned.ticket);
        spawn_local(async move {
            let outcome = async {
                let promise = ack.map_err(|_| "浏览器未能发送取消请求。")?;
                let value = JsFuture::from(promise)
                    .await
                    .map_err(|_| "未收到后台的取消确认。")?;
                let response = value
                    .dyn_into::<web_sys::Response>()
                    .map_err(|_| "取消响应无效。")?;
                if response.ok() {
                    Ok(())
                } else {
                    Err("后台未确认此次取消，可重试取消。")
                }
            }
            .await;
            if leaving || !self.current(serial) {
                return;
            }
            match outcome {
                Ok(()) => {
                    self.owned.set_value(None);
                    self.message.set("后台已确认取消。".into());
                    self.refresh(true);
                }
                Err(message) => {
                    self.phase.set(Phase::CancelFailed);
                    self.error.set(message.into());
                }
            }
        });
    }
}

fn run_path(ticket: &Ticket) -> String {
    format!("/api/sessions/{}/workspace-test", ticket.session_id)
}

fn discard_shell_ticket(ticket: &Ticket) {
    if let Ok(request) = cancel_fetch(ticket) {
        spawn_local(async move {
            let _ = JsFuture::from(request).await;
        });
    }
}

// Dispatch synchronously, including on pagehide. keepalive allows the exact cancellation
// to outlive its initiating document. The already-issued run used the same origin/session.
fn cancel_fetch(ticket: &Ticket) -> Result<js_sys::Promise, wasm_bindgen::JsValue> {
    let headers = web_sys::Headers::new()?;
    headers.set("Content-Type", "application/json")?;
    let init = web_sys::RequestInit::new();
    init.set_method("POST");
    init.set_headers_headers(&headers);
    init.set_body(
        &json!({"task_grant":ticket.task_grant,"attempt":ticket.attempt})
            .to_string()
            .into(),
    );
    js_sys::Reflect::set(init.as_ref(), &"keepalive".into(), &true.into())?;
    Ok(window().fetch_with_str_and_init(&format!("{}/cancel", run_path(ticket)), &init))
}

fn vm_input_note(node: &str) -> String {
    if node == "local" {
        "只复制清单中的笔记本工作区文件，在离线 arm64 Linux VM 中执行。".into()
    } else {
        format!(
            "将从 SSH 主机 {node} 把清单中的文件快照传至笔记本，命令在笔记本的离线 Linux VM 中执行。来源主机需安装支持此功能的新版 Blazar 助手。"
        )
    }
}

fn writeback_note(node: &str, path: &str) -> String {
    if node == "local" {
        "点击“应用此文件”会将该文件的修改写入笔记本工作区。".into()
    } else {
        format!("点击“应用此文件”会将该文件的修改写回 SSH 主机 {node} 的工作区 {path}。")
    }
}

#[component]
pub(super) fn TestDialog(
    workspace: String,
    target: Memo<TestTarget>,
    files: Files,
    #[prop(optional_no_strip)] shell_draft: Option<ShellDraft>,
    close: Callback<()>,
) -> impl IntoView {
    let draft = StoredValue::new(shell_draft.filter(|draft| {
        draft.workspace == workspace
            && target.get_untracked().session.as_ref() == Some(&draft.session)
    }));
    let p = Panel::new(workspace, target, files);
    Effect::new(move |_| {
        if target.get() != p.target.get_value() {
            close.run(());
        }
    });
    p.refresh(false);
    Effect::new(move |_| {
        if p.phase.get() != Phase::Idle || !p.current(p.serial.get_untracked()) {
            return;
        }
        if let Some(script) = draft.try_update_value(Option::take).flatten() {
            if p.shell_base().is_some() {
                p.edit_shell(Some(script.script));
            } else {
                p.error
                    .set("此会话尚未取得可运行的测试登记，请核对工作区配置。".into());
            }
        }
    });
    let unload = window_event_listener(leptos::ev::pagehide, move |_| {
        p.discard_review();
        if p.shell.try_get_untracked().flatten().is_some()
            || p.result
                .try_with_untracked(|done| done.as_ref().is_some_and(|d| d.run.review_changes))
                == Some(true)
        {
            let _ = p.serial.try_update(|g| *g = g.wrapping_add(1));
            let _ = p.shell.try_set(None);
            let _ = p.result.try_set(None);
            let _ = p.stale.try_set(true);
            let _ = p.phase.try_set(Phase::Idle);
        }
        p.stop(true);
    });
    let restore = window_event_listener(leptos::ev::pageshow, move |event| {
        if event.persisted()
            && (p.phase.try_get_untracked() == Some(Phase::Cancelling)
                || p.stale.try_get_untracked() == Some(true))
            && p.owned.try_with_value(Option::is_none) == Some(true)
        {
            p.refresh(true);
        }
    });
    on_cleanup(move || {
        p.discard_review();
        p.stop(true);
        unload.remove();
        restore.remove();
    });
    let disabled = move || !p.editable() || p.review.with(Option::is_some) || p.remove.get();
    let save = move |_| {
        let Some(reg) = p.registration.get_untracked() else {
            return;
        };
        match p.draft.with_untracked(|draft| reg.editable_profile(draft)) {
            Ok(profile) => p.save(Some(profile)),
            Err(error) => p.error.set(error),
        }
    };
    let vm_supported = move || {
        p.registration
            .with(|r| r.as_ref().is_some_and(|r| r.vm_environments().is_some()))
    };
    let vm_selected = move || p.draft.with(|d| d.use_vm);
    let source_supported = move || {
        p.registration
            .with(|r| r.as_ref().is_some_and(|r| r.source_oci_supported))
    };
    let source_registered = move || {
        p.registration
            .with(|r| r.as_ref().is_some_and(Registration::has_source_profile))
    };
    let vm_choice = move || p.draft.with(|d| d.vm_image.clone());
    let environments = move || {
        p.registration.with(|r| {
            r.as_ref()
                .and_then(Registration::vm_environments)
                .unwrap_or_default()
                .iter()
                .filter(|env| env.selectable())
                .cloned()
                .collect::<Vec<_>>()
        })
    };
    let missing_vm = move || {
        let choice = vm_choice();
        !choice.is_empty()
            && p.registration
                .with(|r| r.as_ref().and_then(|r| r.vm_environment(&choice)).is_none())
    };
    let is_configured = move || {
        p.registration
            .with(|r| r.as_ref().is_some_and(|r| r.profile.is_some()))
    };
    let observed = move || {
        p.registration
            .with(|r| r.as_ref().and_then(|r| r.running.clone()))
    };
    view! {
        <Modal label="隔离测试" class="dlg wide" on_close=close>
            <h3>"隔离测试"</h3>
            {move || {
                p.registration
                    .get()
                    .map(|r| {
                        view! {
                            <p>
                                <strong>{r.name}</strong>
                                " · "
                                {r.node}
                                <br />
                                <code style="overflow-wrap:anywhere">{r.path}</code>
                            </p>
                        }
                    })
            }}
            <Show when=move || p.phase.get() == Phase::Loading>
                <p class="muted" role="status">
                    "正在读取测试登记…"
                </p>
            </Show>
            <Show when=move || {
                p.registration.with(Option::is_some) && p.shell.with(Option::is_none)
                    && !p.review.with(Option::is_some) && !p.remove.get()
            }>
                <Show when=move || vm_supported() || vm_selected() || !source_supported()>
                    <label class="field">
                        "执行方式"
                        <select
                            disabled=disabled
                            prop:value=move || if vm_selected() { "vm" } else { "source" }
                            on:change=move |e| {
                                p.draft.update(|d| d.use_vm = event_target_value(&e) == "vm")
                            }
                        >
                            <Show when=move || source_supported() || source_registered()>
                                <option value="source" selected=move || !vm_selected()>
                                    {move || {
                                        if source_supported() {
                                            "Linux 工作区主机 · Podman"
                                        } else {
                                            "Linux 工作区主机 · Podman（仅编辑登记）"
                                        }
                                    }}
                                </option>
                            </Show>
                            <option
                                value="vm"
                                selected=vm_selected
                                disabled=move || !vm_supported()
                            >
                                "笔记本离线 Linux VM"
                            </option>
                        </select>
                    </label>
                </Show>
                <Show when=move || !vm_selected()>
                    <Show when=source_supported>
                        <p class="muted small">
                            "此方式要求工作区主机使用 Linux 无根 Podman 并预载测试镜像。只复制清单中的工作区文件。"
                        </p>
                    </Show>
                    <Show when=move || !source_supported()>
                        <p role="status">
                            "此工作区无法在来源主机运行 Podman 测试。可以编辑或移除旧登记，也可以保留命令和文件清单，改用笔记本离线 Linux VM。"
                        </p>
                    </Show>
                    <label class="field">
                        "本地镜像 ID"
                        <input
                            class="mono"
                            disabled=disabled
                            placeholder="sha256:…"
                            prop:value=move || p.draft.with(|d| d.image.clone())
                            on:input=move |e| p.draft.update(|d| d.image = event_target_value(&e))
                        />
                    </label>
                </Show>
                <Show when=vm_selected>
                    <p class="muted small">
                        {move || {
                            p.registration.with(|r| r.as_ref().map(|r| vm_input_note(&r.node)))
                        }}
                    </p>
                    <Show when=vm_supported>
                        <label class="field">
                            "已导入的 VM 环境"
                            <select
                                disabled=move || disabled() || environments().is_empty()
                                prop:value=vm_choice
                                on:change=move |e| {
                                    p.draft.update(|d| d.vm_image = event_target_value(&e))
                                }
                            >
                                <option value="" selected=move || vm_choice().is_empty()>
                                    "请选择环境"
                                </option>
                                {move || {
                                    missing_vm()
                                        .then(|| {
                                            view! {
                                                <option value=vm_choice() disabled selected=true>
                                                    "已登记环境当前不可用"
                                                </option>
                                            }
                                        })
                                }}
                                {move || {
                                    environments()
                                        .into_iter()
                                        .map(|env| {
                                            let selected = vm_choice() == env.image;
                                            let name = env.option_label();
                                            view! {
                                                <option value=env.image selected=selected>
                                                    {name}
                                                </option>
                                            }
                                        })
                                        .collect_view()
                                }}
                            </select>
                        </label>
                        <p class="muted small">
                            "可在笔记本终端导入环境，随后刷新状态。"<br />
                            <code>
                                "blazar test-env import --kernel … --initramfs … --label …"
                            </code>
                        </p>
                    </Show>
                    <Show when=move || !vm_choice().is_empty()>
                        <p class="muted small">
                            "环境 ID "<code style="overflow-wrap:anywhere">{vm_choice}</code>
                        </p>
                    </Show>
                    <Show when=move || !vm_supported() || missing_vm()>
                        <p role="status">
                            {move || {
                                if vm_choice().is_empty() && !vm_supported() {
                                    "此笔记本当前无法使用离线 Linux VM。"
                                } else {
                                    "已登记的 VM 环境当前不可用，请核对环境并刷新状态。"
                                }
                            }}
                        </p>
                    </Show>
                </Show>
                <label class="field">
                    "程序与参数（JSON 数组）"
                    <textarea
                        class="mono"
                        rows="3"
                        disabled=disabled
                        placeholder=r#"["/usr/bin/cargo", "test", "--offline"]"#
                        prop:value=move || p.draft.with(|d| d.argv.clone())
                        on:input=move |e| p.draft.update(|d| d.argv = event_target_value(&e))
                    ></textarea>
                </label>
                <label class="field">
                    "允许复制的文件（每行一个相对路径）"
                    <textarea
                        class="mono"
                        rows="4"
                        disabled=disabled
                        placeholder="Cargo.toml
                        src/lib.rs"
                        prop:value=move || p.draft.with(|d| d.files.clone())
                        on:input=move |e| p.draft.update(|d| d.files = event_target_value(&e))
                    ></textarea>
                </label>
                <Show when=move || p.changed.get()>
                    <details>
                        <summary>"查看后台当前登记"</summary>
                        <pre style="white-space:pre-wrap;overflow-wrap:anywhere;max-height:12rem;overflow:auto">
                            {move || {
                                p.registration
                                    .with(|r| {
                                        r.as_ref()
                                            .and_then(|r| r.profile.as_ref())
                                            .and_then(|profile| {
                                                serde_json::to_string_pretty(profile).ok()
                                            })
                                            .unwrap_or_else(|| "尚未登记".into())
                                    })
                            }}
                        </pre>
                    </details>
                </Show>
                {move || {
                    observed()
                        .map(|run| {
                            view! {
                                <p class="muted small">
                                    "会话 "<code>{run.session_id}</code>
                                    " 已有隔离测试。更改登记将终止该测试。"
                                </p>
                            }
                        })
                }}
                <Show when=move || {
                    !p.stale.get() && observed().is_none()
                        && p
                            .registration
                            .with(|r| {
                                r.as_ref()
                                    .is_some_and(|r| {
                                        r.session_id.is_none()
                                            || !p
                                                .target
                                                .with_value(|t| t.permits(r.session_id.as_deref()))
                                    })
                            })
                }>
                    <p class="muted small">
                        {if p.target.with_value(|t| t.thread.is_some()) {
                            "可以先保存配置。当前对话有可用的 AMA 原生会话后，刷新状态即可核对运行。"
                        } else {
                            "可以先保存配置。此工作区有可用的 AMA 原生会话后，刷新状态即可核对运行。"
                        }}
                    </p>
                </Show>
                <div class="dlg-foot">
                    <button
                        type="button"
                        class="btn"
                        disabled=move || p.phase.get() != Phase::Idle
                        on:click=move |_| p.refresh(true)
                    >
                        "刷新状态"
                    </button>
                    <Show when=is_configured>
                        <button
                            type="button"
                            class="btn"
                            disabled=move || disabled() || p.stale.get()
                            on:click=move |_| p.remove.set(true)
                        >
                            "移除登记…"
                        </button>
                    </Show>
                    <span class="grow"></span>
                    <button
                        type="button"
                        class="btn"
                        disabled=move || disabled() || p.stale.get() || !p.dirty()
                        on:click=save
                    >
                        {move || {
                            if observed().is_some() {
                                "保存并停止现有测试"
                            } else {
                                "保存配置"
                            }
                        }}
                    </button>
                    <button
                        type="button"
                        class="btn primary"
                        disabled=move || p.saved_run().is_none()
                        on:click=move |_| {
                            p.error.set(String::new());
                            p.review.set(p.saved_run());
                        }
                    >
                        "核对并运行…"
                    </button>
                    <Show when=move || p.target.with_value(TestTarget::has_session)>
                        <button
                            type="button"
                            class="btn"
                            disabled=move || p.shell_base().is_none()
                            on:click=move |_| p.edit_shell(Some(String::new()))
                        >
                            "运行临时 Shell…"
                        </button>
                    </Show>
                </div>
            </Show>
            <Show when=move || p.shell.with(Option::is_some) && p.review.with(Option::is_none)>
                <h4>"临时 Shell"</h4>
                <p>
                    "命令在已登记的离线环境中运行，只能使用清单中的工作区文件。"
                </p>
                {move || {
                    p.registration
                        .with(|r| {
                            r.as_ref()
                                .and_then(|r| {
                                    let profile = r.profile.as_ref()?;
                                    (r.node != "local"
                                        && r.vm_environment(&profile.image).is_some())
                                        .then(|| view! { <p>{vm_input_note(&r.node)}</p> })
                                })
                        })
                }}
                <label class="field">
                    "本次 Shell 命令"
                    <textarea
                        class="mono"
                        rows="5"
                        spellcheck="false"
                        prop:value=move || p.shell.get().unwrap_or_default()
                        on:input=move |e| p.edit_shell(Some(event_target_value(&e)))
                    ></textarea>
                </label>
                <Show when=move || p.offers_changes()>
                    <label>
                        <input
                            type="checkbox"
                            prop:checked=move || p.review_changes.get()
                            on:change=move |e| {
                                p.edit_shell(p.shell.get_untracked());
                                p.review_changes.set(event_target_checked(&e));
                            }
                        />
                        "预览文件修改"
                    </label>
                    <p class="muted small">
                        {move || {
                            p.registration
                                .with(|r| r.as_ref().map(|r| writeback_note(&r.node, &r.path)))
                        }}
                    </p>
                </Show>
                <div class="dlg-foot">
                    <button type="button" class="btn" on:click=move |_| p.edit_shell(None)>
                        "返回登记配置"
                    </button>
                    <button
                        type="button"
                        class="btn primary"
                        disabled=move || {
                            p.phase.get() != Phase::Idle
                                || p.shell.with(|s| s.as_ref().is_none_or(|s| s.trim().is_empty()))
                        }
                        on:click=move |_| p.prepare_shell()
                    >
                        "核对临时命令…"
                    </button>
                </div>
            </Show>
            <Show when=move || p.remove.get()>
                <p>
                    "移除此工作区的测试配置？正在使用该配置的隔离测试也会停止。"
                </p>
                <div class="dlg-foot">
                    <button type="button" class="btn" on:click=move |_| p.remove.set(false)>
                        "返回"
                    </button>
                    <button type="button" class="btn danger" on:click=move |_| p.save(None)>
                        "确认移除登记"
                    </button>
                </div>
            </Show>
            {move || {
                p.review
                    .get()
                    .map(|r| {
                        view! {
                            <h4>
                                {if r.shell { "核对临时 Shell" } else { "核对这次执行" }}
                            </h4>
                            <p>
                                "工作区来源 "<strong>{r.node.clone()}</strong><br />
                                "工作区 "<code>{r.path.clone()}</code><br /> "执行环境 "
                                <strong>
                                    {r
                                        .vm_label
                                        .as_ref()
                                        .map_or_else(
                                            || r.node.clone(),
                                            |name| format!("笔记本离线 Linux VM · {name}"),
                                        )}
                                </strong> <br />"会话 "<code>{r.ticket.session_id}</code>
                            </p>
                            <p class="field">
                                {if r.vm_label.is_some() {
                                    "VM 环境 ID"
                                } else {
                                    "本地镜像 ID"
                                }}<code style="overflow-wrap:anywhere">{r.profile.image}</code>
                            </p>
                            {(r.vm_label.is_some() && r.node != "local")
                                .then(|| view! { <p>{vm_input_note(&r.node)}</p> })}
                            {r
                                .shell
                                .then(|| {
                                    view! {
                                        <label class="field">
                                            "将在隔离环境执行的命令"
                                            <pre style="white-space:pre-wrap;overflow-wrap:anywhere">
                                                {r.profile.argv[2].clone()}
                                            </pre>
                                        </label>
                                    }
                                })}
                            {r
                                .review_changes
                                .then(|| {
                                    view! {
                                        <p>
                                            "已选择预览文件修改，运行后逐文件确认应用。"
                                        </p>
                                    }
                                })}
                            {(r.review_changes && r.node != "local")
                                .then(|| view! { <p>{writeback_note(&r.node, &r.path)}</p> })}
                            <label class="field">
                                "将执行的程序与参数"
                                <textarea
                                    class="mono"
                                    rows="4"
                                    readonly
                                    prop:value=serde_json::to_string_pretty(&r.profile.argv)
                                        .unwrap_or_default()
                                ></textarea>
                            </label>
                            <label class="field">
                                "将复制的文件"
                                <textarea
                                    class="mono"
                                    rows="4"
                                    readonly
                                    prop:value=r.profile.files.join("\n")
                                ></textarea>
                            </label>
                            <div class="dlg-foot">
                                <button
                                    type="button"
                                    class="btn"
                                    on:click=move |_| p.discard_review()
                                >
                                    "返回修改"
                                </button>
                                <button
                                    type="button"
                                    class="btn primary"
                                    on:click=move |_| p.confirm()
                                >
                                    {if r.shell {
                                        "确认执行临时 Shell"
                                    } else {
                                        "确认执行此次测试"
                                    }}
                                </button>
                            </div>
                        }
                    })
            }}
            <Show when=move || {
                matches!(p.phase.get(), Phase::Running | Phase::Cancelling | Phase::CancelFailed)
            }>
                <p role="status">
                    {move || match p.phase.get() {
                        Phase::Running => "测试运行中，关闭窗口会取消本次测试。",
                        Phase::Cancelling => "正在取消本次测试…",
                        _ => "等待确认取消。",
                    }}
                </p>
                <button
                    type="button"
                    class="btn"
                    disabled=move || p.phase.get() == Phase::Cancelling
                    on:click=move |_| p.stop(false)
                >
                    {move || {
                        if p.phase.get() == Phase::CancelFailed {
                            "重试取消"
                        } else {
                            "取消本次测试"
                        }
                    }}
                </button>
            </Show>
            {move || {
                p.result
                    .get()
                    .map(|finished| {
                        let report = finished.report;
                        let sid = finished.run.ticket.session_id.clone();
                        let writeback = writeback_note(&finished.run.node, &finished.run.path);
                        view! {
                            <section aria-label="测试结果">
                                <h4>
                                    {format!(
                                        "{} · 退出码 {}",
                                        if finished.run.shell {
                                            "临时 Shell 结果"
                                        } else {
                                            "测试结果"
                                        },
                                        report.exit_code,
                                    )}
                                </h4>
                                <p class="muted small">
                                    {finished.run.node}" · "<code>{finished.run.path}</code>
                                    " · 会话 "<code>{finished.run.ticket.session_id}</code>
                                </p>
                                {finished
                                    .run
                                    .vm_label
                                    .map(|name| {
                                        view! {
                                            <p class="muted small">
                                                {format!(
                                                    "执行环境 · 笔记本离线 Linux VM · {name} ",
                                                )}
                                                <code style="overflow-wrap:anywhere">
                                                    {finished.run.profile.image}
                                                </code>
                                            </p>
                                        }
                                    })}
                                {(!report.stdout.is_empty())
                                    .then(|| {
                                        view! {
                                            <details open>
                                                <summary>"标准输出"</summary>
                                                <pre style="white-space:pre-wrap;overflow-wrap:anywhere;max-height:14rem;overflow:auto">
                                                    {report.stdout}
                                                </pre>
                                            </details>
                                        }
                                    })}
                                {(!report.stderr.is_empty())
                                    .then(|| {
                                        view! {
                                            <details open>
                                                <summary>"标准错误"</summary>
                                                <pre style="white-space:pre-wrap;overflow-wrap:anywhere;max-height:14rem;overflow:auto">
                                                    {report.stderr}
                                                </pre>
                                            </details>
                                        }
                                    })}
                                {report
                                    .truncated
                                    .then(|| {
                                        view! {
                                            <p class="muted small">
                                                "输出已达上限，仅显示已保留的部分。"
                                            </p>
                                        }
                                    })}
                                {finished
                                    .run
                                    .review_changes
                                    .then(|| {
                                        view! {
                                            <section aria-label="文件修改预览">
                                                <h4>"文件修改预览"</h4>
                                                <p>{writeback}</p>
                                                {report
                                                    .changes_notice
                                                    .as_ref()
                                                    .map(|notice| {
                                                        view! { <p role="status">{notice.clone()}</p> }
                                                    })}
                                                {(report.changes.is_empty()
                                                    && report.changes_notice.is_none())
                                                    .then(|| {
                                                        view! {
                                                            <p class="muted small">
                                                                "没有可应用的文件修改。"
                                                            </p>
                                                        }
                                                    })}
                                                {report
                                                    .changes
                                                    .into_iter()
                                                    .map(|c| {
                                                        let path = c.path.clone();
                                                        let dirty_path = path.clone();
                                                        let original = c.before.clone();
                                                        let unsaved = Memo::new(move |_| {
                                                            p.unsaved_file(&dirty_path, &original)
                                                        });
                                                        let before_summary = model::text_summary(&c.before);
                                                        let after_summary = model::text_summary(&c.after);
                                                        let escaped_before = model::escaped_text(&c.before);
                                                        let escaped_after = model::escaped_text(&c.after);
                                                        view! {
                                                            <details open>
                                                                <summary>
                                                                    <code>{c.path}</code>
                                                                </summary>
                                                                <p>"修改前 · "{before_summary}</p>
                                                                <pre class="shell-file-text">{c.before}</pre>
                                                                <p>"修改后 · "{after_summary}</p>
                                                                <pre class="shell-file-text">{c.after}</pre>
                                                                <details>
                                                                    <summary>
                                                                        "查看转义文本（含空白和控制字符）"
                                                                    </summary>
                                                                    <p>"修改前"</p>
                                                                    <pre class="shell-file-text">{escaped_before}</pre>
                                                                    <p>"修改后"</p>
                                                                    <pre class="shell-file-text">{escaped_after}</pre>
                                                                </details>
                                                                {match c.status {
                                                                    ChangeStatus::Ready => {
                                                                        view! {
                                                                            <Show when=move || unsaved.get()>
                                                                                <p role="status">
                                                                                    "编辑器有未保存的修改，请先处理草稿。"
                                                                                </p>
                                                                            </Show>
                                                                            <button
                                                                                class="btn"
                                                                                type="button"
                                                                                disabled=move || {
                                                                                    !p.can_apply() || unsaved.get() || p.files.readonly(&path)
                                                                                }
                                                                                on:click=move |_| p.apply(&c.receipt)
                                                                            >
                                                                                "应用此文件"
                                                                            </button>
                                                                        }
                                                                            .into_any()
                                                                    }
                                                                    ChangeStatus::Applying => {
                                                                        view! { <p role="status">"正在应用…"</p> }.into_any()
                                                                    }
                                                                    ChangeStatus::Applied => {
                                                                        view! { <p role="status">"已应用到工作区。"</p> }
                                                                            .into_any()
                                                                    }
                                                                    ChangeStatus::Failed(reason) => {
                                                                        view! { <p role="alert">{reason}</p> }.into_any()
                                                                    }
                                                                }}
                                                            </details>
                                                        }
                                                    })
                                                    .collect_view()}
                                            </section>
                                        }
                                    })}
                                {(!matches!(finished.share, Share::Local))
                                    .then(|| {
                                        view! {
                                            <section aria-label="发回原会话的内容">
                                                <h4>"发回原会话的内容"</h4>
                                                <pre style="white-space:pre-wrap;overflow-wrap:anywhere;max-height:14rem;overflow:auto">
                                                    {report.share_preview}
                                                </pre>
                                                {match finished.share {
                                                    Share::Ready(_) => {
                                                        view! {
                                                            <button
                                                                class="btn"
                                                                type="button"
                                                                disabled=move || {
                                                                    p.phase.get() != Phase::Idle || p.stale.get()
                                                                        || !p
                                                                            .registration
                                                                            .with(|r| {
                                                                                r.as_ref()
                                                                                    .is_some_and(|r| r.session_id.as_ref() == Some(&sid))
                                                                            })
                                                                }
                                                                on:click=move |_| p.share()
                                                            >
                                                                "将以上内容发回原会话"
                                                            </button>
                                                        }
                                                            .into_any()
                                                    }
                                                    Share::Sending => {
                                                        view! { <p role="status">"正在发送…"</p> }.into_any()
                                                    }
                                                    Share::Sent => {
                                                        view! { <p role="status">"已发回原会话。"</p> }
                                                            .into_any()
                                                    }
                                                    Share::Unconfirmed | Share::Local => ().into_any(),
                                                }}
                                            </section>
                                        }
                                    })}
                            </section>
                        }
                    })
            }}
            <Show when=move || !p.message.with(String::is_empty)>
                <p role="status">{move || p.message.get()}</p>
            </Show>
            <Show when=move || !p.error.with(String::is_empty)>
                <p role="alert" class="ui-error">
                    {move || p.error.get()}
                </p>
            </Show>
            <div class="dlg-foot">
                <Show when=move || {
                    p.phase.get() == Phase::Idle && p.registration.with(Option::is_none)
                }>
                    <button type="button" class="btn" on:click=move |_| p.refresh(true)>
                        "重新加载"
                    </button>
                </Show>
                <span class="grow"></span>
                <button type="button" class="btn" on:click=move |_| close.run(())>
                    "关闭"
                </button>
            </div>
        </Modal>
    }
}
