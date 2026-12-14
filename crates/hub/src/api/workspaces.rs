use super::*;

#[derive(Debug, Default, Deserialize)]
pub struct CreateWorkspace {
    pub node: String,
    pub path: String,
    pub name: Option<String>,

    pub project: Option<String>,

    #[serde(default)]
    pub parent: Option<String>,

    #[serde(default)]
    pub top: bool,

    #[serde(default)]
    pub agent: bool,

    #[serde(default)]
    pub worktree: bool,

    /// Make the folder (`mkdir -p`, on its machine) when it does not exist yet.
    /// Without it a missing folder is refused: a workspace never points at a
    /// folder that is not there.
    #[serde(default)]
    pub create: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Placed {
    pub id: String,
    pub parent: Option<String>,
    pub reused: bool,
}

pub(crate) async fn ensure_node(st: &AppState, node: &str, now: &str) -> ApiResult<String> {
    let pool = st.db.pool();
    sqlx::query(
        "INSERT INTO nodes (id, name, transport, status, created_at)
         VALUES (?1, ?2, ?3, 'online', ?4) ON CONFLICT (name) DO NOTHING",
    )
    .bind(blazar_core_types::NodeId::new().to_string())
    .bind(node)
    .bind(if node == "local" { "local" } else { "ssh" })
    .bind(now)
    .execute(pool)
    .await?;
    Ok(sqlx::query_scalar("SELECT id FROM nodes WHERE name = ?1")
        .bind(node)
        .fetch_one(pool)
        .await?)
}

async fn project_id_of(
    st: &AppState,
    project: Option<&str>,
    now: &str,
) -> ApiResult<Option<String>> {
    let pool = st.db.pool();
    match project {
        Some(name) if !name.trim().is_empty() => {
            sqlx::query(
                "INSERT INTO projects (id, name, created_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (name) DO NOTHING",
            )
            .bind(blazar_core_types::ProjectId::new().to_string())
            .bind(name)
            .bind(now)
            .execute(pool)
            .await?;
            Ok(
                sqlx::query_scalar("SELECT id FROM projects WHERE name = ?1")
                    .bind(name)
                    .fetch_optional(pool)
                    .await?,
            )
        }
        _ => Ok(None),
    }
}

fn folder_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

async fn project_name(st: &AppState, project_id: Option<&str>) -> sqlx::Result<Option<String>> {
    match project_id {
        Some(pid) => {
            sqlx::query_scalar("SELECT name FROM projects WHERE id = ?1")
                .bind(pid)
                .fetch_optional(st.db.pool())
                .await
        }
        None => Ok(None),
    }
}

async fn make_worktree(st: &AppState, node: &str, repo: &str, path: &str) -> ApiResult<()> {
    let script = format!(
        "git -C {} worktree add --detach {} 2>&1",
        blazar_transport::shell_quote(repo),
        blazar_transport::shell_quote(path)
    );
    let out = st
        .transport(node)
        .exec(
            blazar_transport::ExecSpec::new("bash")
                .arg("-c")
                .arg(script),
        )
        .await
        .map_err(|e| ApiError::bad_request(format!("建 worktree 失败：{e}")))?;
    if out.code != 0 {
        return Err(ApiError::bad_request(format!(
            "建 worktree 失败：{}",
            out.stdout.trim()
        )));
    }
    Ok(())
}

async fn insert_workspace(st: &AppState, req: &CreateWorkspace) -> ApiResult<Placed> {
    let now = Utc::now().to_rfc3339();
    let pool = st.db.pool();
    let node_id = ensure_node(st, &req.node, &now).await?;
    let asked = req
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned);
    let named = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned);
    let bare = blazar_core_types::place::trim(&req.path).to_owned();
    let existing: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, parent_id, archived_at FROM workspaces
         WHERE node_id = ?1 AND (path = ?2 OR path = ?3)",
    )
    .bind(&node_id)
    .bind(&req.path)
    .bind(if bare == req.path {
        format!("{bare}/")
    } else {
        bare.clone()
    })
    .fetch_optional(pool)
    .await?;
    if let Some((id, parent, archived)) = existing {
        if let Some(name) = &named {
            sqlx::query("UPDATE workspaces SET name = ?2 WHERE id = ?1")
                .bind(&id)
                .bind(name)
                .execute(pool)
                .await?;
        }
        if let Some(project) = &asked {
            let old = project_of(st, &id).await?;
            let new = project_id_of(st, Some(project), &now).await?;
            spread_project(st, &id, old.as_deref(), new.as_deref()).await?;
        }
        if archived.is_some() {
            restore(st, &id).await?;
        }
        st.emit(ServerEvent::WorkspacesChanged);
        return Ok(Placed {
            id,
            parent,
            reused: true,
        });
    }
    let spots: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, path, project_id FROM workspaces
         WHERE node_id = ?1 AND archived_at IS NULL AND kind <> 'assistant'",
    )
    .bind(&node_id)
    .fetch_all(pool)
    .await?;
    let mut parent: Option<(String, String, Option<String>)> = None;
    if !req.top
        && let Some(cid) = blazar_core_types::place::container(
            spots
                .iter()
                .map(|(id, path, _)| (id.as_str(), req.node.as_str(), path.as_str())),
            &req.node,
            &req.path,
        )
        && let Some((id, path, pid)) = spots.iter().find(|(id, ..)| id == cid)
    {
        let theirs = project_name(st, pid.as_deref()).await?;
        if asked.is_none() || asked == theirs {
            parent = Some((id.clone(), path.clone(), pid.clone()));
        }
    }
    if parent.is_none()
        && !req.top
        && let Some(hint) = req.parent.as_deref().filter(|h| !h.is_empty())
    {
        parent = sqlx::query_as::<_, (String, String, Option<String>)>(
            "SELECT id, path, project_id FROM workspaces WHERE id = ?1 AND archived_at IS NULL",
        )
        .bind(hint)
        .fetch_optional(pool)
        .await?;
    }
    let inherited = match &parent {
        Some((_, _, pid)) => project_name(st, pid.as_deref()).await?,
        None => None,
    };
    let project = asked.clone().or(inherited);
    if req.agent && parent.is_none() && project.is_none() {
        let known: Vec<String> = sqlx::query_scalar("SELECT name FROM projects ORDER BY name")
            .fetch_all(pool)
            .await?;
        let hint = if known.is_empty() {
            String::new()
        } else {
            format!("已有项目：{}。", known.join("、"))
        };
        return Err(ApiError::bad_request(format!(
            "新建顶层工作区要带 project。{hint}或者把目录建在已有工作区的目录里，它会自动挂成那个工作区的子工作区"
        )));
    }
    if req.worktree {
        let Some((pid, repo, _)) = &parent else {
            return Err(ApiError::bad_request("worktree 要建在某个工作区下面"));
        };
        let same_node: Option<String> =
            sqlx::query_scalar("SELECT id FROM workspaces WHERE id = ?1 AND node_id = ?2")
                .bind(pid)
                .bind(&node_id)
                .fetch_optional(pool)
                .await?;
        if same_node.is_none() {
            return Err(ApiError::bad_request("worktree 要和父工作区在同一台机器上"));
        }
        make_worktree(st, &req.node, repo, &req.path).await?;
    }
    let project_id = project_id_of(st, project.as_deref(), &now).await?;
    let id = WorkspaceId::new().to_string();
    sqlx::query(
        "INSERT INTO workspaces (id, project_id, node_id, name, path, created_at, parent_id, origin)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .bind(&id)
    .bind(&project_id)
    .bind(&node_id)
    .bind(named.unwrap_or_else(|| folder_name(&req.path).to_owned()))
    .bind(&req.path)
    .bind(&now)
    .bind(parent.as_ref().map(|(p, ..)| p.clone()))
    .bind(if req.agent { "agent" } else { "manual" })
    .execute(pool)
    .await?;
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(Placed {
        id,
        parent: parent.map(|(p, ..)| p),
        reused: false,
    })
}

