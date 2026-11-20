#![cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Repo {
    _temp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}
impl Repo {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("repo");
        let home = base.join("fixture-home");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&home).unwrap();
        let fixture = Self {
            _temp: temp,
            root,
            home,
        };
        fixture.git(&["init", "-b", "main"]);
        fixture.git(&["config", "user.name", "Fixture"]);
        fixture.git(&["config", "user.email", "fixture@example.test"]);
        fixture
    }
    fn git(&self, args: &[&str]) {
        let result = Command::new("/usr/bin/git")
            .current_dir(&self.root)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "fixture Git op failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.root.join(path), text).unwrap();
    }
    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-m", "fixture commit"]);
    }
    fn request(&self, root: &Path, opts: &[&str], collect: &[u8]) -> (bool, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_blazar-mcp"))
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .args([blazar_mcp::workspace::git::SUBCOMMAND, "--root"])
            .arg(root)
            .args(opts)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(collect).unwrap();
        let output = child.wait_with_output().unwrap();
        let out = String::from_utf8(output.stdout).unwrap();
        let (ready, body) = out.split_once('\n').unwrap();
        assert_eq!(ready, blazar_mcp::workspace::git::READY);
        let body = body
            .strip_prefix(blazar_mcp::workspace::git::PREPARED)
            .and_then(|s| s.strip_prefix('\n'))
            .unwrap_or(body);
        (output.status.success(), body.to_owned())
    }
    fn collect(&self, opts: &[&str]) -> String {
        let (ok, data) = self.request(&self.root, opts, b"collect\nrelease\n");
        assert!(ok, "helper rejected fixture");
        serde_json::from_str(&data).unwrap()
    }
    fn blocked(&self, opts: &[&str]) {
        let (ok, output) = self.request(&self.root, opts, b"collect\nrelease\n");
        assert!(!ok);
        assert!(output.is_empty(), "rejected request produced material");
    }
}
#[test]
fn staged_worktree_untracked_binary_and_deleted_ordinary_files() {
    let r = Repo::new();
    r.write("code.rs", "first line\n");
    r.write("deleted", "omitted history marker\n");
    r.commit();
    r.write("code.rs", "staged revision\n");
    r.git(&["add", "code.rs"]);
    r.write("code.rs", "worktree revision\n");
    r.write("-space and 'quotes'", "untracked addition\n");
    std::fs::write(r.root.join("binary"), [0, 0xff]).unwrap();
    std::fs::remove_file(r.root.join("deleted")).unwrap();
    let material = r.collect(&[]);
    for expected in [
        "-first line",
        "+staged revision",
        "-staged revision",
        "+worktree revision",
        "untracked addition",
        "[binary file]",
        "historical contents omitted",
        "-space and 'quotes'",
    ] {
        assert!(
            material.contains(expected),
            "missing {expected} in {material}"
        );
    }
    assert!(!material.contains("omitted history marker"));
    assert_eq!(
        r.request(&r.root, &[], b"collect\n"),
        (false, String::new())
    );
    assert_eq!(
        r.request(&r.root, &[], b"unsupported\n"),
        (false, String::new())
    );
}
#[test]
fn protected_index_and_rename_destinations_are_never_collected() {
    let r = Repo::new();
    r.write("normal", "allowed\n");
    r.write("private-file", "fixture excluded bytes\n");
    r.commit();
    let denied = r.root.join("private-file");
    let opts = ["--protect-path", denied.to_str().unwrap()];
    r.git(&["mv", "private-file", "innocuous"]);
    r.write("normal", "ordinary addition\n");
    r.blocked(&opts);
    r.git(&["reset", "--hard", "HEAD"]);
    std::fs::rename(r.root.join("private-file"), r.root.join("other")).unwrap();
    r.blocked(&opts);
    r.git(&["add", "-A"]);
    r.write("private-file", "replacement");
    r.blocked(&opts);
}
#[test]
fn pr_checks_intermediate_commits_and_supports_registered_worktrees() {
    let r = Repo::new();
    r.write("code", "base code\n");
    r.commit();
    let linked = r.home.join("worktree");
    r.git(&["worktree", "add", "-b", "feature", linked.to_str().unwrap()]);
    std::fs::write(linked.join("code"), "linked code\n").unwrap();
    let (ok, body) = r.request(&linked, &[], b"collect\nrelease\n");
    assert!(ok && body.contains("+linked code"));
    r.git(&["switch", "-c", "pr"]);
    r.write("code", "changed PR code\n");
    r.commit();
    assert!(
        r.collect(&["--pr", "--target", "main"])
            .contains("+changed PR code")
    );
    r.write("temporary-sensitive-name", "test fixture\n");
    r.commit();
    r.git(&["mv", "temporary-sensitive-name", "ordinary-looking"]);
    r.commit();
    let denied = r.root.join("temporary-sensitive-name");
    r.blocked(&[
        "--pr",
        "--target",
        "main",
        "--protect-path",
        denied.to_str().unwrap(),
    ]);
}
#[test]
fn unsafe_names_and_external_converters_never_reach_the_draft() {
    let r = Repo::new();
    r.write("code.txt", "original\n");
    r.write(".gitattributes", "*.txt diff=fake filter=fake\n");
    r.commit();
    r.git(&["config", "diff.fake.textconv", "touch forbidden-textconv"]);
    r.git(&["config", "diff.external", "touch forbidden-diff"]);
    r.write("code.txt", "changed safely\n");
    assert!(r.collect(&[]).contains("+changed safely"));
    assert!(!r.root.join("forbidden-textconv").exists() && !r.root.join("forbidden-diff").exists());
    r.write("line\nbreak", "fixture");
    r.blocked(&[]);
    std::fs::remove_file(r.root.join("line\nbreak")).unwrap();
    std::os::unix::fs::symlink(r.root.join("code.txt"), r.root.join("link")).unwrap();
    r.blocked(&[]);
    std::fs::remove_file(r.root.join("link")).unwrap();
    r.git(&["config", "filter.fake.clean", "touch forbidden-filter"]);
    assert!(r.collect(&[]).contains("+changed safely"));
    assert!(!r.root.join("forbidden-filter").exists());
}
#[test]
fn large_text_is_explicitly_truncated() {
    let r = Repo::new();
    r.write("code", "small\n");
    r.commit();
    r.write("code", &"hello\n".repeat(8000));
    let material = r.collect(&[]);
    assert!(material.contains("remaining diff omitted") && material.len() < 15_000);
}

