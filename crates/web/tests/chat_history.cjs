// node crates/web/tests/chat_history.cjs crates/web/dist [path-to-playwright]
// Use only a fresh browser context, local assets, and a synthetic Hub.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(process.argv[3] || 'playwright-core');
const dist = path.resolve(process.argv[2]);
const origin = 'http://127.0.0.1:9844';
const id = n => '12345678-0000-7000-8000-' + String(n).padStart(12, '0');
const session = id(1), workspace = id(2);
const ts = new Date().toISOString();
const thread = { id: session, latest: session, title: 'Test chat', status: 'running',
    runtime: 'codex_app_server', created_at: ts, last_at: ts };
const data = {
    '/api/auth/session': {},
    '/api/events/head': { id: 1 },
    '/api/assistant': { id: workspace, path: '/fixture', threads: [thread] },
    '/api/state': { nodes: [], workspaces: [
        { id: id(3), name: 'Other', node: 'local', path: '/fixture/other', activity: 'idle' },
    ], assistant: {
        id: workspace, name: 'Assistant', node: 'local', path: '/fixture',
        activity: 'running', session_id: session,
    } },
    '/api/accounts': { accounts: [] },
    '/api/runtimes': { machine: { hostname: 'fixture' },
        runtimes: [{ id: 'codex', label: 'Codex', authed: true, installed: true }] },
    '/api/inbox': { items: [], unread: 0 },
    '/api/settings': {},
    '/api/jobs': { jobs: [] },
    '/api/bots': { bots: [] },
};

let seq = 0;
const row = kind => ({ session_id: session, seq: ++seq, ts, kind });
const read = i => [
    row({ type: 'tool_use', id: 'read' + i, name: 'Read', input: { file_path: '/fixture/f' + i } }),
    row({ type: 'tool_result', id: 'read' + i, ok: true, content: 'text' }),
];
const history = [
    row({ type: 'user_message', text: 'First prompt' }),
    row({ type: 'session_started', provider_session_id: 'test', model: 'fixture', cwd: '/fixture' }),
];
for (let i = 1; i < 120; i++) history.push(...read(i));

async function run() {
    const browser = await chromium.launch({ headless: true });
    try {
        const ctx = await browser.newContext({ serviceWorkers: 'block', viewport: { width: 1440, height: 900 } });
        const errors = [];
        const keys = ['/api/accounts', '/api/state', '/api/inbox', '/api/runtimes'];
        const calls = new Map(keys.map(k => [k, 0]));
        let release, measuring = false;
        const hold = new Promise(resolve => { release = resolve; });
        await ctx.route('**/*', async route => {
            const url = new URL(route.request().url());
            const p = url.pathname;
            if (url.origin !== origin) return route.abort();
            if (!p.startsWith('/api/')) {
                const root = p.startsWith('/vendor/') ? path.join(__dirname, '../../hub/static') : dist;
                const file = path.join(root, p === '/' ? 'index.html' : p);
                return fs.existsSync(file) && fs.statSync(file).isFile()
                    ? route.fulfill({ path: file }) : route.fulfill({ status: 404, body: '' });
            }
            if (measuring && calls.has(p)) {
                const n = calls.get(p) + 1;
                calls.set(p, n);
                if (n === 1) {
                    await hold;
                    if (p === '/api/accounts') return route.fulfill({ status: 503, json: {} });
                }
            }
            const json = p.endsWith('/history') ? history : p.endsWith('/sessions') ? [thread] : data[p] ?? [];
            return route.fulfill({ json });
        });
        let socket;
        await ctx.routeWebSocket(/.*/, ws => { socket = ws; });
        const page = await ctx.newPage();
        page.setDefaultTimeout(12000);
        page.on('pageerror', err => errors.push(err.message));
        await page.goto(origin);
        const log = page.locator('.cc-log');
        await log.locator('[title="Edit and continue from here"]').evaluate(button => button.click());
        const editor = log.locator('.cc-edit textarea');
        const draft = '保留我正在编辑的内容';
        await editor.fill(draft);
        const send = event => socket.send(JSON.stringify(event));
        for (const entry of read(120)) send({ kind: 'entry', workspace_id: workspace, session_id: session, entry });
        await editor.waitFor({ state: 'detached' });
        await log.locator('.cc-earlier').click();
        assert.equal(await editor.inputValue(), draft);
        await log.getByRole('button', { name: 'Cancel', exact: true }).click();
        await editor.waitFor({ state: 'detached' });

        // Keep the IME's marked text alive while the running conversation
        // receives more output. No message should leave the composer.
        const prompt = page.locator('textarea.prompt:visible');
        await prompt.click();
        await page.keyboard.type('7');
        const cdp = await ctx.newCDPSession(page);
        await cdp.send('Input.imeSetComposition', {
            text: 'shuru', selectionStart: 5, selectionEnd: 5,
        });
        send({ kind: 'entry', workspace_id: workspace, session_id: session,
            entry: row({ type: 'assistant_message', text: 'Update during conversion' }) });
        await log.getByText('Update during conversion', { exact: true }).first().waitFor();
        assert.equal(await prompt.inputValue(), '7shuru');
        assert.equal(await prompt.evaluate(el => el === document.activeElement), true);
        await page.keyboard.insertText('输入');
        await page.keyboard.type('8');
        assert.equal(await prompt.inputValue(), '7输入8');
        await cdp.detach();
        await prompt.fill('');
        console.log('PASS: native composition survives a live chat update, then accepts ordinary keys');

        const large = 'YWJj'.repeat(4096) + 'end-of-test-record';
        for (const entry of [
            row({ type: 'tool_use', id: 'long', name: 'job_log', input: { job_id: 'fixture' } }),
            row({ type: 'tool_result', id: 'long', ok: true, content: JSON.stringify({ log: large }) }),
        ]) send({ kind: 'entry', workspace_id: workspace, session_id: session, entry });
        const output = log.locator('.cc-out').filter({ hasText: 'YWJj' }).last();
        const toggle = output.locator('.cc-result-toggle');
        await toggle.waitFor();
        assert.ok((await output.textContent()).length < 512);
        await toggle.click();
        assert.ok((await output.textContent()).includes(large));
        await toggle.click();
        assert.ok((await output.textContent()).length < 512);

        // Hold the first wave of responses while notifications arrive. The
        // failed account lookup must also drain its queued refresh.
        measuring = true;
        const notify = () => {
            for (const kind of ['accounts_changed', 'nodes_changed', 'inbox_changed']) send({ kind });
        };
        const waitForCount = async expected => {
            const end = Date.now() + 5000;
            while (Date.now() < end && [...calls.values()].some(n => n < expected)) {
                await new Promise(resolve => setTimeout(resolve, 25));
            }
            assert.deepEqual(Object.fromEntries(calls), Object.fromEntries(keys.map(k => [k, expected])));
        };
        notify();
        await waitForCount(1);
        for (let i = 0; i < 15; i++) notify();
        // A final rendered event acts as a barrier on the same socket.
        send({ kind: 'entry', workspace_id: workspace, session_id: session,
            entry: row({ type: 'assistant_message', text: 'Burst complete' }) });
        await log.getByText('Burst complete', { exact: true }).first().waitFor();
        await waitForCount(1);
        release();
        await waitForCount(2);
        assert.deepEqual(errors, []);
        console.log('PASS: evicted edit restored, 16 updates coalesced per endpoint, failed refresh retried');
    } finally {
        await browser.close();
    }
}
run().catch(error => { console.error(error); process.exitCode = 1; });
