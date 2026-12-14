use blazar_core_types::api::{WorkspaceStep, WorkspaceView};

use crate::vocab::{self, Tone};

#[must_use]
pub fn retrying(step: Option<&WorkspaceStep>) -> Option<(u64, u64)> {
    let s = step.filter(|s| s.kind == "retry")?;
    Some((
        s.input["attempt"].as_u64().unwrap_or(0),
        s.input["max_retries"].as_u64().unwrap_or(0),
    ))
}

#[must_use]
pub fn status(activity: &str, step: Option<&WorkspaceStep>) -> (String, Tone) {
    if matches!(activity, "running" | "starting")
        && let Some((n, max)) = retrying(step)
    {
        return (format!("重试中 {}", vocab::retry_round(n, max)), Tone::Run);
    }
    let (label, tone) = vocab::state(activity);
    (label.to_owned(), tone)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    Running,
    Recent,
}

impl Group {
    pub const ALL: [Self; 2] = [Self::Running, Self::Recent];

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Running => "运行中",
            Self::Recent => "最近",
        }
    }

    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Recent => "recent",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub ws: WorkspaceView,
    pub group: Group,
    pub state: String,
    /// A workspace below that waits on you: the card acts on it directly
    /// (approve, answer). `None` when the card stands for `ws` itself.
    pub child: Option<WorkspaceView>,
    pub urgency: u8,
    /// Workspaces below `ws` (any depth) that are running or wait on you,
    /// most pressing first. The card lists them as separate links.
    pub active: Vec<WorkspaceView>,
}

impl Row {
    #[must_use]
    pub fn subject(&self) -> &WorkspaceView {
        self.child.as_ref().unwrap_or(&self.ws)
    }
}

fn needs(state: &str) -> Option<u8> {
    match state {
        "awaiting_approval" => Some(0),
        "asking" => Some(1),
        "errored" => Some(2),
        _ => None,
    }
}

/// A card whose state waits on you: an approval, a question or a failure.
#[must_use]
pub fn needs_you(state: &str) -> bool {
    needs(state).is_some()
}

/// Whether this workspace, or any workspace below it, waits on you (an
/// approval, a question or a failure). Child workspaces are not listed in the
/// sidebar, so their trouble has to show on the top-level entry. Cycle-safe.
#[must_use]
pub fn family_needs_you(
    w: &WorkspaceView,
    all: &[WorkspaceView],
    shown: &impl Fn(&WorkspaceView) -> String,
) -> bool {
    let mut seen = vec![w.id.as_str()];
    let mut queue = vec![w];
    while let Some(x) = queue.pop() {
        if needs_you(&shown(x)) {
            return true;
        }
        for c in all
            .iter()
            .filter(|c| c.parent.as_deref() == Some(x.id.as_str()))
        {
            if !seen.contains(&c.id.as_str()) {
                seen.push(&c.id);
                queue.push(c);
            }
        }
    }
    false
}

/// Workspaces below `w`, at any depth, that are running or wait on you, most
/// pressing first (approval, question, failure, then running), newest first
/// within each. Cycle-safe.
#[must_use]
pub fn active_descendants(
    w: &WorkspaceView,
    all: &[WorkspaceView],
    shown: &impl Fn(&WorkspaceView) -> String,
) -> Vec<WorkspaceView> {
    let mut seen = vec![w.id.as_str()];
    let mut queue = vec![w];
    let mut found: Vec<(u8, &WorkspaceView)> = Vec::new();
    while let Some(x) = queue.pop() {
        for c in all
            .iter()
            .filter(|c| c.parent.as_deref() == Some(x.id.as_str()))
        {
            if seen.contains(&c.id.as_str()) {
                continue;
            }
            seen.push(&c.id);
            queue.push(c);
            let state = shown(c);
            if let Some(u) = needs(&state) {
                found.push((u, c));
            } else if running(&state) || running(&c.activity) {
                found.push((3, c));
            }
        }
    }
    found.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| last_active(b.1).cmp(last_active(a.1)))
    });
    found.into_iter().map(|(_, c)| c.clone()).collect()
}

/// Child workspaces in display order: those that are active (themselves or
/// through someone below them) first, in `active` order, then the rest as given.
#[must_use]
pub fn hot_first(
    kids: Vec<WorkspaceView>,
    all: &[WorkspaceView],
    shown: &impl Fn(&WorkspaceView) -> String,
) -> Vec<(WorkspaceView, bool)> {
    let rank = |k: &WorkspaceView| -> Option<usize> {
        let state = shown(k);
        if needs(&state).is_some() || running(&state) || running(&k.activity) {
            return Some(0);
        }
        (!active_descendants(k, all, shown).is_empty()).then_some(1)
    };
    let mut ranked: Vec<(Option<usize>, usize, WorkspaceView)> = kids
        .into_iter()
        .enumerate()
        .map(|(i, k)| (rank(&k), i, k))
        .collect();
    ranked.sort_by_key(|(r, i, _)| (r.unwrap_or(usize::MAX), *i));
    ranked
        .into_iter()
        .map(|(r, _, k)| (k, r.is_some()))
        .collect()
}

