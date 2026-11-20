use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use blazar_transport::{ExecSpec, LocalTransport, NodeTransport};
use serde_json::json;

use crate::api::Shared;

#[must_use]
pub fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let tok = s.split_whitespace().find(|t| {
        t.trim_start_matches('v')
            .starts_with(|c: char| c.is_ascii_digit())
    })?;
    let mut it = tok
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|x| !x.is_empty())
        .map(|x| x.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next().flatten().unwrap_or(0)))
}

fn fmt_version(v: (u64, u64, u64)) -> String {
    format!("{}.{}.{}", v.0, v.1, v.2)
}

pub(crate) fn sha256_digest(raw: &str) -> Option<&str> {
    let digest = raw.trim();
    (digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())).then_some(digest)
}

fn npm_dist(meta: &serde_json::Value) -> Result<(&str, &str), String> {
    use base64::Engine;

    let url = meta["dist"]["tarball"]
        .as_str()
        .ok_or("the npm release has no download URL")?;
    let sri = meta["dist"]["integrity"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha512-"))
        .ok_or("the npm release has no sha512 checksum")?;
    let parsed = reqwest::Url::parse(url).map_err(|_| "the npm download URL is invalid")?;
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("registry.npmjs.org")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port_or_known_default() != Some(443)
        || parsed.fragment().is_some()
    {
        return Err("the npm download URL must come from the official HTTPS registry".into());
    }
    let digest = base64::engine::general_purpose::STANDARD
        .decode(sri)
        .map_err(|_| "the npm sha512 checksum is malformed")?;
    if digest.len() != 64 {
        return Err("the npm sha512 checksum has the wrong length".into());
    }
    Ok((url, sri))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

async fn local_version(runtime: &str) -> Option<(u64, u64, u64)> {
    let script = format!("{}\n{runtime} --version", blazar_transport::PATH_PRELUDE);
    let out = LocalTransport
        .exec(ExecSpec::new("bash").arg("-lc").arg(script))
        .await
        .ok()?;
    parse_version(&out.stdout)
}

pub(crate) async fn exports(st: &Shared, node: &str) -> String {
    crate::proxy::node_net_env(st, node)
        .await
        .iter()
        .map(|(k, v)| format!("export {k}={}\n", shell_quote(v)))
        .collect()
}

pub(crate) async fn run(
    st: &Shared,
    node: &str,
    script: &str,
    secs: u64,
) -> Result<String, String> {
    let t = st.transport(node);
    let fut = t.exec(ExecSpec::new("bash").arg("-lc").arg(script));
    match tokio::time::timeout(Duration::from_secs(secs), fut).await {
        Ok(Ok(out)) => Ok(format!("{}{}", out.stdout, out.stderr)),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timed out".into()),
    }
}

pub async fn remote_version(st: &Shared, node: &str, runtime: &str) -> Option<(u64, u64, u64)> {
    let script = format!(
        "{}\n{runtime} --version 2>/dev/null",
        blazar_transport::PATH_PRELUDE
    );
    parse_version(&run(st, node, &script, 30).await.ok()?)
}

async fn other_nodes(st: &Shared, node: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM nodes WHERE name != ?1 AND name != 'local' AND (role IS NULL OR role != 'personal') AND (network IS NOT 'easytier' OR role = 'dev') ORDER BY name")
        .bind(node)
        .fetch_all(st.db.pool())
        .await
        .unwrap_or_default()
}

pub(crate) fn ssh_target(st: &Shared, node: &str) -> String {
    st.transport(node).target().to_owned()
}

fn scp_remote_path(target: &str, path: &str) -> Result<String, String> {
    blazar_transport::validate_ssh_target(target).map_err(|e| e.to_string())?;
    let (user, host) = target
        .split_once('@')
        .map_or((None, target), |(user, host)| (Some(user), host));
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    Ok(match user {
        Some(user) => format!("{user}@{host}:{path}"),
        None => format!("{host}:{path}"),
    })
}

async fn scp(args: &[&str]) -> Result<(), String> {
    let out = tokio::process::Command::new("scp")
        .args(["-q", "-o", "BatchMode=yes", "-o", "ConnectTimeout=15"])
        .args(args)
        .output()
        .await
        .map_err(|e| format!("couldn't start scp: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr)
            .trim()
            .chars()
            .take(200)
            .collect())
    }
}

async fn scp3(src: &str, src_path: &str, dst: &str, dst_path: &str) -> Result<(), String> {
    let src = scp_remote_path(src, src_path)?;
    let dst = scp_remote_path(dst, dst_path)?;
    scp(&["-3", "--", &src, &dst]).await
}

pub(crate) async fn scp_up(
    local: &std::path::Path,
    dst: &str,
    dst_path: &str,
) -> Result<(), String> {
    let dst = scp_remote_path(dst, dst_path)?;
    scp(&["--", &local.to_string_lossy(), &dst]).await
}

const PLATFORM_SH: &str = r#"uname -s; uname -m
if [ -f /lib/libc.musl-x86_64.so.1 ] || [ -f /lib/libc.musl-aarch64.so.1 ] || ldd /bin/ls 2>&1 | grep -q musl; then echo musl; else echo gnu; fi"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Platform {
    pub(crate) os: &'static str,
    pub(crate) arch: &'static str,
    musl: bool,
}

impl Platform {
    fn claude(&self) -> String {
        format!(
            "{}-{}{}",
            self.os,
            self.arch,
            if self.musl { "-musl" } else { "" }
        )
    }

    fn codex(&self) -> (String, String) {
        let triple = match (self.os, self.arch) {
            ("darwin", "arm64") => "aarch64-apple-darwin",
            ("darwin", _) => "x86_64-apple-darwin",
            (_, "arm64") => "aarch64-unknown-linux-musl",
            _ => "x86_64-unknown-linux-musl",
        };
        (format!("{}-{}", self.os, self.arch), triple.to_owned())
    }
}

fn parse_platform(raw: &str) -> Result<Platform, String> {
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let os = match lines.next() {
        Some("Linux") => "linux",
        Some("Darwin") => "darwin",
        other => return Err(format!("unsupported OS: {}", other.unwrap_or("unknown"))),
    };
    let arch = match lines.next() {
        Some("x86_64" | "amd64") => "x64",
        Some("aarch64" | "arm64") => "arm64",
        other => {
            return Err(format!(
                "unsupported CPU architecture: {}",
                other.unwrap_or("unknown")
            ));
        }
    };
    let musl = os == "linux" && lines.next() == Some("musl");
    Ok(Platform { os, arch, musl })
}

pub(crate) async fn platform(st: &Shared, node: &str) -> Result<Platform, String> {
    parse_platform(&run(st, node, PLATFORM_SH, 30).await?)
}

const CLAUDE_DIST: &str = "https://downloads.claude.ai/claude-code-releases";

pub(crate) fn http() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())
}

