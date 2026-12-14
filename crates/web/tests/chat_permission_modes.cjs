// node crates/web/tests/chat_permission_modes.cjs crates/web/dist <path-to-playwright>
// Offline, empty browser profile. Only the synthetic Hub receives permission changes.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(process.argv[3] || 'playwright-core');
const { data, thread } = require('./ui_review.fixture.cjs');
const dist = path.resolve(process.argv[2]);
const origin = 'http://127.0.0.1:9844';
const full = 'danger-full-access', auto = 'workspace-write', read = 'read-only';
const a = { id: thread.id, latest: '23456789-0000-7000-8000-000000000004', title: 'Codex A', runtime: 'codex',
    status: 'running', created_at: thread.created_at, last_at: thread.last_at };
const bId = '23456789-0000-7000-8000-000000000003';
const b = { ...a, id: bId, latest: bId, title: 'Codex B', status: 'done', last_at: a.created_at };
const assistant = { ...data['/api/assistant'], threads: [a, b] };
const agents = [{ id: 'codex', label: 'Codex', installed: true, authed: true, remote_hands: true }];
const api = {
    ...data,
    '/api/assistant': assistant,
    '/api/state': { ...data['/api/state'], assistant: {
        ...data['/api/state'].assistant, activity: 'running', ask: undefined, session_id: a.latest,
    } },
    '/api/agents': agents,
    '/api/routing': { enabled: false },
    '/api/runtimes': { machine: { hostname: 'fixture' }, runtimes: agents },
    '/api/inbox': { items: [], unread: 0 },
};

function history(id) {
    const session = id === a.id ? a.latest : b.latest;
    return [
        { type: 'user_message', text: 'Synthetic request' },
        { type: 'session_started', provider_session_id: 'fixture', permission_mode: 'workspaceWrite',
            cwd: assistant.path, model: 'fixture' },
        { type: 'assistant_message', text: id === a.id ? 'Reply A' : 'Reply B' },
    ].map((kind, i) => ({ session_id: session, seq: i + 1, ts: a.created_at, kind }));
}