#[must_use]
pub fn card_line(w: &WorkspaceView, state: &str, root: &str) -> StepText {
    if state == "asking"
        && let Some(a) = &w.ask
    {
        return StepText::plain(a.question.clone());
    }
    if let Some(s) = w.summary.as_deref().filter(|s| !s.trim().is_empty()) {
        return StepText::plain(s.trim());
    }
    step_text(w.step.as_ref(), state, root)
}

fn running(state: &str) -> bool {
    matches!(state, "running" | "starting")
}

fn last_active(w: &WorkspaceView) -> &str {
    w.last_active_at.as_deref().unwrap_or("")
}

fn classify(
    w: WorkspaceView,
    all: &[WorkspaceView],
    shown: &impl Fn(&WorkspaceView) -> String,
) -> Row {
    let state = shown(&w);
    let active = active_descendants(&w, all, shown);
    if needs(&state).is_some() {
        return Row {
            ws: w,
            group: Group::Recent,
            state,
            child: None,
            urgency: 0,
            active,
        };
    }
    let busy = running(&state) || active.iter().any(|c| running(&c.activity));
    // active_descendants already puts approvals, questions and failures first,
    // including those more than one level down.
    if let Some(c) = active.first()
        && let s = shown(c)
        && needs_you(&s)
    {
        return Row {
            ws: w,
            group: if busy { Group::Running } else { Group::Recent },
            state: s,
            child: Some(c.clone()),
            urgency: u8::from(busy),
            active,
        };
    }
    if running(&state) {
        return Row {
            ws: w,
            group: Group::Running,
            state,
            child: None,
            urgency: 0,
            active,
        };
    }
    // Work running further down: the card stays the parent's (its name, its
    // own summary, a click opens it) and lists what runs below as links.
    if active.iter().any(|c| running(&c.activity)) {
        return Row {
            ws: w,
            group: Group::Running,
            state: "running".into(),
            child: None,
            urgency: 1,
            active,
        };
    }
    Row {
        ws: w,
        group: Group::Recent,
        state,
        child: None,
        urgency: 0,
        active,
    }
}

/// Every running workspace for the console header, children and grandchildren
/// included, wherever it runs: work the console dispatches lands in child
/// workspaces, and their top-level parent is usually idle.
#[must_use]
pub fn running_labels(all: &[WorkspaceView]) -> Vec<String> {
    all.iter()
        .filter(|w| !w.archived && running(&w.activity))
        .map(|w| blazar_core_types::api::workspace_label(&w.name, &w.node))
        .collect()
}

/// The card is in 「运行中」 only because of work below it: the parent itself
/// is not running and no child is picked to stand for the card.
#[must_use]
pub fn runs_below_only(row: &Row, shown: &impl Fn(&WorkspaceView) -> String) -> bool {
    row.group == Group::Running && row.child.is_none() && !running(&shown(&row.ws))
}

fn runs(c: &WorkspaceView, shown: &impl Fn(&WorkspaceView) -> String) -> bool {
    running(&shown(c)) || running(&c.activity)
}

/// Workspaces actually running across `rows`: each card's own workspace when it
/// runs, plus every running workspace below it.
#[must_use]
pub fn running_count(rows: &[Row], shown: &impl Fn(&WorkspaceView) -> String) -> usize {
    rows.iter()
        .map(|r| {
            usize::from(runs(&r.ws, shown)) + r.active.iter().filter(|c| runs(c, shown)).count()
        })
        .sum()
}

/// When the card's work last moved: its subject or anything active below it,
/// whichever is newest.
#[must_use]
pub fn latest_active(row: &Row) -> Option<&str> {
    std::iter::once(row.subject())
        .chain(row.active.iter())
        .filter_map(|w| w.last_active_at.as_deref())
        .max()
}

/// The second line of a card that runs only below: the most recently active
/// running child and what it is doing, not the parent's stale last words.
#[must_use]
pub fn below_line(row: &Row, shown: &impl Fn(&WorkspaceView) -> String) -> Option<StepText> {
    if !runs_below_only(row, shown) {
        return None;
    }
    let mut running_kids: Vec<&WorkspaceView> =
        row.active.iter().filter(|c| runs(c, shown)).collect();
    running_kids.sort_by(|a, b| last_active(b).cmp(last_active(a)));
    let c = running_kids.first()?;
    let name = blazar_core_types::api::workspace_title(&c.name, &c.node);
    let line = card_line(c, &shown(c), &c.path);
    let more = match running_kids.len() {
        1 => String::new(),
        n => format!("（共 {n} 个在跑）"),
    };
    Some(if line == StepText::default() {
        StepText::plain(format!("{name} 在跑{more}"))
    } else {
        StepText {
            label: format!("{name}{more}：{}", line.label),
            code: line.code,
        }
    })
}