async fn claude_latest() -> Result<(u64, u64, u64), String> {
    let text = http()?
        .get(format!("{CLAUDE_DIST}/latest"))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("couldn't look up the latest Claude Code version: {e}"))?
        .text()
        .await
        .map_err(|e| e.to_string())?;
    parse_version(&text)
        .ok_or_else(|| "the latest Claude Code version number is malformed".to_owned())
}

async fn claude_checksum(v: &str, platform: &str) -> Result<String, String> {
    let manifest: serde_json::Value = http()?
        .get(format!("{CLAUDE_DIST}/{v}/manifest.json"))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("couldn't fetch the Claude Code {v} release manifest: {e}"))?
        .bytes()
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| format!("the Claude Code {v} release manifest is malformed"))?;
    manifest["platforms"][platform]["checksum"]
        .as_str()
        .and_then(sha256_digest)
        .map(str::to_owned)
        .ok_or_else(|| format!("Claude Code {v} has no build for {platform}"))
}

pub(crate) fn cache_dir(st: &Shared) -> std::path::PathBuf {
    st.mesh_ctx
        .staging_dir
        .parent()
        .map_or_else(std::env::temp_dir, std::path::Path::to_path_buf)
        .join("agent-cache")
}

pub(crate) async fn cached_download(
    path: &std::path::Path,
    url: &str,
    sha256: &str,
) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let hex = |d: &[u8]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
    if let Ok(bytes) = tokio::fs::read(path).await
        && hex(&Sha256::digest(&bytes)) == sha256
    {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|e| e.to_string())?;
    }
    let part = path.with_extension("part");
    let mut resp = http()?
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("download on this computer failed: {e}"))?;
    let mut file = tokio::fs::File::create(&part)
        .await
        .map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("download on this computer was interrupted: {e}"))?
    {
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
    }
    file.flush().await.map_err(|e| e.to_string())?;
    drop(file);
    if hex(&hash.finalize()) != sha256 {
        let _ = tokio::fs::remove_file(&part).await;
        return Err("the file downloaded on this computer failed the checksum".into());
    }
    tokio::fs::rename(&part, path)
        .await
        .map_err(|e| e.to_string())
}