/// Makes sure `path` is a folder on `node`, creating it when asked. A worktree
/// is made by git itself, so it is not checked here.
pub(crate) async fn ensure_folder(
    st: &AppState,
    node: &str,
    path: &str,
    create: bool,
) -> ApiResult<bool> {
    if !path.starts_with('/') {
        return Err(ApiError::bad_request(format!("路径要写成绝对路径：{path}")));
    }
    let q = blazar_transport::shell_quote(path);
    let script = if create {
        format!("test -d {q} && echo there || {{ mkdir -p -- {q} && echo made; }}")
    } else {
        format!("test -d {q} && echo there || echo missing")
    };
    let out = st
        .transport(node)
        .exec(blazar_transport::ExecSpec::new("sh").arg("-c").arg(script))
        .await
        .map_err(|e| {
            ApiError::bad_request(format!("连不上 {node}，没法确认 {path} 在不在：{e}"))
        })?;
    match out.stdout.trim() {
        "there" => Ok(false),
        "made" => Ok(true),
        "missing" => Err(ApiError::bad_request(format!(
            "{node} 上没有目录 {path}：先建好目录，或者带 create=true 让 Blazar 在 {node} 上 mkdir -p"
        ))),
        _ => Err(ApiError::bad_request(format!(
            "在 {node} 上建目录 {path} 失败：{}",
            out.stderr.trim()
        ))),
    }
}

pub async fn create_workspace(
    State(st): State<Shared>,
    Json(req): Json<CreateWorkspace>,
) -> ApiResult<Json<serde_json::Value>> {
    let made = if req.worktree {
        false
    } else {
        ensure_folder(&st, &req.node, &req.path, req.create).await?
    };
    let placed = insert_workspace(&st, &req).await?;
    Ok(Json(serde_json::json!({
        "id": placed.id,
        "parent": placed.parent,
        "reused": placed.reused,
        "created_folder": made,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateWorkspace {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
}

pub(crate) async fn family(st: &AppState, id: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "WITH RECURSIVE down(id) AS (
            SELECT ?1 UNION SELECT w.id FROM workspaces w JOIN down d ON w.parent_id = d.id)
         SELECT id FROM down",
    )
    .bind(id)
    .fetch_all(st.db.pool())
    .await
}

async fn lineage(st: &AppState, id: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "WITH RECURSIVE up(id, parent) AS (
            SELECT id, parent_id FROM workspaces WHERE id = ?1
            UNION SELECT w.id, w.parent_id FROM workspaces w JOIN up u ON w.id = u.parent)
         SELECT id FROM up",
    )
    .bind(id)
    .fetch_all(st.db.pool())
    .await
}

async fn project_of(st: &AppState, id: &str) -> sqlx::Result<Option<String>> {
    Ok(
        sqlx::query_scalar::<_, Option<String>>("SELECT project_id FROM workspaces WHERE id = ?1")
            .bind(id)
            .fetch_optional(st.db.pool())
            .await?
            .flatten(),
    )
}

async fn spread_project(
    st: &AppState,
    id: &str,
    old: Option<&str>,
    new: Option<&str>,
) -> sqlx::Result<()> {
    for member in family(st, id).await? {
        let mine = project_of(st, &member).await?;
        if member == id || mine.is_none() || mine.as_deref() == old {
            sqlx::query("UPDATE workspaces SET project_id = ?2 WHERE id = ?1")
                .bind(&member)
                .bind(new)
                .execute(st.db.pool())
                .await?;
        }
    }
    Ok(())
}

pub(crate) async fn reshape(st: &AppState, id: &str, req: &UpdateWorkspace) -> ApiResult<()> {
    let now = Utc::now().to_rfc3339();
    let pool = st.db.pool();
    locate(st, id).await?;
    if let Some(name) = req.name.as_deref().map(str::trim) {
        if name.is_empty() {
            return Err(ApiError::bad_request("名称不能为空"));
        }
        sqlx::query("UPDATE workspaces SET name = ?2 WHERE id = ?1")
            .bind(id)
            .bind(name)
            .execute(pool)
            .await?;
    }
    if let Some(parent) = req.parent.as_deref().map(str::trim) {
        if parent.is_empty() {
            sqlx::query("UPDATE workspaces SET parent_id = NULL WHERE id = ?1")
                .bind(id)
                .execute(pool)
                .await?;
        } else {
            let row: Option<(Option<String>, Option<String>)> =
                sqlx::query_as("SELECT project_id, archived_at FROM workspaces WHERE id = ?1")
                    .bind(parent)
                    .fetch_optional(pool)
                    .await?;
            let Some((parent_project, parent_archived)) = row else {
                return Err(ApiError::bad_request("要挂到的工作区不存在"));
            };
            if parent_archived.is_some() {
                return Err(ApiError::bad_request(
                    "不能挂到已归档的工作区下面，先恢复它",
                ));
            }
            if family(st, id).await?.iter().any(|m| m == parent) {
                return Err(ApiError::bad_request("不能挂到自己或自己下面的工作区"));
            }
            sqlx::query("UPDATE workspaces SET parent_id = ?2 WHERE id = ?1")
                .bind(id)
                .bind(parent)
                .execute(pool)
                .await?;
            if req.project.is_none() && project_of(st, id).await?.is_none() {
                spread_project(st, id, None, parent_project.as_deref()).await?;
            }
        }
    }
    if let Some(project) = req.project.as_deref() {
        let old = project_of(st, id).await?;
        let new = project_id_of(st, Some(project), &now).await?;
        spread_project(st, id, old.as_deref(), new.as_deref()).await?;
    }
    match req.archived {
        Some(true) => {
            let members = family(st, id).await?;
            for m in &members {
                let running: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM sessions WHERE workspace_id = ?1 AND status = 'running'",
                )
                .bind(m)
                .fetch_one(pool)
                .await?;
                if running > 0 {
                    return Err(ApiError::bad_request(
                        "这个工作区或它下面的工作区还有会话在跑，停下后再归档",
                    ));
                }
            }
            for m in &members {
                sqlx::query(
                    "UPDATE workspaces SET archived_at = ?2 WHERE id = ?1 AND archived_at IS NULL",
                )
                .bind(m)
                .bind(&now)
                .execute(pool)
                .await?;
            }
        }
        Some(false) => restore(st, id).await?,
        None => {}
    }
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(())
}

