use serde_json::{Value, json};

pub type HttpCall = (&'static str, String, Option<Value>);

pub struct Tool {
    pub name: &'static str,
    pub description: &'static str,
    pub schema: fn() -> Value,
    pub build: fn(&Value) -> anyhow::Result<HttpCall>,
}

fn s(t: &str, desc: &str) -> Value {
    json!({ "type": t, "description": desc })
}
fn obj(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required })
}
fn waits_for() -> Value {
    json!({
        "type": "array",
        "description": "它在等什么；任何一项不在了，hub 会提醒你（job_orphan）。每项只写一个键：{\"node\": 机器名} / {\"fact\": 事实 key} / {\"path\": 任务所在机器上的绝对路径} / {\"job\": 后台任务 id}",
        "items": { "type": "object" },
    })
}
fn arg<'a>(v: &'a Value, k: &str) -> anyhow::Result<&'a str> {
    v.get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Missing required parameter: {k}"))
}
fn enc(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

const WAIT_CAP_SECS: u64 = 50;

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "list_workspaces",
        description: "列出所有工作区（跨机器），含活动状态、所在机器、项目归属。已归档的默认不列。",
        schema: || {
            obj(
                json!({ "include_archived": { "type": "boolean", "description": "连已归档的一起列出" } }),
                &[],
            )
        },
        build: |v| {
            let all = v
                .get("include_archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok((
                "GET",
                if all {
                    "/api/workspaces?archived=true".into()
                } else {
                    "/api/workspaces".into()
                },
                None,
            ))
        },
    },
    Tool {
        name: "update_workspace",
        description: "改一个工作区：改名、改项目、挂到别的工作区下面、归档或恢复。只改给了的字段。改项目时子工作区跟着改；归档时子工作区一起归档，会话和历史都保留，可以恢复。",
        schema: || {
            obj(
                json!({
                    "workspace_id": s("string", "工作区 id"),
                    "name": s("string", "新的显示名"),
                    "project": s("string", "项目名；传空字符串清掉项目"),
                    "parent": s("string", "挂到哪个工作区下面（工作区 id）；传空字符串改回顶层"),
                    "archived": { "type": "boolean", "description": "true 归档，false 恢复" },
                }),
                &["workspace_id"],
            )
        },
        build: |v| {
            let id = enc(arg(v, "workspace_id")?);
            let mut body = v.clone();
            if let Some(o) = body.as_object_mut() {
                o.remove("workspace_id");
            }
            Ok(("PATCH", format!("/api/workspaces/{id}"), Some(body)))
        },
    },
    Tool {
        name: "tidy_workspaces",
        description: "整理工作区。不带 apply 只出预览：哪些挪到所在目录树的工作区下面、哪些归到同一个项目、哪些归档（本机中转目录、目录已不存在的）。先把预览用 ask_user 给用户确认，再带 apply=true 执行；only 只执行预览里列出的这些 key。",
        schema: || {
            obj(
                json!({
                    "apply": { "type": "boolean", "description": "true 时执行，默认只预览" },
                    "only": { "type": "array", "items": { "type": "string" }, "description": "只执行这些 key" },
                }),
                &[],
            )
        },
        build: |v| {
            if v.get("apply").and_then(Value::as_bool).unwrap_or(false) {
                let only = v.get("only").cloned().unwrap_or(Value::Null);
                Ok((
                    "POST",
                    "/api/workspaces/tidy".into(),
                    Some(json!({ "only": only })),
                ))
            } else {
                Ok(("GET", "/api/workspaces/tidy".into(), None))
            }
        },
    },
    Tool {
        name: "list_nodes",
        description: "列出 mesh 里的所有机器，含在线状态与链路延迟。",
        schema: || obj(json!({}), &[]),
        build: |_| Ok(("GET", "/api/nodes".into(), None)),
    },
    Tool {
        name: "discover_agents",
        description: "发现某台机器上装了哪些 AI coding CLI，含版本与登录态。",
        schema: || obj(json!({ "node": s("string", "机器名") }), &["node"]),
        build: |v| {
            Ok((
                "GET",
                format!("/api/nodes/{}/agents", enc(arg(v, "node")?)),
                None,
            ))
        },
    },
    Tool {
        name: "probe_node",
        description: "采集一台机器的 CPU/内存/磁盘/GPU 与 AI API 出口可达性。调度前必须先体检。",
        schema: || obj(json!({ "node": s("string", "机器名") }), &["node"]),
        build: |v| {
            Ok((
                "POST",
                format!("/api/nodes/{}/probe", enc(arg(v, "node")?)),
                None,
            ))
        },
    },
    Tool {
        name: "create_workspace",
        description: "在某台机器的某个目录上建一个工作区。只有确实需要隔离改动（例如并行改同一个 git 仓库）时才建；能在当前工作区里做的就别建，优先复用已有的子工作区（先用 list_workspaces 看当前工作区下已有哪些）。目录落在已有工作区的目录树里，会自动建成那个工作区的子工作区并继承项目；这个目录已经是工作区就直接复用。从会话里调用时，其余情况建成这个会话所在工作区的子工作区，并标记为智能体创建。子工作区不出现在侧栏，只在父工作区里显示。不要用 standalone 建顶层工作区，除非用户明确要一个新的独立工作区；建顶层工作区（中控台调用，或 standalone）必须带 project。git 仓库要隔离改动可以加 worktree。path 必须是那台机器上已经存在的目录；还没建的话带 create=true，Blazar 会在那台机器上 mkdir -p。",
        schema: || {
            obj(
                json!({
                    "node": s("string", "机器名，本机用 local"),
                    "path": s("string", "该机器上的绝对路径"),
                    "name": s("string", "显示名，留空取目录名"),
                    "project": s("string", "项目名；同名项目下的多个工作区即多机副本"),
                    "standalone": { "type": "boolean", "description": "建成独立工作区，不挂在调用方名下（仍要带 project，没给就用调用方的项目）" },
                    "worktree": { "type": "boolean", "description": "在父工作区的 git 仓库里用 git worktree 建这个目录，作为隔离改动的并行副本" },
                    "create": { "type": "boolean", "description": "目录还不存在时在那台机器上 mkdir -p 建出来。不带时 path 必须已经存在，否则直接报错（不会建出指向空目录的工作区）" },
                }),
                &["node", "path"],
            )
        },
        build: |v| Ok(("POST", "/api/workspaces".into(), Some(v.clone()))),
    },
    Tool {
        name: "read_file",
        description: "读取工作区里的一个文件。路径相对工作区根目录。",
        schema: || {
            obj(
                json!({ "workspace_id": s("string", "工作区 id"), "path": s("string", "相对路径") }),
                &["workspace_id", "path"],
            )
        },
        build: |v| {
            Ok((
                "GET",
                format!(
                    "/api/workspaces/{}/file?path={}",
                    enc(arg(v, "workspace_id")?),
                    enc(arg(v, "path")?)
                ),
                None,
            ))
        },
    },
    Tool {
        name: "list_files",
        description: "列出工作区的文件树，标注哪些文件相对基线有改动。",
        schema: || {
            obj(
                json!({ "workspace_id": s("string", "工作区 id") }),
                &["workspace_id"],
            )
        },
        build: |v| {
            Ok((
                "GET",
                format!("/api/workspaces/{}/tree", enc(arg(v, "workspace_id")?)),
                None,
            ))
        },
    },
    Tool {
        name: "search_code",
        description: "跨所有机器并行全文搜索，只回传匹配行。",
        schema: || obj(json!({ "query": s("string", "搜索词") }), &["query"]),
        build: |v| {
            Ok((
                "GET",
                format!("/api/search?q={}", enc(arg(v, "query")?)),
                None,
            ))
        },
    },
    Tool {
        name: "get_diff",
        description: "看工作区相对基线的改动。",
        schema: || {
            obj(
                json!({ "workspace_id": s("string", "工作区 id") }),
                &["workspace_id"],
            )
        },
        build: |v| {
            Ok((
                "GET",
                format!("/api/workspaces/{}/diff", enc(arg(v, "workspace_id")?)),
                None,
            ))
        },
    },
    Tool {
        name: "copy_files",
        description: "把一个工作区里的文件或文件夹拷到另一个工作区，两个工作区可以在不同机器上，数据经本机中转。文件夹按 git 规则跳过被忽略的内容；单次合计不超过 32MB。",
        schema: || {
            obj(
                json!({
                    "from_workspace_id": s("string", "来源工作区 id"),
                    "paths": { "type": "array", "items": { "type": "string" },
                        "description": "来源工作区里的相对路径，文件或文件夹都行" },
                    "to_workspace_id": s("string", "目标工作区 id"),
                    "dest": s("string", "目标工作区里的相对目录，留空放到根目录；每一项都会放进这个目录下同名的位置"),
                }),
                &["from_workspace_id", "paths", "to_workspace_id"],
            )
        },
        build: |v| {
            let body = json!({
                "to": arg(v, "to_workspace_id")?,
                "paths": v.get("paths").cloned().unwrap_or(json!([])),
                "dest": v.get("dest").and_then(Value::as_str).unwrap_or(""),
            });
            Ok((
                "POST",
                format!("/api/workspaces/{}/copy", enc(arg(v, "from_workspace_id")?)),
                Some(body),
            ))
        },
    },
    Tool {
        name: "send_prompt",
        description: "在某个工作区里让 agent 干活。会话在后台跑，此调用立即返回。",
        schema: || {
            obj(
                json!({
                    "workspace_id": s("string", "工作区 id"),
                    "text": s("string", "给 agent 的指令"),
                    "agent": s("string", "claude / codex 等；默认 claude"),
                    "account": s("string", "用哪个账号（账号 id，如 ep-ama-b、codex-default）；不填按续接的对话、目标工作区、全局默认挑。返回里的 account 是实际用的账号"),
                    "model": s("string", "用哪个模型；不填就按续接的对话上一轮、目标工作区默认、全局默认的顺序取"),
                    "effort": s("string", "思考强度 low / medium / high / xhigh / max；不填同上"),
                    "resume": { "type": "boolean", "description": "是否续接上一轮上下文" },
                    "permission_mode": s("string", "通常留空以沿用派活会话的权限。继承完整权限时优先采用目标配置。指定 auto / acceptEdits / default / bypassPermissions / plan 会覆盖默认值。acceptEdits 仍可能逐条询问命令。"),
                    "wait_secs": { "type": "integer",
                        "description": "等 agent 真的开始干活的秒数，最多 50。送达不等于开工 —— 建议填 15，否则 agent 起不来时你会以为成功了" },
                    "interject": { "type": "boolean",
                        "description": "对方正在跑一轮时，把这段话插进它正在跑的这一轮（像在 CLI 里边跑边打字）。不填时对方在忙会返回 admitted=false" },
                    "end_background_tasks": { "type": "boolean",
                        "description": "仅当返回过 input_closed=true（对方这一轮已结束、输入已关，进程只在等后台任务）时使用：先结束对方的后台任务和进程，再续接对话把这段话发出去。后台任务会被终止" },
                }),
                &["workspace_id", "text"],
            )
        },
        build: |v| {
            let mut body = v.clone();
            body.as_object_mut().map(|m| m.remove("workspace_id"));
            if let Some(w) = body.get("wait_secs").and_then(Value::as_u64) {
                body["wait_secs"] = json!(w.min(WAIT_CAP_SECS));
            }
            Ok((
                "POST",
                format!("/api/workspaces/{}/prompt", enc(arg(v, "workspace_id")?)),
                Some(body),
            ))
        },
    },
    Tool {
        name: "get_history",
        description: "读取工作区的对话与执行记录。默认只给最近 200 条；带 after 从某条之后往后翻，mode=summary 只看消息和工具名。",
        schema: || {
            obj(
                json!({
                    "workspace_id": s("string", "工作区 id"),
                    "session": s("string", "只看这个对话（thread id）"),
                    "after": s("string", "上一页最后一条的 cursor，从它之后开始"),
                    "limit": s("integer", "最多几条，默认 200，上限 5000"),
                    "mode": s("string", "summary（只要消息、工具名和审批）或 full"),
                }),
                &["workspace_id"],
            )
        },
        build: |v| {
            let mut qs = Vec::new();
            for k in ["session", "after", "mode"] {
                if let Some(x) = v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()) {
                    qs.push(format!("{k}={}", enc(x)));
                }
            }
            qs.push(format!(
                "limit={}",
                v.get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(200)
                    .clamp(1, 5000)
            ));
            Ok((
                "GET",
                format!(
                    "/api/workspaces/{}/history?{}",
                    enc(arg(v, "workspace_id")?),
                    qs.join("&")
                ),
                None,
            ))
        },
    },
    Tool {
        name: "list_bots",
        description: "列出 hub 里的常驻 bot：handle、职责、状态、认领摘要、待处理邮件数。",
        schema: || obj(json!({}), &[]),
        build: |_| Ok(("GET", "/api/bots".into(), None)),
    },
    Tool {
        name: "spawn_bot",
        description: "临时拉一个 bot 来干一件事：给一句职责和第一条指令，它会在 hub 上醒来处理，闲置超过 idle_ttl_secs（默认 1 天）自动归档；干得久了可以转成固定 bot。总控专用。",
        schema: || {
            obj(
                json!({
                    "duty": s("string", "它负责什么，一句话到几行都行"),
                    "text": s("string", "第一条指令"),
                    "handle": s("string", "想固定一个名字就填，留空自动生成 tmp-xxxx"),
                    "runtime": s("string", "claude（默认）/ codex"),
                    "idle_ttl_secs": s("integer", "闲置多少秒后归档，默认 86400"),
                    "priority": s("string", "P0 / P1（默认）/ P2"),
                }),
                &["duty", "text"],
            )
        },
        build: |v| {
            arg(v, "duty")?;
            arg(v, "text")?;
            Ok(("POST", "/api/bots/spawn".into(), Some(v.clone())))
        },
    },
    Tool {
        name: "bot_status",
        description: "看一个 bot 的现状：状态、当前线程、最后一条指令、最近几步操作、待处理邮件、认领的资源、它的后台任务。",
        schema: || {
            obj(
                json!({ "bot": s("string", "bot 的 handle 或 id") }),
                &["bot"],
            )
        },
        build: |v| {
            Ok((
                "GET",
                format!("/api/bots/{}/status", enc(arg(v, "bot")?)),
                None,
            ))
        },
    },
    Tool {
        name: "fleet_status",
        description: "一次拿到所有 bot 的现状，加上机器在线情况、账号额度、最近告警、失联的事实、在跑和刚结束的后台任务。总控看全局用这个。",
        schema: || obj(json!({}), &[]),
        build: |_| Ok(("GET", "/api/fleet/status".into(), None)),
    },
    Tool {
        name: "send_message",
        description: "给另一个 bot 发一封邮件。对方空闲时会被唤醒处理；urgent 会打断它正在跑的一轮。返回邮件 id，可用 wait_reply 等回复。",
        schema: || {
            obj(
                json!({
                    "to": s("string", "对方 bot 的 handle"),
                    "body": s("string", "正文"),
                    "subject": s("string", "主题，可省"),
                    "thread": s("string", "投到对方的哪个线程（bot_threads id），省略投到 main"),
                    "priority": s("string", "normal（默认）或 urgent"),
                    "expires_in_secs": s("integer", "多少秒内没处理就作废"),
                }),
                &["to", "body"],
            )
        },
        build: |v| {
            let mut body = v.clone();
            body.as_object_mut().map(|m| m.remove("to"));
            Ok((
                "POST",
                format!("/api/bots/{}/mail", enc(arg(v, "to")?)),
                Some(body),
            ))
        },
    },
    Tool {
        name: "reply",
        description: "回复一封收到的邮件。回复自动投到发件人的同一线程；发件人是用户时进用户的收件箱。",
        schema: || {
            obj(
                json!({ "mail_id": s("string", "邮件 id"), "body": s("string", "回复正文") }),
                &["mail_id", "body"],
            )
        },
        build: |v| {
            Ok((
                "POST",
                format!("/api/mail/{}/reply", enc(arg(v, "mail_id")?)),
                Some(json!({ "body": arg(v, "body")? })),
            ))
        },
    },
    Tool {
        name: "wait_reply",
        description: "等一封邮件得到回复，或者对方处理完它。每次最多等 50 秒（调用方一分钟就会断开），没等到就返回 timed_out，再调一次接着等。",
        schema: || {
            obj(
                json!({
                    "mail_id": s("string", "邮件 id"),
                    "timeout_secs": s("integer", "这次最多等多少秒，默认也是上限 50"),
                }),
                &["mail_id"],
            )
        },
        build: |v| {
            let t = v
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(WAIT_CAP_SECS)
                .clamp(1, WAIT_CAP_SECS);
            Ok((
                "GET",
                format!("/api/mail/{}/wait?timeout={t}", enc(arg(v, "mail_id")?)),
                None,
            ))
        },
    },
    Tool {
        name: "facts_get",
        description: "读一条事实（含状态 ok/stale/lost 和负责人）。",
        schema: || {
            obj(
                json!({ "key": s("string", "如 run/q01"), "history": { "type": "boolean", "description": "带上历史值" } }),
                &["key"],
            )
        },
        build: |v| {
            let h = v.get("history").and_then(Value::as_bool).unwrap_or(false);
            Ok((
                "GET",
                format!("/api/facts/{}?history={h}", enc(arg(v, "key")?)),
                None,
            ))
        },
    },
    Tool {
        name: "facts_list",
        description: "按前缀列出事实，比如 run/ 或 gpu/gpu-1/。",
        schema: || obj(json!({ "prefix": s("string", "key 前缀，留空全部") }), &[]),
        build: |v| {
            let p = v.get("prefix").and_then(Value::as_str).unwrap_or("");
            Ok(("GET", format!("/api/facts?prefix={}", enc(p)), None))
        },
    },
    Tool {
        name: "facts_put",
        description: "写一条你负责的事实。给了 ttl_secs 就要按这个间隔更新，超过 2 倍标 stale、5 倍标 lost 并告警。别人负责的事实写不了。登记常驻服务用 kind=service、key 如 service/ali/demo-ingest，value 写 {node, label, 再加 port、url、process 三选一}，hub 每 2 分钟检查，连续挂了会提醒用户。",
        schema: || {
            obj(
                json!({
                    "key": s("string", "如 run/q01、gpu/gpu-1/0、node/robot-1/online"),
                    "value": { "description": "任意 JSON" },
                    "kind": s("string", "run / gpu / node / dataset / service / custom，省略按 key 前缀猜"),
                    "ttl_secs": s("integer", "心跳间隔秒数"),
                }),
                &["key", "value"],
            )
        },
        build: |v| {
            let mut body = v.clone();
            body.as_object_mut().map(|m| m.remove("key"));
            Ok((
                "PUT",
                format!("/api/facts/{}", enc(arg(v, "key")?)),
                Some(body),
            ))
        },
    },
    Tool {
        name: "facts_delete",
        description: "删除一条事实（比如不再需要的服务监控 service/<机器>/<名字>）。只有负责人能删自己的；没有负责人、由用户登记的事实，中控（lead）可以删。",
        schema: || {
            obj(
                json!({ "key": s("string", "如 service/ali/demo-ingest") }),
                &["key"],
            )
        },
        build: |v| {
            Ok((
                "DELETE",
                format!("/api/facts/{}", enc(arg(v, "key")?)),
                None,
            ))
        },
    },
    Tool {
        name: "claim",
        description: "认领一台机器上的资源：gpu:0,1 / dir:/data/queue / repo / port:8766 / device:can1。和别人独占的范围重叠会被拒，并告诉你找谁。",
        schema: || {
            obj(
                json!({
                    "scope": s("string", "范围"),
                    "node": s("string", "机器名；给了 workspace_id 就不用"),
                    "workspace_id": s("string", "认领整个工作区时填，会给你挂一个对应的远程手"),
                    "mode": s("string", "exclusive（默认）/ shared / read"),
                    "note": s("string", "用途"),
                    "expires_in_secs": s("integer", "多久后自动过期"),
                }),
                &["scope"],
            )
        },
        build: |v| Ok(("POST", "/api/claims".into(), Some(v.clone()))),
    },
    Tool {
        name: "release",
        description: "释放一条自己的认领。",
        schema: || obj(json!({ "claim_id": s("string", "认领 id") }), &["claim_id"]),
        build: |v| {
            Ok((
                "DELETE",
                format!("/api/claims/{}", enc(arg(v, "claim_id")?)),
                None,
            ))
        },
    },
    Tool {
        name: "claims",
        description: "列出认领：默认全部，给了 bot 只看它的。",
        schema: || obj(json!({ "bot": s("string", "handle，留空看全部") }), &[]),
        build: |v| {
            let b = v.get("bot").and_then(Value::as_str).unwrap_or("");
            Ok(("GET", format!("/api/claims?bot={}", enc(b)), None))
        },
    },
    Tool {
        name: "memory_list",
        description: "列出共享 memory 和你自己的 memory 的索引（名字和描述）。",
        schema: || {
            obj(
                json!({ "scope": s("string", "shared 或 bot:<id>，留空看你能看的全部") }),
                &[],
            )
        },
        build: |v| {
            let sc = v.get("scope").and_then(Value::as_str).unwrap_or("");
            Ok(("GET", format!("/api/memories?scope={}", enc(sc)), None))
        },
    },
    Tool {
        name: "memory_read",
        description: "读一条 memory 的正文。",
        schema: || {
            obj(
                json!({ "memory": s("string", "memory 的 id 或名字") }),
                &["memory"],
            )
        },
        build: |v| {
            Ok((
                "GET",
                format!("/api/memories/{}", enc(arg(v, "memory")?)),
                None,
            ))
        },
    },
    Tool {
        name: "memory_write",
        description: "写一条 memory。同名或描述很接近的已有条目会被拦下并返回它；要更新就带上它的 version。",
        schema: || {
            obj(
                json!({
                    "name": s("string", "kebab-case 名字"),
                    "description": s("string", "一句话描述"),
                    "body": s("string", "正文"),
                    "type": s("string", "user / feedback / project / reference"),
                    "scope": s("string", "shared（默认）或 bot:<你的 id>"),
                    "version": s("integer", "更新已有条目时带上当前版本号"),
                }),
                &["name", "description", "body"],
            )
        },
        build: |v| Ok(("POST", "/api/memories".into(), Some(v.clone()))),
    },
    Tool {
        name: "job_spawn",
        description: "在某个工作区所在的机器上起一个后台任务（训练、评测、长时间脚本）。进程和 ssh 脱钩，hub 每 30 秒巡检；结束时把标签、退出码、耗时和日志最后 20 行发回给你（bot 收邮件，会话被续接或插话）。立即返回任务 id。",
        schema: || {
            obj(
                json!({
                    "workspace_id": s("string", "工作区 id，决定在哪台机器上跑、默认在哪个目录跑"),
                    "command": s("string", "要跑的 shell 命令，stdout 和 stderr 一起进日志"),
                    "label": s("string", "一句话标签，通知和列表里显示它"),
                    "cwd": s("string", "工作目录，相对路径相对工作区根目录；留空用工作区根目录"),
                    "deadline_mins": s("integer", "多少分钟后还没结束就提醒一次（只提醒，不会结束它）"),
                    "notify": s("string", "结束时怎么通知：wake（默认，唤醒发起方）/ inbox（只进收件箱）/ none"),
                    "waits_for": waits_for(),
                }),
                &["workspace_id", "command", "label"],
            )
        },
        build: |v| {
            arg(v, "workspace_id")?;
            arg(v, "command")?;
            arg(v, "label")?;
            Ok(("POST", "/api/jobs".into(), Some(v.clone())))
        },
    },
    Tool {
        name: "job_register",
        description: "把一台机器上已经在跑的进程登记成后台任务，hub 替你盯着它，结束时通知你。这种任务拿不到退出码，结束一律按 done 记。会话里自己起的进程默认随这一轮结束被清掉（setsid、nohup 都一样）；要它活过这一轮，启动时加上 BLAZAR_DETACH=1（例如 `BLAZAR_DETACH=1 setsid nohup cmd > log 2>&1 &`，只在 Linux 机器上生效），再用这个工具登记。能用 job_spawn 的优先用 job_spawn。worker 必须给自己认领或家工作区的 workspace_id，机器从工作区推出来；登记来的任务 worker 不能结束，只有总控和用户能。",
        schema: || {
            obj(
                json!({
                    "workspace_id": s("string", "进程所在机器上的工作区 id，决定是哪台机器；worker 必填"),
                    "node": s("string", "机器名，只有总控在不给工作区时用"),
                    "pid": s("integer", "进程号"),
                    "label": s("string", "一句话标签"),
                    "log_path": s("string", "它的日志文件（绝对路径），可省；给了才能用 job_log 看"),
                    "deadline_mins": s("integer", "多少分钟后还没结束就提醒一次"),
                    "notify": s("string", "wake（默认）/ inbox / none"),
                    "waits_for": waits_for(),
                }),
                &["pid", "label"],
            )
        },
        build: |v| {
            if arg(v, "workspace_id").is_err() && arg(v, "node").is_err() {
                anyhow::bail!("workspace_id (or node) is required");
            }
            arg(v, "label")?;
            if !v.get("pid").is_some_and(Value::is_u64) {
                anyhow::bail!("Missing required parameter: pid");
            }
            Ok(("POST", "/api/jobs/register".into(), Some(v.clone())))
        },
    },
    Tool {
        name: "list_jobs",
        description: "列出后台任务：状态、标签、机器、发起方、开始时间、截止时间、退出码。worker 只看得到自己的。",
        schema: || {
            obj(
                json!({
                    "status": s("string", "running / done / failed / killed / lost，留空全部"),
                    "workspace_id": s("string", "只看这个工作区的"),
                }),
                &[],
            )
        },
        build: |v| {
            let mut qs = Vec::new();
            for k in ["status", "workspace_id"] {
                if let Some(x) = v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()) {
                    qs.push(format!("{k}={}", enc(x)));
                }
            }
            let tail = if qs.is_empty() {
                String::new()
            } else {
                format!("?{}", qs.join("&"))
            };
            Ok(("GET", format!("/api/jobs{tail}"), None))
        },
    },
    Tool {
        name: "job_log",
        description: "看一个后台任务日志的最后几行。",
        schema: || {
            obj(
                json!({
                    "job_id": s("string", "任务 id"),
                    "tail": s("integer", "最后多少行，默认 50，最多 2000"),
                }),
                &["job_id"],
            )
        },
        build: |v| {
            let tail = v
                .get("tail")
                .and_then(Value::as_u64)
                .unwrap_or(50)
                .clamp(1, 2000);
            Ok((
                "GET",
                format!("/api/jobs/{}/log?tail={tail}", enc(arg(v, "job_id")?)),
                None,
            ))
        },
    },
    Tool {
        name: "job_kill",
        description: "结束一个还在跑的后台任务，状态记为 killed。worker 只能停自己的。",
        schema: || obj(json!({ "job_id": s("string", "任务 id") }), &["job_id"]),
        build: |v| {
            Ok((
                "POST",
                format!("/api/jobs/{}/kill", enc(arg(v, "job_id")?)),
                None,
            ))
        },
    },
    Tool {
        name: "list_tasks",
        description: "列出看板上的任务，可按工作区、状态、关键词筛选。状态：backlog/todo/in_progress/in_review/done/cancelled。",
        schema: || {
            obj(
                json!({ "workspace_id": s("string", "只看这个工作区的"), "status": s("string", "只看这个状态的"),
                        "q": s("string", "标题 / 描述 / 编号里的关键词") }),
                &[],
            )
        },
        build: |v| {
            let mut qs = Vec::new();
            for (k, p) in [
                ("workspace_id", "workspace"),
                ("status", "status"),
                ("q", "q"),
            ] {
                if let Some(x) = v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()) {
                    qs.push(format!("{p}={}", enc(x)));
                }
            }
            let tail = if qs.is_empty() {
                String::new()
            } else {
                format!("?{}", qs.join("&"))
            };
            Ok(("GET", format!("/api/tasks{tail}"), None))
        },
    },
    Tool {
        name: "get_task",
        description: "取一个任务的详情：描述、评论、执行日志（每次运行）、子任务。",
        schema: || obj(json!({ "task_id": s("string", "任务 id") }), &["task_id"]),
        build: |v| {
            Ok((
                "GET",
                format!("/api/tasks/{}", enc(arg(v, "task_id")?)),
                None,
            ))
        },
    },
    Tool {
        name: "create_task",
        description: "在看板上建一个任务。给了 workspace_id 和智能体（agent_profile）或运行时（runtime）才能开始。",
        schema: || {
            obj(
                json!({ "title": s("string", "标题"), "description": s("string", "要做什么，越具体越好"),
                        "priority": s("string", "urgent/high/medium/low/none"),
                        "workspace_id": s("string", "在哪个工作区做"),
                        "agent_profile": s("string", "指派给哪个智能体（id）"),
                        "runtime": s("string", "或直接用运行时：claude / codex / …"),
                        "parent_id": s("string", "作为哪个任务的子任务") }),
                &["title"],
            )
        },
        build: |v| {
            arg(v, "title")?;
            Ok(("POST", "/api/tasks".into(), Some(v.clone())))
        },
    },
    Tool {
        name: "update_task",
        description: "改任务的标题、描述、状态、优先级、工作区或指派。只改给了的字段。",
        schema: || {
            obj(
                json!({ "task_id": s("string", "任务 id"), "title": s("string", ""), "description": s("string", ""),
                        "status": s("string", "backlog/todo/in_progress/in_review/done/cancelled"),
                        "priority": s("string", "urgent/high/medium/low/none"),
                        "workspace_id": s("string", ""), "agent_profile": s("string", ""), "runtime": s("string", "") }),
                &["task_id"],
            )
        },
        build: |v| {
            let id = enc(arg(v, "task_id")?);
            let mut body = v.clone();
            if let Some(o) = body.as_object_mut() {
                o.remove("task_id");
            }
            Ok(("PUT", format!("/api/tasks/{id}"), Some(body)))
        },
    },
    Tool {
        name: "start_task",
        description: "开始（或继续）一个任务：在它的工作区里让指派的智能体开工。第一次用标题 + 描述开新对话，之后续接同一段对话。",
        schema: || {
            obj(
                json!({ "task_id": s("string", "任务 id"), "text": s("string", "附加说明；不给就用标题 + 描述") }),
                &["task_id"],
            )
        },
        build: |v| {
            let id = enc(arg(v, "task_id")?);
            let body = json!({ "text": v.get("text").cloned().unwrap_or(Value::Null) });
            Ok(("POST", format!("/api/tasks/{id}/start"), Some(body)))
        },
    },
    Tool {
        name: "wait_workspace",
        description: "等一个工作区停下来：跑完（idle），或者停下来等人裁决（blocked），返回最后一句回复。每次最多等 50 秒（调用方一分钟就会断开），还没停下来就返回 reached=false、timed_out=true 和当前状态，再调一次接着等。很久没动静会以 agent_prompt_stalled 失败。",
        schema: || {
            obj(
                json!({
                    "workspace_id": s("string", "工作区 id"),
                    "until": s("string", "idle（默认，跑完为止）或 blocked（跑完或等人裁决，先到哪个算哪个）"),
                    "timeout_secs": s("integer", "这次最多等多少秒，默认也是上限 50"),
                }),
                &["workspace_id"],
            )
        },
        build: |v| {
            let id = enc(arg(v, "workspace_id")?);
            let until = v
                .get("until")
                .and_then(Value::as_str)
                .filter(|u| *u == "blocked")
                .unwrap_or("idle");
            let timeout = v
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(WAIT_CAP_SECS)
                .clamp(1, WAIT_CAP_SECS);
            Ok((
                "GET",
                format!("/api/workspaces/{id}/wait?until={until}&timeout={timeout}"),
                None,
            ))
        },
    },
    Tool {
        name: "list_autopilots",
        description: "列出自动化：触发方式、下一次运行时间、最近一次结果。",
        schema: || obj(json!({}), &[]),
        build: |_| Ok(("GET", "/api/autopilots".into(), None)),
    },
    Tool {
        name: "run_autopilot",
        description: "手动触发一次自动化（暂停着的也能跑）。",
        schema: || {
            obj(
                json!({ "autopilot_id": s("string", "自动化 id") }),
                &["autopilot_id"],
            )
        },
        build: |v| {
            let id = enc(arg(v, "autopilot_id")?);
            Ok(("POST", format!("/api/autopilots/{id}/run"), None))
        },
    },
    Tool {
        name: "list_inbox",
        description: "收件箱里没读的：跑完 / 失败、等人裁决、agent 在提问、自动化被暂停、额度告警。",
        schema: || obj(json!({}), &[]),
        build: |_| Ok(("GET", "/api/inbox?filter=unread".into(), None)),
    },
    Tool {
        name: "get_analytics",
        description: "一段时间里的运行统计：按天趋势、成功率、费用、各智能体排行、失败原因。",
        schema: || {
            obj(
                json!({ "days": s("integer", "统计最近多少天，默认 30") }),
                &[],
            )
        },
        build: |v| {
            let days = v
                .get("days")
                .and_then(Value::as_u64)
                .unwrap_or(30)
                .clamp(1, 365);
            Ok(("GET", format!("/api/analytics?days={days}"), None))
        },
    },
    Tool {
        name: "get_usage",
        description: "token 消耗与费用统计，按 agent、机器、工作区分组。",
        schema: || obj(json!({}), &[]),
        build: |_| Ok(("GET", "/api/usage".into(), None)),
    },
    Tool {
        name: "ask_user",
        description: "把要用户拍板的事做成一张带选项的卡片，放进用户的「需要你处理」。立即返回卡片 id，不等回答：发完接着做不依赖这个回答的事，没有可做的了才结束这一轮；用户点选或回复后，原话会以新的用户消息出现在这条对话里，正在干活时也会插进来。一次只问一件事，选项 2～6 个、每个一句话。卡片不会自动关闭：问题变了就用 replaces 换掉旧卡；用户在对话里用文字答了，就用 close_ask 关掉。",
        schema: || {
            obj(
                json!({
                    "question": s("string", "要用户决定的问题，一句话"),
                    "options": {
                        "type": "array",
                        "description": "可选的答案，2～6 个短句；用户也可以自己打字回复",
                        "items": { "type": "string" },
                    },
                    "context": s("string", "一两句背景：为什么要定、各选项的后果"),
                    "replaces": s("string", "可选：要换掉的旧卡片 id（问题改了、选项变了时用），旧卡片会被关掉"),
                }),
                &["question"],
            )
        },
        build: |v| {
            let mut body = json!({
                "question": arg(v, "question")?,
                "options": v.get("options").cloned().unwrap_or_else(|| json!([])),
                "context": v.get("context").and_then(Value::as_str).unwrap_or_default(),
            });
            if let Some(old) = v.get("replaces").and_then(Value::as_str) {
                body["replaces"] = json!(old);
            }
            Ok(("POST", "/api/asks".into(), Some(body)))
        },
    },
    Tool {
        name: "request_scope",
        description: "同一项核验要反复跑几条命令（查目录、读日志、跑检测）时，先把这几条命令原样列出来，申请一次「核验范围」。用户在卡片上审阅完整清单后批准一次，有效期内这条对话里和清单逐字相同的 Bash 命令就不再逐条弹审批，可以重复执行；清单外的命令、改动过的命令、改文件和其他工具照常请求批准。命令要写成之后真正执行时的样子，逐字一致才算数。只能申请，不能自己批准；没批准前照常逐条审批。再次申请会替换这条对话里还没批的旧申请。",
        schema: || {
            obj(
                json!({
                    "title": s("string", "这项核验是什么，一句话，比如「构建产物与基准文件校验」"),
                    "steps": {
                        "type": "array",
                        "description": "1～20 步，每步一条之后会原样执行的 Bash 命令和它的用途",
                        "items": obj(
                            json!({
                                "command": s("string", "完整命令，和执行时逐字一致"),
                                "why": s("string", "这一步做什么，一句话"),
                            }),
                            &["command"],
                        ),
                    },
                    "minutes": s("integer", "批准后多少分钟内有效，默认 60，最多 240"),
                }),
                &["title", "steps"],
            )
        },
        build: |v| {
            let steps = v
                .get("steps")
                .and_then(Value::as_array)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: steps"))?;
            let mut body = json!({ "title": arg(v, "title")?, "steps": steps });
            if let Some(m) = v.get("minutes").and_then(Value::as_i64) {
                body["minutes"] = json!(m);
            }
            Ok(("POST", "/api/approval-scopes".into(), Some(body)))
        },
    },
    Tool {
        name: "close_ask",
        description: "关掉自己发过的一张卡片（ask_user 返回的 id）。用户已经在对话里用文字回答了、或者这件事不用再问了，就把卡片关掉，免得还挂在「需要你处理」里。",
        schema: || obj(json!({ "id": s("string", "卡片 id") }), &["id"]),
        build: |v| {
            Ok((
                "POST",
                format!("/api/asks/{}/close", enc(arg(v, "id")?)),
                None,
            ))
        },
    },
    Tool {
        name: "report",
        description: "向中控台汇报。level=info：一句话进中控台的汇报流，不打扰用户，用在阶段完成（上线了、跑完了、渲完了、方案出来了）或发现异常时；level=decision：要用户拍板，发一张带选项的卡片进「需要你处理」，等同于 ask_user。普通的中间进展不用汇报。有数可数时带上进度：做完 5 件，共 30 件就写 done=5、total=30、unit=件，项目页按最近一条带进度的汇报画进度条。",
        schema: || {
            obj(
                json!({
                    "level": {
                        "type": "string",
                        "enum": ["info", "decision"],
                        "description": "info 只进汇报流；decision 发卡片等用户定",
                    },
                    "text": s("string", "一句话：结果或要定的问题"),
                    "detail": s("string", "要点或背景，一两句"),
                    "options": {
                        "type": "array",
                        "description": "level=decision 时的选项，2～6 个短句",
                        "items": { "type": "string" },
                    },
                    "done": s("integer", "可选进度：已经做完的数量"),
                    "total": s("integer", "可选进度：一共多少；带上它项目页才画进度条"),
                    "unit": s("string", "可选进度的单位，比如 件、页、个"),
                }),
                &["level", "text"],
            )
        },
        build: |v| {
            let level = arg(v, "level")?;
            if !matches!(level, "info" | "decision") {
                anyhow::bail!("level must be info or decision");
            }
            let num = |k: &str| {
                v.get(k)
                    .and_then(|x| {
                        x.as_u64()
                            .or_else(|| x.as_str().and_then(|s| s.trim().parse().ok()))
                    })
                    .map(|n| n.min(u64::from(u32::MAX)))
            };
            let mut body = json!({
                "level": level,
                "text": arg(v, "text")?,
                "detail": v.get("detail").and_then(Value::as_str).unwrap_or_default(),
                "options": v.get("options").cloned().unwrap_or_else(|| json!([])),
            });
            if let Some(total) = num("total") {
                body["total"] = json!(total);
                body["done"] = json!(num("done").unwrap_or(0));
                if let Some(unit) = v.get("unit").and_then(Value::as_str) {
                    body["unit"] = json!(unit.trim());
                }
            }
            Ok(("POST", "/api/reports".into(), Some(body)))
        },
    },
];

