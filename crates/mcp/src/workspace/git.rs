//! One-shot, source-side Git material for the explicit draft action. Never an MCP tool.
use std::collections::BTreeSet;
use std::io::{BufRead, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use blazar_vfs::WorkspaceDir;
use clap::Parser;

pub const SUBCOMMAND: &str = "__workspace-git-context";
pub const READY: &str = r#"{"git_context_version":1,"protected_paths_version":1}"#;
pub const PREPARED: &str = r#"{"material_ready":true}"#;
const METADATA: usize = 4 * 1024 * 1024;
const FILE: usize = 256 * 1024;
const OUTPUT: usize = 14_000;
const MAX_COMMITS: usize = 100;

#[derive(Parser)]
struct Options {
    #[arg(long)]
    root: PathBuf,
    #[arg(long)]
    pr: bool,
    #[arg(long)]
    target: Option<String>,
    #[arg(long = "protect-path")]
    protected: Vec<PathBuf>,
}

pub fn serve(args: &[String]) -> Result<()> {
    let options = Options::try_parse_from(
        std::iter::once(SUBCOMMAND).chain(args.iter().map(String::as_str)),
    )?;
    let scope = super::scoped_dir(&options.root, &options.protected)?;
    // This process serves one request. All Git subprocesses inherit this open directory,
    // including if another process swaps the path to a different checkout.
    rustix::process::fchdir(scope.checked_root()?)?;
    agree(READY, b"collect\n")?;
    let material = collect(&scope, options.pr, options.target.as_deref())?;
    agree(PREPARED, b"release\n")?;
    scope.checked_root()?;
    material.validate(&scope)?;
    println!("{}", serde_json::to_string(&material.text)?);
    Ok(())
}

fn agree(phase: &str, expected: &[u8]) -> Result<()> {
    println!("{phase}");
    std::io::stdout().flush()?;
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .take(9)
        .read_until(b'\n', &mut input)?;
    ensure!(input == expected, "Git context protocol mismatch");
    Ok(())
}

struct Material {
    text: String,
    mentioned: BTreeSet<String>,
    disclosed: BTreeSet<String>,
}

impl Material {
    fn validate(&self, scope: &WorkspaceDir) -> Result<()> {
        for path in &self.mentioned {
            authorize(scope, path)?;
        }
        ensure!(
            self.disclosed.iter().all(|p| scope.permits_git_file(p)),
            "Git path authorization changed"
        );
        Ok(())
    }
}

fn git() -> Command {
    let mut command = Command::new("/usr/bin/git");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.excludesFile=/dev/null",
            "-c",
            "diff.ignoreSubmodules=all",
        ]);
    command
}

fn bounded(mut command: Command, cap: usize) -> Result<(i32, Vec<u8>)> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .context("missing output")?
        .take(cap as u64 + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() > cap {
        let _ = child.kill();
        let _ = child.wait();
        bail!("Git context exceeds collection limit");
    }
    let status = child.wait()?;
    Ok((status.code().unwrap_or(-1), bytes))
}

fn query(args: &[&str]) -> Result<Vec<u8>> {
    let mut command = git();
    command.args(args);
    let (code, out) = bounded(command, METADATA)?;
    ensure!(code == 0, "Git metadata unavailable");
    Ok(out)
}

fn oid(raw: &str) -> Result<&str> {
    ensure!(
        matches!(raw.len(), 40 | 64) && raw.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid Git object id"
    );
    Ok(raw)
}

fn rev(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty() && !name.starts_with('-') && name.len() <= 256,
        "invalid Git reference"
    );
    let out = query(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{name}^{{commit}}"),
    ])?;
    Ok(oid(std::str::from_utf8(&out)?.trim())?.to_owned())
}

fn names(bytes: &[u8]) -> Result<impl Iterator<Item = Result<&str>>> {
    ensure!(
        bytes.is_empty() || bytes.last() == Some(&0),
        "unterminated Git path"
    );
    let body = bytes.strip_suffix(&[0]).unwrap_or_default();
    Ok(body
        .split(|c| *c == 0)
        .filter(|_| !bytes.is_empty())
        .map(|p| {
            ensure!(!p.is_empty(), "empty Git path");
            Ok(std::str::from_utf8(p)?)
        }))
}

