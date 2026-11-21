//! The account row's status column says whether an account can be used. Which
//! AMA it runs on is not repeated there.

const ROW: &str = include_str!("../src/pages/runtimes/accounts.rs");

#[test]
fn the_status_column_does_not_spell_out_the_ama_route() {
    assert!(!ROW.contains("原生 CLI · {node}"));
    assert!(!ROW.contains("签发环境 · {node}"));
}
