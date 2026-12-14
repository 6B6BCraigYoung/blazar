//! 输入框底栏放不下时逐级折叠文字（`data-fit` 0..=5，CSS 按档位隐藏）。
//!
//! 每次读 scrollWidth 都会逼浏览器同步重排，长对话里一次重排就要把整页文字重新整形。
//! 所以这里只在真正可能改变结果时才测：底栏宽度变了，或者按钮和文字的组成变了
//! （只是数字在跳的计数、计时不算）；测的时候从当前档位起步，通常一两次读就定下来。

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

#[path = "fit_level.rs"]
mod level;
use level::settle;

fn crowded(bar: &web_sys::Element) -> bool {
    if bar.scroll_width() > bar.client_width() {
        return true;
    }
    let Ok(parts) = bar.query_selector_all(".cb-btn, .cb-tx") else {
        return false;
    };
    (0..parts.length())
        .filter_map(|i| parts.item(i)?.dyn_into::<web_sys::Element>().ok())
        .any(|e| e.client_width() > 0 && e.scroll_width() > e.client_width() + 1)
}

fn set_level(bar: &web_sys::Element, level: u8) {
    let v = level.to_string();
    if bar.get_attribute("data-fit").as_deref() != Some(v.as_str()) {
        let _ = bar.set_attribute("data-fit", &v);
    }
}

fn fit(bar: &web_sys::Element, from: u8) -> u8 {
    let level = settle(from, |l| {
        set_level(bar, l);
        crowded(bar)
    });
    set_level(bar, level);
    level
}

/// 底栏里决定宽度的东西：有哪些按钮、每段写的什么。只读 DOM 不读布局，不会触发重排。
/// 数字一律记成 0，计数、计时从 12 走到 13 这类刷新不会引起重测；位数变了才算。
fn shape(bar: &web_sys::Element) -> String {
    let Ok(parts) = bar.query_selector_all(".cb-btn, .cb-tx, .muted") else {
        return String::new();
    };
    let mut out = String::new();
    for i in 0..parts.length() {
        let Some(e) = parts
            .item(i)
            .and_then(|n| n.dyn_into::<web_sys::Element>().ok())
        else {
            continue;
        };
        out.push_str(&e.class_name());
        out.push(':');
        out.extend(
            e.text_content()
                .unwrap_or_default()
                .chars()
                .map(|c| if c.is_ascii_digit() { '0' } else { c }),
        );
        out.push('\u{1f}');
    }
    out
}

/// 登记底栏和其中每个按钮。重新 observe 会立刻补报一次尺寸，宽度和 shape 都没变时什么也不做。
fn observe_all(ro: &web_sys::ResizeObserver, bar: &web_sys::Element) {
    ro.disconnect();
    ro.observe(bar);
    let Ok(items) = bar.query_selector_all(".cb-btn") else {
        return;
    };
    for i in 0..items.length() {
        if let Some(e) = items
            .item(i)
            .and_then(|n| n.dyn_into::<web_sys::Element>().ok())
        {
            ro.observe(&e);
        }
    }
}

#[derive(Default)]
struct State {
    level: Cell<u8>,
    width: Cell<f64>,
    shape: RefCell<String>,
    queued: Cell<bool>,
}

pub fn keep_fitting(bar: NodeRef<html::Div>) {
    let state = Rc::new(State::default());

    // The frame can land after the composer is gone (leaving the console while its bar is
    // still updating), so the node is read with `try_`.
    let run = {
        let state = state.clone();
        move || {
            state.queued.set(false);
            if let Some(el) = bar.try_get_untracked().flatten() {
                state.shape.replace(shape(&el));
                state.level.set(fit(&el, state.level.get()));
            }
        }
    };
    let schedule = {
        let state = state.clone();
        let run = Rc::new(run);
        move || {
            if !state.queued.replace(true) {
                let run = run.clone();
                request_animation_frame(move || run());
            }
        }
    };
    let schedule = Rc::new(schedule);

    // 底栏只观察两样东西，都不需要逐字监听文字（characterData）：
    // - 底栏自己的宽度：没变就不测。底栏折叠时高度会变，ResizeObserver 也会报，不能拿它当重测信号。
    // - 每个按钮的尺寸：标签文字变了（换模型、换智能体），按钮会变宽变窄；
    //   再用 shape 过滤掉只是数字在跳、或者折叠本身引起的尺寸变化。
    // 按钮增删靠 MutationObserver 的 childList，增删后重新登记要观察的按钮。
    let observer = Rc::new(RefCell::new(None::<web_sys::ResizeObserver>));
    let on_resize = {
        let state = state.clone();
        let schedule = schedule.clone();
        Closure::<dyn Fn(js_sys::Array)>::new(move |entries: js_sys::Array| {
            let Some(el) = bar.try_get_untracked().flatten() else {
                return;
            };
            let mut items_moved = false;
            let mut width = None;
            for e in entries
                .iter()
                .filter_map(|e| e.dyn_into::<web_sys::ResizeObserverEntry>().ok())
            {
                if e.target().is_same_node(Some(&el)) {
                    width = Some(e.content_rect().width());
                } else {
                    items_moved = true;
                }
            }
            if let Some(w) = width
                && (w - state.width.get()).abs() >= 0.5
            {
                state.width.set(w);
                schedule();
            } else if items_moved && *state.shape.borrow() != shape(&el) {
                schedule();
            }
        })
    };
    let on_mutate = {
        let state = state.clone();
        let schedule = schedule.clone();
        let observer = observer.clone();
        Closure::<dyn Fn()>::new(move || {
            let Some(el) = bar.try_get_untracked().flatten() else {
                return;
            };
            if let Some(ro) = observer.borrow().as_ref() {
                observe_all(ro, &el);
            }
            if *state.shape.borrow() != shape(&el) {
                schedule();
            }
        })
    };
    let resize = web_sys::ResizeObserver::new(on_resize.as_ref().unchecked_ref()).ok();
    observer.replace(resize);
    let mutate = web_sys::MutationObserver::new(on_mutate.as_ref().unchecked_ref()).ok();
    let held = StoredValue::new_local((observer, mutate, on_resize, on_mutate));
    bar.on_load(move |el| {
        held.with_value(|(observer, mutate, _, _)| {
            if let Some(ro) = observer.borrow().as_ref() {
                observe_all(ro, &el);
            }
            if let Some(mo) = mutate {
                let init = web_sys::MutationObserverInit::new();
                init.set_child_list(true);
                init.set_subtree(true);
                let _ = mo.observe_with_options(&el, &init);
            }
        });
        schedule();
    });
    on_cleanup(move || {
        held.with_value(|(observer, mutate, _, _)| {
            if let Some(ro) = observer.borrow().as_ref() {
                ro.disconnect();
            }
            if let Some(mo) = mutate {
                mo.disconnect();
            }
        });
    });
}