#[must_use]
pub fn group_rows(
    top: Vec<WorkspaceView>,
    all: &[WorkspaceView],
    shown: impl Fn(&WorkspaceView) -> String,
) -> Vec<Row> {
    let mut rows: Vec<Row> = top.into_iter().map(|w| classify(w, all, &shown)).collect();
    rows.sort_by(|a, b| {
        let ga = Group::ALL.iter().position(|g| *g == a.group);
        let gb = Group::ALL.iter().position(|g| *g == b.group);
        ga.cmp(&gb)
            .then_with(|| a.urgency.cmp(&b.urgency))
            .then_with(|| {
                let (ta, tb) = (last_active(a.subject()), last_active(b.subject()));
                match (ta.is_empty(), tb.is_empty()) {
                    (true, false) => std::cmp::Ordering::Greater,
                    (false, true) => std::cmp::Ordering::Less,
                    _ => tb.cmp(ta),
                }
            })
            .then_with(|| a.ws.name.cmp(&b.ws.name))
    });
    rows
}

pub const UNASSIGNED: &str = "未归项目";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Band {
    pub key: String,
    pub title: String,
    pub count: usize,
    pub total: usize,
    pub running: usize,
    pub needs: usize,
    pub progress: Option<(u64, u64)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Filter {
    All,
    Needs,
    Running,
}

impl Filter {
    pub const OPTIONS: [(Self, &'static str); 3] = [
        (Self::All, "全部"),
        (Self::Needs, "待处理"),
        (Self::Running, "运行中"),
    ];

    #[must_use]
    pub fn matches(self, row: &Row) -> bool {
        match self {
            Self::All => true,
            Self::Needs => needs_you(&row.state),
            Self::Running => {
                row.group == Group::Running
                    || running(&row.ws.activity)
                    || row.active.iter().any(|c| running(&c.activity))
            }
        }
    }
}

/// Search the visible workspace and the active children linked from it.
#[must_use]
pub fn matching_rows(rows: &[Row], query: &str) -> Vec<Row> {
    let query = query.trim().to_lowercase();
    let matches = |w: &WorkspaceView| {
        [
            w.name.as_str(),
            w.project.as_deref().unwrap_or(UNASSIGNED),
            &w.node,
            blazar_core_types::api::machine_label(&w.node),
        ]
        .iter()
        .any(|v| v.to_lowercase().contains(&query))
    };
    rows.iter()
        .filter(|r| query.is_empty() || matches(&r.ws) || r.active.iter().any(matches))
        .cloned()
        .collect()
}

#[must_use]
pub fn by_project(
    rows: Vec<Row>,
    all: &[WorkspaceView],
    shown: impl Fn(&WorkspaceView) -> String,
) -> (Vec<Row>, Vec<Band>) {
    let mut projects = std::collections::BTreeMap::<String, Vec<Row>>::new();
    for r in rows {
        projects
            .entry(r.ws.project.clone().unwrap_or_default())
            .or_default()
            .push(r);
    }
    let mut groups = Vec::new();
    for (key, mut members) in projects {
        // Preserve recency within a priority level. Progress covers the whole
        // project, even when a filter hides some of its workspaces.
        members.sort_by_key(|r| !needs_you(&r.state));
        let (done, total) = all
            .iter()
            .filter(|w| !key.is_empty() && !w.archived && w.project.as_ref() == Some(&key))
            .filter_map(|w| w.progress.as_ref())
            .fold((0u64, 0u64), |(d, t), p| {
                (d + u64::from(p.done.min(p.total)), t + u64::from(p.total))
            });
        let band = Band {
            title: if key.is_empty() {
                UNASSIGNED.to_owned()
            } else {
                key.clone()
            },
            count: members.len(),
            total: members.len(),
            running: running_count(&members, &shown),
            needs: members.iter().filter(|r| needs_you(&r.state)).count(),
            progress: (total > 0).then_some((done, total)),
            key,
        };
        groups.push((band, members));
    }
    groups.sort_by_key(|(b, _)| (b.needs == 0, b.key.is_empty()));
    let mut ordered = Vec::new();
    let mut bands = Vec::new();
    for (band, members) in groups {
        ordered.extend(members);
        bands.push(band);
    }
    (ordered, bands)
}

/// Trim before assigning indices so arrows, shortcuts and menus all address
/// the same rows as the DOM. Pending items are never hidden behind "more".
#[must_use]
pub fn by_status(rows: Vec<Row>, expanded: bool) -> (Vec<Row>, Vec<Band>) {
    let (needs, other): (Vec<_>, Vec<_>) = rows.into_iter().partition(|r| needs_you(&r.state));
    let (running, recent): (Vec<_>, Vec<_>) =
        other.into_iter().partition(|r| r.group == Group::Running);
    let mut ordered = Vec::new();
    let mut bands = Vec::new();
    for (key, title, members) in [
        ("needs", "待处理", needs),
        (Group::Running.key(), Group::Running.title(), running),
        (Group::Recent.key(), Group::Recent.title(), recent),
    ] {
        let total = members.len();
        if total == 0 {
            continue;
        }
        let count = if key == Group::Recent.key() && !expanded {
            total.min(RECENT_ROWS)
        } else {
            total
        };
        bands.push(Band {
            title: title.into(),
            key: key.into(),
            count,
            total,
            running: 0,
            needs: 0,
            progress: None,
        });
        ordered.extend(members.into_iter().take(count));
    }
    (ordered, bands)
}

pub const RECENT_ROWS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Move {
    Left,
    Right,
    Up,
    Down,
}

impl Move {
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "ArrowLeft" => Some(Self::Left),
            "ArrowRight" => Some(Self::Right),
            "ArrowUp" | "k" => Some(Self::Up),
            "ArrowDown" | "j" => Some(Self::Down),
            _ => None,
        }
    }
}

