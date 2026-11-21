// Pass the built Web asset directory and, optionally, the local playwright-core installation.
const { chromium } = require(process.argv[3] || 'playwright-core');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');

const dist = path.resolve(process.argv[2]);
const vendor = path.resolve(__dirname, '../../hub/static');
const origin = 'http://127.0.0.1:9843';
const remoteOrigin = 'http://blazar.test';
const ws = {id: 'fixture-ws', name: 'Fixture', node: 'local', path: '/fixture', activity: 'idle'};
const claude = {id: 'claude', label: 'Claude Code', installed: false, remote_hands: true};
const imported = {id: 'registered-dir', label: 'Partial fixture', provider: 'claude', kind: 'token',
    status: 'unknown', egress_node: 'ama-1', native_config_dir: '/srv/fixture/partial'};
const old = {id: 'old', label: 'Old fixture', provider: 'claude', kind: 'token', status: 'logged_out'};
const endpoint = {id: 'custom', label: 'Endpoint fixture', provider: 'claude', kind: 'endpoint',
    status: 'unknown', endpoint: {base_url: 'https://fixture.invalid', default_model: 'fixture'}};
const accounts = [imported, old, endpoint];
const writes = [], opened = [], errors = [];
let rejectFirstSave = true;

async function intercept(route) {
    const request = route.request(), url = new URL(request.url());
    if (url.origin !== origin && url.origin !== remoteOrigin) return route.abort();
    const endpoint = url.pathname;
    if (endpoint.startsWith('/api/')) {
        let json = {};
        if (request.method() !== 'GET') {
            const body = request.postDataJSON();
            writes.push({method: request.method(), endpoint, body});
            if (request.method() === 'PUT' && accounts.some(a => endpoint === '/api/accounts/' + a.id)) {
                assert.deepEqual(Object.keys(body).sort(), ['egress_node', 'native_config_dir', 'native_login_email']);
                if (rejectFirstSave) {
                    rejectFirstSave = false;
                    return route.fulfill({status: 409, json: {error: 'fixture conflict'}});
                }
                const account = accounts.find(a => endpoint === '/api/accounts/' + a.id);
                Object.assign(account, body);
                return route.fulfill({json: account});
            }
        }
        if (endpoint === '/api/accounts') json = {accounts, modes: {claude: 'registered-dir'}};
        if (endpoint === '/api/runtimes') json = {machine: {hostname: 'fixture'}, runtimes: [claude]};
        if (endpoint === '/api/agents') json = [claude];
        if (endpoint === '/api/agent-configs' || endpoint.endsWith('/threads') || endpoint.endsWith('/sessions')) json = [];
        if (endpoint === '/api/state') json = {workspaces: [ws], nodes: []};
        if (endpoint === '/api/assistant') json = {id: 'other', path: '/fixture/assistant'};
        if (endpoint === '/api/inbox') json = {items: [], unread: 0, total: 0};
        if (endpoint.endsWith('/detail')) json = ws;
        return route.fulfill({json});
    }
    const file = path.join(endpoint.startsWith('/vendor/') ? vendor : dist, endpoint);
    if (fs.existsSync(file) && fs.statSync(file).isFile()) return route.fulfill({path: file});
    if (request.isNavigationRequest()) return route.fulfill({path: path.join(dist, 'index.html')});
    return route.fulfill({status: 404, body: ''});
}

