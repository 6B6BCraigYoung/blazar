use std::collections::VecDeque;

use anyhow::{Context, Result, ensure};
use blazar_vfs::{MAX_READ_BYTES, WorkspaceDir};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_json::Value;

use crate::remote::{glob_prefix, glob_regex};

const MAX_ENTRIES: usize = 20_000;
const MAX_SEARCH_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ROWS: usize = 1_000;
const MAX_PATTERN_BYTES: usize = 4_096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    path: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Content,
    Count,
    #[default]
    FilesWithMatches,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    glob: Option<String>,
    #[serde(default)]
    output_mode: Mode,
    #[serde(rename = "-i", default)]
    insensitive: bool,
    #[serde(default)]
    case_insensitive: bool,
    #[serde(rename = "-C", default)]
    context: u64,
}

fn check_pattern(s: &str) -> Result<()> {
    ensure!(
        !s.is_empty() && s.len() <= MAX_PATTERN_BYTES,
        "Pattern must contain 1 to {MAX_PATTERN_BYTES} bytes"
    );
    Ok(())
}

fn relative<'a>(path: &'a str, base: &str) -> &'a str {
    path.strip_prefix(base)
        .and_then(|p| p.strip_prefix('/'))
        .unwrap_or(path)
}

#[derive(Default)]
struct Output {
    text: String,
    rows: usize,
    truncated: bool,
}

impl Output {
    fn line(&mut self, line: &str) -> bool {
        if self.rows == MAX_ROWS || self.text.len() == super::MAX_TEXT {
            self.truncated = true;
            return false;
        }
        if self.rows > 0 {
            self.text.push('\n');
        }
        self.rows += 1;
        let remaining = super::MAX_TEXT - self.text.len();
        if line.len() > remaining {
            let mut end = remaining;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            self.text.push_str(&line[..end]);
            self.truncated = true;
            return false;
        }
        self.text.push_str(line);
        true
    }

    fn finish(mut self, empty: &str, incomplete: bool) -> String {
        if self.rows == 0 {
            self.text.push_str(empty);
        }
        if self.truncated {
            self.text.push_str("\n[Output truncated]");
        }
        if incomplete {
            self.text.push_str(
                "\n[Search incomplete: scan limit reached or entries could not be searched]",
            );
        }
        self.text
    }
}

pub(super) fn glob(root: &WorkspaceDir, args: &Value) -> Result<String> {
    let args: GlobArgs = serde_json::from_value(args.clone())?;
    check_pattern(&args.pattern)?;
    let pattern = blazar_vfs::safe_relative_path(&args.pattern)?;
    let re = glob_regex(&pattern).context("Invalid glob pattern")?;
    let base = match args.path.as_deref().unwrap_or(".") {
        "" | "." | "./" => String::new(),
        p => blazar_vfs::safe_relative_path(p)?,
    };
    let prefix = glob_prefix(&pattern);
    let start = [base.as_str(), prefix]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let scan = root.scan_files(&start, MAX_ENTRIES, &["node_modules"])?;
    ensure!(scan.directory.is_some(), "Glob path must be a directory");
    let mut out = Output::default();
    for file in scan.files {
        let name = relative(&file.path, &base);
        if re.is_match(name) && !out.line(name) {
            break;
        }
    }
    Ok(out.finish("No files found", scan.incomplete))
}

struct Filter {
    regex: Regex,
    basename: bool,
    exclude: bool,
}

impl Filter {
    fn new(pattern: &str) -> Result<Self> {
        check_pattern(pattern)?;
        let (exclude, pattern) = pattern
            .strip_prefix('!')
            .map_or((false, pattern), |p| (true, p));
        let basename = !pattern.contains('/');
        Ok(Self {
            regex: glob_regex(pattern.trim_start_matches('/').trim_start_matches("./"))
                .context("Invalid glob filter")?,
            basename,
            exclude,
        })
    }

    fn matches(&self, name: &str) -> bool {
        let name = if self.basename {
            name.rsplit('/').next().unwrap_or(name)
        } else {
            name
        };
        self.regex.is_match(name) != self.exclude
    }
}

fn matching_lines(out: &mut Output, path: &str, text: &str, regex: &Regex, context: usize) {
    let mut before: VecDeque<(usize, &str)> = VecDeque::with_capacity(context);
    let mut after = 0;
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        if regex.is_match(line) {
            for (num, saved) in before.drain(..) {
                if !out.line(&format!("{path}-{num}-{saved}")) {
                    return;
                }
            }
            if !out.line(&format!("{path}:{n}:{line}")) {
                return;
            }
            after = context;
        } else if after > 0 {
            if !out.line(&format!("{path}-{n}-{line}")) {
                return;
            }
            after -= 1;
        } else if context > 0 {
            if before.len() == context {
                before.pop_front();
            }
            before.push_back((n, line));
        }
    }
}