/// After a card is dealt with, the next one (wrapping around) that still needs you.
#[must_use]
pub fn next_need(needs: &[bool], from: usize) -> Option<usize> {
    let n = needs.len();
    (1..n).map(|d| (from + d) % n).find(|&i| needs[i])
}

#[must_use]
pub fn grid_move(
    groups: &[usize],
    cols: usize,
    current: Option<usize>,
    dir: Move,
) -> Option<usize> {
    let cols = cols.max(1);
    let n: usize = groups.iter().sum();
    if n == 0 {
        return None;
    }
    let Some(i) = current.map(|i| i.min(n - 1)) else {
        return Some(match dir {
            Move::Right | Move::Down => 0,
            Move::Left | Move::Up => n - 1,
        });
    };
    let spans: Vec<(usize, usize)> = groups
        .iter()
        .scan(0, |start, &len| {
            let s = *start;
            *start += len;
            Some((s, len))
        })
        .filter(|(_, len)| *len > 0)
        .collect();
    let g = spans.iter().position(|(s, len)| i >= *s && i < s + len)?;
    let (start, len) = spans[g];
    let local = i - start;
    let (row, col) = (local / cols, local % cols);
    let rows = len.div_ceil(cols);
    Some(match dir {
        Move::Right => (i + 1).min(n - 1),
        Move::Left => i.saturating_sub(1),
        Move::Down if row + 1 < rows => (i + cols).min(start + len - 1),
        Move::Down => match spans.get(g + 1) {
            Some(&(s, l)) => s + col.min(l - 1),
            None => i,
        },
        Move::Up if row > 0 => i - cols,
        Move::Up => match g.checked_sub(1).map(|p| spans[p]) {
            Some((s, l)) => s + (((l - 1) / cols) * cols + col).min(l - 1),
            None => i,
        },
    })
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct StepText {
    pub label: String,
    pub code: String,
}

impl StepText {
    pub fn plain(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            code: String::new(),
        }
    }
}

/// Extract readable inline text without destinations, raw HTML or formatting.
/// Keep this bounded even when a tool returns an unusually large message.
#[must_use]
pub fn summary_text(input: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, TagEnd};
    let end = input
        .char_indices()
        .nth(512)
        .map_or(input.len(), |(i, _)| i);
    let mut out = String::new();
    for e in Parser::new_ext(&input[..end], Options::ENABLE_STRIKETHROUGH) {
        match e {
            Event::Text(t) | Event::Code(t) => out.push_str(&t),
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::CodeBlock,
            ) => out.push(' '),
            _ => {}
        }
    }
    let line = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((cut, _)) = line.char_indices().nth(128) {
        format!("{}…", line[..cut].trim_end())
    } else {
        line
    }
}