pub(crate) async fn restore(st: &AppState, id: &str) -> sqlx::Result<()> {
    let mut members = family(st, id).await?;
    members.extend(lineage(st, id).await?);
    for m in members {
        sqlx::query("UPDATE workspaces SET archived_at = NULL WHERE id = ?1")
            .bind(&m)
            .execute(st.db.pool())
            .await?;
    }
    Ok(())
}

pub async fn update_workspace(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(req): Json<UpdateWorkspace>,
) -> ApiResult<Json<serde_json::Value>> {
    reshape(&st, &id, &req).await?;
    Ok(Json(serde_json::json!({ "id": id })))
}

#[derive(Debug, Deserialize)]
pub struct CloneWorkspace {
    pub url: String,
    #[serde(default)]
    pub node: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
}

const CLONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

const GIT_SCHEMES: [&str; 4] = ["https://", "http://", "ssh://", "git://"];

fn plain_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '[' | ']' | ':'))
}

#[must_use]
pub fn looks_like_git_url(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty()
        || t.starts_with('-')
        || t.contains("::")
        || t.chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\'' || c == '"')
    {
        return false;
    }
    if let Some(rest) = GIT_SCHEMES.iter().find_map(|p| t.strip_prefix(p)) {
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit('@').next().unwrap_or(authority);
        return plain_host(host) && !path.starts_with('-');
    }
    if t.contains("://") {
        return false;
    }
    let Some((user, rest)) = t.split_once('@') else {
        return false;
    };
    let Some((host, path)) = rest.split_once(':') else {
        return false;
    };
    !user.is_empty()
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && plain_host(host)
        && !host.contains(':')
        && !path.is_empty()
        && !path.starts_with('-')
}

#[must_use]
pub fn repo_name(url: &str) -> Option<String> {
    let tail = url
        .trim()
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()?
        .trim_end_matches(".git");
    let name: String = tail
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    Some(name.trim_matches('.').to_owned()).filter(|n| !n.is_empty())
}

fn clone_folder_name(name: &str) -> ApiResult<String> {
    blazar_vfs::entry_name(name)
        .map(str::to_owned)
        .map_err(|e| ApiError::bad_request(format!("仓库文件夹名不合法：{e}")))
}

fn clone_script(url: &str, name: &str) -> String {
    format!(
        r#"set -e
if [ "$(uname)" = Darwin ]; then root="$HOME/Developer"; else root="$HOME/Projects"; fi
mkdir -p "$root"
dest="$root/{name}"
if [ -e "$dest" ]; then echo "EXISTS $dest"; exit 3; fi
export GIT_TERMINAL_PROMPT=0
git -c protocol.ext.allow=never -c protocol.fd.allow=never -c protocol.file.allow=never clone --quiet -- {url} "$dest"
cd "$dest" && pwd -P"#,
        url = blazar_transport::shell_quote(url),
        name = blazar_transport::shell_quote(name),
    )
}

/// git 的报错原文只进详情；界面上只说发生了什么、下一步做什么。
fn clone_failure(stderr: &str) -> &'static str {
    let lower = stderr.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    if has(&["git: command not found", "git: not found"]) {
        return "这台机器上没有 git，先装好 git 再试";
    }
    if has(&[
        "could not read username",
        "could not read password",
        "authentication failed",
        "terminal prompts disabled",
        "permission denied (publickey",
        "invalid username or password",
        "access denied",
        "returned error: 403",
    ]) {
        "这是私有仓库，先在终端里登录 git（能在终端里 git clone 成功就行），再回来克隆"
    } else if has(&[
        "repository not found",
        "not found",
        "does not appear to be a git repository",
    ]) {
        "找不到这个仓库：检查地址有没有写错；如果是私有仓库，先在终端里登录 git"
    } else if has(&[
        "could not resolve host",
        "failed to connect",
        "connection timed out",
        "connection refused",
        "network is unreachable",
        "operation timed out",
    ]) {
        "连不上仓库所在的服务器，检查网络后再试"
    } else if has(&["host key verification failed"]) {
        "第一次连这台 git 服务器，先在终端里 git clone 一次、确认主机指纹，再回来克隆"
    } else if has(&["no space left on device"]) {
        "磁盘满了，清出空间后再试"
    } else {
        "克隆没有成功"
    }
}

pub async fn clone_workspace(
    State(st): State<Shared>,
    Json(req): Json<CloneWorkspace>,
) -> ApiResult<Json<serde_json::Value>> {
    let url = req.url.trim().to_owned();
    if !looks_like_git_url(&url) {
        return Err(ApiError::bad_request("这不像一个 Git 地址"));
    }
    let name = match req.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(given) => clone_folder_name(given)?,
        None => clone_folder_name(
            &repo_name(&url).ok_or_else(|| ApiError::bad_request("从地址里看不出仓库名"))?,
        )?,
    };
    let node = req.node.clone().unwrap_or_else(|| "local".to_owned());
    let spec = blazar_transport::ExecSpec::new("bash")
        .arg("-lc")
        .arg(clone_script(&url, &name));
    let out = tokio::time::timeout(
        CLONE_TIMEOUT,
        blazar_transport::NodeTransport::exec(&*st.transport(&node), spec),
    )
    .await
    .map_err(|_| ApiError::bad_request("克隆超过 10 分钟还没完成，已放弃"))??;
    if out.code != 0 {
        let tail = out.stdout.trim();
        if let Some(existing) = tail.strip_prefix("EXISTS ") {
            return Err(ApiError::bad_request(format!(
                "文件夹已存在：{existing}。要用它的话，请直接选择这个文件夹"
            )));
        }
        return Err(ApiError::bad_request_with_detail(
            clone_failure(&out.stderr),
            out.stderr.trim(),
        ));
    }
    let path = out
        .stdout
        .lines()
        .last()
        .map(str::trim)
        .filter(|p| p.starts_with('/'))
        .ok_or_else(|| ApiError::bad_request("克隆完成，但没拿到目录位置"))?
        .to_owned();
    let id = insert_workspace(
        &st,
        &CreateWorkspace {
            node,
            path: path.clone(),
            name: Some(name),
            project: req.project.clone(),
            ..Default::default()
        },
    )
    .await?
    .id;
    Ok(Json(serde_json::json!({ "id": id, "path": path })))
}