struct Change {
    path: String,
    old: String,
    new: String,
    status: char,
    worktree: bool,
}

fn authorize(scope: &WorkspaceDir, path: &str) -> Result<()> {
    ensure!(
        scope.permits_git_path(path),
        "change set contains an unapproved path"
    );
    Ok(())
}

const RAW: &[&str] = &[
    "--raw",
    "-z",
    "--no-abbrev",
    "--no-renames",
    "--no-ext-diff",
    "--no-textconv",
    "--ignore-submodules=none",
];

fn changes(scope: &WorkspaceDir, prefix: &[&str], refs: &[&str]) -> Result<Vec<Change>> {
    let bytes = query(&[prefix, RAW, refs, &["--", "."]].concat())?;
    let mut fields = names(&bytes)?;
    let mut changes = Vec::new();
    while let Some(header) = fields.next() {
        let parts: Vec<_> = header?
            .strip_prefix(':')
            .context("invalid Git record")?
            .split_ascii_whitespace()
            .collect();
        ensure!(parts.len() == 5, "invalid Git change record");
        // With rename/copy detection disabled both sides appear as independent D/A
        // records. Reject unexpected formats instead of misinterpreting the second name.
        ensure!(
            matches!(parts[4], "M" | "A" | "D" | "T"),
            "unsupported Git change"
        );
        ensure!(
            parts[..2]
                .iter()
                .all(|mode| matches!(*mode, "000000" | "100644" | "100755")),
            "non-regular Git entry"
        );
        let path = fields.next().context("missing Git path")??;
        authorize(scope, path)?;
        changes.push(Change {
            path: path.to_owned(),
            old: oid(parts[2])?.to_owned(),
            new: oid(parts[3])?.to_owned(),
            status: parts[4].chars().next().unwrap(),
            worktree: false,
        });
    }
    Ok(changes)
}

fn allow_checkout() -> Result<()> {
    // Require an actual checkout root or Git's registered linked-worktree layout.
    // A handwritten .git pointer must not redirect blob reads to an unrelated repository.
    let meta = std::fs::symlink_metadata(".git")?;
    ensure!(meta.is_dir() || meta.is_file(), "unsupported Git directory");
    if meta.is_file() {
        let dir = query(&["rev-parse", "--absolute-git-dir"])?;
        let path = PathBuf::from(std::str::from_utf8(&dir)?.trim_end_matches('\n'));
        let read_small = |path: &Path| -> Result<String> {
            let m = std::fs::symlink_metadata(path)?;
            ensure!(
                m.is_file() && m.nlink() == 1 && m.len() < 4096,
                "invalid Git worktree registration"
            );
            Ok(std::fs::read_to_string(path)?
                .trim_end_matches('\n')
                .to_owned())
        };
        ensure!(
            path.parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "worktrees"),
            "unsupported Git directory"
        );
        let registered = PathBuf::from(read_small(&path.join("gitdir"))?);
        ensure!(
            read_small(&path.join("commondir"))? == "../.."
                && registered.is_absolute()
                && registered.canonicalize()? == Path::new(".git").canonicalize()?,
            "unregistered Git worktree"
        );
    }
    ensure!(
        query(&["rev-parse", "--show-prefix"])? == b"\n",
        "registered workspace must be the Git root"
    );
    // Unsupported configuration must not redirect the repository or fetch missing objects.
    // No Git command compares working-tree contents or invokes configured conversion drivers.
    let config = query(&[
        "config",
        "--local",
        "--no-includes",
        "--name-only",
        "--null",
        "--list",
    ])?;
    for name in names(&config)? {
        let key = name?.to_ascii_lowercase();
        ensure!(
            !key.starts_with("include.")
                && !key.starts_with("includeif.")
                && !matches!(
                    key.as_str(),
                    "core.worktree" | "extensions.worktreeconfig" | "extensions.partialclone"
                )
                && !key.ends_with(".promisor"),
            "unsupported Git repository configuration"
        );
    }
    Ok(())
}

