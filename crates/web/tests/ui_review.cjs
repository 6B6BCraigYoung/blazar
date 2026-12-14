// node crates/web/tests/ui_review.cjs crates/web/dist <path-to-playwright> <outdir> [--baseline] [--light]
// Use --baseline only to capture the old layout that hides same-thread questions.
// A fresh context, local build assets and synthetic responses only. No live Hub.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(process.argv[3] || 'playwright-core');
const { ask, body, workspaces, data, history, thread } = require('./ui_review.fixture.cjs');
const dist = path.resolve(process.argv[2]);
const out = path.resolve(process.argv[4]);
const baseline = process.argv.includes('--baseline');
const theme = process.argv.includes('--light') ? 'light' : 'dark';
const origin = 'http://127.0.0.1:9844';

async function run() {
    assert.ok(fs.statSync(path.join(dist, 'index.html')).isFile());
    fs.mkdirSync(out, { recursive: true });
    const browser = await chromium.launch({ headless: true, args: ['--disable-background-networking'] });
    try {
        const ctx = await browser.newContext({
            offline: true, serviceWorkers: 'block', colorScheme: theme, locale: 'zh-CN',
            viewport: { width: 1440, height: 900 }, reducedMotion: 'reduce',
        });
        const errors = [];
        const mocked = [];
        let allowMock = false;
        let releaseMock;
        const response = new Promise(resolve => releaseMock = resolve);
        await ctx.routeWebSocket(/.*/, () => {}); // Never connect to a real socket.
        await ctx.route('**/*', async route => {
            const req = route.request();
            const url = new URL(req.url());
            const p = url.pathname;
            if (url.origin !== origin) {
                errors.push('external request blocked');
                return route.abort();
            }
            // Hold a synthetic answer in flight to check cross-surface double-click protection.
            if (allowMock && req.method() === 'POST'
                && p === '/api/asks/' + data['/api/inbox'].items[0].id + '/answer') {
                mocked.push(req.postDataJSON());
                await response;
                return route.fulfill({ json: { delivered: false, reason: '离线测试' } });
            }
            const bootstrap = req.method() === 'POST' && ['/api/auth/session', '/api/assistant'].includes(p);
            if (req.method() !== 'GET' && !bootstrap) {
                errors.push('unexpected mutation: ' + req.method() + ' ' + p);
                return route.fulfill({ status: 403, json: {} });
            }
            if (p.startsWith('/api/')) {
                const json = p.endsWith('/history') ? history : p.endsWith('/sessions') ? [thread] : data[p] ?? [];
                return route.fulfill({ json });
            }
            const root = p.startsWith('/vendor/') ? path.resolve(__dirname, '../../hub/static') : dist;
            const file = path.join(root, p === '/' || p === '/workspaces' ? 'index.html' : p);
            return file.startsWith(root + path.sep) && fs.existsSync(file) && fs.statSync(file).isFile()
                ? route.fulfill({ path: file }) : route.fulfill({ status: 404, body: '' });
        });
        const page = await ctx.newPage();
        page.setDefaultTimeout(10000);
        page.on('pageerror', err => errors.push(err.message));
        const shot = async name => {
            await page.mouse.move(1, 1);
            await page.evaluate(async () => {
                await document.fonts.ready;
                await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
            });
            await page.screenshot({ path: path.join(out, name + '.png'), animations: 'disabled', caret: 'hide' });
            assert.deepEqual(errors, []);
        };
        const checkAsk = async root => {
            await root.getByText(ask.question).filter({ visible: true }).first().waitFor();
            // Keep the assertions valid when clauses and option details have their own elements.
            for (const point of body.split(/(?<=。)/)) {
                await root.getByText(point).filter({ visible: true }).first().waitFor();
            }
            for (const option of ask.options) {
                const [head, ...notes] = option.replace('，优先推荐。', '').split('，');
                const button = root.getByRole('button', { name: new RegExp(head) });
                await button.waitFor();
                assert.ok((await button.innerText()).includes(notes.join('，')), 'missing option detail: ' + head);
                assert.ok(await button.evaluate(el => el.scrollWidth <= el.clientWidth + 1
                    && el.scrollHeight <= el.clientHeight + 1), 'clipped option: ' + head);
            }
        };
        await page.goto(origin + '/workspaces');
        await page.getByRole('button', { name: '按项目' }).click();
        await page.locator('.home-group').getByText('Atlas', { exact: true }).first().waitFor();
        await page.locator('.needs-nav').getByText('1', { exact: true }).first().waitFor();
        assert.equal(await page.locator('.home-card').count(), workspaces.length);
        await shot('01-projects');

        if (!baseline) {
            const cards = page.locator('.home-card');
            const search = page.locator('.home-search input');
            const filter = page.locator('.home-filters');
            assert.ok((await cards.first().innerText()).includes('链接检查'));
            await filter.getByRole('button', { name: /待处理/ }).click();
            assert.equal(await cards.count(), 1);
            await filter.getByRole('button', { name: /运行中/ }).click();
            assert.equal(await cards.count(), workspaces.filter(w => w.activity === 'running').length);
            await filter.getByRole('button', { name: /全部/ }).click();
            await search.fill('不存在的工作区');
            assert.equal(await cards.count(), 0);
            await search.fill('ner-c');
            assert.equal(await cards.count(), workspaces.filter(w => w.node === 'runner-c').length);
            await search.press('Escape');
            assert.equal(await cards.count(), workspaces.length);
            await search.fill('Atlas');
            await page.getByRole('button', { name: '按状态' }).click();
            assert.equal(await cards.count(), workspaces.filter(w => w.project === 'Atlas').length);
            await page.getByRole('button', { name: '清空搜索' }).click();
            await page.getByRole('button', { name: '按项目' }).click();
            assert.equal(await cards.count(), workspaces.length);
        }
        await page.locator('.needs-nav').click();
        const sheet = page.locator('.needs-sheet');
        await checkAsk(sheet);
        await shot('02-needs');
        if (!baseline) {
            assert.equal(await sheet.locator('.decision-tag').count(), 1);
            assert.equal(await sheet.locator('.decision-points li').count(), 3);
            assert.equal(await sheet.locator('.inbox-wait').count(), 0);
            await sheet.screenshot({ path: path.join(out, 'card.png'), animations: 'disabled' });
        }

        await sheet.getByRole('link', { name: '打开中控台' }).click();
        await page.locator('.cc-log').getByText('预览版准备好了吗？还需要检查哪些页面？').first().waitFor();
        const decisions = page.locator('.thread-decisions');
        const rail = page.locator('.rail-needs');
        if (baseline) {
            await rail.locator('[data-here="true"][data-open="false"]').waitFor();
            assert.equal(await decisions.count(), 0);
            await shot('03-console');
            console.log('BASELINE: same-thread question collapsed in the rail, absent in the conversation');
            return;
        }
        const summary = decisions.locator(':scope > summary');
        await summary.waitFor();
        await checkAsk(rail);
        await shot('03-console');
        if (!await decisions.evaluate(el => el.open)) await summary.click();
        await checkAsk(decisions);
        assert.ok(await rail.locator('.decision-panel').isHidden());
        await shot('04-expanded');
        await page.setViewportSize({ width: 1050, height: 710 });
        await checkAsk(decisions);
        for (const root of [rail, decisions]) {
            assert.ok(await root.evaluate(el => el.scrollWidth <= el.clientWidth + 1), 'sideways overflow');
        }
        await shot('05-narrow');
        await summary.click();
        await checkAsk(rail);
        await rail.locator('.inbox-reply').fill('右栏草稿');
        await summary.click();
        await checkAsk(rail);
        const reply = decisions.locator('.inbox-reply');
        await reply.fill('草稿应保留');
        await reply.dispatchEvent('keydown', { key: 'Enter', isComposing: true });
        assert.deepEqual(errors, []);
        allowMock = true;
        await decisions.locator('.decision-choice').first().click();
        await rail.locator('.decision-choice:disabled').first().waitFor();
        assert.equal(await rail.locator('.decision-resolve').isDisabled(), true);
        assert.equal(await reply.isDisabled(), true);
        releaseMock();
        await decisions.locator('.decision-choice:enabled').first().waitFor();
        assert.deepEqual(mocked, [{ text: ask.options[0] }]);
        assert.equal(await reply.inputValue(), '草稿应保留');
        assert.deepEqual(errors, []);
        // A request from a child workspace is independent of the current
        // conversation's mode. Check the copy and wrapping without approving it.
        allowMock = false;
        const source = workspaces[1];
        const approval = {
            ...data['/api/inbox'].items[0], kind: 'approval', ref_id: 'fixture-command',
            workspace_id: source.id, workspace_name: source.name, node: source.node,
            session_id: source.session_id, thread_id: source.session_id,
            title: '复核单步输出', body: '', ask: undefined,
        };
        data['/api/inbox'].items = [approval];
        data['/api/approvals'] = [{ id: approval.ref_id, session_id: source.session_id,
            request: { tool_name: 'Bash', input: { command: 'cargo test && cargo check' } } }];
        await page.reload({ waitUntil: 'domcontentloaded' });
        const panel = rail.locator('.approval-actions');
        await panel.getByRole('button', { name: /仅允许一次/ }).waitFor();
        await panel.getByRole('button', { name: /记住这条命令/ }).waitFor();
        assert.match(await panel.innerText(), /脚本或参数变化仍需批准/);
        assert.ok(await panel.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
        await panel.screenshot({ path: path.join(out, 'approval-card.png') });
        data['/api/approvals'][0].request.input.command = 'cargo test -q';
        await page.reload({ waitUntil: 'domcontentloaded' });
        await panel.getByRole('button', { name: /记住命令前缀/ }).waitFor();
        assert.deepEqual(errors, []);
        console.log('PASS: project groups, needs sheet and console with the same unanswered question');
    } finally {
        await browser.close();
    }
}
run().catch(error => { console.error(error); process.exitCode = 1; });