pub async fn delete_workspace(
    State(st): State<Shared>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let workspace = WorkspaceId(id.parse()?);
    let _guard = st.quiesce(workspace).map_err(ApiError::bad_request)?;
    stop_sessions_of(&st, workspace).await?;
    close_terminals(&st, &id).await;
    super::model_choice::forget_workspace(&st, &id).await;
    sqlx::query("DELETE FROM workspaces WHERE id = ?1")
        .bind(&id)
        .execute(st.db.pool())
        .await?;
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn close_terminals(st: &AppState, id: &str) {
    let Ok((node, _)) = locate(st, id).await else {
        return;
    };
    let spec = blazar_transport::ExecSpec::new("bash")
        .arg("-lc")
        .arg(blazar_terminal::cleanup_script(id));
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        st.transport(&node).exec(spec),
    )
    .await;
}

pub(crate) async fn locate(st: &AppState, id: &str) -> anyhow::Result<(String, String)> {
    let row = sqlx::query(
        "SELECT n.name AS node, w.path FROM workspaces w
         JOIN nodes n ON n.id = w.node_id WHERE w.id = ?1",
    )
    .bind(id)
    .fetch_optional(st.db.pool())
    .await?
    .ok_or_else(|| NotFound("这个工作区不存在，可能已被删除".into()))?;
    Ok((row.try_get("node")?, row.try_get("path")?))
}

/// 和 [`locate`] 一样，但机器已判离线时直接报 [`super::NodeOffline`]，
/// 并在后台补测一次；给浏览文件这类“等不起 SSH 超时”的请求用。
pub(crate) async fn locate_live(st: &Shared, id: &str) -> anyhow::Result<(String, String)> {
    let (node, path) = locate(st, id).await?;
    if crate::health::is_offline(st, &node).await {
        crate::health::recheck_soon(st, &node);
        return Err(super::NodeOffline(node).into());
    }
    Ok((node, path))
}

pub async fn local_roots(st: &AppState) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT w.path FROM workspaces w
         JOIN nodes n ON n.id = w.node_id WHERE n.name = 'local'",
    )
    .fetch_all(st.db.pool())
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|r| r.try_get::<String, _>("path").ok())
        .collect())
}

pub(crate) fn vfs_for(st: &AppState, node: &str, path: &str) -> Vfs {
    Vfs::new(st.transport(node), path)
}

#[derive(Debug, Deserialize)]
pub struct ChildBody {
    pub node: String,
    pub path: String,
    pub name: Option<String>,
    #[serde(default)]
    pub copy: bool,
}

const MAX_CHILD_COPY_BYTES: u64 = 128 * 1024 * 1024;

pub async fn create_child_workspace(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<ChildBody>,
) -> ApiResult<Json<serde_json::Value>> {
    let pool = st.db.pool();
    let parent = sqlx::query(
        "SELECT w.project_id, w.path, n.name AS node FROM workspaces w
         JOIN nodes n ON n.id = w.node_id WHERE w.id = ?1",
    )
    .bind(&id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ApiError::bad_request("父工作区不存在"))?;
    let parent_project: Option<String> = parent.try_get("project_id").unwrap_or(None);
    let parent_path: String = parent.try_get("path").unwrap_or_default();
    let parent_node: String = parent.try_get("node").unwrap_or_default();
    let path = body.path.trim().trim_end_matches('/').to_owned();
    if path.is_empty() {
        return Err(ApiError::bad_request("请先选一个目录"));
    }
    if body.node == parent_node && path == parent_path.trim_end_matches('/') {
        return Err(ApiError::bad_request("子工作区不能和父工作区是同一个目录"));
    }
    let taken = sqlx::query(
        "SELECT w.name, w.parent_id FROM workspaces w JOIN nodes n ON n.id = w.node_id
         WHERE n.name = ?1 AND (w.path = ?2 OR w.path = ?2 || '/')",
    )
    .bind(&body.node)
    .bind(&path)
    .fetch_optional(pool)
    .await?;
    if let Some(row) = taken {
        let owner: Option<String> = row.try_get("parent_id").unwrap_or(None);
        if owner.as_deref() != Some(id.as_str()) {
            let name: String = row.try_get("name").unwrap_or_default();
            return Err(ApiError::bad_request(format!(
                "这个目录已经是工作区「{name}」了，换一个目录"
            )));
        }
    }
    let name = body
        .name
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(&path).to_owned());
    let created = create_workspace(
        State(st.clone()),
        Json(CreateWorkspace {
            node: body.node.clone(),
            path: path.clone(),
            name: Some(name.clone()),
            project: None,
            ..Default::default()
        }),
    )
    .await?;
    let child = created.0["id"].as_str().unwrap_or_default().to_owned();
    if child == id {
        return Err(ApiError::bad_request("子工作区不能是父工作区自己"));
    }
    sqlx::query("UPDATE workspaces SET parent_id = ?1, project_id = ?2 WHERE id = ?3")
        .bind(&id)
        .bind(&parent_project)
        .bind(&child)
        .execute(pool)
        .await?;
    if body.copy {
        let from = vfs_for(&st, &parent_node, &parent_path);
        let to = vfs_for(&st, &body.node, &path);
        let archive = from.archive_base64(".", MAX_CHILD_COPY_BYTES).await?;
        to.extract_base64(".", &archive).await?;
    }
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(Json(serde_json::json!({
        "id": child,
        "name": name,
        "node": body.node,
        "path": path,
        "parent": id,
        "copied": body.copy,
    })))
}

#[derive(Debug, Deserialize)]
pub struct CopyBody {
    pub to: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub dest: String,
}

const MAX_COPY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_COPY_ITEMS: usize = 64;

fn not_a_folder(error: &blazar_vfs::VfsError) -> bool {
    matches!(
        error,
        blazar_vfs::VfsError::Transport(blazar_transport::TransportError::Command { code: 4, .. })
    )
}

pub async fn workspace_copy(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<CopyBody>,
) -> ApiResult<Json<serde_json::Value>> {
    if body.paths.is_empty() {
        return Err(ApiError::bad_request("Pass at least one path"));
    }
    if body.paths.len() > MAX_COPY_ITEMS {
        return Err(ApiError::bad_request(format!(
            "At most {MAX_COPY_ITEMS} items per copy"
        )));
    }
    let dest = body.dest.trim().trim_matches('/').to_owned();
    if !dest.is_empty() {
        blazar_vfs::safe_relative_path(&dest).map_err(|e| ApiError::bad_request(e.to_string()))?;
    }
    let (from_node, from_path) = locate(&st, &id).await?;
    let (to_node, to_path) = locate(&st, &body.to).await?;
    let from = vfs_for(&st, &from_node, &from_path);
    let to = vfs_for(&st, &to_node, &to_path);
    let mut budget = MAX_COPY_BYTES;
    let mut copied = Vec::new();
    for raw in &body.paths {
        let rel = blazar_vfs::safe_relative_path(raw)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let name = rel.rsplit('/').next().unwrap_or(&rel).to_owned();
        let target = if dest.is_empty() {
            name
        } else {
            format!("{dest}/{name}")
        };
        let (payload, kind) = match from.archive_base64(&rel, budget).await {
            Ok(archive) => (archive, "dir"),
            Err(error) if not_a_folder(&error) => (from.read_base64(&rel, budget).await?, "file"),
            Err(error) => return Err(error.into()),
        };
        budget = budget.saturating_sub(payload.len() as u64 * 3 / 4);
        if kind == "dir" {
            to.extract_base64(&target, &payload).await?;
        } else {
            to.write_base64(&target, &payload).await?;
        }
        copied.push(serde_json::json!({ "path": target, "kind": kind }));
    }
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(Json(serde_json::json!({
        "to": body.to,
        "node": to_node,
        "copied": copied,
        "remaining_bytes": budget,
    })))
}

