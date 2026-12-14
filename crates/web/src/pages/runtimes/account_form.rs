use leptos::prelude::*;
use leptos::task::spawn_local;
use serde_json::json;

use crate::api::{self, Account, EndpointPreset};
use crate::components::modal::Modal;
use crate::components::status::InlineError;
use crate::components::toast::toast;

use super::accounts::plan_label;
use super::{Form, login, patch};

#[component]
pub(super) fn AccountForm(
    f: Form,
    provider: String,
    #[prop(optional)] presets: Vec<EndpointPreset>,
    /// The Hub's AMA roster; the machine choices for a Claude account.
    ama_nodes: Vec<String>,
    on_close: impl Fn() + Copy + Send + Sync + 'static,
    on_saved: Callback<()>,
) -> impl IntoView {
    let gate = RwSignal::new(crate::action_gate::ActionGate::default());
    let form_error = RwSignal::new(None::<String>);
    let name = RwSignal::new(String::new());
    let enrolled = match &f {
        Form::NativeEnrollment(a) => Some(a),
        _ => None,
    };
    let source = RwSignal::new(
        enrolled
            .and_then(|a| a.egress_node.clone())
            .unwrap_or_default(),
    );
    let directory = RwSignal::new(
        enrolled
            .and_then(|a| a.native_config_dir.clone())
            .unwrap_or_default(),
    );
    let adding_claude = matches!(&f, Form::Add) && provider == "claude";
    let local_form = adding_claude || matches!(&f, Form::NativeEnrollment(_));
    let allowed = RwSignal::new(!local_form);
    if local_form {
        spawn_local(async move {
            allowed.try_set(crate::desktop::local_account_edits().await);
        });
    }
    let plan = RwSignal::new(match &f {
        Form::Plan(a) => a.plan.clone().unwrap_or_default(),
        _ => String::new(),
    });
    let _ = presets;
    let busy = move || gate.read().busy("form");
    let close = move || {
        if !busy() {
            on_close();
        }
    };
    let f2 = f.clone();
    let p2 = provider.clone();
    let roster = StoredValue::new(ama_nodes);
    let submit = move || {
        if !gate.write().begin("form") {
            return;
        }
        form_error.set(None);
        let f = f2.clone();
        let provider = p2.clone();
        spawn_local(async move {
            let mut saved = false;
            let r: Result<(), api::ApiError> = async {
                if !allowed.get_untracked() { return Ok(()); }
                match &f {
                    Form::Add if adding_claude => {
                        let _: Account = api::send("POST","/api/accounts",&json!({
                            "provider":"claude","label":name.get_untracked(),"egress_node":source.get_untracked(),
                            "native_config_dir":directory.get_untracked()
                        })).await?;
                        saved = true;
                    }
                    Form::Add => {
                        let label = name.get_untracked().trim().to_owned();
                        if label.is_empty() { form_error.set(Some("请输入账号名称".into())); return Ok(()); }
                        let a: Account = api::send("POST", "/api/accounts", &json!({ "provider": provider, "label": label })).await?;
                        saved = true;
                        login(&a);
                    }
                    Form::Token(_) => return Ok(()),
                    Form::NativeEnrollment(a) => {
                        let node = source.get_untracked();
                        if !roster.with_value(|nodes| nodes.contains(&node)) {
                            form_error.set(Some("请选择此账号原来的 AMA".into()));
                            return Ok(());
                        }
                        let path = directory.get_untracked();
                        if !path.starts_with('/') || path[1..].split('/').any(|s| matches!(s, "" | "." | "..")) || path.chars().any(char::is_control) {
                            form_error.set(Some("请输入 AMA 上现有 CLI 配置目录的绝对路径".into()));
                            return Ok(());
                        }
                        patch(a, json!({ "egress_node": node, "native_config_dir": path })).await?;
                        saved = true;
                        toast(format!("「{}」已登记，将在绑定的 AMA 上运行", a.label));
                    }
                    Form::Plan(a) => {
                        patch(a, json!({ "plan": plan.get_untracked() })).await?;
                        saved = true;
                    }
                }
                Ok(())
            }.await;
            let mut completed = false;
            let _ = gate.try_update(|g| completed = g.complete("form", r.is_ok() && saved));
            if let Err(e) = r {
                let _ = form_error.try_set(Some(crate::vocab::lead("保存失败", e.explained()).0));
            }
            if completed {
                on_saved.run(());
                on_close();
            }
        });
    };
    let title = match &f {
        Form::Add if adding_claude => "登记 AMA 上的 Claude 账号",
        Form::Add => "添加账号",
        Form::NativeEnrollment(_) => "登记远端账号",
        Form::Token(a) if a.can_verify => "更换令牌后重新验证",
        Form::Token(_) => "凭据由 AMA 管理",
        Form::Plan(_) => "订阅类型",
    };
    // The token dialog saves nothing; for an AMA account its action is the
    // verification below.
    let verifiable = match &f {
        Form::Token(a) => a.can_verify.then(|| a.clone()),
        _ => None,
    };
    let readonly = matches!(f, Form::Token(_));
    let verdict = RwSignal::new(None::<api::Verdict>);
    let verify = {
        let target = verifiable.clone();
        move || {
            let Some(a) = target.clone() else { return };
            if !gate.write().begin("form") {
                return;
            }
            form_error.set(None);
            spawn_local(async move {
                let r = api::verify_account(&a.id).await;
                let ok = r.is_ok();
                match r {
                    Ok(r) => {
                        let _ = verdict.try_set(Some(r.verdict));
                    }
                    Err(e) => {
                        let _ = form_error
                            .try_set(Some(crate::vocab::lead("没能发起验证", e.explained()).0));
                    }
                }
                let _ = gate.try_update(|g| {
                    g.complete("form", false);
                });
                if ok {
                    on_saved.run(());
                }
            });
        }
    };
    let body = match f {
        Form::Token(a) if a.can_verify => {
            let place = a
                .route
                .clone()
                .or_else(|| a.egress_node.clone())
                .unwrap_or_else(|| "绑定的 AMA".into());
            let label = a.label.clone();
            view! {
                <p>
                    {format!(
                        "「{}」的令牌保存在 AMA 上（{place}），Blazar 不保存、也不会改动它。",
                        a.label,
                    )}
                </p>
                <p class="muted small">
                    "在那台 AMA 上换好令牌后，点「重新验证」：Blazar 经这台 AMA 发一次不耗额度的认证请求，只看结果，不改令牌。"
                </p>
                {move || {
                    verdict
                        .get()
                        .map(|v| {
                            let tone = if v.outcome == "ok" { "other" } else { "attention" };
                            let line = super::verify_view::result_line(
                                &label,
                                &v.outcome,
                                &v.detail,
                            );
                            view! {
                                <p class="status" data-tone=tone role="status">
                                    {line}
                                </p>
                            }
                        })
                }}
            }
            .into_any()
        }
        Form::Token(_) => view! { <p>"请在账号绑定的 AMA 上管理凭据。"</p> }.into_any(),
        Form::Add | Form::NativeEnrollment(_) => view! {
            {matches!(f, Form::Add)
                .then(|| {
                    view! {
                        <label class="field">
                            "账号名称"
                            <input on:input=move |e| name.set(event_target_value(&e)) />
                        </label>
                    }
                })}
            {local_form
                .then(|| {
                    view! {
                        <label class="field">
                            "账号所在的 AMA"
                            <select
                                prop:value=move || source.get()
                                on:change=move |e| source.set(event_target_value(&e))
                            >
                                <option value="">"请选择"</option>
                                {roster
                                    .get_value()
                                    .into_iter()
                                    .map(|node| view! { <option>{node}</option> })
                                    .collect_view()}
                            </select>
                        </label>
                        <label class="field">
                            "远端 Claude 配置目录"
                            <input
                                placeholder="/root/.claude"
                                prop:value=move || directory.get()
                                on:input=move |e| directory.set(event_target_value(&e))
                            />
                        </label>
                    }
                })}
        }
        .into_any(),
        Form::Plan(_) => view! {
            <label class="field">
                "订阅类型"
                <select
                    data-modal-initial-focus=""
                    disabled=busy
                    on:change=move |e| plan.set(event_target_value(&e))
                >
                    <option value="" selected=move || plan.get().is_empty()>
                        "不标"
                    </option>
                    {["pro", "max5x", "max20x", "team", "enterprise"]
                        .into_iter()
                        .map(|x| {
                            view! {
                                <option value=x selected=move || plan.get() == x>
                                    {plan_label(x)}
                                </option>
                            }
                        })
                        .collect_view()}
                </select>
            </label>
            <div class="muted small">
                "只用于展示；能用哪些模型以实际运行结果为准。"
            </div>
        }
        .into_any(),
    };
    view! {
        <Modal label=title.clone() on_close=Callback::new(move |_| close())>
            <h3>{title}</h3>
            {body}
            {move || form_error.get().map(|message| view! { <InlineError message /> })}
            <div class="dlg-foot">
                <button class="btn" disabled=busy on:click=move |_| close()>
                    "关闭"
                </button>
                <button
                    class="btn primary"
                    hidden=readonly
                    disabled=move || busy() || !allowed.get()
                    on:click=move |_| submit()
                >
                    "保存"
                </button>
                {verifiable
                    .is_some()
                    .then(|| {
                        view! {
                            <button class="btn primary" disabled=busy on:click=move |_| verify()>
                                {move || if busy() { "正在验证…" } else { "重新验证" }}
                            </button>
                        }
                    })}
            </div>
        </Modal>
    }
}
