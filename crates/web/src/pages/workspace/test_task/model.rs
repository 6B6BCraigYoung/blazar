use serde::{Deserialize, Serialize};

const VM_PREFIX: &str = "vm-sha256:";

pub fn valid_session_id(session: &str) -> bool {
    !session.is_empty()
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn valid_id(image: &str, prefix: &str) -> bool {
    image.strip_prefix(prefix).is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub image: String,
    pub argv: Vec<String>,
    pub files: Vec<String>,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Draft {
    pub image: String,
    pub use_vm: bool,
    pub vm_image: String,
    pub argv: String,
    pub files: String,
}

impl Draft {
    pub fn saved(profile: Option<&Profile>) -> Self {
        let Some(profile) = profile else {
            return Self::default();
        };
        let mut draft = Self {
            argv: serde_json::to_string_pretty(&profile.argv).unwrap_or_default(),
            files: profile.files.join("\n"),
            ..Self::default()
        };
        if profile.image.starts_with(VM_PREFIX) {
            draft.use_vm = true;
            draft.vm_image = profile.image.clone();
        } else {
            draft.image = profile.image.clone();
        }
        draft
    }

    pub fn profile(&self) -> Result<Profile, String> {
        let image = if self.use_vm {
            if !valid_id(&self.vm_image, VM_PREFIX) {
                return Err("请选择已导入的笔记本 Linux VM 环境。".into());
            }
            &self.vm_image
        } else {
            if !valid_id(&self.image, "sha256:") {
                return Err("请输入本地镜像的完整 sha256 ID。".into());
            }
            &self.image
        };
        let argv: Vec<String> =
            serde_json::from_str(&self.argv).map_err(|_| "程序与参数须为 JSON 字符串数组。")?;
        if argv
            .first()
            .is_none_or(|s| !s.starts_with('/') || s.len() < 2)
        {
            return Err("第一项须为测试环境内程序的绝对路径。".into());
        }
        let files: Vec<String> = self.files.lines().map(str::to_owned).collect();
        if files.is_empty() || files.len() > 256 || files.iter().any(|f| f.is_empty()) {
            return Err("每行填写一个具体文件的相对路径，最多 256 个。".into());
        }
        Ok(Profile {
            image: image.clone(),
            argv,
            files,
        })
    }
    pub fn matches(&self, profile: Option<&Profile>) -> bool {
        match profile {
            Some(p) => self.profile().as_ref() == Ok(p),
            None => {
                !self.use_vm
                    && self.image.is_empty()
                    && self.argv.is_empty()
                    && self.files.is_empty()
            }
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct Registration {
    pub workspace_id: String,
    pub name: String,
    pub node: String,
    pub path: String,
    pub location_grant: String,
    pub task_grant: Option<String>,
    pub profile: Option<Profile>,
    pub next_run: Option<String>,
    pub session_id: Option<String>,
    pub running: Option<ObservedRun>,
    #[serde(default = "source_oci_legacy_default")]
    pub source_oci_supported: bool,
    #[serde(default)]
    pub shell_writeback: bool,
    #[serde(default)]
    pub notebook_vm: Option<NotebookVm>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct NotebookVm {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub ssh_source: bool,
    #[serde(default)]
    pub environments: Vec<Environment>,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct Environment {
    pub image: String,
    pub label: String,
}

impl Environment {
    pub fn selectable(&self) -> bool {
        valid_id(&self.image, VM_PREFIX) && !self.label.trim().is_empty()
    }

    pub fn option_label(&self) -> String {
        let digest = self.image.trim_start_matches(VM_PREFIX);
        format!("{} · {}", self.label, digest.get(..12).unwrap_or(digest))
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct ObservedRun {
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub session_id: String,
    pub task_grant: String,
    pub attempt: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Review {
    pub ticket: Ticket,
    pub workspace_id: String,
    pub node: String,
    pub path: String,
    pub location: String,
    pub profile: Profile,
    pub vm_label: Option<String>,
    pub shell: bool,
    pub review_changes: bool,
}

#[derive(Deserialize)]
pub struct ShellPreview {
    pub session_id: String,
    pub task_grant: String,
    pub next_run: String,
    pub profile: Profile,
    #[serde(default)]
    pub review_changes: bool,
}

impl Review {
    pub fn shell_review(
        &self,
        preview: ShellPreview,
        command: &str,
        review_changes: bool,
    ) -> Option<Self> {
        let review = Self {
            profile: preview.profile,
            ticket: Ticket {
                session_id: preview.session_id,
                task_grant: preview.task_grant,
                attempt: preview.next_run,
            },
            shell: true,
            review_changes: preview.review_changes,
            ..self.clone()
        };
        self.matches_shell(&review, command, review_changes)
            .then_some(review)
    }

    pub fn matches_shell(&self, shown: &Self, command: &str, review_changes: bool) -> bool {
        !self.shell
            && shown.shell
            && shown.review_changes == review_changes
            && (!review_changes || self.vm_label.is_some())
            && self.workspace_id == shown.workspace_id
            && self.location == shown.location
            && self.node == shown.node
            && self.path == shown.path
            && self.vm_label == shown.vm_label
            && self.ticket.session_id == shown.ticket.session_id
            && self.ticket.task_grant == shown.ticket.task_grant
            && !shown.ticket.attempt.is_empty()
            && self.ticket.attempt != shown.ticket.attempt
            && self.profile.image == shown.profile.image
            && self.profile.files == shown.profile.files
            && !command.trim().is_empty()
            && shown.profile.argv == ["/bin/sh", "-c", command]
    }
}

fn source_oci_legacy_default() -> bool {
    true
}

impl Registration {
    pub fn has_source_profile(&self) -> bool {
        self.profile
            .as_ref()
            .is_some_and(|profile| valid_id(&profile.image, "sha256:"))
    }

    pub fn saved_draft(&self) -> Draft {
        let mut draft = Draft::saved(self.profile.as_ref());
        if self.profile.is_none() && !self.source_oci_supported {
            draft.use_vm = true;
        }
        draft
    }

    pub fn matches_draft(&self, draft: &Draft) -> bool {
        if self.profile.is_none() && !self.source_oci_supported {
            draft == &self.saved_draft()
        } else {
            draft.matches(self.profile.as_ref())
        }
    }

    pub fn vm_environments(&self) -> Option<&[Environment]> {
        self.notebook_vm
            .as_ref()
            .filter(|vm| {
                vm.supported && (self.node == "local" || vm.ssh_source && !self.node.is_empty())
            })
            .map(|vm| vm.environments.as_slice())
    }

    pub fn vm_environment(&self, image: &str) -> Option<&Environment> {
        self.vm_environments()?
            .iter()
            .find(|env| env.image == image && env.selectable())
    }

    pub fn editable_profile(&self, draft: &Draft) -> Result<Profile, String> {
        if !draft.use_vm && !self.source_oci_supported && !self.has_source_profile() {
            return Err(
                "此工作区无法在来源主机运行 Podman 测试。请选择笔记本离线 Linux VM。".into(),
            );
        }
        let profile = draft.profile()?;
        if draft.use_vm && self.vm_environment(&profile.image).is_none() {
            return Err(
                "此 VM 环境当前不可用。请在笔记本导入环境并刷新状态，或选择其他已导入环境。".into(),
            );
        }
        Ok(profile)
    }

    pub fn review(&self, draft: &Draft) -> Option<Review> {
        let profile = self.editable_profile(draft).ok()?;
        if self.running.is_some()
            || self.profile.as_ref() != Some(&profile)
            || !draft.use_vm && !self.source_oci_supported
        {
            return None;
        }
        let session = self.session_id.as_deref()?;
        if !valid_session_id(session) {
            return None;
        }
        let grant = self.task_grant.as_ref().filter(|v| !v.is_empty())?;
        let attempt = self.next_run.as_ref().filter(|v| !v.is_empty())?;
        Some(Review {
            shell: false,
            review_changes: false,
            workspace_id: self.workspace_id.clone(),
            node: self.node.clone(),
            path: self.path.clone(),
            location: self.location_grant.clone(),
            vm_label: self
                .vm_environment(&profile.image)
                .map(|env| env.label.clone()),
            profile,
            ticket: Ticket {
                session_id: session.into(),
                task_grant: grant.clone(),
                attempt: attempt.clone(),
            },
        })
    }
}

#[derive(Clone, Deserialize)]
pub struct Report {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    #[serde(default)]
    pub truncated: bool,
    pub receipt: Option<String>,
    pub share_preview: Option<String>,
    pub operation: Option<String>,
    #[serde(default)]
    pub changes: Vec<FileChange>,
    pub changes_notice: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub before: String,
    pub after: String,
    pub receipt: String,
    #[serde(skip)]
    pub status: ChangeStatus,
}

#[derive(Clone, Default)]
pub enum ChangeStatus {
    #[default]
    Ready,
    Applying,
    Applied,
    Failed(String),
}

pub fn text_summary(value: &str) -> String {
    let ending = if value.is_empty() {
        "空文件"
    } else if value.ends_with("\r\n") {
        "末尾 CRLF"
    } else if value.ends_with('\n') {
        "末尾 LF"
    } else if value.ends_with('\r') {
        "末尾 CR"
    } else {
        "末尾无换行"
    };
    format!("{ending} · {} 字节", value.len())
}

/// Printable ASCII JSON, including escaped spaces and invisible Unicode.
pub fn escaped_text(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::from("\"");
    for unit in value.encode_utf16() {
        match unit {
            9 => out.push_str("\\t"),
            10 => out.push_str("\\n"),
            13 => out.push_str("\\r"),
            34 => out.push_str("\\\""),
            92 => out.push_str("\\\\"),
            33..=126 => out.push(unit as u8 as char),
            _ => write!(out, "\\u{unit:04x}").unwrap(),
        }
    }
    out.push('"');
    out
}

fn valid_receipt(receipt: &str) -> bool {
    receipt.len() == 32
        && receipt
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Report {
    pub fn check_changes(&mut self, review: &Review) {
        if !review.shell || !review.review_changes || !self.matches_operation(true) {
            self.changes.clear();
            self.changes_notice = None;
            return;
        }
        let mut paths = std::collections::HashSet::new();
        let mut receipts = std::collections::HashSet::new();
        let valid = self.changes.len() <= 8
            && self.changes.iter().all(|c| {
                review.profile.files.contains(&c.path)
                    && paths.insert(&c.path)
                    && valid_receipt(&c.receipt)
                    && receipts.insert(&c.receipt)
                    && self.receipt.as_ref() != Some(&c.receipt)
                    && c.before.len() <= 16 * 1024
                    && c.after.len() <= 16 * 1024
            })
            && self.changes.iter().map(|c| c.before.len()).sum::<usize>() <= 64 * 1024
            && self.changes.iter().map(|c| c.after.len()).sum::<usize>() <= 64 * 1024;
        if !valid {
            self.changes.clear();
            self.changes_notice = Some("文件修改预览无效，请重新运行并核对。".into());
        }
    }
    pub fn matches_operation(&self, shell: bool) -> bool {
        self.operation.as_deref() == shell.then_some("shell")
    }

    pub fn take_share_receipt(&mut self) -> Option<String> {
        let receipt = self.receipt.take()?;
        (valid_receipt(&receipt)
            && self
                .share_preview
                .as_ref()
                .is_some_and(|s| !s.is_empty() && s.len() <= 320 * 1024))
        .then_some(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sharing_requires_a_single_receipt_and_the_bounded_server_preview() {
        let json = serde_json::json!({"exit_code":1,"stdout":"out","stderr":"err"});
        let original: Report = serde_json::from_value(json).unwrap();
        let good = "01ab".repeat(8);
        for (receipt, preview, valid) in [
            (None, None, false),
            (None, Some("preview".into()), false),
            (Some(good.clone()), None, false),
            (Some(good.clone()), Some(String::new()), false),
            (Some(good.clone()), Some("x".repeat(320 * 1024 + 1)), false),
            (Some("A".repeat(32)), Some("preview".into()), false),
            (Some(good.clone()), Some("preview".into()), true),
        ] {
            let mut report = Report {
                receipt,
                share_preview: preview,
                ..original.clone()
            };
            assert_eq!(report.take_share_receipt(), valid.then(|| good.clone()));
            assert!(report.take_share_receipt().is_none());
        }
    }
    fn sample() -> Registration {
        Registration {
            workspace_id: "w".into(),
            name: "test".into(),
            node: "local".into(),
            path: "/work".into(),
            location_grant: "l".into(),
            task_grant: Some("g".into()),
            profile: Some(Profile {
                image: format!("sha256:{}", "f".repeat(64)),
                argv: vec!["/bin/check".into(), "".into(), "unit test".into()],
                files: vec!["src/a b".into()],
            }),
            session_id: Some("s".into()),
            next_run: Some("one".into()),
            running: None,
            shell_writeback: false,
            notebook_vm: None,
            source_oci_supported: true,
        }
    }
    #[test]
    fn only_an_exact_saved_profile_and_issued_attempt_can_be_confirmed() {
        let mut reg = sample();
        let draft = Draft::saved(reg.profile.as_ref());
        assert_eq!(draft.profile().unwrap(), reg.profile.clone().unwrap());
        let first = reg.review(&draft).unwrap();
        let mut dirty = draft.clone();
        dirty.files.push_str("\nmore");
        assert!(reg.review(&dirty).is_none());
        reg.next_run = Some("two".into());
        assert!(reg.review(&draft).unwrap() != first);
        reg.running = Some(ObservedRun {
            session_id: "other".into(),
        });
        assert!(reg.review(&draft).is_none());
        reg.running = None;
        reg.session_id = None;
        assert!(reg.review(&draft).is_none());
    }
    #[test]
    fn temporary_shell_uses_only_the_exact_server_preview_for_this_session() {
        let reg = sample();
        let profile = reg.profile.clone().unwrap();
        let base = reg.review(&Draft::saved(Some(&profile))).unwrap();
        let script = "printf '%s\\n' \"$PWD\"\ncat 'src/a b'";
        let reply = || ShellPreview {
            review_changes: false,
            session_id: base.ticket.session_id.clone(),
            task_grant: base.ticket.task_grant.clone(),
            next_run: "temporary-attempt".into(),
            profile: Profile {
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                ..profile.clone()
            },
        };
        let valid = base.shell_review(reply(), script, false).unwrap();
        assert_eq!(valid.profile.argv[2], script);
        assert_eq!(reg.profile.as_ref(), Some(&profile));
        assert!(!base.matches_shell(&valid, "changed", false));
        let mut changed = reply();
        changed.session_id = "other".into();
        assert!(base.shell_review(changed, script, false).is_none());
        let mut changed = reply();
        changed.task_grant = "old".into();
        assert!(base.shell_review(changed, script, false).is_none());
        let mut changed = reply();
        changed.profile.files.push("unselected".into());
        assert!(base.shell_review(changed, script, false).is_none());
        let mut changed = reply();
        changed.profile.image = format!("sha256:{}", "0".repeat(64));
        assert!(base.shell_review(changed, script, false).is_none());
        let mut changed = reply();
        changed.next_run = base.ticket.attempt.clone();
        assert!(base.shell_review(changed, script, false).is_none());
    }
    #[test]
    fn reports_keep_exit_and_raw_output_separate() {
        let mut report: Report = serde_json::from_str(
            r#"{"exit_code":7,"stdout":"a","stderr":"<raw>","truncated":true}"#,
        )
        .unwrap();
        assert!(report.matches_operation(false));
        assert!(!report.matches_operation(true));
        report.operation = Some("shell".into());
        assert!(!report.matches_operation(false));
        assert!(report.matches_operation(true));
        report.operation = Some("unknown".into());
        assert!(!report.matches_operation(false) && !report.matches_operation(true));
        assert_eq!(
            (
                report.exit_code,
                report.stdout.as_str(),
                report.stderr.as_str(),
                report.truncated
            ),
            (7, "a", "<raw>", true)
        );
    }

    #[test]
    fn file_previews_require_a_reviewed_shell_and_unique_registered_files_and_receipts() {
        let reg = sample();
        let mut review = reg.review(&Draft::saved(reg.profile.as_ref())).unwrap();
        let file = serde_json::json!({
            "path": review.profile.files[0], "before": "before", "after": "after", "receipt": "4a".repeat(16)
        });
        let report = |changes| {
            serde_json::from_value::<Report>(serde_json::json!({
            "operation":"shell","exit_code":0,"truncated":false,"stdout":"out","stderr":"",
            "changes":changes, "changes_notice":"local preview", "receipt":"5a".repeat(16),"share_preview":"share text"
        })).unwrap()
        };
        let mut unapproved = report(vec![file.clone()]);
        review.shell = true;
        unapproved.check_changes(&review);
        assert!(unapproved.changes.is_empty() && unapproved.changes_notice.is_none());
        review.review_changes = true;
        let mut valid = report(vec![file.clone()]);
        valid.check_changes(&review);
        assert_eq!(valid.changes.len(), 1);
        assert!(valid.take_share_receipt().is_some());
        for (key, value) in [
            ("path", "unregistered".into()),
            ("receipt", "5a".repeat(16)),
            ("receipt", "bogus".into()),
            ("after", "界".repeat(5462)),
        ] {
            let mut other = file.clone();
            other[key] = value.into();
            let mut invalid = report(vec![other]);
            invalid.check_changes(&review);
            assert!(invalid.changes.is_empty());
            assert!(invalid.changes_notice.unwrap().contains("无效"));
        }
        let mut duplicates = report(vec![file.clone(), file]);
        duplicates.check_changes(&review);
        assert!(duplicates.changes.is_empty());
    }

    #[test]
    fn escaped_text_preserves_whitespace_and_invisible_characters_unambiguously() {
        for text in [
            "",
            "\n",
            " \r\n",
            "\t",
            "\\u0020",
            "\"",
            "界\u{200b}\u{202e}\u{7f}🙃",
        ] {
            let escaped = escaped_text(text);
            assert!(escaped.bytes().all(|b| (33..=126).contains(&b)));
            assert_eq!(serde_json::from_str::<String>(&escaped).unwrap(), text);
        }
        assert!(text_summary("a").contains("无换行") && text_summary("a\r\n").contains("CRLF"));
        assert_ne!(escaped_text("a "), escaped_text("a"));
    }

    #[test]
    fn legacy_payload_remains_source_linux_and_contains_only_original_fields() {
        let reg: Registration = serde_json::from_value(serde_json::json!({
            "workspace_id":"w", "name":"W", "node":"local", "path":"/w",
            "location_grant":"l", "task_grant":"g", "next_run":"one",
            "session_id":"s", "running":null,
            "profile":{"image": format!("sha256:{}", "1".repeat(64)), "argv":["/usr/bin/test","", "a b"], "files":["p"]}
        })).unwrap();
        assert!(reg.vm_environments().is_none());
        let d = Draft::saved(reg.profile.as_ref());
        assert!(!d.use_vm);
        let review = reg.review(&d).unwrap();
        assert!(review.vm_label.is_none());
        assert_eq!(
            serde_json::to_value(review.profile).unwrap(),
            serde_json::json!({
                "image":format!("sha256:{}", "1".repeat(64)), "argv":["/usr/bin/test","", "a b"], "files":["p"]
            })
        );
    }

    #[test]
    fn unsupported_source_oci_keeps_old_edits_and_defaults_new_registrations_to_vm() {
        let mut r = sample();
        r.source_oci_supported = false;
        let old = r.saved_draft();
        assert!(!old.use_vm && r.matches_draft(&old));
        assert!(r.editable_profile(&old).is_ok());
        assert!(r.review(&old).is_none()); // Even if an outdated Hub response contained a ticket.
        let mut edit = old.clone();
        edit.files.push_str("\nCargo.toml");
        assert!(r.editable_profile(&edit).is_ok() && !r.matches_draft(&edit));
        r.profile = None;
        assert!(r.editable_profile(&old).is_err());
        let draft = r.saved_draft();
        assert!(draft.use_vm && r.matches_draft(&draft));
        r.source_oci_supported = true;
        assert!(!r.saved_draft().use_vm);
    }

    #[test]
    fn vm_requires_the_exact_advertised_environment_on_the_laptop() {
        let mut reg = sample();
        let id = format!("vm-sha256:{}", "f".repeat(64));
        let mut d = Draft::saved(reg.profile.as_ref());
        let original = d.profile().unwrap();
        d.use_vm = true;
        d.vm_image = id.clone();
        assert!(reg.editable_profile(&d).is_err());
        reg.notebook_vm = Some(NotebookVm {
            supported: true,
            ssh_source: false,
            environments: vec![Environment {
                image: id.clone(),
                label: "Unit tests".into(),
            }],
        });
        assert_eq!(
            reg.vm_environment(&id).unwrap().option_label(),
            "Unit tests · ffffffffffff"
        );
        let profile = reg.editable_profile(&d).unwrap();
        assert_eq!(profile.argv, original.argv);
        assert_eq!(profile.files, original.files);
        assert_eq!(profile.image, id);
        assert!(reg.review(&d).is_none()); // unsaved change
        reg.profile = Some(profile);
        let restored = Draft::saved(reg.profile.as_ref());
        let captured = reg.review(&restored).unwrap();
        assert_eq!(captured.node, "local");
        assert_eq!(captured.vm_label.as_deref(), Some("Unit tests"));
        assert_eq!(captured.profile.image, id);

        d.use_vm = false;
        assert_eq!(reg.editable_profile(&d).unwrap(), original); // switching back restores the OCI draft
        d.image = id;
        assert!(reg.editable_profile(&d).is_err()); // free text in the OCI field cannot select a VM
        reg.node = "remote-source".into();
        assert!(reg.vm_environments().is_none());
        assert!(reg.review(&restored).is_none());
        reg.node = "local".into();
        reg.notebook_vm.as_mut().unwrap().supported = false;
        assert!(reg.review(&restored).is_none());
        let vm = reg.notebook_vm.as_mut().unwrap();
        vm.supported = true;
        vm.environments[0].image = format!("vm-sha256:{}", "e".repeat(64));
        assert!(reg.review(&restored).is_none()); // same label refers to a different image
        reg.notebook_vm.as_mut().unwrap().environments.clear();
        assert!(reg.editable_profile(&restored).is_err());
        reg.notebook_vm = serde_json::from_str(r#"{"supported":false}"#).unwrap();
        assert!(reg.vm_environments().is_none());
    }

    #[test]
    fn configuration_does_not_need_a_session_and_parse_failures_keep_all_editor_text() {
        let mut reg = sample();
        reg.session_id = None;
        reg.next_run = None;
        let mut draft = Draft::saved(reg.profile.as_ref());
        assert!(draft.matches(reg.profile.as_ref()));
        draft.argv = "invalid text".into();
        assert!(draft.profile().is_err());
        assert_eq!(draft.argv, "invalid text");
        draft.argv = r#"["/bin/test"," --exact ",""]"#.into();
        assert_eq!(draft.profile().unwrap().argv[1], " --exact ");
    }
}
