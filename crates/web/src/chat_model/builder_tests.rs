use super::*;
use serde_json::json;

use crate::chat_model::{
    Body, Step, always_rule, approval_choices, approval_title, first_open, step_sig,
};

fn row(sid: &str, seq: u64, ts: i64, kind: Value) -> Row {
    Row {
        session_id: sid.into(),
        seq,
        ts,
        parent: None,
        rewound: false,
        elided: false,
        kind: serde_json::from_value(kind).unwrap(),
    }
}

#[test]
fn folds_intermediate_steps_and_pairs_results() {
    let rows = vec![
        row("s", 1, 1000, json!({"type":"user_message","text":"修一下"})),
        row("s", 2, 2000, json!({"type":"thinking","text":"想想"})),
        row(
            "s",
            3,
            3000,
            json!({"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls -la","description":"列目录"}}),
        ),
        row(
            "s",
            4,
            3500,
            json!({"type":"tool_result","id":"t1","ok":true,"content":"a\nb\nc\nd\ne\nf"}),
        ),
        row(
            "s",
            5,
            4000,
            json!({"type":"assistant_message","text":"好了"}),
        ),
        row(
            "s",
            6,
            4100,
            json!({"type":"token_usage","input":10,"output":5,"cost_usd":0.12}),
        ),
        row(
            "s",
            7,
            4200,
            json!({"type":"finished","status":"success","text":"好了"}),
        ),
    ];
    let t = build(&rows, "/w", false);
    assert_eq!(t.items.len(), 3, "{:#?}", t.items);
    assert!(matches!(&t.items[0].body, Body::User { first: true, .. }));
    let Body::Fold(f) = &t.items[1].body else {
        panic!()
    };
    assert!(matches!(&f.steps[0], Step::Thinking { secs: 1, .. }));
    let Step::Tool(tool) = &f.steps[1] else {
        panic!()
    };
    assert_eq!(
        (tool.label.as_str(), tool.arg.as_str(), tool.state),
        ("Bash", "ls -la", St::Ok)
    );
    assert_eq!(tool.ms, Some(500));
    assert_eq!(
        tool.result.as_ref().map(|r| (r.shown.as_str(), r.more)),
        Some(("Success · 0.5s", 6))
    );
    assert!(
        matches!(&t.items[2].body, Body::Assistant { .. }),
        "最终文本和上一条回答一样，不重复"
    );
}

