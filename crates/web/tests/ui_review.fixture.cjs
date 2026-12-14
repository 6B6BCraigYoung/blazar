// Synthetic hub responses for ui_review.cjs. No saved state or account data.
const id = n => '23456789-0000-7000-8000-' + String(n).padStart(12, '0');
const now = Date.now();
const ago = minutes => new Date(now - minutes * 60000).toISOString();
const session = id(1);
const ask = {
    question: 'Atlas 文档站下一轮预览要覆盖哪些页面？',
    options: [
        '只检查改动页面，先验证目录和导航链接，优先推荐。',
        '检查全部页面，重新生成索引并逐页对比移动端和桌面端的预览结果。',
        '暂缓更新，保留当前预览供编辑核对。',
    ],
};
const body = '上一次预览在 14:30 生成。目录索引和页面排版已经更新，还有两处旧链接指向已删除的页面。选择全站检查后，将重新生成预览并附上修改前后的截图供编辑核对。';
const assistant = { id: id(2), node: 'local', name: '中控台', path: '/fixture/console',
    activity: 'completed', session_id: session, last_active_at: ago(1), ask };
const thread = { id: session, latest: session, title: 'Atlas 文档预览', status: 'done',
    runtime: 'codex_app_server', created_at: ago(185), last_at: ago(1), ask, summary: body };
const history = [];
function message(age, kind) {
    history.push({ session_id: session, seq: history.length + 1, ts: ago(age), kind });
}
message(185, { type: 'user_message', text: '请为新版文档生成预览，分别检查目录、排版和失效链接。完成后列出需要编辑确认的页面。' });
message(185, { type: 'session_started', provider_session_id: 'fixture', model: 'gpt-5.4', cwd: assistant.path });
message(182, { type: 'assistant_message', text: '已开始构建预览。检查结果会按页面分组，便于逐项校对。' });
message(2, { type: 'user_message', text: '预览版准备好了吗？还需要检查哪些页面？' });
message(1, { type: 'assistant_message', text: '预览已经生成，还有两处链接需要修订。\n\n- **目录**　新增页面已加入索引。\n- **排版**　移动端表格可完整展开。\n- **链接**　两处旧版地址需要编辑确认。\n\n建议先检查改动页面，再决定是否更新全站。' });

const workspaces = [];
function workspace(project, name, node, age, activity, summary, progress, diff) {
    const n = workspaces.length;
    const item = {
        id: id(100 + n), session_id: id(200 + n), path: '/fixture/project-' + n,
        project, name, node, last_active_at: ago(age), activity, summary,
    };
    if (progress) item.progress = { done: progress[0], total: progress[1] };
    if (diff) item.diff = { added: diff[0], removed: diff[1], files: 3 };
    workspaces.push(item);
    return item;
}
const replay = workspace('Atlas', '新版文档预览', 'runner-a', 0, 'running', '正在生成移动端预览，完成后会按栏目整理桌面与移动端截图。', [28, 36], [82, 13]);
workspace('Atlas', 'A · 目录索引', 'runner-a', 2, 'completed', '新页面已加入目录，站内搜索索引已更新。', null, [46, 8]);
workspace('Atlas', 'B · 页面排版', 'runner-b', 3, 'completed', '表格换行已修正，移动端预览已更新。', null, [35, 12]);
workspace('Atlas', 'C · 链接检查', 'runner-c', 4, 'errored', '两条链接指向已删除的页面，请确认替换地址。');
workspace('Atlas', '文档分类', 'local', 23, 'idle', '已整理导航分组，等待编辑核对。');
workspace('Atlas', '插图预览', 'local', 61, 'idle', '已按章节排列示意图和图注。');
workspace('Atlas', '示例校对', 'runner-b', 83, 'idle', '已核对命令示例和预期输出。');
workspace('Atlas', '版本说明', 'runner-c', 103, 'idle', '补充了本次更新的变更列表。');
workspace('Canvas', '主题预览', 'runner-b', 1, 'running', '正在生成深色和浅色主题的对照图。', [15, 24]);
const report = workspace('Canvas', '差异报告', 'local', 16, 'completed', '组件变更对照图已生成。');
workspace('Canvas', '控件状态', 'runner-a', 48, 'idle', '补充禁用和加载状态。', null, [24, 7]);
workspace('Canvas', '图标清单', 'local', 96, 'idle', '已检查图标尺寸和命名。');
workspace('词典', '术语整理', 'runner-c', 2, 'running', '按字母和章节核对新增术语的中英文释义。', [9, 14]);
const inventory = workspace('词典', '词条映射', 'local', 32, 'completed', '词条编号已核对。');
workspace('词典', '索引更新', 'local', 121, 'idle', '已刷新关键词索引。');
workspace('词典', '译文校对', 'runner-a', 243, 'idle', '已标记需要补充示例的条目。');

function inbox(n, w, age, kind, title) {
    return { id: id(300 + n), workspace_id: w.id, workspace_name: w.name, node: w.node,
        session_id: w.session_id, thread_id: w.session_id, created_at: ago(age),
        read: kind !== 'question', kind, title };
}
const items = [
    { ...inbox(1, assistant, 1, 'question', ask.question), ref_id: 'ask:' + session, body, ask },
    inbox(2, replay, 8, 'report', '预览截图已归档，正在整理校对清单'),
    inbox(3, report, 16, 'run_done', '组件变更对照图已生成'),
    inbox(4, inventory, 32, 'run_done', '词条编号已核对'),
];
const nodes = [...new Set(workspaces.map(w => w.node))].map(name => ({
    name, transport: name === 'local' ? 'local' : 'ssh', status: 'online',
    workspace_count: workspaces.filter(w => w.node === name).length,
}));
const data = {
    '/api/auth/session': {},
    '/api/events/head': { id: 1 },
    '/api/assistant': { id: assistant.id, path: assistant.path, threads: [thread] },
    '/api/state': { nodes, workspaces, assistant },
    '/api/accounts': { accounts: [] },
    '/api/runtimes': { machine: { hostname: 'fixture' },
        runtimes: [{ id: 'codex', label: 'Codex', authed: true, installed: true }] },
    '/api/inbox': { items, unread: 1 },
    '/api/settings': {},
    '/api/jobs': { jobs: [] },
    '/api/bots': { bots: [] },
};
module.exports = { ask, body, workspaces, data, history, thread };