pub const MANAGED_BIN: &str = ".blazar/bin";

fn claude_install_script(v: &str, sha256: &str, source: &str) -> String {
    format!(
        r#"set -e
umask 022
R="$HOME/.blazar/agents/claude/{v}"
F="$R/claude.part"
mkdir -p "$R" "$HOME/{MANAGED_BIN}"
{source}
S=$( (sha256sum "$F" 2>/dev/null || shasum -a 256 "$F") | cut -d' ' -f1)
[ "$S" = {sum} ] || {{ rm -f "$F"; echo "checksum mismatch" >&2; exit 1; }}
chmod +x "$F" && mv -f "$F" "$R/claude"
ln -sfn "$R/claude" "$HOME/{MANAGED_BIN}/claude"
"#,
        sum = shell_quote(sha256),
    )
}

async fn install_claude(st: &Shared, node: &str, want: (u64, u64, u64)) -> Result<String, String> {
    let v = fmt_version(want);
    let p = platform(st, node).await?;
    let plat = p.claude();
    let sum = claude_checksum(&v, &plat).await?;
    let url = format!("{CLAUDE_DIST}/{v}/{plat}/claude");
    let fetch = format!(
        "curl -fsSL --connect-timeout 15 --max-time 900 --speed-limit 50000 --speed-time 30 --retry 2 -o \"$F\" -- {u} 2>/dev/null || wget -q -T 30 -t 2 -O \"$F\" -- {u}",
        u = shell_quote(&url)
    );
    let script = format!(
        "{}{}",
        exports(st, node).await,
        claude_install_script(&v, &sum, &fetch)
    );
    let remote_log = run(st, node, &script, 900).await.unwrap_or_else(|e| e);
    if remote_version(st, node, "claude").await == Some(want) {
        return Ok(format!(
            "Installed Claude Code {v} on {node} (official release, sha256 verified)"
        ));
    }
    // 本机没有“由别处下载再传过来”的退路，后面的 scp 兜底只对远端有意义。
    if node == "local" {
        return Err(format!(
            "Couldn't download Claude Code {v}: {}",
            remote_log.lines().last().unwrap_or("").trim()
        ));
    }

    let target = ssh_target(st, node);
    let dst = format!(".blazar/agents/claude/{v}/claude.part");
    let local = cache_dir(st)
        .join("claude")
        .join(&v)
        .join(&plat)
        .join("claude");
    let pushed = match cached_download(&local, &url, &sum).await {
        Ok(()) => {
            let _ = run(
                st,
                node,
                &format!("mkdir -p ~/.blazar/agents/claude/{v}"),
                30,
            )
            .await;
            scp_up(&local, &target, &dst).await
        }
        Err(e) => Err(e),
    };
    if pushed.is_ok() {
        let _ = run(st, node, &claude_install_script(&v, &sum, ":"), 120).await;
        if remote_version(st, node, "claude").await == Some(want) {
            return Ok(format!(
                "{node} couldn't download it, so this computer downloaded Claude Code {v} and copied it over (sha256 verified)"
            ));
        }
    }

    for src in other_nodes(st, node).await {
        if remote_version(st, &src, "claude").await != Some(want)
            || platform(st, &src).await.ok().as_ref() != Some(&p)
        {
            continue;
        }
        let Ok(path) = run(
            st,
            &src,
            &format!(
                "{}\nreadlink -f \"$(command -v claude)\"",
                blazar_transport::PATH_PRELUDE
            ),
            30,
        )
        .await
        else {
            continue;
        };
        let path = path.trim();
        if !path.starts_with('/') {
            continue;
        }
        let _ = run(
            st,
            node,
            &format!("mkdir -p ~/.blazar/agents/claude/{v}"),
            30,
        )
        .await;
        if let Err(e) = scp3(&ssh_target(st, &src), path, &target, &dst).await {
            tracing::warn!(target: "blazar::remote_cli", "从 {src} 拷 claude 到 {node} 失败：{e}");
            continue;
        }
        let _ = run(st, node, &claude_install_script(&v, &sum, ":"), 120).await;
        if remote_version(st, node, "claude").await == Some(want) {
            return Ok(format!(
                "Downloads failed, so Claude Code {v} was copied over from {src} (sha256 verified)"
            ));
        }
    }
    Err(format!(
        "Couldn't install Claude Code {v} on {node}: the download there failed ({}), {}, and no other machine has this version to copy from",
        remote_log.lines().last().unwrap_or("").trim(),
        match pushed {
            Ok(()) => "the copy from this computer failed verification".to_owned(),
            Err(e) => format!("copying from this computer failed too ({e})"),
        }
    ))
}