#[test]
fn fleet_calls_name_the_child_and_summarise_the_result() {
    let rows = vec![
        row("s", 1, 0, json!({"type":"user_message","text":"派活"})),
        row(
            "s",
            2,
            1000,
            json!({"type":"tool_use","id":"t1","name":"mcp__blazar-fleet__send_prompt",
                "input":{"workspace_id":"w1","text":"\n  run the third pass\nthen report"}}),
        ),
        row(
            "s",
            3,
            1500,
            json!({"type":"tool_result","id":"t1","ok":true,"content":"{\"session_id\":\"x\"}"}),
        ),
        row(
            "s",
            4,
            2000,
            json!({"type":"tool_use","id":"t2","name":"mcp__blazar-fleet__wait_workspace",
                "input":{"workspace_id":"w1"}}),
        ),
        row(
            "s",
            5,
            2500,
            json!({"type":"tool_result","id":"t2","ok":true,
                "content":"{\"reached\":true,\"activity\":\"completed\",\"last_reply\":\"loss 0.82\"}"}),
        ),
        row(
            "s",
            6,
            3000,
            json!({"type":"assistant_message","text":"好了"}),
        ),
    ];
    let t = build(&rows, "/w", false);
    let Body::Fold(f) = &t.items[1].body else {
        panic!("{:#?}", t.items)
    };
    let tools: Vec<&Tool> = f
        .steps
        .iter()
        .filter_map(|s| match s {
            Step::Tool(t) => Some(t.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        (
            tools[0].label.as_str(),
            tools[0].tail.as_str(),
            tools[0].arg.as_str()
        ),
        ("Prompt", "", "run the third pass")
    );
    assert!(
        matches!(&tools[0].extra, Extra::Dispatch { ws, text } if ws == "w1" && text.starts_with("run the third pass")),
        "{:?}",
        tools[0].extra
    );
    assert_eq!(
        tools[0].result.as_ref().map(|r| r.shown.as_str()),
        Some("Dispatched")
    );
    let raw = tools[0].raw.as_deref().unwrap_or_default();
    assert!(
        raw.starts_with("Input\n{")
            && raw.contains("\"workspace_id\": \"w1\"")
            && raw.contains("\nOutput\n{\n  \"session_id\": \"x\"\n}"),
        "{raw}"
    );
    assert_eq!(
        (tools[1].label.as_str(), tools[1].tail.as_str()),
        ("Wait for", "")
    );
    assert_eq!(tools[1].extra, Extra::Fleet("w1".into()));
    assert_eq!(
        tools[1].result.as_ref().map(|r| r.shown.as_str()),
        Some("Finished\nloss 0.82")
    );
}

#[test]
fn live_fold_and_pending_approval() {
    let rows = vec![
        row("s", 1, 0, json!({"type":"user_message","text":"x"})),
        row(
            "s",
            2,
            0,
            json!({"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/w/src/a.rs","old_string":"a","new_string":"b"}}),
        ),
        row(
            "s",
            3,
            0,
            json!({"type":"approval","id":"01a0fa80-9ab8-7320-bd31-48d9174e2bcd","request":{"tool_name":"Edit","input":{"file_path":"/w/src/a.rs"}}}),
        ),
    ];
    let t = build(&rows, "/w", true);
    let Body::Fold(f) = &t.items[1].body else {
        panic!()
    };
    assert!(f.live);
    assert_eq!(t.pending.len(), 1);
    assert_eq!(
        approval_title(&t.pending[0].request, "/w", None),
        "Allow edits to src/a.rs?"
    );
    let Step::Tool(tool) = &f.steps[0] else {
        panic!()
    };
    assert_eq!(
        tool.extra,
        Extra::Diff {
            rows: vec![('-', "a".into()), ('+', "b".into())],
            more: 0,
            added: 1,
            removed: 1,
            start: None,
        }
    );

    let mut rows2 = rows.clone();
    rows2.push(row("s", 4, 0, json!({"type":"approval_resolved","id":"01a0fa80-9ab8-7320-bd31-48d9174e2bcd","decision":{"kind":"allow"}})));
    let t2 = build(&rows2, "/w", true);
    assert!(t2.pending.is_empty());
    let Body::Fold(f2) = &t2.items[1].body else {
        panic!()
    };
    assert!(matches!(&f2.steps[1], Step::Note(n) if n == "Allowed · Edit"));
    assert_ne!(t.items[1].sig, t2.items[1].sig, "内容变了签名要变");
    assert_eq!(t.items[0].sig, t2.items[0].sig, "没变的条目签名不变");
}

#[test]
fn live_turn_shows_its_token_count() {
    let rows = vec![
        row("s", 1, 0, json!({"type":"user_message","text":"x"})),
        row(
            "s",
            2,
            0,
            json!({"type":"progress","message_id":"m1","output_tokens":800}),
        ),
        row("s", 3, 0, json!({"type":"thinking","text":""})),
        row(
            "s",
            4,
            0,
            json!({"type":"progress","message_id":"m1","output_tokens":900}),
        ),
        row(
            "s",
            5,
            0,
            json!({"type":"progress","message_id":"m2","output_tokens":300}),
        ),
    ];
    let t = build(&rows, "", true);
    assert_eq!(t.turn_tokens, 1200, "每次调用取最大值再加总");
    assert!(matches!(&t.items[1].body, Body::Fold(f) if f.live));
    let mut more = rows.clone();
    more.push(row(
        "s",
        6,
        0,
        json!({"type":"thinking","text":"x".repeat(8000)}),
    ));
    assert_eq!(
        build(&more, "", true).turn_tokens,
        2000,
        "上报的偏小时用估算值"
    );
}

#[test]
fn subagent_steps_nest_under_task_and_rewound_turns_group() {
    let mut sub = row(
        "s",
        3,
        0,
        json!({"type":"tool_use","id":"c1","name":"Read","input":{"file_path":"/w/x.rs"}}),
    );
    sub.parent = Some("task1".into());
    let mut rw = row("s", 1, 0, json!({"type":"user_message","text":"旧的"}));
    rw.rewound = true;
    let rows = vec![
        rw,
        row(
            "s",
            2,
            0,
            json!({"type":"tool_use","id":"task1","name":"Task","input":{"description":"查一下"}}),
        ),
        sub,
    ];
    let t = build(&rows, "/w", false);
    assert!(matches!(&t.items[0].body, Body::Rewound { turns: 1, items } if items.len() == 1));
    let Body::Fold(f) = &t.items[1].body else {
        panic!("{:#?}", t.items)
    };
    let Step::Tool(task) = &f.steps[0] else {
        panic!()
    };
    assert_eq!((task.sub_calls, task.sub_last.as_str()), (1, "Read x.rs"));
    assert_eq!(task.sub.len(), 1);
}

#[test]
fn elided_subagent_rows_hide_output_until_full_rows_replace_them() {
    let sub = |seq, kind: Value, elided| {
        let mut r = row("s", seq, 0, kind);
        r.parent = Some("task1".into());
        r.elided = elided;
        r
    };
    let rows = |elided: bool| {
        vec![
            row(
                "s",
                1,
                0,
                json!({"type":"tool_use","id":"task1","name":"Task","input":{"description":"查一下"}}),
            ),
            sub(
                2,
                json!({"type":"tool_use","id":"c1","name":"Bash","input":{"command":"ls"}}),
                false,
            ),
            sub(
                3,
                json!({"type":"thinking","text": if elided { "" } else { "想一想" }}),
                elided,
            ),
            sub(
                4,
                json!({"type":"tool_result","id":"c1","ok":false,"content": if elided { "" } else { "a\nb" }}),
                elided,
            ),
        ]
    };
    let task = |rows: &[Row]| {
        let t = build(rows, "/w", false);
        let Body::Fold(f) = &t.items[0].body else {
            panic!("{:#?}", t.items)
        };
        let Step::Tool(task) = &f.steps[0] else {
            panic!()
        };
        (**task).clone()
    };

    let thin = task(&rows(true));
    assert!(thin.sub_elided);
    assert_eq!(thin.sub.len(), 1);
    let Step::Tool(call) = &thin.sub[0] else {
        panic!()
    };
    assert_eq!((call.state, call.result.is_none()), (St::Err, true));

    let full = task(&rows(false));
    assert!(!full.sub_elided);
    assert_eq!(full.sub.len(), 2);
    let Step::Tool(call) = &full.sub[0] else {
        panic!()
    };
    assert_eq!(call.state, St::Err);
    assert_eq!(
        call.result.as_ref().map(|r| r.full.as_str()),
        Some("Failed\na\nb")
    );
    assert_ne!(
        step_sig(&Step::Tool(Box::new(thin))),
        step_sig(&Step::Tool(Box::new(full)))
    );
}

#[test]
fn failure_offers_account_switch() {
    let rows = vec![row(
        "s",
        1,
        0,
        json!({"type":"finished","status":"failed","message":"API Error: 429 rate_limit_error"}),
    )];
    let t = build(&rows, "", false);
    assert!(matches!(
        &t.items[0].body,
        Body::Error {
            by_account: true,
            ..
        }
    ));
    assert_eq!(
        always_rule(&json!({"tool_name":"Bash","input":{"command":"cargo test -p x"}})),
        ("Bash".into(), "cargo test".into())
    );
}

#[test]
fn api_errors_read_as_plain_words() {
    assert!(
        human_error("API Error: 529 {\"type\":\"overloaded_error\"}")
            .starts_with("Service overloaded")
    );
    assert!(human_error("API Error: 429 rate limit").starts_with("Rate limited"));
    assert!(human_error("401 not logged in").starts_with("Not logged in"));
    assert_eq!(human_error("disk full"), "disk full");
}

#[test]
fn a_pending_bash_approval_always_gets_a_card() {
    let rows = vec![
        row(
            "s",
            1,
            0,
            json!({"type":"user_message","text":"跑一下冒烟训练"}),
        ),
        row(
            "s",
            2,
            0,
            json!({"type":"tool_use","id":"t1","name":"Bash","input":{"command":"python train.py --steps 200"}}),
        ),
        row(
            "s",
            3,
            0,
            json!({"type":"approval","id":"01a0fa80-9ab8-7320-bd31-48d9174e2bce","request":{"tool_name":"Bash","input":{"command":"python train.py --steps 200"}}}),
        ),
    ];
    for live in [true, false] {
        let t = build(&rows, "/w", live);
        let card = first_open(&t.pending, |_| false).expect("有待审批时必须有审批卡");
        assert!(!card.ask);
        assert_eq!(
            approval_title(&card.request, "/w", None),
            "Allow this Bash command?"
        );
        assert!(
            first_open(&t.pending, |id| id
                == "01a0fa80-9ab8-7320-bd31-48d9174e2bce")
            .is_none()
        );
    }
    let (choices, hint) = approval_choices(false);
    assert_eq!(
        choices,
        [
            "Yes, just this once",
            "Yes, and don't ask again in this workspace (until removed)",
            "No",
        ]
    );
    assert_eq!(hint, "Tell Claude what to do differently");
    assert_eq!(approval_choices(true).0.len(), 3);
}

#[test]
fn api_retries_show_once_and_clear_when_the_turn_moves_on() {
    let retry = |seq, attempt| {
        row(
            "s",
            seq,
            0,
            json!({"type":"api_retry","attempt":attempt,"max_retries":10,"delay_ms":4000,"status":529,"error":"server_error"}),
        )
    };
    let mut rows = vec![
        row("s", 1, 0, json!({"type":"user_message","text":"x"})),
        retry(2, 1),
        retry(3, 2),
    ];
    let t = build(&rows, "", true);
    assert_eq!(t.items.len(), 2);
    assert!(matches!(
        &t.items[1].body,
        Body::Retry { why, attempt: 2, max: 10, until: 4000 } if why == "Overloaded (529)"
    ));
    rows.push(row(
        "s",
        4,
        0,
        json!({"type":"assistant_message","text":"好了"}),
    ));
    let t = build(&rows, "", true);
    assert_eq!(t.items.len(), 2);
    assert!(matches!(&t.items[1].body, Body::Assistant { .. }));
    let err = build(
        &[row(
            "s",
            1,
            0,
            json!({"type":"error","message":"API Error: 529 Overloaded"}),
        )],
        "",
        false,
    );
    assert!(matches!(
        &err.items[0].body,
        Body::Error { text, .. } if text == "Service overloaded. Try again shortly\nAPI Error: 529 Overloaded"
    ));
}

#[test]
fn lost_resume_points_read_as_a_note_and_other_failures_carry_their_cause() {
    use blazar_core_types::failure::FailureCause;
    let lost = build(
        &[row(
            "s",
            1,
            0,
            json!({"type":"finished","status":"failed","message":"agent 异常退出（退出码 1）。stderr: No message found with message.uuid of: 9b915e37-5c1e-4a7e-9d3b-2f1c0a8e7b6d"}),
        )],
        "",
        false,
    );
    assert!(
        matches!(&lost.items[0].body, Body::Meta { bad: false, text } if text.contains("started a fresh one")),
        "{:?}",
        lost.items[0].body
    );
    let asleep = build(
        &[row(
            "s",
            1,
            0,
            json!({"type":"finished","status":"failed","message":"API Error: Connection lost while your computer was asleep"}),
        )],
        "",
        false,
    );
    assert!(matches!(
        &asleep.items[0].body,
        Body::Error {
            cause: FailureCause::Network,
            ..
        }
    ));
    let signed_out = build(
        &[row(
            "s",
            1,
            0,
            json!({"type":"error","message":"authentication_failed：Not logged in · Please run /login"}),
        )],
        "",
        false,
    );
    assert!(matches!(
        &signed_out.items[0].body,
        Body::Error {
            cause: FailureCause::Login,
            by_account: true,
            ..
        }
    ));
}

const REFUSED: &str = "Permission for this action was denied by the Claude Code auto mode classifier. Reason: [Remote Shell Writes]. If you have other tasks that don't depend on this action, continue working on those.";
const CMD: &str = "ssh edge.invalid 'systemctl restart demo-agent'";

fn denied_turn(sid: &str, mode: &str, base: u64) -> Vec<Row> {
    vec![
        row(
            sid,
            base,
            0,
            json!({"type":"session_started","provider_session_id":"p","model":"m","cwd":"/w","permission_mode":mode}),
        ),
        row(
            sid,
            base + 1,
            0,
            json!({"type":"user_message","text":"重启 edge.invalid 上的 demo-agent"}),
        ),
        row(
            sid,
            base + 2,
            0,
            json!({"type":"tool_use","id":"t1","name":"Bash","input":{"command":CMD}}),
        ),
        row(
            sid,
            base + 3,
            0,
            json!({"type":"tool_result","id":"t1","ok":false,"content":REFUSED}),
        ),
        row(
            sid,
            base + 4,
            0,
            json!({"type":"finished","status":"success","text":"被拦下了","denied":[format!("Bash: {CMD}")],
                "denials":[{"tool_name":"Bash","tool_use_id":"t1","input":{"command":CMD}}]}),
        ),
    ]
}

fn warn_of(t: &Transcript) -> (Vec<String>, Vec<DeniedCall>, bool) {
    t.items
        .iter()
        .find_map(|i| match &i.body {
            Body::Warn {
                denied,
                calls,
                auto,
            } => Some((denied.clone(), calls.clone(), *auto)),
            _ => None,
        })
        .expect("有被拦下的操作就该有提示")
}

#[test]
fn a_classifier_denial_in_auto_mode_becomes_a_card_with_the_full_command_and_reason() {
    let t = build(&denied_turn("s", "auto", 1), "/w", false);
    let (denied, calls, auto) = warn_of(&t);
    assert!(auto);
    assert_eq!(denied, [format!("Bash: {CMD}")]);
    assert_eq!(calls.len(), 1);
    let c = &calls[0];
    assert_eq!((c.sid.as_str(), c.tool_use_id.as_str()), ("s", "t1"));
    assert_eq!((c.tool_name.as_str(), c.what.as_str()), ("Bash", CMD));
    assert_eq!(c.reason.as_deref(), Some("Remote Shell Writes"));
    assert_eq!(c.detail, REFUSED);
    assert_eq!((c.decided.clone(), c.hard), (None, false));
    assert!(c.shell());
    let manual = build(&denied_turn("s", "acceptEdits", 1), "/w", false);
    assert!(!warn_of(&manual).2, "别的模式还是老样子");
}

#[test]
fn a_decision_marks_the_card_and_a_second_denial_of_the_same_command_is_a_hard_stop() {
    let mut rows = denied_turn("s", "auto", 1);
    rows.push(row(
        "s",
        6,
        0,
        json!({"type":"denial_decided","tool_use_id":"t1","allow":true,"by":"me","what":CMD}),
    ));
    let t = build(&rows, "/w", false);
    let (_, calls, _) = warn_of(&t);
    assert_eq!(calls[0].decided, Some((true, "me".to_owned())));
    assert!(!calls[0].hard, "第一张卡只是被批准了，不是硬拦截");
    let mut retry = denied_turn("s2", "auto", 1);
    retry[1] = row(
        "s2",
        2,
        0,
        json!({"type":"user_message","text":blazar_core_types::denial::retry_message("Bash", CMD)}),
    );
    rows.extend(retry);
    let t = build(&rows, "/w", false);
    let cards: Vec<&DeniedCall> = t
        .items
        .iter()
        .filter_map(|i| match &i.body {
            Body::Warn { calls, .. } => Some(calls),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(cards.len(), 2);
    assert_eq!((cards[0].hard, cards[1].hard), (false, true));
    assert_eq!(cards[1].sid, "s2");
    assert_eq!(cards[1].reason.as_deref(), Some("Remote Shell Writes"));
    let skipped = {
        let mut r = denied_turn("s", "auto", 1);
        r.push(row(
            "s",
            6,
            0,
            json!({"type":"denial_decided","tool_use_id":"t1","allow":false,"by":"me","what":CMD}),
        ));
        r.extend(denied_turn("s2", "auto", 1));
        build(&r, "/w", false)
    };
    let hard: Vec<bool> = skipped
        .items
        .iter()
        .filter_map(|i| match &i.body {
            Body::Warn { calls, .. } => Some(calls.iter().map(|c| c.hard)),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(hard, [false, false], "没批准过的命令再次被拦不算硬拦截");
}

#[test]
fn a_retry_without_any_response_reads_as_a_connection_error() {
    assert_eq!(retry_why(None, "unknown"), "Connection error");
    assert_eq!(retry_why(None, "connection_error"), "Connection error");
    assert_eq!(
        retry_why(Some(400), "invalid_request"),
        "Request failed (400)"
    );
    assert_eq!(retry_why(None, "rate_limit"), "Rate limited");
}

#[test]
fn a_failed_turn_that_repeats_the_error_above_it_is_one_row() {
    let out = build(
        &[
            row(
                "s",
                1,
                0,
                json!({"type":"error","message":"API Error: Connection error."}),
            ),
            row(
                "s",
                2,
                0,
                json!({"type":"finished","status":"failed","message":"API Error: Connection error.（api_error）"}),
            ),
        ],
        "",
        false,
    );
    let errors: Vec<_> = out
        .items
        .iter()
        .filter_map(|i| match &i.body {
            Body::Error { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(!errors[0].contains("Server error"), "{errors:?}");
}

#[test]
fn an_approval_cut_off_by_a_restart_stops_asking_and_says_so() {
    let id = "0f0e0d0c-0b0a-4908-8706-050403020100";
    let rows = vec![
        row("s", 1, 0, json!({"type":"user_message","text":"x"})),
        row(
            "s",
            2,
            0,
            json!({"type":"tool_use","id":"t1","name":"Write","input":{"file_path":"/w/notes.md","content":"hi"}}),
        ),
        row(
            "s",
            3,
            0,
            json!({"type":"approval","id":id,"request":{"tool_name":"Write","input":{"file_path":"/w/notes.md"}}}),
        ),
    ];
    assert_eq!(build(&rows, "/w", false).pending.len(), 1);
    let mut cut = rows.clone();
    cut.push(row(
        "s",
        4,
        0,
        json!({"type":"approval_resolved","id":id,"decision":{"kind":"interrupted"}}),
    ));
    let t = build(&cut, "/w", false);
    assert!(t.pending.is_empty(), "被重启打断的审批不再挂着让人点");
    let Body::Fold(f) = &t.items[1].body else {
        panic!()
    };
    assert!(
        f.steps
            .iter()
            .any(|s| matches!(s, Step::Note(n) if n.starts_with("Interrupted by a restart"))),
        "{:?}",
        f.steps
    );
}

#[test]
fn tokens_add_up_across_runs_like_the_cost() {
    let rows = vec![
        row("a", 1, 1000, json!({"type":"user_message","text":"hi"})),
        row(
            "a",
            2,
            1100,
            json!({"type":"token_usage","input":100,"output":5,"cache_read":900}),
        ),
        row(
            "a",
            3,
            1200,
            json!({"type":"token_usage","input":120,"output":7,"cache_read":900}),
        ),
        row("b", 4, 2000, json!({"type":"user_message","text":"again"})),
        row(
            "b",
            5,
            2100,
            json!({"type":"token_usage","input":0,"output":0}),
        ),
        row(
            "b",
            6,
            2200,
            json!({"type":"token_usage","input":50,"output":3,"cache_creation":10}),
        ),
    ];
    let t = build(&rows, "/w", false);
    assert_eq!(
        t.tokens,
        (1020 + 60, 7 + 3),
        "同一次运行取最新，不同运行相加，全零的不算"
    );
    assert!(t.cost.abs() < f64::EPSILON, "没有估价就不显示钱");
    assert_eq!(t.context, None);
}

#[test]
fn plain_history_keeps_the_message_window_and_partial_first_page() {
    use crate::chat_model::WINDOW_STEPS;
    let rows: Vec<_> = (1..=WINDOW_STEPS as u64 + 3)
        .map(|i| {
            row(
                "s",
                i,
                0,
                json!({"type":"user_message","text":i.to_string()}),
            )
        })
        .collect();
    let t = build(&rows, "/w", false);
    assert_eq!(t.page_start(t.items.len()), 3);
    assert_eq!(t.page_start(3), 0);
    assert_eq!(t.page_start(0), 0);
}

#[test]
fn a_long_tool_run_pages_without_losing_keys_or_late_results() {
    use crate::chat_model::{FOLD_STEPS, WINDOW_STEPS};
    let n = (WINDOW_STEPS * 3 + 1) as u64;
    let mut rows: Vec<_> = (1..=n)
        .map(|i| {
            row(
                "s", i, 0,
                json!({"type":"tool_use","id":i.to_string(),"name":"Bash","input":{"command":"pwd"}}),
            )
        })
        .collect();
    let mut model = Model::new("/w");
    let before = model.update(&rows, 0, true);
    rows.push(row(
        "s",
        n + 1,
        1000,
        json!({"type":"tool_result","id":"1","ok":true,"content":"late"}),
    ));
    let t = model.update(&rows, 0, true);
    assert_eq!(t.items, build(&rows, "/w", true).items);
    assert_eq!(before.items.len(), t.items.len());
    let mut end = t.items.len();
    let mut total = 0;
    while end > 0 {
        let start = t.page_start(end);
        assert!(start < end);
        let mut count = 0;
        for (i, it) in t.items.iter().enumerate().take(end).skip(start) {
            assert_eq!(it.key, before.items[i].key);
            assert_eq!(t.item(&it.key), Some(it.as_ref()));
            let Body::Fold(f) = &it.body else { panic!() };
            assert!(f.steps.len() <= FOLD_STEPS);
            assert_eq!(f.live, i + 1 == t.items.len());
            count += f.steps.len();
        }
        assert!(count <= WINDOW_STEPS);
        total += count;
        end = start;
    }
    assert_eq!(total, n as usize);
    let Body::Fold(first) = &t.items[0].body else {
        panic!()
    };
    let Step::Tool(tool) = &first.steps[0] else {
        panic!()
    };
    assert_eq!(tool.state, St::Ok);
    assert!(tool.result.as_ref().unwrap().full.contains("late"));
}