pub(super) fn grep(root: &WorkspaceDir, args: &Value) -> Result<String> {
    let args: GrepArgs = serde_json::from_value(args.clone())?;
    check_pattern(&args.pattern)?;
    let regex = RegexBuilder::new(&args.pattern)
        .case_insensitive(args.insensitive || args.case_insensitive)
        .size_limit(2 * 1024 * 1024)
        .build()
        .context("Invalid search regex")?;
    let filter = args.glob.as_deref().map(Filter::new).transpose()?;
    let scan = root.scan_files(args.path.as_deref().unwrap_or("."), MAX_ENTRIES, &[])?;
    let mut incomplete = scan.incomplete;
    let mut remaining = MAX_SEARCH_BYTES;
    let mut out = Output::default();
    let base = scan.directory.as_deref().unwrap_or("");
    for file in scan.files {
        if filter
            .as_ref()
            .is_some_and(|f| !f.matches(relative(&file.path, base)))
        {
            continue;
        }
        if file.size > MAX_READ_BYTES || file.size > remaining {
            incomplete = true;
            continue;
        }
        remaining -= file.size;
        let Ok(bytes) = root.read_bytes(&file.path, file.size) else {
            incomplete = true;
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        match args.output_mode {
            Mode::Content => matching_lines(
                &mut out,
                &file.path,
                text,
                &regex,
                args.context.min(20) as usize,
            ),
            Mode::Count => {
                let count = text.lines().filter(|line| regex.is_match(line)).count();
                if count > 0 {
                    out.line(&format!("{}:{count}", file.path));
                }
            }
            Mode::FilesWithMatches => {
                if text.lines().any(|line| regex.is_match(line)) {
                    out.line(&file.path);
                }
            }
        }
        if out.truncated {
            break;
        }
    }
    Ok(out.finish("No matches found", incomplete))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn queries_match_relative_globs_and_search_only_regular_utf8_text() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        fs::create_dir_all(dir.join("src/sub")).unwrap();
        fs::create_dir_all(dir.join("src/.GiT")).unwrap();
        fs::create_dir_all(dir.join("src/.blazar-write-test.lock")).unwrap();
        let grant = WorkspaceDir::open(&dir).unwrap();
        fs::write(
            dir.join("src/sub/app.rs"),
            "before\nNeedle\nneedle twice\nafter\n",
        )
        .unwrap();
        fs::write(dir.join("src/readme.md"), "needle\n").unwrap();
        fs::write(dir.join("src/binary.rs"), b"needle\0tail").unwrap();
        fs::write(dir.join("src/invalid.rs"), b"needle\n\xff").unwrap();
        fs::write(dir.join("src/.GiT/private"), "needle").unwrap();
        fs::write(dir.join("src/.blazar-write-test.lock/pending"), "needle").unwrap();
        fs::write(tmp.path().join("outside"), "needle").unwrap();
        symlink(tmp.path().join("outside"), dir.join("src/link.rs")).unwrap();
        assert_eq!(
            glob(&grant, &json!({"path":"src","pattern":"sub/**/*.{rs,md}"})).unwrap(),
            "sub/app.rs"
        );
        assert_eq!(
            grep(
                &grant,
                &json!({"path":"src","pattern":"needle","glob":"*.rs"})
            )
            .unwrap(),
            "src/sub/app.rs"
        );
        assert_eq!(
            grep(
                &grant,
                &json!({"pattern":"^needle","glob":"**/*.rs","output_mode":"count","-i":true})
            )
            .unwrap(),
            "src/sub/app.rs:2"
        );
        assert_eq!(grep(&grant, &json!({"path":"src","pattern":"^needle","case_insensitive":true,"glob":"*.rs","output_mode":"content","-C":1})).unwrap(),
            "src/sub/app.rs-1-before\nsrc/sub/app.rs:2:Needle\nsrc/sub/app.rs:3:needle twice\nsrc/sub/app.rs-4-after");
        assert_eq!(
            grep(
                &grant,
                &json!({"path":"src","pattern":"needle","glob":"!*.rs"})
            )
            .unwrap(),
            "src/readme.md"
        );
        assert!(grep(&grant, &json!({"pattern":"(?="})).is_err());
        assert!(glob(&grant, &json!({"pattern":"../**"})).is_err());
    }

    #[test]
    fn search_reaches_past_the_list_limit_and_marks_clipped_results() {
        let tmp = tempfile::tempdir().unwrap();
        let grant = WorkspaceDir::open(tmp.path()).unwrap();
        for i in 0..300 {
            fs::write(tmp.path().join(format!("file-{i:03}")), "x").unwrap();
        }
        let names = glob(&grant, &json!({"pattern":"file-*"})).unwrap();
        assert_eq!(names.lines().count(), 300);
        assert!(names.ends_with("file-299"));
        let names = grep(&grant, &json!({"pattern":"x"})).unwrap();
        assert_eq!(names.lines().count(), 300);
        fs::write(
            tmp.path().join("large-line"),
            "界".repeat(super::super::MAX_TEXT),
        )
        .unwrap();
        let text = grep(
            &grant,
            &json!({"pattern":"界","path":"large-line","output_mode":"content"}),
        )
        .unwrap();
        assert!(text.ends_with("[Output truncated]"));
        assert!(text.len() <= super::super::MAX_TEXT + 20);
        fs::File::create(tmp.path().join("oversize"))
            .unwrap()
            .set_len(MAX_READ_BYTES + 1)
            .unwrap();
        let text = grep(&grant, &json!({"pattern":"x","path":"oversize"})).unwrap();
        assert!(text.contains("[Search incomplete"));
    }
}