pub async fn workspace_tree(
    State(st): State<Shared>,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    let (node, path) = locate_live(&st, &id).await?;
    let (entries, stat) = vfs_for(&st, &node, &path).tree_with_stat(None).await?;

    let truncated = entries.len() >= blazar_vfs::MAX_TREE_ENTRIES;

    if let Some(d) = stat {
        let _ = sqlx::query(
            "UPDATE workspaces SET diff_added = ?1, diff_removed = ?2, diff_files = ?3,
                    diff_at = ?4 WHERE id = ?5",
        )
        .bind(i64::try_from(d.added).unwrap_or(i64::MAX))
        .bind(i64::try_from(d.removed).unwrap_or(i64::MAX))
        .bind(i64::try_from(d.files).unwrap_or(i64::MAX))
        .bind(Utc::now().to_rfc3339())
        .bind(&id)
        .execute(st.db.pool())
        .await;
    }
    Ok(Json(serde_json::json!({
        "entries": entries,
        "truncated": truncated,
        "stat": stat,
    })))
}

#[derive(Debug, Deserialize)]
pub struct FileQuery {
    pub path: String,
}

pub async fn workspace_file(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<FileQuery>,
) -> ApiResult<Json<blazar_vfs::FileContent>> {
    let (node, path) = locate_live(&st, &id).await?;
    #[cfg(unix)]
    if node == "local" {
        let file = tokio::task::spawn_blocking(move || {
            blazar_vfs::WorkspaceDir::open(std::path::Path::new(&path))?.read(&q.path)
        })
        .await
        .map_err(|error| ApiError(error.into()))??;
        return Ok(Json(file));
    }
    Ok(Json(vfs_for(&st, &node, &path).read(&q.path).await?))
}

#[derive(Debug, Deserialize)]
pub struct DirQuery {
    #[serde(default)]
    pub path: String,
}

pub async fn workspace_ls(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<DirQuery>,
) -> ApiResult<Json<blazar_vfs::DirItems>> {
    let (node, path) = locate_live(&st, &id).await?;
    Ok(Json(vfs_for(&st, &node, &path).list_dir(&q.path).await?))
}

/// 绝对路径在工作区里就换成相对路径；在工作区外（比如 /tmp 下的截图）就以它所在
/// 的目录为根去读，仍然只认图片、音视频和 PDF 的扩展名。
pub(super) fn raw_target(root: &str, path: &str) -> (String, String) {
    let Some(abs) = path.strip_prefix('/') else {
        return (root.to_owned(), path.to_owned());
    };
    let root_dir = root.trim_end_matches('/');
    if let Some(rel) = path
        .strip_prefix(root_dir)
        .and_then(|r| r.strip_prefix('/'))
    {
        return (root.to_owned(), rel.to_owned());
    }
    match abs.rsplit_once('/') {
        Some((dir, name)) => (format!("/{dir}"), name.to_owned()),
        None => ("/".to_owned(), abs.to_owned()),
    }
}

const DOWNLOAD_MAX: u64 = 128 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct DownloadQuery {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub dir: bool,
}

pub async fn workspace_download(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<DownloadQuery>,
) -> Response {
    serve_download(&st, &id, &q, DOWNLOAD_MAX).await
}