async function run() {
    const browser = await chromium.launch({ headless: true, args: ['--disable-background-networking'] });
    try {
        const ctx = await browser.newContext({ offline: true, serviceWorkers: 'block', reducedMotion: 'reduce' });
        const errors = [], controls = [];
        let socket;
        await ctx.routeWebSocket(/.*/, ws => { socket = ws; });
        await ctx.route('**/*', async route => {
            const req = route.request(), url = new URL(req.url()), p = url.pathname;
            if (url.origin !== origin) {
                errors.push('external request blocked');
                return route.abort();
            }
            if (p === '/api/sessions/' + a.latest + '/control' && req.method() === 'POST') {
                const body = req.postDataJSON();
                controls.push(body);
                return route.fulfill({ json: body.permission_mode === read
                    ? { accepted: false, reason: 'Fixture refused the switch' }
                    : { accepted: true, applied: ['permission_mode'], permission_effect: 'next_turn' } });
            }
            if (p === '/api/workspaces/' + assistant.id + '/prompt' && req.method() === 'POST') {
                return route.fulfill({ json: { admitted: true } });
            }
            const bootstrap = req.method() === 'POST' && ['/api/auth/session', '/api/assistant'].includes(p);
            if (req.method() !== 'GET' && !bootstrap) {
                errors.push('unexpected write: ' + req.method() + ' ' + p);
                return route.fulfill({ status: 403, json: {} });
            }
            if (p.startsWith('/api/')) {
                const json = p.endsWith('/history') ? history(url.searchParams.get('session'))
                    : p.endsWith('/sessions') ? assistant.threads : api[p] ?? [];
                return route.fulfill({ json });
            }
            const root = p.startsWith('/vendor/') ? path.resolve(__dirname, '../../hub/static') : dist;
            const file = path.join(root, req.isNavigationRequest() ? 'index.html' : p);
            return file.startsWith(root + path.sep) && fs.existsSync(file) && fs.statSync(file).isFile()
                ? route.fulfill({ path: file }) : route.fulfill({ status: 404, body: '' });
        });
        const page = await ctx.newPage();
        page.setDefaultTimeout(20000);
        page.on('pageerror', e => errors.push(e.message));
        const mode = page.locator('.cb-mode');
        const picker = page.locator('.chat-pick .ws-thread-btn');
        const ready = async item => {
            await picker.filter({ hasText: item.title }).waitFor();
            await page.locator('.cc-log').getByText(item === a ? 'Reply A' : 'Reply B').first().waitFor();
            await mode.waitFor();
        };
        const check = async (expected, reason) => {
            const actual = await mode.getAttribute('data-mode');
            if (expected !== actual) errors.push(reason + ': expected ' + expected + ', got ' + actual);
        };
        const select = async label => {
            await mode.click();
            await page.locator('.cp-row').filter({ has: page.getByText(label, { exact: true }) }).click();
        };
        const choose = async (label, value) => {
            const before = controls.length;
            await Promise.all([
                page.waitForResponse(r => r.url() === origin + '/api/sessions/' + a.latest + '/control'),
                select(label),
            ]);
            assert.deepEqual(controls.slice(before), [{ permission_mode: value }]);
            await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
        };
        const switchTo = async item => {
            await picker.click();
            await page.locator('.hist-row').filter({ hasText: item.title }).click();
            await ready(item);
        };
        await page.goto(origin + '/', { waitUntil: 'domcontentloaded' });
        await ready(a);
        await check(auto, 'initial default');
        await choose('Full Access', full);
        await check(full, 'accepted change');
        const toast = page.locator('.toast-text');
        const messages = (await toast.allTextContents()).join(' ');
        if (!/下一轮|下轮|next turn/i.test(messages) || /applied to the current turn/i.test(messages)) {
            errors.push('next-turn change misreported: ' + messages);
        }
        // A changed title proves that the throttled /sessions refresh has rendered.
        a.title = 'Codex A refreshed';
        for (const kind of ['workspaces_changed', 'accounts_changed', 'inbox_changed']) {
            socket.send(JSON.stringify({ kind }));
        }
        await ready(a);
        await check(full, 'same-thread refresh');
        await choose('Read Only', read);
        await check(full, 'rejected change');
        // Keep the isolation test meaningful even if the rejected change was mishandled.
        if (await mode.getAttribute('data-mode') !== full) await choose('Full Access', full);
        let writes = controls.length;
        await switchTo(b);
        await check(auto, 'permission leaked from A to B');
        await select('Read Only');
        await check(read, 'idle B preference');
        await switchTo(a);
        await check(full, 'return to A');
        assert.equal(controls.length, writes, 'selecting a mode on idle B must not issue a live control');
        if (await mode.getAttribute('data-mode') !== full) await choose('Full Access', full);
        writes = controls.length;
        await page.locator('.nav[href="/workspaces"]').click();
        await page.locator('.home-card').first().waitFor();
        await page.locator('.nav[href="/"]').click();
        await ready(a);
        await check(full, 'return from workspaces');
        assert.equal(controls.length, writes, 'navigation must not issue a live control');
        if (await mode.getAttribute('data-mode') !== full) await choose('Full Access', full);
        writes = controls.length;
        await page.reload({ waitUntil: 'domcontentloaded' });
        await ready(a);
        await check(full, 'reload A');
        await switchTo(b);
        await check(read, 'reload B');
        // Check the permission sent to the synthetic Hub, not only the displayed label.
        await page.getByRole('textbox', { name: 'Message', exact: true }).fill('Synthetic follow-up');
        const [request] = await Promise.all([
            page.waitForRequest(r => r.method() === 'POST' && r.url() === origin + '/api/workspaces/' + assistant.id + '/prompt'),
            page.locator('button.cb-send').click(),
        ]);
        const sent = request.postDataJSON();
        assert.equal(sent.resume_session, b.id);
        if (sent.permission_mode !== read) errors.push('B follow-up submitted with ' + sent.permission_mode);
        assert.equal(controls.length, writes, 'rendering a saved preference must not issue a live control');
        // With no per-thread picks, follow the enabled runtime defaults, with
        // the current machine overriding the global setting.
        api['/api/agent-configs/permissions'] = [
            { agent_id: 'codex', node: null, permission_mode: full },
            { agent_id: 'codex', node: 'elsewhere', permission_mode: read },
        ];
        await page.evaluate(() => sessionStorage.clear());
        await page.reload({ waitUntil: 'domcontentloaded' });
        await mode.waitFor();
        await page.locator('.cb-mode[data-mode="' + full + '"]').waitFor();
        api['/api/agent-configs/permissions'].push({ agent_id: 'codex', node: 'local', permission_mode: read });
        await page.reload({ waitUntil: 'domcontentloaded' });
        await page.locator('.cb-mode[data-mode="' + read + '"]').waitFor();
        assert.equal(controls.length, writes, 'loading runtime defaults must not mutate a live session');
        assert.deepEqual(errors, []);
        console.log('PASS: next-turn and rejected changes, refresh, thread isolation, navigation and reload');
    } finally {
        await browser.close();
    }
}
run().catch(error => { console.error(error); process.exitCode = 1; });
