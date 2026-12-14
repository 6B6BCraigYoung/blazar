//! The roster of AMA machines: the SSH aliases a Claude subscription account
//! may be bound to. The list is configuration, not code, so machines can be
//! added, disabled or removed without touching any route or check. It holds
//! names only; credentials stay on the AMAs themselves.

/// Environment variable that overrides the roster outright.
pub const AMA_NODES_ENV: &str = "BLAZAR_AMA_NODES";

/// Environment variable naming the shared AMA hosts file; when unset the Hub
/// looks for [`AMA_HOSTS_DEFAULT`] under the home directory.
pub const AMA_HOSTS_ENV: &str = "BLAZAR_AMA_HOSTS";

/// The hosts file every AMA script reads, relative to the home directory.
pub const AMA_HOSTS_DEFAULT: &str = ".config/ama/hosts.tsv";

// There is deliberately no built-in roster: an AMA that is not configured is
// not an egress. With neither the variable nor the hosts file the roster is
// empty and every AMA-bound Claude request is refused (fail closed).

/// An AMA name is a plain lowercase SSH alias: it never carries a user, port,
/// domain or option, and it cannot shadow the local machine.
#[must_use]
pub fn valid_ama_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase() | bytes[0].is_ascii_digit()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && name != "local"
}

/// Parses a roster spec: names separated by commas or whitespace. A name
/// written as `!name` stays on the list but is disabled. `None` (variable
/// unset) and an empty spec both enable no AMA. Malformed
/// names are dropped, so a typo can only ever narrow the allowed set.
#[must_use]
pub fn parse_ama_roster(spec: Option<&str>) -> Vec<String> {
    let Some(spec) = spec else {
        return Vec::new();
    };
    let mut nodes: Vec<String> = Vec::new();
    for entry in spec.split(|c: char| c == ',' || c.is_whitespace()) {
        if entry.is_empty() || entry.starts_with('!') || !valid_ama_name(entry) {
            continue;
        }
        if !nodes.iter().any(|n| n == entry) {
            nodes.push(entry.to_owned());
        }
    }
    nodes
}

/// Parses the shared AMA hosts file (`~/.config/ama/hosts.tsv`). One machine
/// per line, tab-separated: name, SOCKS port, expected egress IP, time zone,
/// enabled (`1`/`0`), account reference. Only the name and the enabled flag
/// matter here; the reference column names an account, it never holds a
/// credential, and it is not read. `#` lines and blank lines are skipped, and
/// so is any row whose name is malformed or whose enabled column is not `1`.
#[must_use]
pub fn parse_ama_hosts(text: &str) -> Vec<String> {
    let mut nodes: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').map(str::trim).collect();
        let (Some(name), Some(enabled)) = (cols.first(), cols.get(4)) else {
            continue;
        };
        if *enabled == "1" && valid_ama_name(name) && !nodes.iter().any(|n| n == name) {
            nodes.push((*name).to_owned());
        }
    }
    nodes
}

/// Where the roster comes from, in order: an explicit [`AMA_NODES_ENV`]
/// spec; else the hosts file (`hosts`, the file's text if it could be read);
/// else nothing at all.
#[must_use]
pub fn resolve_ama_roster(env_spec: Option<&str>, hosts: Option<&str>) -> Vec<String> {
    match (env_spec, hosts) {
        (Some(spec), _) => parse_ama_roster(Some(spec)),
        (None, Some(text)) => parse_ama_hosts(text),
        (None, None) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_roster_enables_no_ama() {
        assert!(parse_ama_roster(None).is_empty());
    }

    #[test]
    fn configured_roster_adds_disables_and_removes() {
        assert_eq!(
            parse_ama_roster(Some("ama-0, ama-1 !ama-2,ama-3")),
            ["ama-0", "ama-1", "ama-3"]
        );
        assert_eq!(parse_ama_roster(Some("ama-1")), ["ama-1"]);
        assert!(parse_ama_roster(Some("")).is_empty());
        assert_eq!(parse_ama_roster(Some("ama-0,ama-0")), ["ama-0"]);
    }

    #[test]
    fn malformed_names_never_enter_the_roster() {
        let bad = "AMA-0 user@ama-0 ama-0.example -oProxyCommand=x local ama_0 [::1] ama-0:22 \
                   ama;rm ama$x";
        assert!(parse_ama_roster(Some(bad)).is_empty());
        assert!(!valid_ama_name(""));
        assert!(!valid_ama_name("-ama"));
        assert!(!valid_ama_name(&"a".repeat(64)));
        assert!(valid_ama_name("ama-2"));
    }

    const HOSTS: &str = "# AMA 机器清单。列：名字\tSOCKS端口\t期望出口IP\t时区\t启用(1/0)\t账号引用(可空)\n\
        ama-0\t1080\t192.0.2.10\tAmerica/Los_Angeles\t1\t第一个账号\n\
        ama-1\t1081\t192.0.2.11\tAmerica/Los_Angeles\t0\t第二个账号\n\
        \n\
        ama-2\t1082\t192.0.2.12\tAmerica/Los_Angeles\t1\n\
        ama-7\t1087\t192.0.2.17\tAsia/Shanghai\t1\t\r\n\
        AMA-3\t1083\t192.0.2.13\tUTC\t1\tbad name\n\
        ama-4 1084 192.0.2.14 UTC 1\n\
        ama-5\t1085\n\
        ama-0\t1080\t192.0.2.10\tUTC\t1\tduplicate\n";

    #[test]
    fn hosts_file_lists_enabled_rows_in_file_order() {
        assert_eq!(parse_ama_hosts(HOSTS), ["ama-0", "ama-2", "ama-7"]);
        assert!(parse_ama_hosts("").is_empty());
        assert!(parse_ama_hosts("# only a header\n").is_empty());
    }

    #[test]
    fn the_reference_column_is_never_part_of_the_roster() {
        let text = "ama-0\t1080\t192.0.2.10\tUTC\t1\tsk-ant-oat01-fixture\n";
        let roster = parse_ama_hosts(text);
        assert_eq!(roster, ["ama-0"]);
        assert!(roster.iter().all(|n| !n.contains("sk-ant")));
    }

    #[test]
    fn env_overrides_file_and_file_overrides_default() {
        assert_eq!(resolve_ama_roster(Some("ama-9"), Some(HOSTS)), ["ama-9"]);
        assert_eq!(
            resolve_ama_roster(None, Some(HOSTS)),
            ["ama-0", "ama-2", "ama-7"]
        );
        assert!(resolve_ama_roster(None, None).is_empty());
        // A hosts file that disables everything enables nothing.
        assert!(resolve_ama_roster(None, Some("ama-0\t1\t2\t3\t0\n")).is_empty());
    }
}