fn codex_install_script(v: &str, triple: &str, sri_b64: &str, source: &str) -> String {
    format!(
        r#"set -e
umask 022
T={triple}
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
{source}
[ "$(openssl dgst -sha512 -binary "$TMP/pkg.tgz" | openssl base64 -A)" = {sri_b64} ] || {{ echo checksum mismatch; exit 1; }}
tar xzf "$TMP/pkg.tgz" -C "$TMP"
R=$HOME/.blazar/agents/codex/{v}
rm -rf "$R"; mkdir -p "$(dirname "$R")" "$HOME/{MANAGED_BIN}"
cp -a "$TMP/package/vendor/$T" "$R"
for b in "$R"/bin/*; do ln -sfn "$b" "$HOME/{MANAGED_BIN}/$(basename "$b")"; done
"#,
        sri_b64 = shell_quote(sri_b64),
    )
}

async fn codex_latest() -> Result<(u64, u64, u64), String> {
    let meta: serde_json::Value = http()?
        .get("https://registry.npmjs.org/@openai%2fcodex/latest")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("couldn't look up the latest Codex version: {e}"))?
        .bytes()
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| "the Codex release info is malformed".to_owned())?;
    meta["version"]
        .as_str()
        .and_then(parse_version)
        .ok_or_else(|| "the latest Codex version number is malformed".to_owned())
}

async fn install_codex(st: &Shared, node: &str, want: (u64, u64, u64)) -> Result<String, String> {
    let v = fmt_version(want);
    let (npm_plat, triple) = platform(st, node).await?.codex();
    let meta: serde_json::Value = http()?
        .get(format!(
            "https://registry.npmjs.org/@openai%2fcodex/{v}-{npm_plat}"
        ))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("couldn't fetch the Codex {v} release info from npm: {e}"))?
        .bytes()
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or_else(|| "couldn't fetch the Codex release info from npm".to_owned())?;
    let (url, sri) = npm_dist(&meta)?;
    let remote_fetch = format!(
        "curl -fsSL --connect-timeout 15 --max-time 900 --speed-limit 50000 --speed-time 30 --retry 2 -o \"$TMP/pkg.tgz\" -- {u} 2>/dev/null || wget -q -T 30 -t 2 -O \"$TMP/pkg.tgz\" -- {u}",
        u = shell_quote(url)
    );
    let script = format!(
        "{}{}",
        exports(st, node).await,
        codex_install_script(&v, &triple, sri, &remote_fetch)
    );
    let remote_log = run(st, node, &script, 900).await.unwrap_or_else(|e| e);
    if remote_version(st, node, "codex").await == Some(want) {
        return Ok(format!(
            "Installed Codex {v} on {node} (official npm registry, sha512 verified)"
        ));
    }
    if node == "local" {
        return Err(format!(
            "Couldn't download Codex {v}: {}",
            remote_log.lines().last().unwrap_or("").trim()
        ));
    }
    let local = cache_dir(st)
        .join("codex")
        .join(&v)
        .join(&npm_plat)
        .join("pkg.tgz");
    if let Some(dir) = local.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    let downloaded = tokio::process::Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(local.with_extension("part"))
        .arg("--")
        .arg(url)
        .status()
        .await
        .is_ok_and(|s| s.success());
    if !downloaded {
        return Err(format!(
            "Couldn't install Codex {v}: neither {node} nor this computer could download it"
        ));
    }
    let _ = tokio::fs::rename(local.with_extension("part"), &local).await;
    let remote_tmp = format!("/tmp/blazar-codex-{v}.tgz");
    scp_up(&local, &ssh_target(st, node), &remote_tmp)
        .await
        .map_err(|e| format!("Couldn't copy the Codex package to {node}: {e}"))?;
    let local_src = format!("mv {remote_tmp} \"$TMP/pkg.tgz\"");
    let _ = run(
        st,
        node,
        &codex_install_script(&v, &triple, sri, &local_src),
        600,
    )
    .await;
    if remote_version(st, node, "codex").await == Some(want) {
        Ok(format!(
            "{node} couldn't download it, so this computer downloaded Codex {v} and copied it over (sha512 verified)"
        ))
    } else {
        Err(format!("Couldn't install Codex {v} on {node}"))
    }
}

pub async fn store_agents(st: &Shared, node: &str, agents: &[blazar_runtime::DiscoveredAgent]) {
    let Ok(json) = serde_json::to_string(agents) else {
        return;
    };
    let _ = sqlx::query(
        "UPDATE nodes SET capabilities = json_set(
             CASE WHEN capabilities = '' OR capabilities IS NULL THEN '{}' ELSE capabilities END,
             '$.agents', json(?1))
         WHERE name = ?2",
    )
    .bind(json)
    .bind(node)
    .execute(st.db.pool())
    .await;
    st.emit(crate::state::ServerEvent::NodesChanged);
}

pub(crate) use blazar_runtime::discover::discover_without_claude_probe as inventory;

pub fn installable(runtime: &str) -> bool {
    runtime == "codex"
}

pub async fn install(st: &Shared, node: &str, runtime: &str) -> Result<(String, String), String> {
    if !installable(runtime) { return Err("仅支持在 AMA 上独立维护 Claude Code".into()); }
    let want = match local_version(runtime).await {
        Some(v) => v,
        None if runtime == "claude" => claude_latest().await?,
        None if runtime == "codex" => codex_latest().await?,
        None => return Err(format!("{runtime} can't be installed automatically")),
    };
    let msg = if runtime == "claude" {
        install_claude(st, node, want).await?
    } else {
        install_codex(st, node, want).await?
    };
    if let Ok(found) = inventory(&st.transport(node)).await {
        store_agents(st, node, &found).await;
    }
    Ok((fmt_version(want), msg))
}

pub async fn target_version(runtime: &str) -> Option<String> {
    if !installable(runtime) { return None; }
    match local_version(runtime).await {
        Some(v) => Some(fmt_version(v)),
        None if runtime == "claude" => claude_latest().await.ok().map(fmt_version),
        None if runtime == "codex" => codex_latest().await.ok().map(fmt_version),
        None => None,
    }
}

pub async fn versions(State(st): State<Shared>, Path(node): Path<String>) -> Response {
    let remote = st.transport(&node);
    let (local_claude, remote_claude, local_codex, remote_codex) = tokio::join!(
        claude_installation_version(&LocalTransport),
        claude_installation_version(remote.as_ref()),
        local_version("codex"),
        remote_version(&st, &node, "codex"),
    );
    let pair = |local: Option<_>, remote: Option<_>| {
        json!({"local":local.map(fmt_version), "remote":remote.map(fmt_version),
            "behind":matches!((local, remote), (Some(l), Some(r)) if r < l)})
    };
    Json(json!({
        "claude":pair(local_claude, remote_claude),
        "codex":pair(local_codex, remote_codex),
    }))
    .into_response()
}

async fn claude_installation_version(transport: &dyn NodeTransport) -> Option<(u64, u64, u64)> {
    let spec = blazar_runtime::discover::claude_version_metadata_command();
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        transport.exec_without_login_shell(spec),
    )
    .await
    .ok()?
    .ok()?;
    if out.code != 0 {
        return None;
    }
    parse_version(&out.stdout)
}

static LOCAL_INSTALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 开始清单和空对话里的「安装」：用给远端装 CLI 的同一套流程装到本机的 ~/.blazar，
/// 只走官方发布（Claude Code 校验 sha256，Codex 校验 npm 的 sha512），不动系统里已有的东西。
pub async fn install_here(State(st): State<Shared>, Path(runtime): Path<String>) -> Response {
    let fail = |s: StatusCode, m: String, detail: Option<String>| {
        (s, Json(json!({ "error": m, "detail": detail }))).into_response()
    };
    if !installable(&runtime) {
        return fail(
            StatusCode::BAD_REQUEST,
            format!("不支持安装 {runtime}"),
            None,
        );
    }
    let Ok(_guard) = LOCAL_INSTALL.try_lock() else {
        return fail(StatusCode::CONFLICT, "正在安装，稍等一会儿".into(), None);
    };
    let label = if runtime == "claude" {
        "Claude Code"
    } else {
        "Codex"
    };
    if let Some(v) = local_version(&runtime).await {
        return Json(json!({ "ok": true, "version": fmt_version(v), "message": format!("{label} 已经装好了") }))
            .into_response();
    }
    match install(&st, "local", &runtime).await {
        Ok((version, message)) => {
            Json(json!({ "ok": true, "version": version, "message": message })).into_response()
        }
        Err(e) => {
            tracing::warn!(target: "blazar::remote_cli", "本机安装 {runtime} 失败：{e}");
            fail(
                StatusCode::BAD_GATEWAY,
                format!("没能装好 {label}，检查网络后再试"),
                Some(e),
            )
        }
    }
}

pub async fn update(
    State(st): State<Shared>,
    Path((node, runtime)): Path<(String, String)>,
) -> Response {
    let fail = |s: StatusCode, m: String| (s, Json(json!({ "error": m }))).into_response();
    let known: Option<String> = sqlx::query_scalar("SELECT name FROM nodes WHERE name = ?1")
        .bind(&node)
        .fetch_optional(st.db.pool())
        .await
        .ok()
        .flatten();
    if known.is_none() || node == "local" {
        return fail(StatusCode::NOT_FOUND, "没有这台机器".into());
    }
    if !installable(&runtime) {
        return fail(StatusCode::BAD_REQUEST, format!("不支持安装 {runtime}"));
    }
    match install(&st, &node, &runtime).await {
        Ok((version, message)) => {
            Json(json!({ "ok": true, "version": version, "message": message })).into_response()
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_targets_are_validated_before_scp_path_generation() {
        for target in ["-invalid", "", "Alice@-invalid", "host name"] {
            assert!(scp_remote_path(target, "package.tgz").is_err());
        }
        assert_eq!(
            scp_remote_path("hub-host", "package.tgz").unwrap(),
            "hub-host:package.tgz"
        );
        assert_eq!(
            scp_remote_path("Alice@::1", "package.tgz").unwrap(),
            "Alice@[::1]:package.tgz"
        );
        assert_eq!(
            scp_remote_path("[::1]", "package.tgz").unwrap(),
            "[::1]:package.tgz"
        );
    }

    #[test]
    fn remote_checksum_requires_hexadecimal_digits() {
        let valid = "0123456789abcdef".repeat(4);
        assert_eq!(sha256_digest(&format!("{valid}\n")), Some(valid.as_str()));
        assert!(sha256_digest(&"g".repeat(64)).is_none());
        assert!(sha256_digest(&"0".repeat(63)).is_none());
    }

    #[test]
    fn npm_dist_rejects_untrusted_downloads_and_malformed_digests() {
        use base64::Engine;
        let integrity = format!(
            "sha512-{}",
            base64::engine::general_purpose::STANDARD.encode([0_u8; 64])
        );
        let official = "https://registry.npmjs.org/@openai/codex/-/codex-1.2.3-linux-x64.tgz";
        assert!(npm_dist(&json!({"dist": {"tarball": official, "integrity": integrity}})).is_ok());
        for url in [
            "http://registry.npmjs.org/package.tgz",
            "https://example.com/package.tgz",
            "https://registry.npmjs.org@example.com/package.tgz",
            "--help",
        ] {
            assert!(
                npm_dist(&json!({"dist": {"tarball": url, "integrity": integrity}})).is_err(),
                "{url}"
            );
        }
        for digest in ["sha512-short", "sha512-", "sha256-aabb"] {
            assert!(
                npm_dist(&json!({"dist": {"tarball": official, "integrity": digest}})).is_err()
            );
        }
    }

    #[test]
    fn platforms_map_to_release_names() {
        let p = parse_platform("Linux\nx86_64\ngnu\n").unwrap();
        assert_eq!(p.claude(), "linux-x64");
        assert_eq!(p.codex().1, "x86_64-unknown-linux-musl");
        let p = parse_platform("Linux\naarch64\nmusl\n").unwrap();
        assert_eq!(p.claude(), "linux-arm64-musl");
        assert_eq!(
            p.codex(),
            ("linux-arm64".into(), "aarch64-unknown-linux-musl".into())
        );
        let p = parse_platform("Darwin\narm64\nmusl\n").unwrap();
        assert_eq!(p.claude(), "darwin-arm64");
        assert_eq!(p.codex().1, "aarch64-apple-darwin");
        assert!(parse_platform("FreeBSD\nx86_64\n").is_err());
        assert!(parse_platform("Linux\nriscv64\n").is_err());
    }

    #[test]
    fn claude_install_script_verifies_and_links_into_managed_bin() {
        use sha2::{Digest, Sha256};
        let home = tempfile::tempdir().unwrap();
        let src = home.path().join("payload");
        std::fs::write(&src, "#!/bin/sh\necho 9.8.7 '(Claude Code)'\n").unwrap();
        let sum: String = Sha256::digest(std::fs::read(&src).unwrap())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let fetch = format!("cp {} \"$F\"", shell_quote(&src.to_string_lossy()));
        let run = |script: String| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .env("HOME", home.path())
                .output()
                .unwrap()
        };

        let bad = run(claude_install_script("9.8.7", &"0".repeat(64), &fetch));
        assert!(!bad.status.success());
        assert!(!home.path().join(".blazar/bin/claude").exists());
        assert!(
            !home
                .path()
                .join(".blazar/agents/claude/9.8.7/claude.part")
                .exists()
        );

        let ok = run(claude_install_script("9.8.7", &sum, &fetch));
        assert!(
            ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );
        let out = run(format!(
            "{}\nclaude --version",
            blazar_transport::PATH_PRELUDE
        ));
        assert_eq!(
            parse_version(&String::from_utf8_lossy(&out.stdout)),
            Some((9, 8, 7))
        );
    }

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(parse_version("2.1.37 (Claude Code)"), Some((2, 1, 37)));
        assert_eq!(parse_version("codex-cli 0.159.3"), Some((0, 159, 3)));
        assert_eq!(parse_version("v1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("command not found"), None);
        assert!(
            parse_version("2.1.37").unwrap() < parse_version("2.1.283").unwrap(),
            "按数字比，不按字符串"
        );
    }

    #[cfg(unix)]
    #[test]
    fn node_scan_reads_installer_versions_without_invoking_claude_or_shell_profiles() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".blazar/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let command = bin.join("claude");
        let scan = || {
            let spec = blazar_runtime::discover::claude_version_metadata_command();
            let out = std::process::Command::new(spec.program)
                .args(spec.args)
                .env_clear()
                .env("HOME", home.path())
                .env("PATH", "/usr/bin:/bin")
                .env("BASH_ENV", home.path().join("startup"))
                .output()
                .unwrap();
            assert!(out.status.success(), "{:?}", out.stderr);
            assert!(!home.path().join("unexpected").exists());
            parse_version(&String::from_utf8(out.stdout).unwrap())
        };
        let body = "#!/bin/sh\ntouch \"$HOME/unexpected\"\n";
        std::fs::write(home.path().join("startup"), body).unwrap();
        for (path, expected) in [
            (".local/share/claude/versions/2.3.4", Some((2, 3, 4))),
            (".blazar/agents/claude/4.5.6/claude", Some((4, 5, 6))),
            ("unknown/claude", None),
        ] {
            let binary = home.path().join(path);
            std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
            std::fs::write(&binary, body).unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
            symlink(&binary, &command).unwrap();
            assert_eq!(scan(), expected);
            std::fs::remove_file(&command).unwrap();
        }
        std::fs::write(&command, body).unwrap();
        std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(scan(), None);
    }
}