#[must_use]
pub fn step_text(step: Option<&WorkspaceStep>, state: &str, root: &str) -> StepText {
    let Some(step) = step else {
        return match state {
            "running" | "starting" => StepText::plain("正在开始…"),
            "errored" => StepText::plain("失败"),
            _ => StepText::default(),
        };
    };
    match step.kind.as_str() {
        "tool" => {
            let (label, arg) = crate::chat_model::tool_title(&step.tool, &step.input, root);
            StepText { label, code: arg }
        }
        "prompt" => StepText {
            label: "正在开始".into(),
            code: step.text.clone(),
        },
        "retry" => StepText::plain(match retrying(Some(step)) {
            Some((n, _)) if n > 0 => format!("重试中（第 {n} 次）"),
            _ => "重试中".to_owned(),
        }),
        "error" => StepText::plain(format!("失败：{}", vocab::cause(&step.text))),
        crate::link_state::HUB_RECONNECTING_STEP => StepText::plain(format!(
            "正在重新连接 {}…",
            blazar_core_types::api::machine_label(&step.text)
        )),
        _ => StepText::plain(step.text.clone()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn after_a_decision_the_next_card_that_needs_you_is_picked() {
        let needs = [true, true, false, true, false];
        assert_eq!(next_need(&needs, 0), Some(1));
        assert_eq!(next_need(&needs, 1), Some(3));
        assert_eq!(next_need(&needs, 3), Some(0));
        assert_eq!(next_need(&[true, false], 0), None);
        assert_eq!(next_need(&[], 0), None);
        assert!(needs_you("errored") && needs_you("asking") && !needs_you("running"));
    }

    #[test]
    fn j_and_k_move_like_the_arrows() {
        assert!(matches!(Move::from_key("j"), Some(Move::Down)));
        assert!(matches!(Move::from_key("k"), Some(Move::Up)));
    }

    use super::*;

    fn ws(id: &str, activity: &str, at: Option<&str>, parent: Option<&str>) -> WorkspaceView {
        WorkspaceView {
            id: id.into(),
            name: id.into(),
            node: "local".into(),
            path: format!("/srv/{id}"),
            project: None,
            activity: activity.into(),
            last_active_at: at.map(str::to_owned),
            session_id: None,
            diff: None,
            diff_at: None,
            parent: parent.map(str::to_owned),
            step: None,
            failure: None,
            summary: None,
            ask: None,
            archived: false,
            progress: None,
        }
    }

    fn shown(w: &WorkspaceView) -> String {
        w.activity.clone()
    }

    #[test]
    fn a_child_or_grandchild_in_trouble_flags_its_top_level_parent() {
        let all = vec![
            ws("top", "idle", None, None),
            ws("kid", "running", None, Some("top")),
            ws("grandkid", "errored", None, Some("kid")),
            ws("calm", "idle", None, None),
            ws("calm-kid", "running", None, Some("calm")),
        ];
        assert!(family_needs_you(&all[0], &all, &shown));
        assert!(
            !family_needs_you(&all[3], &all, &shown),
            "running alone needs nothing from you"
        );
        let waiting = vec![
            ws("p", "idle", None, None),
            ws("c", "awaiting_approval", None, Some("p")),
        ];
        assert!(family_needs_you(&waiting[0], &waiting, &shown));
    }

    #[test]
    fn a_parent_cycle_does_not_loop() {
        let all = vec![
            ws("a", "idle", None, Some("b")),
            ws("b", "idle", None, Some("a")),
        ];
        assert!(!family_needs_you(&all[0], &all, &shown));
    }

    #[test]
    fn project_bands_prioritize_pending_and_sum_progress() {
        let mut all = vec![
            ws("cad", "running", Some("3"), None),
            ws("render", "idle", Some("2"), None),
            ws("lane", "running", Some("1"), Some("cad")),
            ws("misc", "asking", Some("4"), None),
        ];
        for w in &mut all[..3] {
            w.project = Some("byte".into());
        }
        all[1].project = Some("art".into());
        all[1].progress = Some(blazar_core_types::api::Progress {
            done: 2,
            total: 4,
            ..Default::default()
        });
        all[2].progress = Some(blazar_core_types::api::Progress {
            done: 9,
            total: 6,
            ..Default::default()
        });
        let top: Vec<WorkspaceView> = all.iter().filter(|w| w.parent.is_none()).cloned().collect();
        let (rows, bands) = by_project(group_rows(top, &all, shown), &all, shown);
        let order: Vec<&str> = rows.iter().map(|r| r.ws.id.as_str()).collect();
        assert_eq!(order, ["misc", "render", "cad"]);
        let heads: Vec<String> = bands
            .iter()
            .map(|b| {
                format!(
                    "{} {} {} {} {:?}",
                    b.title, b.count, b.running, b.needs, b.progress
                )
            })
            .collect();
        assert_eq!(
            heads,
            [
                &format!("{UNASSIGNED} 1 0 1 None"),
                "art 1 0 0 Some((2, 4))",
                "byte 1 2 0 Some((6, 6))",
            ]
        );
    }

    #[test]
    fn rows_fall_into_running_then_recent_and_waiting_cards_stay_in_recent() {
        let all = vec![
            ws("old", "idle", Some("2026-10-01T00:00:00+00:00"), None),
            ws("busy", "running", Some("2026-10-22T10:00:00+00:00"), None),
            ws(
                "ask",
                "awaiting_approval",
                Some("2026-10-22T09:00:00+00:00"),
                None,
            ),
            ws("broken", "errored", Some("2026-10-22T11:00:00+00:00"), None),
            ws(
                "fresh",
                "completed",
                Some("2026-10-22T12:00:00+00:00"),
                None,
            ),
            ws("never", "idle", None, None),
        ];
        let rows = group_rows(all.clone(), &all, shown);
        let order: Vec<(&str, Group)> = rows.iter().map(|r| (r.ws.id.as_str(), r.group)).collect();
        assert_eq!(
            order,
            vec![
                ("busy", Group::Running),
                ("fresh", Group::Recent),
                ("broken", Group::Recent),
                ("ask", Group::Recent),
                ("old", Group::Recent),
                ("never", Group::Recent),
            ]
        );
    }

    #[test]
    fn a_child_waiting_for_you_names_the_child_on_its_parents_card() {
        let all = vec![
            ws("parent", "idle", Some("2026-10-20T00:00:00+00:00"), None),
            ws(
                "kid-run",
                "running",
                Some("2026-10-22T00:00:00+00:00"),
                Some("parent"),
            ),
            ws(
                "kid-ask",
                "awaiting_approval",
                Some("2026-10-21T00:00:00+00:00"),
                Some("parent"),
            ),
            ws(
                "solo",
                "awaiting_approval",
                Some("2026-10-19T00:00:00+00:00"),
                None,
            ),
        ];
        let top = vec![all[0].clone(), all[3].clone()];
        let rows = group_rows(top, &all, shown);
        assert_eq!(rows[0].ws.id, "parent");
        assert_eq!(rows[0].group, Group::Running);
        assert_eq!(
            rows[0].child.as_ref().map(|c| c.id.as_str()),
            Some("kid-ask")
        );
        assert_eq!(rows[0].state, "awaiting_approval");
        assert_eq!(rows[1].ws.id, "solo");
        assert_eq!(rows[1].group, Group::Recent);
        let quiet = vec![all[0].clone(), all[2].clone()];
        let rows = group_rows(vec![quiet[0].clone()], &quiet, shown);
        assert_eq!(rows[0].group, Group::Recent);
        assert_eq!(
            rows[0].child.as_ref().map(|c| c.id.as_str()),
            Some("kid-ask")
        );
    }

    #[test]
    fn a_child_running_puts_an_idle_parent_in_the_running_group() {
        let all = vec![
            ws("parent", "idle", None, None),
            ws(
                "kid",
                "running",
                Some("2026-10-22T00:00:00+00:00"),
                Some("parent"),
            ),
        ];
        let rows = group_rows(vec![all[0].clone()], &all, shown);
        assert_eq!(rows[0].group, Group::Running);
        // The card stays the parent's; what runs below is listed on it.
        assert!(rows[0].child.is_none());
        assert_eq!(rows[0].subject().id, "parent");
        assert_eq!(
            rows[0]
                .active
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            ["kid"]
        );
    }

    #[test]
    fn active_children_come_first_on_the_workspace_page() {
        let all = vec![
            ws("cad", "idle", None, None),
            ws("old", "completed", None, Some("cad")),
            ws("calm", "idle", None, Some("cad")),
            ws("mid", "idle", None, Some("cad")),
            ws("deep", "running", None, Some("mid")),
            ws("l5", "running", None, Some("cad")),
        ];
        let kids: Vec<WorkspaceView> = all[1..]
            .iter()
            .filter(|w| w.parent.as_deref() == Some("cad"))
            .cloned()
            .collect();
        let order = hot_first(kids, &all, &shown);
        assert_eq!(
            order
                .iter()
                .map(|(w, hot)| (w.id.as_str(), *hot))
                .collect::<Vec<_>>(),
            [("l5", true), ("mid", true), ("old", false), ("calm", false)],
            "running itself, then active below, then the rest in their usual order"
        );
    }

    #[test]
    fn every_active_descendant_is_listed_most_pressing_first() {
        let all = vec![
            ws("cad", "idle", Some("2026-11-16T00:00:00+00:00"), None),
            ws(
                "l5",
                "running",
                Some("2026-11-21T03:00:00+00:00"),
                Some("cad"),
            ),
            ws(
                "cad-kid",
                "running",
                Some("2026-11-21T04:00:00+00:00"),
                Some("cad"),
            ),
            ws(
                "deep",
                "errored",
                Some("2026-11-21T02:00:00+00:00"),
                Some("l5"),
            ),
            ws(
                "quiet",
                "completed",
                Some("2026-11-21T05:00:00+00:00"),
                Some("cad"),
            ),
            ws("loop-a", "running", None, Some("loop-b")),
            ws("loop-b", "running", None, Some("loop-a")),
        ];
        let active = active_descendants(&all[0], &all, &shown);
        assert_eq!(
            active.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["deep", "cad-kid", "l5"],
            "a failure two levels down first, then running ones newest first; idle ones left out"
        );
        let rows = group_rows(vec![all[0].clone()], &all, shown);
        assert_eq!(rows[0].group, Group::Running);
        assert_eq!(rows[0].ws.id, "cad");
        assert_eq!(rows[0].active.len(), 3);
        assert!(
            active_descendants(&all[5], &all, &shown)
                .iter()
                .all(|c| c.id == "loop-b")
        );
    }

    #[test]
    fn a_card_prefers_the_question_then_the_summary_then_the_step() {
        let mut w = ws("w", "completed", None, None);
        w.step = Some(WorkspaceStep {
            kind: "tool".into(),
            tool: "Bash".into(),
            input: serde_json::json!({ "command": "pytest" }),
            text: String::new(),
        });
        assert_eq!(card_line(&w, "running", "").label, "Bash");
        w.summary = Some("给 /users 加了分页，测试通过".into());
        assert_eq!(
            card_line(&w, "idle", ""),
            StepText::plain("给 /users 加了分页，测试通过")
        );
        w.ask = Some(blazar_core_types::api::Ask {
            question: "正式 hub 要不要一起改？".into(),
            options: vec![],
        });
        assert_eq!(card_line(&w, "asking", "").label, "正式 hub 要不要一起改？");
        let rows = group_rows(vec![w.clone()], &[w], |_| "asking".to_owned());
        assert_eq!(rows[0].group, Group::Recent);
        assert_eq!(rows[0].state, "asking");
    }

    #[test]
    fn rows_follow_the_state_they_are_shown_with() {
        let all = vec![ws(
            "quiet",
            "errored",
            Some("2026-10-22T00:00:00+00:00"),
            None,
        )];
        let rows = group_rows(all.clone(), &all, |_| "idle".to_owned());
        assert_eq!(rows[0].group, Group::Recent);
        assert_eq!(rows[0].state, "idle");
    }

    #[test]
    fn retries_read_as_running_and_failures_name_their_cause() {
        let retry = WorkspaceStep {
            kind: "retry".into(),
            text: "server_error".into(),
            input: serde_json::json!({ "attempt": 2, "max_retries": 10, "status": 529 }),
            ..WorkspaceStep::default()
        };
        assert_eq!(
            status("running", Some(&retry)),
            ("重试中 2/10".to_owned(), Tone::Run)
        );
        assert_eq!(status("errored", Some(&retry)).1, Tone::Failed);
        assert_eq!(status("idle", None), ("空闲".to_owned(), Tone::Other));
        assert_eq!(
            step_text(Some(&retry), "running", "").label,
            "重试中（第 2 次）"
        );
        let failed = WorkspaceStep {
            kind: "error".into(),
            text: "API Error: 529 Overloaded".into(),
            ..WorkspaceStep::default()
        };
        assert_eq!(
            step_text(Some(&failed), "errored", "").label,
            "失败：服务繁忙（529）"
        );
    }

    #[test]
    fn steps_read_as_a_label_and_a_code_argument() {
        let tool = WorkspaceStep {
            kind: "tool".into(),
            tool: "Bash".into(),
            input: serde_json::json!({ "command": "python -m pytest -q" }),
            text: String::new(),
        };
        assert_eq!(
            step_text(Some(&tool), "running", "/srv/app"),
            StepText {
                label: "Bash".into(),
                code: "python -m pytest -q".into()
            }
        );
        let edit = WorkspaceStep {
            kind: "tool".into(),
            tool: "Edit".into(),
            input: serde_json::json!({ "file_path": "/srv/app/src/main.rs" }),
            text: String::new(),
        };
        assert_eq!(
            step_text(Some(&edit), "running", "/srv/app").code,
            "src/main.rs"
        );
        let retry = WorkspaceStep {
            kind: "retry".into(),
            text: "server_error".into(),
            ..WorkspaceStep::default()
        };
        assert_eq!(step_text(Some(&retry), "running", "").label, "重试中");
        assert_eq!(step_text(None, "errored", "").label, "失败");
        assert_eq!(step_text(None, "running", "").label, "正在开始…");
        assert_eq!(step_text(None, "idle", ""), StepText::default());
        let said = WorkspaceStep {
            kind: "message".into(),
            text: "改好了。".into(),
            ..WorkspaceStep::default()
        };
        assert_eq!(step_text(Some(&said), "running", "").label, "改好了。");
    }

    #[test]
    fn list_indices_follow_filters_and_recent_cap() {
        let mut all: Vec<_> = (0..12)
            .map(|i| ws(&format!("item{i:02}"), "idle", None, None))
            .collect();
        all[0].activity = "running".into();
        all[1].activity = "asking".into();
        all[3].project = Some("Design".into());
        all[5].node = "Mac-lab".into();
        let rows = group_rows(all.clone(), &all, shown);
        assert_eq!(matching_rows(&rows, " DESIGN ")[0].ws.id, "item03");
        assert_eq!(matching_rows(&rows, "mac-LAB")[0].ws.id, "item05");
        assert_eq!(matching_rows(&rows, "本机").len(), 11);
        assert!(matching_rows(&rows, "missing").is_empty());
        let (shown, bands) = by_status(rows.clone(), false);
        assert_eq!(
            bands.iter().map(|b| (b.count, b.total)).collect::<Vec<_>>(),
            [(1, 1), (1, 1), (8, 10)]
        );
        assert_eq!(shown[0].ws.id, "item01");
        assert_eq!(shown[1].ws.id, "item00");
        assert_eq!(shown.len(), 10);
        assert_eq!(by_status(rows.clone(), true).0.len(), 12);
        let filtered = matching_rows(&rows, "ITEM1");
        let (shown, _) = by_status(filtered, true);
        assert_eq!(
            shown[grid_move(&[2], 1, Some(0), Move::Down).unwrap()]
                .ws
                .id,
            "item11"
        );
    }

    #[test]
    fn a_nested_question_remains_reachable_with_a_running_sibling() {
        let all = vec![
            ws("a", "idle", None, None),
            ws("middle", "idle", None, Some("a")),
            ws("grandchild", "asking", None, Some("middle")),
            ws("busy", "running", None, Some("a")),
        ];
        let rows = group_rows(vec![all[0].clone()], &all, shown);
        let r = &matching_rows(&rows, "Grandchild")[0];
        assert!(Filter::Needs.matches(r) && Filter::Running.matches(r));
        assert_eq!(r.subject().id, "grandchild");
    }

    #[test]
    fn summaries_preserve_code_and_visible_link_text() {
        assert_eq!(
            summary_text("## **进展**\n\n- [说明](https://example.org) 已更新 `src/x_y.rs`"),
            "进展 说明 已更新 src/x_y.rs"
        );
        assert_eq!(summary_text("**完成**  5/7\n下一步"), "完成 5/7 下一步");
        assert!(summary_text(&"字".repeat(600)).ends_with('…'));
    }

    #[test]
    fn arrows_walk_the_grid_row_by_row_and_across_groups() {
        let groups = [2, 5, 8];
        let step = |i, dir| grid_move(&groups, 4, Some(i), dir);
        assert_eq!(grid_move(&groups, 4, None, Move::Down), Some(0));
        assert_eq!(grid_move(&groups, 4, None, Move::Up), Some(14));
        assert_eq!(grid_move(&[0, 0, 0], 4, None, Move::Down), None);
        assert_eq!(step(0, Move::Right), Some(1));
        assert_eq!(step(1, Move::Right), Some(2));
        assert_eq!(step(14, Move::Right), Some(14));
        assert_eq!(step(0, Move::Left), Some(0));
        assert_eq!(step(2, Move::Left), Some(1));
        assert_eq!(step(1, Move::Down), Some(3));
        assert_eq!(step(3, Move::Down), Some(6));
        assert_eq!(step(5, Move::Down), Some(6));
        assert_eq!(step(6, Move::Down), Some(7));
        assert_eq!(step(4, Move::Down), Some(6));
        assert_eq!(step(13, Move::Down), Some(13));
        assert_eq!(step(11, Move::Up), Some(7));
        assert_eq!(step(7, Move::Up), Some(6));
        assert_eq!(step(9, Move::Up), Some(6));
        assert_eq!(step(6, Move::Up), Some(2));
        assert_eq!(step(3, Move::Up), Some(1));
        assert_eq!(step(0, Move::Up), Some(0));
        assert_eq!(grid_move(&[0, 3, 0], 4, Some(9), Move::Left), Some(1));
        assert_eq!(grid_move(&[3], 0, Some(1), Move::Down), Some(2));
    }
    #[test]
    fn a_parent_running_only_below_shows_its_children() {
        let mut parent = ws("root", "completed", Some("2026-11-24T08:31:44Z"), None);
        parent.summary = Some("上一次检查使用旧版快照".into());
        let mut a = ws(
            "duck",
            "running",
            Some("2026-11-24T09:20:51Z"),
            Some("root"),
        );
        a.summary = Some("校对第 8 页".into());
        let b = ws(
            "line",
            "running",
            Some("2026-11-24T09:20:40Z"),
            Some("root"),
        );
        let mid = ws("mid", "idle", Some("2026-11-20T00:00:00Z"), Some("root"));
        let c = ws(
            "devin",
            "running",
            Some("2026-11-24T09:20:53Z"),
            Some("mid"),
        );
        let other = ws("solo", "running", Some("2026-11-24T09:00:00Z"), None);
        let all = vec![parent.clone(), a, b, mid, c, other.clone()];
        let rows = group_rows(vec![parent, other], &all, shown);
        let root = rows.iter().find(|r| r.ws.id == "root").unwrap();
        assert_eq!(root.group, Group::Running);
        assert!(runs_below_only(root, &shown));
        // Header counts running workspaces, not cards.
        let running_rows: Vec<Row> = rows
            .iter()
            .filter(|r| r.group == Group::Running)
            .cloned()
            .collect();
        assert_eq!(running_rows.len(), 2);
        assert_eq!(running_count(&running_rows, &shown), 4);
        // Time comes from the freshest workspace below, not the parent.
        assert_eq!(latest_active(root), Some("2026-11-24T09:20:53Z"));
        // The line names the freshest running child, never the parent's summary.
        let line = below_line(root, &shown).unwrap();
        assert!(
            line.label.starts_with("devin（共 3 个在跑）"),
            "{}",
            line.label
        );
        assert!(!line.label.contains("旧版快照"));
        let solo = rows.iter().find(|r| r.ws.id == "solo").unwrap();
        assert!(!runs_below_only(solo, &shown) && below_line(solo, &shown).is_none());
        assert_eq!(latest_active(solo), Some("2026-11-24T09:00:00Z"));
    }

    #[test]
    fn below_line_carries_the_child_summary() {
        let parent = ws("root", "idle", None, None);
        let mut a = ws(
            "duck",
            "running",
            Some("2026-11-24T09:20:51Z"),
            Some("root"),
        );
        a.summary = Some("校对第 8 页".into());
        let all = vec![parent.clone(), a];
        let rows = group_rows(vec![parent], &all, shown);
        assert_eq!(
            below_line(&rows[0], &shown).unwrap().label,
            "duck：校对第 8 页"
        );
    }

    #[test]
    fn header_counts_dispatched_children_on_any_machine() {
        let mut gone = ws("old", "running", None, None);
        gone.archived = true;
        let mut remote = ws("duck", "running", None, Some("atlas"));
        remote.node = "runner-a".into();
        let all = vec![
            ws("console", "completed", None, None),
            ws("atlas", "completed", None, None),
            remote,
            ws("line", "running", None, Some("atlas")),
            ws("research", "starting", None, Some("line")),
            ws("tidy", "idle", None, Some("atlas")),
            gone,
        ];
        assert_eq!(running_labels(&all).len(), 3);
    }
}