(async () => {
    const browser = await chromium.launch({headless: true, args: ['--disable-background-networking', '--disable-component-update']});
    try {
        const ctx = await browser.newContext({serviceWorkers: 'block'});
        await ctx.routeWebSocket(/.*/, () => {});
        await ctx.route('**/*', intercept);
        await ctx.exposeFunction('fixtureOpen', args => opened.push(args));
        await ctx.addInitScript(() => {
            if (!sessionStorage.getItem('mock-desktop-mode')) return;
            window.__TAURI__ = {core: {invoke: async (command, args) => {
                if (command === 'hub_mode') return {mode: sessionStorage.getItem('mock-desktop-mode')};
                if (command === 'open_account_import') return window.fixtureOpen(args);
                return null;
            }}};
        });
        const page = await ctx.newPage();
        page.setDefaultTimeout(10000);
        page.on('pageerror', e => errors.push(e.message));
        const open = p => page.goto(origin + p);
        const dlg = page.getByRole('dialog');
        const button = (name, base = page) => base.getByRole('button', {name, exact: true});
        const dir = dlg.getByLabel('原 AMA 上已有的 Claude CLI 配置目录');
        const email = dlg.getByLabel('此目录中已登录的 Claude 邮箱');
        const withheld = async () => {
            await dlg.getByText(/请在笔记本打开 Blazar.app/).waitFor();
            assert.equal(await dlg.locator('input[type=password]').count(), 0);
            assert.equal(await button('在本机导入…', dlg).count(), 0);
        };
        for (const base of [remoteOrigin, origin]) {
            await page.goto(base + '/runtimes/claude');
            await button('添加账号').click();
            await withheld();
            await button('取消', dlg).click();
        }
        await page.evaluate(() => sessionStorage.setItem('mock-desktop-mode', 'remote'));
        await page.reload();
        await button('添加账号').click();
        await withheld();
        await button('取消', dlg).click();
        await page.evaluate(() => sessionStorage.setItem('mock-desktop-mode', 'embedded'));
        await page.reload();
        await button('添加账号').click();
        await button('在本机导入…', dlg).waitFor();
        assert.equal(await dlg.locator('input[type=password]').count(), 0);
        await page.evaluate(() => sessionStorage.setItem('mock-desktop-mode', 'remote'));
        await button('在本机导入…', dlg).click();
        await withheld();
        assert.equal(opened.length, 0);
        await button('取消', dlg).click();
        await page.evaluate(() => sessionStorage.removeItem('mock-desktop-mode'));
        await open('/w/fixture-ws');
        await page.getByRole('link', {name: '登记「Partial fixture」'}).click();
        await page.waitForURL('**/runtimes/claude?account=registered-dir');
        await button('登记原 AMA 账号…').click();
        assert.equal(await dir.inputValue(), '/srv/fixture/partial');
        assert.equal(await dir.isEditable(), false);
        assert.equal(await dlg.locator('input[type=password]').count(), 0);
        await email.fill('partial@example.test');
        await button('保存登记', dlg).click();
        await dlg.getByText(/保存失败/).waitFor();
        assert.equal(await email.inputValue(), 'partial@example.test');
        await button('保存登记', dlg).click();
        await page.locator('.acc-row').filter({hasText: 'Partial fixture'}).getByText('已登记', {exact: true}).waitFor();
        // The status column says whether the account is usable; which AMA it runs on is not repeated there.
        assert.equal(await page.getByText(/^(原生 CLI|签发环境) · ama-\d$/).count(), 0);
        await open('/w/fixture-ws');
        const picker = page.getByRole('button', {name: 'Agent and runtime'});
        await picker.click();
        await page.getByText('partial@example.test · ama-1', {exact: true}).waitFor();
        const pending = page.getByRole('link', {name: /Old fixture.*待登记/});
        assert.equal(await pending.getAttribute('href'), '/runtimes/claude?account=old');
        await pending.click();
        await button('登记原 AMA 账号…').click();
        await dlg.getByLabel('签发此账号 token 的原 AMA').selectOption('ama-0');
        await dir.fill('/srv/fixture/old');
        await email.fill('old@example.test');
        await button('保存登记', dlg).click();
        await page.locator('.acc-row').filter({hasText: 'Old fixture'}).getByText('原生 CLI 登录邮箱 · old@example.test', {exact: true}).waitFor();
        assert.equal(await page.getByText(/^(原生 CLI|签发环境) · ama-\d$/).count(), 0);
        // This imported record previously reported logged_out. Registering its existing
        // AMA identity must still leave recovery as a separate, explicit decision.
        await button('恢复使用…').click();
        await dlg.getByText(/old@example\.test/).waitFor();
        await button('取消', dlg).click();
        await open('/runtimes/claude');
        const endpointRow = page.locator('.acc-row').filter({hasText: 'Endpoint fixture'});
        assert.equal(await button('登记原 AMA 账号…', endpointRow).count(), 0);
        await button('添加账号').click();
        await dlg.getByLabel('接入方式').selectOption('endpoint');
        const key = dlg.getByLabel('密钥', {exact:true});
        await key.fill('Bearer sk-ant-oat01-misplaced');
        await dlg.getByText(/请在笔记本打开 Blazar.app/).waitFor();
        assert.equal(await key.inputValue(), '');
        await button('测试', dlg).click();
        await button('创建', dlg).click();
        await key.fill('ordinary-fixture-api-key');
        await dlg.getByLabel('接入方式').selectOption('token');
        await dlg.getByLabel('接入方式').selectOption('endpoint');
        assert.equal(await key.inputValue(), '');
        await button('取消', dlg).click();
        await page.getByRole('button', {name:'放弃修改', exact:true}).click();
        await button('Endpoint fixture的更多操作').click();
        await page.getByRole('menuitem', {name:'更换密钥'}).click();
        const newKey = dlg.getByLabel('新密钥');
        await newKey.fill('sk-ant-oat01-also-misplaced');
        assert.equal(await newKey.inputValue(), '');
        await button('保存', dlg).click();
        await button('取消', dlg).click();
        assert(!writes.some(w => /endpoint-test|\/token$/.test(w.endpoint)));
        await page.evaluate(() => sessionStorage.setItem('mock-desktop-mode', 'embedded'));
        await page.reload();
        await button('Partial fixture的更多操作').click();
        await page.getByRole('menuitem', {name:'更换 token'}).click();
        await button('在本机导入…', dlg).click();
        await dlg.waitFor({state:'hidden'});
        await button('添加账号').click();
        await button('在本机导入…', dlg).click();
        await dlg.waitFor({state:'hidden'});
        assert.deepEqual(opened, [{accountId:'registered-dir'},{accountId:null}]);
        // A successful independent window publishes AccountsChanged; also cover missed
        // events, by completing a mock import while the account page is unfocused.
        accounts.push({id: 'new-import', label: 'New fixture', provider: 'claude', kind: 'token',
            status: 'unknown', egress_node: 'ama-1'});
        await page.waitForTimeout(1550);
        await page.evaluate(() => window.dispatchEvent(new FocusEvent('focus')));
        const row = page.locator('.acc-row').filter({hasText: 'New fixture'}).first();
        await row.getByText('已导入 · 待登记', {exact: true}).waitFor();
        // No per-row "use this account" control any more: accounts are picked per conversation.
        assert.equal(await row.getByRole('button', {name: '使用', exact: true}).count(), 0);
        await button('登记原 AMA 账号…', row).click();
        await dir.fill('/srv/fixture/new');
        await email.fill('new@example.test');
        await button('保存登记', dlg).click();
        await row.getByText('已登记', {exact: true}).waitFor();
        assert.equal(await row.getByText(/^(原生 CLI|签发环境) · ama-\d$/).count(), 0);
        assert.equal(writes.filter(w => w.endpoint === '/api/accounts' && w.method === 'POST').length, 0);
        assert.equal(writes.filter(w => /\/login|\/token$|\/prompt$|\/install$|\/native-recovery$/.test(w.endpoint)).length, 0);
        assert.deepEqual(writes.filter(w => w.method === 'PUT' && w.endpoint !== '/api/accounts/mode').map(w => w.endpoint),
            ['/api/accounts/registered-dir','/api/accounts/registered-dir','/api/accounts/old','/api/accounts/new-import']);
        assert(!writes.some(w => JSON.stringify(w.body ?? null).includes('sk-ant-oat')));
        assert.deepEqual(errors, []);
        console.log('PASS: pending accounts, no local CLI, local registration, missing metadata, preserved edits, explicit account picker, remote/loopback browsers have no secret field, embedded desktop opens only the independent window, endpoint mistakes blocked before HTTP and mode changes erase keys');
    } finally {
        await browser.close();
    }
})().catch(e => { console.error(e); process.exitCode = 1; });