#[test]
fn non_utf8_index_names_fail_before_material_even_on_utf8_only_filesystems() {
    let r = Repo::new();
    r.write("code", "fixture\n");
    r.commit();
    let git = |args: &[&str]| {
        let mut command = Command::new("/usr/bin/git");
        command
            .current_dir(&r.root)
            .env_clear()
            .env("HOME", &r.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("PATH", "/usr/bin:/bin")
            .args(args);
        command
    };
    let blob = git(&["rev-parse", "HEAD:code"]).output().unwrap().stdout;
    let mut record =
        format!("100644 {}\t", std::str::from_utf8(&blob).unwrap().trim()).into_bytes();
    record.extend_from_slice(b"odd-\xff\0");
    let mut child = git(&["update-index", "-z", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&record).unwrap();
    assert!(child.wait().unwrap().success());
    r.blocked(&[]);
}

#[test]
fn moved_workspace_cannot_release_prepared_material() {
    use std::io::{BufRead, BufReader, Read};
    let r = Repo::new();
    r.write("file", "old fixture\n");
    r.commit();
    r.write("file", "new fixture\n");
    let mut child = Command::new(env!("CARGO_BIN_EXE_blazar-mcp"))
        .env_clear()
        .env("HOME", &r.home)
        .env("PATH", "/usr/bin:/bin")
        .args([blazar_mcp::workspace::git::SUBCOMMAND, "--root"])
        .arg(&r.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), blazar_mcp::workspace::git::READY);
    input.write_all(b"collect\n").unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), blazar_mcp::workspace::git::PREPARED);
    std::fs::rename(&r.root, r.home.join("moved")).unwrap();
    std::fs::create_dir(&r.root).unwrap();
    input.write_all(b"release\n").unwrap();
    drop(input);
    let mut material = String::new();
    output.read_to_string(&mut material).unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(material.is_empty());
}
