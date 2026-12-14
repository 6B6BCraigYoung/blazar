mod composer;
mod dock;
mod log;
pub mod model_source;
mod offline;
pub mod queue_notes;
mod shell_block;
pub mod state;
mod threads;
mod turns;

use leptos::prelude::*;

use wasm_bindgen::JsCast;

use crate::realtime::use_bus;

use composer::Composer;
pub use dock::Dock;
use log::{Log, Starters};
pub use state::Chat;
pub(crate) use threads::CHEVRON;
pub use threads::ThreadPicker;

#[component]
pub fn ChatPane(
    chat: Chat,
    tree_files: Signal<Vec<String>>,
    draft: RwSignal<Option<String>>,
    mention: RwSignal<Option<String>>,
    #[prop(optional)] thread: Option<Signal<Option<String>>>,
    #[prop(optional)] ready: Option<RwSignal<bool>>,
) -> impl IntoView {
    let bus = use_bus();
    chat.wire(bus);
    let query = leptos_router::hooks::use_query_map();
    let requested = thread.unwrap_or_else(|| {
        Signal::derive(move || query.read().get("thread").filter(|s| !s.is_empty()))
    });
    let ready = ready.unwrap_or_else(|| RwSignal::new(false));
    chat.init(requested, ready);
    Effect::new(move |_| {
        let target = requested.get();
        if ready.get()
            && let Some(id) = target
        {
            if chat.view.get_untracked().as_ref() != Some(&id) {
                chat.activate(Some(id));
            }
            chat.show_aux.run(());
        }
    });
    chat.load_catalogs();
    Effect::new(move |prev: Option<Option<String>>| {
        let view = chat.view.get();
        if prev.as_ref().is_some_and(|p| *p != view) {
            chat.fresh_pick.set(std::collections::HashMap::new());
        }
        if ready.get() {
            chat.load_choices();
        }
        view
    });
    let keys = window_event_listener(leptos::ev::keydown, move |e| {
        match crate::shortcuts::action(&e) {
            Some("newchat") => {
                chat.new_chat();
                chat.show_aux.run(());
            }
            Some("prevchat") => threads::cycle(chat, -1),
            Some("nextchat") => threads::cycle(chat, 1),
            _ => return,
        }
        e.prevent_default();
    });
    let menu = crate::shortcuts::on_menu(move |id| match id {
        "act:newchat" => {
            chat.new_chat();
            chat.show_aux.run(());
        }
        "act:prevchat" => threads::cycle(chat, -1),
        "act:nextchat" => threads::cycle(chat, 1),
        _ => {}
    });
    on_cleanup(move || {
        keys.remove();
        menu.remove();
    });
    Effect::new(move |previous: Option<Option<String>>| {
        let profile = query.read().get("agent").filter(|id| !id.is_empty());
        let fresh = query.read().get("new").as_deref() == Some("1");
        if !ready.get() {
            return None;
        }
        if fresh && profile.is_some() && previous.as_ref() != Some(&profile) {
            chat.new_chat();
            chat.set_agent(format!("p:{}", profile.as_deref().unwrap_or_default()));
            chat.show_aux.run(());
        }
        profile
    });
    Effect::new(move |_| {
        if let Some(text) = draft.get() {
            draft.set(None);
            chat.new_chat();
            chat.prompt.set(text);
            chat.show_aux.run(());
            crate::components::toast::toast(
                "Draft added to a new conversation. Pick an agent and send.",
            );
        }
    });

    Effect::new(move |_| {
        if let Some(path) = mention.get() {
            mention.set(None);
            chat.prompt.update(|p| {
                if !p.is_empty() && !p.ends_with(char::is_whitespace) {
                    p.push(' ');
                }
                p.push('@');
                p.push_str(&path);
                p.push(' ');
            });
            request_animation_frame(|| {
                if let Ok(Some(el)) = document().query_selector(".cc-box .prompt")
                    && let Ok(el) = el.dyn_into::<web_sys::HtmlElement>()
                {
                    let _ = el.focus();
                }
            });
        }
    });

    let tick = RwSignal::new(0u32);
    let iv = StoredValue::new_local(None::<gloo_timers::callback::Interval>);
    Effect::new(move |_| {
        if chat.running.get() {
            if iv.with_value(Option::is_none) {
                iv.set_value(Some(gloo_timers::callback::Interval::new(120, move || {
                    tick.try_update(|t| *t = t.wrapping_add(1));
                })));
            }
        } else {
            iv.set_value(None);
        }
    });
    on_cleanup(move || iv.set_value(None));

    let log_h = RwSignal::new(0.0f64);
    let blank = Memo::new(move |_| log::blank(chat));
    view! {
        <div class="chat-body" data-blank=move || blank.get().to_string()>
            <super::children::ActiveBelow id=chat.ws_id() />
            <super::children::ChildrenPanel id=chat.ws_id() />
            <Log chat tick log_h />
            <crate::pages::inbox::ThreadDecisions thread=chat.view.into() />
            <Composer chat tree_files log_h />
            <Starters chat blank />
        </div>
    }
}