// Git supplies only index metadata. In particular, even a repository filter configured
// while this draft is being collected cannot execute while Git compares working files.
fn working_changes(scope: &WorkspaceDir) -> Result<Vec<Change>> {
    let index = query(&["ls-files", "--stage", "--debug", "-z", "--", "."])?;
    let mut remaining = std::str::from_utf8(&index)?;
    let mut result = Vec::new();
    while !remaining.is_empty() {
        let (record, next) = remaining
            .split_once('\0')
            .context("invalid Git index path")?;
        let (fields, path) = record.split_once('\t').context("invalid Git index entry")?;
        let fields: Vec<_> = fields.split(' ').collect();
        ensure!(
            fields.len() == 3 && fields[2] == "0" && matches!(fields[0], "100644" | "100755"),
            "unsupported Git index entry"
        );
        let mut lines = next.splitn(6, '\n');
        let ctime = lines
            .next()
            .and_then(|s| s.strip_prefix("  ctime: "))
            .context("invalid Git index ctime")?;
        let mtime = lines
            .next()
            .and_then(|s| s.strip_prefix("  mtime: "))
            .context("invalid Git index mtime")?;
        let inode = lines
            .next()
            .and_then(|s| s.split_once("\tino: "))
            .context("invalid Git index inode")?
            .1
            .parse::<u32>()?;
        ensure!(
            lines.next().is_some_and(|s| s.starts_with("  uid: ")),
            "invalid Git index uid"
        );
        let (size, flags) = lines
            .next()
            .and_then(|s| s.strip_prefix("  size: "))
            .and_then(|s| s.split_once("\tflags: "))
            .context("invalid Git index size")?;
        ensure!(
            matches!(flags, "0" | "20004000"),
            "unsupported Git index flags"
        );
        let size = size.parse::<u32>()?;
        remaining = lines.next().context("incomplete Git index metadata")?;
        let old = oid(fields[1])?.to_owned();
        let status = if let Some(m) = scope.git_file_metadata(path) {
            let mode_matches = (fields[0] == "100755") == (m.mode() & 0o100 != 0);
            if mode_matches
                && m.ino() as u32 == inode
                && m.len() == u64::from(size)
                && ctime == format!("{}:{}", m.ctime(), m.ctime_nsec())
                && mtime == format!("{}:{}", m.mtime(), m.mtime_nsec())
            {
                continue;
            }
            if mode_matches { 'M' } else { 'T' }
        } else {
            authorize(scope, path)?;
            'D'
        };
        result.push(Change {
            path: path.to_owned(),
            old,
            new: String::new(),
            status,
            worktree: true,
        });
    }
    Ok(result)
}

fn collect(scope: &WorkspaceDir, pr: bool, target: Option<&str>) -> Result<Material> {
    allow_checkout()?;
    let mut grouped = Vec::new();
    let mut historical_paths = BTreeSet::new();
    if pr {
        ensure!(
            query(&["rev-parse", "--is-shallow-repository"])? == b"false\n",
            "incomplete Git history"
        );
        let head = rev("HEAD")?;
        let target = if let Some(t) = target {
            rev(t)?
        } else {
            [
                "refs/heads/main",
                "refs/heads/master",
                "refs/heads/develop",
                "refs/heads/trunk",
                "refs/remotes/origin/HEAD",
            ]
            .into_iter()
            .find_map(|t| rev(t).ok())
            .context("no target branch")?
        };
        let merge = query(&["merge-base", &head, &target])?;
        let base = oid(std::str::from_utf8(&merge)?.trim())?;
        let range = format!("{base}..{head}");
        let history = query(&["rev-list", "--max-count=101", &range])?;
        let commits: Vec<_> = std::str::from_utf8(&history)?.lines().collect();
        ensure!(
            commits.len() <= MAX_COMMITS,
            "Git history exceeds review limit"
        );
        // Check all parents of every commit, including paths removed or renamed again
        // before HEAD. Commit messages are not source files and are never sent.
        for commit in commits {
            for change in changes(
                scope,
                &["diff-tree", "--root", "-r", "-m", "--no-commit-id"],
                &[oid(commit)?],
            )? {
                historical_paths.insert(change.path);
                ensure!(
                    historical_paths.len() <= 8192,
                    "too many paths in Git history"
                );
            }
        }
        grouped.push((
            "branch",
            changes(
                scope,
                &["diff-tree", "-r", "--no-commit-id"],
                &[base, &head],
            )?,
        ));
    } else {
        grouped.push(("staged", changes(scope, &["diff", "--cached"], &[])?));
        let mut working = working_changes(scope)?;
        let fresh = query(&[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--",
            ".",
        ])?;

        for path in names(&fresh)? {
            let path = path?;
            authorize(scope, path)?;
            working.push(Change {
                path: path.to_owned(),
                old: String::new(),
                new: String::new(),
                status: 'A',
                worktree: true,
            });
        }
        grouped.push(("working tree", working));
    }

    let mut out = String::new();
    let tmp = tempfile::Builder::new()
        .prefix("blazar-describe-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let mut count = 0;
    let mut disclosed = BTreeSet::new();
    'groups: for (label, changes) in &grouped {
        for change in changes {
            count += 1;
            if count > 80 || out.len() + 256 >= OUTPUT {
                out.push_str("\n[remaining changes omitted: draft limit]\n");
                break 'groups;
            }
            if emit(scope, change, label, tmp.path(), &mut out)? {
                disclosed.insert(change.path.clone());
            }
            if out.len() > OUTPUT {
                let mut end = OUTPUT;
                while !out.is_char_boundary(end) {
                    end -= 1;
                }
                out.truncate(end);
                out.push_str("\n[remaining diff omitted: draft limit]\n");
                break 'groups;
            }
        }
    }
    historical_paths.extend(
        grouped
            .into_iter()
            .flat_map(|(_, changes)| changes.into_iter().map(|c| c.path)),
    );
    let material = Material {
        text: out,
        mentioned: historical_paths,
        disclosed,
    };
    material.validate(scope)?;
    Ok(material)
}

