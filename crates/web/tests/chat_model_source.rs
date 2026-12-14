#[path = "../src/pages/workspace/chat/model_source.rs"]
mod model_source;

#[test]
fn lists_say_where_they_came_from() {
    assert_eq!(
        model_source::note(Some("ama_cli"), true),
        Some(" · 由 AMA 上的 CLI 提供")
    );
    assert_eq!(
        model_source::note(Some("endpoint"), true),
        Some(" · 由账号配置提供")
    );
    assert_eq!(model_source::note(None, true), Some(" · 由账号配置提供"));
    assert_eq!(model_source::note(Some("builtin"), false), None);
    assert_eq!(model_source::note(Some("cli"), false), None);
}