async fn serve_download(st: &AppState, id: &str, q: &DownloadQuery, max: u64) -> Response {
    let (node, root) = match locate(st, id).await {
        Ok(v) => v,
        Err(e) => return ApiError(e).into_response(),
    };
    // Media the agent mentions can sit outside the workspace; absolute paths open only for media.
    let (root, rel) =
        if !q.dir && q.path.starts_with('/') && super::raw::media_type(&q.path).is_some() {
            raw_target(&root, &q.path)
        } else {
            (root, q.path.clone())
        };
    let download = match vfs_for(st, &node, &root)
        .open_download(&rel, q.dir, max)
        .await
    {
        Ok(d) => d,
        Err(e) => return download_refused(&e).into_response(),
    };
    let name = download_name(&rel, &root, q.dir);
    let ctype = if q.dir {
        "application/gzip"
    } else {
        "application/octet-stream"
    };
    let mut response = Response::builder()
        .header(axum::http::header::CONTENT_TYPE, ctype)
        .header(axum::http::header::CONTENT_DISPOSITION, attachment(&name))
        .header(axum::http::header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(axum::http::header::CACHE_CONTROL, "no-store");
    if let Some(size) = download.size {
        response = response.header(axum::http::header::CONTENT_LENGTH, size);
    }
    response
        .body(axum::body::Body::from_stream(download_body(download, max)))
        .unwrap_or_else(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response())
}

pub(super) fn download_refused(e: &blazar_vfs::VfsError) -> (StatusCode, String) {
    use blazar_transport::TransportError;
    use blazar_vfs::VfsError;
    match e {
        VfsError::PathEscape(_) => (StatusCode::BAD_REQUEST, "路径越界".into()),
        VfsError::Transport(TransportError::Command { code: 4, stderr }) => {
            (StatusCode::NOT_FOUND, stderr.clone())
        }
        VfsError::Transport(TransportError::Command { code: 8, stderr }) => {
            (StatusCode::PAYLOAD_TOO_LARGE, stderr.clone())
        }
        VfsError::Transport(TransportError::Command { code: 3, .. }) => {
            (StatusCode::NOT_FOUND, "工作区目录不存在或无权限访问".into())
        }
        e => (StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

/// 把节点进程的 stdout 原样转发给客户端。传输不完整时以错误结束响应体，
/// hyper 会直接断开连接，客户端拿到的是“下载失败”而不是一个被截断却看似完整的文件。
/// 客户端断开时响应体被丢弃，节点上的进程随之被杀掉。
pub(super) fn download_body(
    download: blazar_vfs::Download,
    max: u64,
) -> impl futures::Stream<Item = std::io::Result<axum::body::Bytes>> + Send {
    use futures::StreamExt;
    let fail = |why: String| std::io::Error::other(why);
    futures::stream::unfold(Some((download, 0u64)), move |state| async move {
        let (mut d, sent) = state?;
        let Some(chunk) = d.stream.stdout.next().await else {
            return match d.finished(sent).await {
                Ok(()) => None,
                Err(why) => {
                    tracing::warn!("下载没有传完：{why}");
                    Some((Err(fail(why)), None))
                }
            };
        };
        let len = chunk.len() as u64;
        let limit = d.size.unwrap_or(max);
        if sent + len > limit {
            return Some((
                Err(fail(if d.size.is_some() {
                    "文件在下载途中变大了".to_owned()
                } else {
                    format!("打包后超过 {} MB", max >> 20)
                })),
                None,
            ));
        }
        Some((Ok(axum::body::Bytes::from(chunk)), Some((d, sent + len))))
    })
}

fn download_name(path: &str, root: &str, folder: bool) -> String {
    let base = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|n| !n.is_empty() && *n != ".")
        .map_or_else(
            || {
                root.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            },
            str::to_owned,
        );
    let base = if base.is_empty() {
        "download".to_owned()
    } else {
        base
    };
    if folder {
        format!("{base}.tar.gz")
    } else {
        base
    }
}

fn attachment(name: &str) -> String {
    let fallback: String = name
        .chars()
        .map(|c| {
            if c == ' ' || (c.is_ascii_graphic() && !matches!(c, '"' | '\\')) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

#[derive(Debug, Deserialize)]
pub struct WriteFile {
    pub path: String,
    pub content: String,

    #[serde(default)]
    pub expect_mtime: Option<u64>,

    #[serde(default)]
    pub expect_version: Option<String>,
}

pub async fn workspace_file_write(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(b): Json<WriteFile>,
) -> ApiResult<Json<blazar_vfs::Written>> {
    let (node, path) = locate(&st, &id).await?;
    let w = vfs_for(&st, &node, &path)
        .write_checked(
            &b.path,
            &b.content,
            b.expect_mtime,
            b.expect_version.as_deref(),
        )
        .await?;
    if w.saved {
        st.emit(ServerEvent::WorkspacesChanged);
    }
    Ok(Json(w))
}

#[derive(Debug, Deserialize)]
pub struct RenameEntry {
    pub path: String,
    pub name: String,
}

pub async fn workspace_rename(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(b): Json<RenameEntry>,
) -> ApiResult<Json<serde_json::Value>> {
    let (node, root) = locate(&st, &id).await?;
    let path = vfs_for(&st, &node, &root).rename(&b.path, &b.name).await?;
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(Json(serde_json::json!({ "path": path })))
}

#[derive(Debug, Deserialize)]
pub struct RemoveEntry {
    pub path: String,
}

pub async fn workspace_remove(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(b): Json<RemoveEntry>,
) -> ApiResult<Json<serde_json::Value>> {
    let (node, root) = locate(&st, &id).await?;
    vfs_for(&st, &node, &root).remove(&b.path).await?;
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Debug, Default, Deserialize)]
pub struct DiffQuery {
    #[serde(default)]
    pub base: Option<String>,

    #[serde(default)]
    pub w: Option<String>,
}

pub(crate) const MAX_DIFF_BYTES: usize = 3 * 1024 * 1024;

pub async fn workspace_diff(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<DiffQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let (node, path) = locate_live(&st, &id).await?;
    let vfs = vfs_for(&st, &node, &path);

    let branch = q.base.as_deref().map(str::trim).filter(|b| {
        !b.is_empty() && *b != "head" && !b.starts_with('-') && !b.contains(char::is_whitespace)
    });
    let base = match branch {
        Some(b) => b.to_owned(),
        None => vfs.head_commit().await?.unwrap_or_else(|| "HEAD".into()),
    };
    let opts = blazar_vfs::DiffOpts {
        merge_base: branch.is_some(),
        ignore_ws: q.w.as_deref().is_some_and(|w| w == "1" || w == "true"),
        max_bytes: Some(MAX_DIFF_BYTES + 1),
    };

    match vfs.diff_opts(&base, opts).await {
        Ok(mut diff) => {
            let truncated = diff.len() > MAX_DIFF_BYTES;
            if truncated {
                let mut cut = MAX_DIFF_BYTES;
                while !diff.is_char_boundary(cut) {
                    cut -= 1;
                }
                diff.truncate(cut);
            }
            Ok(Json(serde_json::json!({
                "base": base, "diff": diff, "truncated": truncated,
            })))
        }
        Err(blazar_vfs::VfsError::NotARepo(path)) => Ok(Json(serde_json::json!({
            "base": base,
            "diff": "",
            "reason": format!("{path} is not a git repository, so there's no baseline to compare against"),
        }))),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn local_state(root: &std::path::Path) -> Shared {
        let db = blazar_db::Db::open_in_memory().await.unwrap();
        AppState::with_services(
            db,
            "local".into(),
            None,
            crate::mesh::MeshCtx::new(None, root.to_path_buf()),
            crate::services::Services::Isolated,
        )
    }

    async fn local_workspace(st: &Shared, path: &std::path::Path) -> String {
        let created = create_workspace(
            State(st.clone()),
            Json(CreateWorkspace {
                node: "local".into(),
                path: path.to_string_lossy().into_owned(),
                name: None,
                project: None,
                ..Default::default()
            }),
        )
        .await
        .map_err(|e| e.message())
        .unwrap();
        created.0["id"].as_str().unwrap().to_owned()
    }

    /// create_workspace never records a folder that is not there: it refuses,
    /// or with create=true makes it first (mkdir -p on that machine).
    #[tokio::test]
    async fn a_workspace_is_never_created_on_a_missing_folder() {
        let dir = tempfile::tempdir().unwrap();
        let st = local_state(dir.path()).await;
        let path = dir.path().join("runs/demo_build_report");
        let req = |create: bool| CreateWorkspace {
            node: "local".into(),
            path: path.to_string_lossy().into_owned(),
            top: true,
            create,
            ..Default::default()
        };
        let Err(refused) = create_workspace(State(st.clone()), Json(req(false))).await else {
            panic!("a missing folder must be refused");
        };
        assert!(
            refused.message().contains("create=true"),
            "{}",
            refused.message()
        );
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workspaces")
            .fetch_one(st.db.pool())
            .await
            .unwrap();
        assert_eq!(n, 0, "nothing recorded");
        let made = create_workspace(State(st.clone()), Json(req(true)))
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()));
        assert!(path.is_dir());
        assert_eq!(made.0["created_folder"], true);
        // An existing folder needs no flag and is not "created".
        let again = create_workspace(State(st.clone()), Json(req(false)))
            .await
            .unwrap_or_else(|e| panic!("{}", e.message()));
        assert_eq!(again.0["created_folder"], false);
        assert!(
            ensure_folder(&st, "local", "relative/path", true)
                .await
                .is_err()
        );
    }

    async fn origin_of(st: &Shared, id: &str) -> String {
        sqlx::query_scalar("SELECT origin FROM workspaces WHERE id = ?1")
            .bind(id)
            .fetch_one(st.db.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn workspaces_an_agent_creates_are_marked_and_user_ones_are_not() {
        let root = tempfile::tempdir().unwrap();
        let st = local_state(root.path()).await;
        let parent_dir = tempfile::tempdir().unwrap();
        let parent = local_workspace(&st, parent_dir.path()).await;
        assert_eq!(origin_of(&st, &parent).await, "manual");
        let lane = parent_dir.path().join("lane");
        std::fs::create_dir_all(&lane).unwrap();
        let made = create_workspace(
            State(st.clone()),
            Json(CreateWorkspace {
                node: "local".into(),
                path: lane.to_string_lossy().into_owned(),
                agent: true,
                parent: Some(parent.clone()),
                ..Default::default()
            }),
        )
        .await
        .map_err(|e| e.message())
        .unwrap()
        .0;
        let child = made["id"].as_str().unwrap();
        assert_eq!(made["parent"], parent.as_str());
        assert_eq!(origin_of(&st, child).await, "agent");
        // Reusing an existing workspace leaves its origin alone.
        let again = create_workspace(
            State(st.clone()),
            Json(CreateWorkspace {
                node: "local".into(),
                path: parent_dir.path().to_string_lossy().into_owned(),
                agent: true,
                ..Default::default()
            }),
        )
        .await
        .map_err(|e| e.message())
        .unwrap()
        .0;
        assert_eq!(again["reused"], true);
        assert_eq!(origin_of(&st, &parent).await, "manual");
    }

    #[tokio::test]
    async fn child_workspaces_inherit_the_project_and_can_start_from_a_copy() {
        let root = tempfile::tempdir().unwrap();
        let st = local_state(root.path()).await;
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(a.path().join("src")).unwrap();
        std::fs::write(a.path().join("src/main.rs"), "fn main() {}").unwrap();
        let parent = create_workspace(
            State(st.clone()),
            Json(CreateWorkspace {
                node: "local".into(),
                path: a.path().to_string_lossy().into_owned(),
                name: Some("orbit".into()),
                project: Some("Orbit".into()),
                ..Default::default()
            }),
        )
        .await
        .map_err(|e| e.message())
        .unwrap()
        .0["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let child = create_child_workspace(
            State(st.clone()),
            Path(parent.clone()),
            Json(ChildBody {
                node: "local".into(),
                path: b.path().to_string_lossy().into_owned(),
                name: None,
                copy: true,
            }),
        )
        .await
        .map_err(|e| e.message())
        .unwrap()
        .0;
        let folder = b.path().file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(child["name"], folder.as_str());
        assert_eq!(child["parent"], parent);
        assert_eq!(
            std::fs::read_to_string(b.path().join("src/main.rs")).unwrap(),
            "fn main() {}"
        );
        let snapshot = super::super::snapshot(&st).await.unwrap();
        let view = snapshot
            .workspaces
            .iter()
            .find(|w| w.id == child["id"].as_str().unwrap())
            .unwrap();
        assert_eq!(view.parent.as_deref(), Some(parent.as_str()));
        assert_eq!(view.project.as_deref(), Some("Orbit"));
        let children = crate::fleet::children_of(&st, &parent).await;
        assert_eq!(children.len(), 1);
        assert!(
            crate::fleet::briefing(&parent, &children)
                .contains(&format!("- {folder}: machine local"))
        );
        let same = create_child_workspace(
            State(st.clone()),
            Path(parent.clone()),
            Json(ChildBody {
                node: "local".into(),
                path: a.path().to_string_lossy().into_owned(),
                name: None,
                copy: false,
            }),
        )
        .await;
        assert!(same.is_err());
    }

    #[tokio::test]
    async fn copy_moves_files_and_folders_between_workspaces() {
        let root = tempfile::tempdir().unwrap();
        let st = local_state(root.path()).await;
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(a.path().join("pkg/src")).unwrap();
        std::fs::write(a.path().join("pkg/src/lib.rs"), "pub fn x() {}").unwrap();
        std::fs::write(a.path().join("notes.md"), "# notes").unwrap();
        let from = local_workspace(&st, a.path()).await;
        let to = local_workspace(&st, b.path()).await;
        let out = workspace_copy(
            State(st.clone()),
            Path(from.clone()),
            Json(CopyBody {
                to: to.clone(),
                paths: vec!["pkg".into(), "notes.md".into()],
                dest: "incoming".into(),
            }),
        )
        .await
        .map_err(|e| e.message())
        .unwrap()
        .0;
        assert_eq!(out["copied"].as_array().unwrap().len(), 2);
        assert_eq!(out["copied"][0]["kind"], "dir");
        assert_eq!(out["copied"][1]["kind"], "file");
        assert_eq!(
            std::fs::read_to_string(b.path().join("incoming/pkg/src/lib.rs")).unwrap(),
            "pub fn x() {}"
        );
        assert_eq!(
            std::fs::read_to_string(b.path().join("incoming/notes.md")).unwrap(),
            "# notes"
        );
        for (paths, dest) in [
            (vec!["../secret".to_owned()], String::new()),
            (vec!["notes.md".to_owned()], "../out".to_owned()),
            (Vec::new(), String::new()),
            (vec!["missing.txt".to_owned()], String::new()),
        ] {
            let bad = workspace_copy(
                State(st.clone()),
                Path(from.clone()),
                Json(CopyBody {
                    to: to.clone(),
                    paths,
                    dest,
                }),
            )
            .await;
            assert!(bad.is_err());
        }
        assert!(!b.path().join("secret").exists());
        assert!(!root.path().join("out").exists());
    }

    #[test]
    fn download_names_survive_quotes_and_unicode() {
        assert_eq!(
            attachment("报告 \"v2\".pdf"),
            "attachment; filename=\"__ _v2_.pdf\"; filename*=UTF-8''%E6%8A%A5%E5%91%8A%20%22v2%22.pdf"
        );
    }

    #[test]
    fn file_write_requests_keep_legacy_mtime_and_accept_content_versions() {
        let legacy: WriteFile = serde_json::from_value(serde_json::json!({
            "path": "note.txt", "content": "note", "expect_mtime": 12
        }))
        .unwrap();
        assert_eq!(legacy.expect_mtime, Some(12));
        assert_eq!(legacy.expect_version, None);
        let version = "a".repeat(64);
        let current: WriteFile = serde_json::from_value(serde_json::json!({
            "path": "note.txt", "content": "note", "expect_version": version
        }))
        .unwrap();
        assert_eq!(current.expect_mtime, None);
        assert_eq!(current.expect_version.as_deref(), Some(version.as_str()));
    }

    #[test]
    fn repository_names_come_from_the_last_path_segment() {
        assert_eq!(
            repo_name("https://github.com/acme/atlas-api.git").as_deref(),
            Some("atlas-api")
        );
        assert_eq!(
            repo_name("git@github.com:acme/nebula_web").as_deref(),
            Some("nebula_web")
        );
        assert_eq!(
            repo_name("ssh://git@host:2222/team/orbit.docs.git/").as_deref(),
            Some("orbit.docs")
        );
        assert_eq!(repo_name("https://host/").as_deref(), Some("host"));
        assert_eq!(repo_name("https://"), None);
    }

    #[test]
    fn only_plain_git_addresses_are_accepted() {
        for ok in [
            "https://github.com/acme/atlas-api.git",
            "http://git.example.internal/team/repo",
            "ssh://git@host:2222/team/repo.git",
            "git://host/team/repo",
            "git@github.com:acme/atlas-api.git",
            "deploy@10.0.0.7:/srv/git/repo.git",
            "https://user:token@github.com/acme/repo.git",
        ] {
            assert!(looks_like_git_url(ok), "{ok}");
        }
        for bad in [
            "",
            "atlas-api",
            "ext::sh",
            "ext::sh -c id",
            "fd::3",
            "file:///etc",
            "/tmp/x.git",
            "../x.git",
            "-oProxyCommand=id",
            "--upload-pack=id",
            "https://-host/x",
            "https://host/-x",
            "git@host:-x",
            "git clone https://a/b",
            "https://a b/c.git",
            "git@host:a b.git",
            "https://a/b'; rm -rf /",
            "git@ext::sh:x",
            "git@host:ext::sh",
            "x.git",
            "host:repo.git",
        ] {
            assert!(!looks_like_git_url(bad), "{bad}");
        }
    }

    #[test]
    fn clone_folder_names_cannot_leave_the_projects_root() {
        let long = "n".repeat(256);
        for bad in [
            "../../tmp/x",
            "..",
            ".",
            "a/b",
            "a\\b",
            "x\u{7}y",
            "",
            long.as_str(),
        ] {
            assert!(clone_folder_name(bad).is_err(), "{bad:?}");
        }
        for ok in ["atlas-api", "nebula_web", "orbit.docs", "深空", "a..b"] {
            assert_eq!(clone_folder_name(ok).ok().as_deref(), Some(ok));
        }
        assert_eq!(repo_name("https://host/team/..").as_deref(), None);
    }

    #[test]
    fn clone_failures_say_what_to_do_next() {
        let private = "Cloning into '/Users/me/Developer/x'...\nfatal: could not read Username for 'https://github.com': terminal prompts disabled";
        assert!(clone_failure(private).starts_with("这是私有仓库"));
        assert!(clone_failure("git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.").starts_with("这是私有仓库"));
        assert!(clone_failure("remote: Repository not found.\nfatal: repository 'https://github.com/a/b.git/' not found").starts_with("找不到这个仓库"));
        assert!(
            clone_failure("fatal: unable to access 'https://x/': Could not resolve host: x")
                .starts_with("连不上")
        );
        assert!(clone_failure("bash: git: command not found").contains("没有 git"));
        assert_eq!(clone_failure("fatal: something else"), "克隆没有成功");
        assert_eq!(clone_failure(""), "克隆没有成功");
    }

    #[test]
    fn the_clone_script_quotes_the_address_and_lands_under_the_home_folder() {
        let script = clone_script("https://github.com/acme/atlas-api.git", "atlas-api");
        assert!(
            script
                .contains(
                    "git -c protocol.ext.allow=never -c protocol.fd.allow=never -c protocol.file.allow=never clone --quiet -- 'https://github.com/acme/atlas-api.git' \"$dest\"",
                )
        );
        assert!(script.contains("$HOME/Developer"));
        assert!(script.contains("$HOME/Projects"));
        assert!(script.contains("dest=\"$root/'atlas-api'\""));
        assert_eq!(folder_name("/home/me/app/"), "app");
        assert_eq!(folder_name("/"), "/");
    }
}

#[cfg(test)]
#[path = "download_tests.rs"]
mod download_tests;

/// Recovery choices for a workspace whose folder is gone.
pub(crate) async fn missing_options(st: &AppState, id: &str) -> serde_json::Value {
    let row: Option<(Option<String>, Option<String>, Option<String>, String)> = sqlx::query_as(
        "SELECT branch, base_commit, repo_root, node_id FROM workspaces WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(st.db.pool())
    .await
    .ok()
    .flatten();
    let Some((branch, base, repo, node)) = row else {
        return super::workspace_missing_options(false, None);
    };
    let isolated = branch.is_some() && base.is_some() && repo.is_some();
    let main: Option<String> = match repo.as_deref() {
        Some(repo) => sqlx::query_scalar(
            "SELECT id FROM workspaces WHERE node_id = ?1 AND path = ?2 AND id != ?3
               AND archived_at IS NULL LIMIT 1",
        )
        .bind(&node)
        .bind(repo)
        .bind(id)
        .fetch_optional(st.db.pool())
        .await
        .ok()
        .flatten(),
        None => None,
    };
    super::workspace_missing_options(isolated, main.as_deref())
}

#[derive(Debug, Deserialize)]
pub struct RelocateRequest {
    /// `recreate`: make an empty folder at the recorded path;
    /// `move`: point the workspace at `path`, which must already exist.
    pub action: String,
    #[serde(default)]
    pub path: Option<String>,
}

pub async fn relocate_workspace(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Json(req): Json<RelocateRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let (node, old) = locate(&st, &id).await?;
    let (path, script) = match req.action.as_str() {
        "recreate" => (
            old.clone(),
            format!("mkdir -p -- {}", blazar_transport::shell_quote(&old)),
        ),
        "move" => {
            let path = req
                .path
                .as_deref()
                .map(str::trim)
                .filter(|p| p.starts_with('/') && !p.contains('\0'))
                .ok_or_else(|| ApiError::bad_request("新路径要写成绝对路径"))?
                .trim_end_matches('/')
                .to_owned();
            let check = format!("test -d {}", blazar_transport::shell_quote(&path));
            (path, check)
        }
        _ => return Err(ApiError::bad_request("action 只能是 recreate 或 move")),
    };
    let out = st
        .transport(&node)
        .exec(blazar_transport::ExecSpec::new("sh").arg("-c").arg(script))
        .await
        .map_err(|e| ApiError::bad_request(format!("连不上 {node}：{e}")))?;
    if out.code != 0 {
        return Err(ApiError::bad_request(if req.action == "move" {
            format!("{node} 上没有目录 {path}")
        } else {
            format!("在 {node} 上建目录 {path} 失败：{}", out.stderr.trim())
        }));
    }
    if path != old {
        sqlx::query("UPDATE workspaces SET path = ?2 WHERE id = ?1")
            .bind(&id)
            .bind(&path)
            .execute(st.db.pool())
            .await?;
    }
    st.emit(ServerEvent::WorkspacesChanged);
    Ok(Json(
        serde_json::json!({ "id": id, "node": node, "path": path }),
    ))
}