fn snapshot(id: &str) -> Result<Option<Vec<u8>>> {
    if id.is_empty() || id.bytes().all(|b| b == b'0') {
        return Ok(Some(Vec::new()));
    }
    oid(id)?;
    let size = query(&["cat-file", "-s", id])?;
    if std::str::from_utf8(&size)?.trim().parse::<usize>()? > FILE {
        return Ok(None);
    }
    let mut cmd = git();
    cmd.args(["cat-file", "blob", id]);
    let (code, data) = bounded(cmd, FILE)?;
    ensure!(code == 0, "Git blob unavailable");
    Ok(Some(data))
}

fn emit(
    scope: &WorkspaceDir,
    change: &Change,
    label: &str,
    temp: &Path,
    out: &mut String,
) -> Result<bool> {
    authorize(scope, &change.path)?;
    let path = serde_json::to_string(&change.path)?;
    let start = out.len();
    out.push_str(&format!("diff --git {path} [{label}, {}]\n", change.status));
    if !scope.permits_git_file(&change.path) || change.status == 'D' {
        out.push_str("[deleted or unavailable file; historical contents omitted]\n");
        return Ok(false);
    }
    let old = snapshot(&change.old)?;
    let new = if change.worktree {
        scope.read_bytes(&change.path, FILE as u64).ok()
    } else {
        snapshot(&change.new)?
    };
    let (Some(old), Some(new)) = (old, new) else {
        out.push_str("[file contents omitted: read limit]\n");
        return Ok(false);
    };
    if change.worktree && change.status == 'M' && old == new {
        out.truncate(start);
        return Ok(false);
    }
    if [&old, &new]
        .iter()
        .any(|b| b.contains(&0) || std::str::from_utf8(b).is_err())
    {
        out.push_str("[binary file]\n");
        return Ok(false);
    }
    // Diff only the already-authorized bytes, away from any project attributes/config.
    std::fs::write(temp.join("before"), &old)?;
    std::fs::write(temp.join("after"), &new)?;
    let mut diff = Command::new("/usr/bin/diff");
    diff.env_clear()
        .env("LC_ALL", "C")
        .current_dir(temp)
        .args(["-u", "before", "after"]);
    let (code, patch) = bounded(diff, FILE * 4)?;
    ensure!(matches!(code, 0 | 1), "cannot generate file diff");
    if code == 1 {
        let hunk = std::str::from_utf8(&patch)?
            .splitn(3, '\n')
            .nth(2)
            .context("invalid file diff")?;
        out.push_str(hunk);
    }
    Ok(code == 1)
}