#[must_use]
pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

#[must_use]
pub fn manifest() -> Value {
    json!({
        "tools": TOOLS.iter().map(|t| json!({
            "name": t.name,
            "description": t.description,
            "inputSchema": (t.schema)(),
        })).collect::<Vec<_>>()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_unique_name_and_object_schema() {
        let mut seen = std::collections::HashSet::new();
        for t in TOOLS {
            assert!(seen.insert(t.name), "工具名重复: {}", t.name);
            let sc = (t.schema)();
            assert_eq!(sc["type"], "object", "{} 的 schema 必须是 object", t.name);
            assert!(!t.description.is_empty());
        }
    }

    #[test]
    fn missing_required_arg_is_rejected() {
        let t = find("read_file").unwrap();
        assert!(
            (t.build)(&json!({ "workspace_id": "w1" })).is_err(),
            "缺 path 应报错"
        );
        assert!((t.build)(&json!({})).is_err());
    }

    #[test]
    fn path_params_are_percent_encoded() {
        let t = find("discover_agents").unwrap();
        let (_, url, _) = (t.build)(&json!({ "node": "gpu 机/1" })).unwrap();
        assert!(!url.contains(' '), "空格必须转义: {url}");

        assert_eq!(url, "/api/nodes/gpu%20%E6%9C%BA%2F1/agents");

        assert_eq!(url.matches('/').count(), 4, "只应有结构性分隔符: {url}");
    }

    #[test]
    fn send_prompt_moves_id_to_path_not_body() {
        let t = find("send_prompt").unwrap();
        let (m, url, body) = (t.build)(&json!({
            "workspace_id": "w1", "text": "hi", "agent": "codex"
        }))
        .unwrap();
        assert_eq!(m, "POST");
        assert!(url.contains("/w1/prompt"));
        let b = body.unwrap();
        assert!(
            b.get("workspace_id").is_none(),
            "id 已在路径里，不该再出现在请求体"
        );
        assert_eq!(b["agent"], "codex");
    }

    #[test]
    fn waits_answer_before_the_caller_gives_up() {
        for (name, args) in [
            (
                "wait_workspace",
                json!({ "workspace_id": "w1", "timeout_secs": 600 }),
            ),
            ("wait_workspace", json!({ "workspace_id": "w1" })),
            (
                "wait_reply",
                json!({ "mail_id": "m1", "timeout_secs": 3600 }),
            ),
            ("wait_reply", json!({ "mail_id": "m1" })),
        ] {
            let (_, url, _) = (find(name).unwrap().build)(&args).unwrap();
            assert!(url.ends_with(&format!("timeout={WAIT_CAP_SECS}")), "{url}");
        }
        let (_, url, _) = (find("wait_workspace").unwrap().build)(&json!({
            "workspace_id": "w1", "timeout_secs": 5
        }))
        .unwrap();
        assert!(url.ends_with("timeout=5"), "{url}");
        let (_, _, body) = (find("send_prompt").unwrap().build)(&json!({
            "workspace_id": "w1", "text": "hi", "wait_secs": 300
        }))
        .unwrap();
        assert_eq!(body.unwrap()["wait_secs"], WAIT_CAP_SECS);
        // 中控 can say which account does the work.
        let t = find("send_prompt").unwrap();
        assert!((t.schema)()["properties"]["account"].is_object());
        let (_, _, body) = (t.build)(&json!({
            "workspace_id": "w1", "text": "hi", "account": "ep-ama-b"
        }))
        .unwrap();
        assert_eq!(body.unwrap()["account"], "ep-ama-b");
    }

    #[test]
    fn facts_delete_is_a_delete_of_the_key() {
        let (m, url, body) = (find("facts_delete").unwrap().build)(&json!({
            "key": "service/ali/demo-ingest"
        }))
        .unwrap();
        assert_eq!(
            (m, url.as_str()),
            ("DELETE", "/api/facts/service%2Fali%2Fdemo-ingest")
        );
        assert!(body.is_none());
    }

    #[test]
    fn workspace_tools_shape_their_requests() {
        let (method, url, body) = (find("update_workspace").unwrap().build)(&json!({
            "workspace_id": "w 1", "parent": "", "archived": true
        }))
        .unwrap();
        assert_eq!((method, url.as_str()), ("PATCH", "/api/workspaces/w%201"));
        let body = body.unwrap();
        assert!(body.get("workspace_id").is_none());
        assert_eq!(body["parent"], "");
        assert_eq!(body["archived"], true);

        let (method, url, body) = (find("tidy_workspaces").unwrap().build)(&json!({})).unwrap();
        assert_eq!(
            (method, url.as_str(), body),
            ("GET", "/api/workspaces/tidy", None)
        );
        let (method, _, body) = (find("tidy_workspaces").unwrap().build)(&json!({
            "apply": true, "only": ["nest:a"]
        }))
        .unwrap();
        assert_eq!(method, "POST");
        assert_eq!(body.unwrap()["only"], json!(["nest:a"]));

        let (_, url, _) =
            (find("list_workspaces").unwrap().build)(&json!({ "include_archived": true })).unwrap();
        assert_eq!(url, "/api/workspaces?archived=true");
    }

    #[test]
    fn lists_ask_only_for_what_they_list() {
        for (name, path) in [
            ("list_workspaces", "/api/workspaces"),
            ("list_nodes", "/api/nodes"),
        ] {
            let (method, url, _) = (find(name).unwrap().build)(&json!({})).unwrap();
            assert_eq!((method, url.as_str()), ("GET", path));
        }
    }

    #[test]
    fn job_tools_build_the_jobs_api() {
        let (m, url, body) = (find("job_spawn").unwrap().build)(&json!({
            "workspace_id": "w1", "command": "sleep 1", "label": "nap", "deadline_mins": 5
        }))
        .unwrap();
        assert_eq!((m, url.as_str()), ("POST", "/api/jobs"));
        assert_eq!(body.unwrap()["deadline_mins"], 5);
        for name in ["job_spawn", "job_register"] {
            let schema = (find(name).unwrap().schema)();
            assert_eq!(schema["properties"]["waits_for"]["type"], "array");
        }
        assert!((find("job_spawn").unwrap().build)(&json!({ "workspace_id": "w1" })).is_err());
        assert!(
            (find("job_register").unwrap().build)(&json!({ "node": "local", "label": "x" }))
                .is_err()
        );
        assert!(
            (find("job_register").unwrap().build)(&json!({ "pid": 42, "label": "x" })).is_err()
        );
        let (_, url, _) = (find("job_register").unwrap().build)(
            &json!({ "workspace_id": "w1", "pid": 42, "label": "x" }),
        )
        .unwrap();
        assert_eq!(url, "/api/jobs/register");
        let (_, url, _) =
            (find("job_log").unwrap().build)(&json!({ "job_id": "j/1", "tail": 9999 })).unwrap();
        assert_eq!(url, "/api/jobs/j%2F1/log?tail=2000");
        let (m, url, _) = (find("job_kill").unwrap().build)(&json!({ "job_id": "j1" })).unwrap();
        assert_eq!((m, url.as_str()), ("POST", "/api/jobs/j1/kill"));
        let (_, url, _) =
            (find("list_jobs").unwrap().build)(&json!({ "status": "running" })).unwrap();
        assert_eq!(url, "/api/jobs?status=running");
    }

    #[test]
    fn report_posts_to_the_console() {
        let (m, url, body) = (find("report").unwrap().build)(&json!({
            "level": "info", "text": "demo-repo 上线了", "detail": "迁移和同步都完成",
        }))
        .unwrap();
        assert_eq!((m, url.as_str()), ("POST", "/api/reports"));
        let body = body.unwrap();
        assert_eq!(body["level"], "info");
        assert!(body.get("total").is_none());
        let (_, _, counted) = (find("report").unwrap().build)(&json!({
            "level": "info", "text": "图纸转好一批", "done": "5", "total": 30, "unit": " 件 ",
        }))
        .unwrap();
        let counted = counted.unwrap();
        assert_eq!(
            (&counted["done"], &counted["total"], &counted["unit"]),
            (&json!(5), &json!(30), &json!("件"))
        );
        assert!((find("report").unwrap().build)(&json!({ "level": "loud", "text": "x" })).is_err());
        assert!((find("report").unwrap().build)(&json!({ "level": "info" })).is_err());
    }

    #[test]
    fn ask_user_posts_the_card() {
        let (m, url, body) = (find("ask_user").unwrap().build)(&json!({
            "question": "推不推？", "options": ["推", "不推"], "context": "两批一起"
        }))
        .unwrap();
        assert_eq!((m, url.as_str()), ("POST", "/api/asks"));
        let body = body.unwrap();
        assert_eq!(body["options"][1], "不推");
        assert_eq!(body["context"], "两批一起");
        assert!((find("ask_user").unwrap().build)(&json!({ "options": ["a"] })).is_err());
        let (_, _, body) = (find("ask_user").unwrap().build)(&json!({
            "question": "换个问法？", "replaces": "c1"
        }))
        .unwrap();
        assert_eq!(body.unwrap()["replaces"], "c1");
    }

    #[test]
    fn send_prompt_can_name_the_model() {
        let (m, url, body) = (find("send_prompt").unwrap().build)(&json!({
            "workspace_id": "w 1", "text": "go", "model": "opus", "effort": "high"
        }))
        .unwrap();
        assert_eq!((m, url.as_str()), ("POST", "/api/workspaces/w%201/prompt"));
        let body = body.unwrap();
        assert_eq!(body["model"], "opus");
        assert_eq!(body["effort"], "high");
        assert!(body.get("workspace_id").is_none());
    }

    #[test]
    fn close_ask_targets_the_card() {
        let (m, url, body) = (find("close_ask").unwrap().build)(&json!({ "id": "c 1" })).unwrap();
        assert_eq!((m, url.as_str()), ("POST", "/api/asks/c%201/close"));
        assert!(body.is_none());
        assert!((find("close_ask").unwrap().build)(&json!({})).is_err());
    }

    #[test]
    fn manifest_is_wellformed() {
        let m = manifest();
        assert_eq!(m["tools"].as_array().unwrap().len(), TOOLS.len());
        assert!(m["tools"][0]["inputSchema"].is_object());
    }
}
