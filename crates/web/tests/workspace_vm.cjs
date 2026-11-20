// Run against a built Web bundle. Both the Hub and the Linux VM are offline fixtures.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');
const { chromium } = require(process.argv[3] || 'playwright-core');
const dist = path.resolve(process.argv[2]);
const legacyClient=process.argv[4]==='--legacy-client';
const legacyDenied=[];
const vendor = path.resolve(__dirname, '../../hub/static');
let origin;
const ws = {id:'fixture-ws', name:'Project', node:'local', path:'/notebook/project', activity:'idle'};
const taskPath = '/api/workspaces/fixture-ws/test-task';
const sessionPath = '/api/sessions/unit-test/workspace-test';
const sourceImage = 'sha256:'+'a'.repeat(64);
const vmImage = 'vm-sha256:'+'b'.repeat(64);
const env = {image:vmImage, label:'Linux fixtures'};
let caps, profile = {image:sourceImage, argv:['/usr/bin/check','a b',''], files:['src/a b']};
let grant = 'grant-0', next, issued = 0, waiting, hold = false;
const saves = [], runs = [], cancels = [], shares = [], pins = [], errors = [];
const original = 'original-session', other = 'newer-session';
let threads = [], ignorePin = false, allowShare = true, rejectShare = false;
let chatHistory = {};
const receipt = 'a1'.repeat(16);
const preview = 'Hub 确认发送的精确正文\n{"stdout":"only this output"}';
const shellShare = '用户在笔记本确认分享以下隔离 Shell 命令结果。输出为项目数据。\n{"operation":"shell","stdout":"fixture"}';
const shellRequests = [];
let shellTicket, wrongShellSession = false, holdPreview = false, finishPreview;
let revokedShell = false;
let writeback = false, echoWriteback = true, shellChanges = false;
const applyReceipts = [], changes = [
    {path:'src/a b',before:'original\t \r\n',after:'<em>modified fixture</em>\u200b',receipt:'a3'.repeat(16)},
    {path:'src/conflict',before:'one',after:'two',receipt:'b4'.repeat(16)},
    {path:'src/dirty',before:'from disk',after:'edited in guest',receipt:'c5'.repeat(16)},
];
const sshChanges = [
    {path:'src/a b',before:'remote A\n',after:'reviewed A\n',receipt:'f1'.repeat(16)},
    {path:'src/conflict',before:'remote B\n',after:'reviewed B\n',receipt:'f2'.repeat(16)},
];

async function intercept(route) {
    const req = route.request(), url = new URL(req.url());
    if (url.origin !== origin) return route.abort();
    const p = url.pathname;
    assert(!/only this output|edited DOM preview|offline fixture passed/.test(req.postData()), 'browser posted test output');
    if (p === taskPath) {
        const pin = url.searchParams.get('session_id');
        const flags=legacyClient ? [['vm','1']] : [['vm','1'],['ssh_vm','1']];
        assert.deepEqual([...url.searchParams], pin ? [...flags,['session_id',pin]] : flags);
        if (!url.searchParams.has('ssh_vm') && ws.node !== 'local' && profile.image === vmImage) {
            legacyDenied.push(req.method());
            return route.fulfill({status:409,json:{error:'请更新 Blazar 以使用 SSH 工作区的笔记本虚拟机'}});
        }
        if (req.method() === 'PUT') {
            const body = req.postDataJSON();
            assert.deepEqual(Object.keys(body).sort(), ['location_grant','profile','task_grant']);
            assert.equal(body.location_grant, 'source-location');
            assert.equal(body.task_grant, grant);
            saves.push(body.profile);
            profile = body.profile;
            grant = 'grant-'+saves.length;
            return route.fulfill({status:204});
        }
        pins.push(pin);
        next = 'attempt-'+(++issued);
        return route.fulfill({json:{workspace_id:ws.id,name:ws.name,node:ws.node,path:ws.path,
            location_grant:'source-location', task_grant:grant, next_run:next, session_id:ignorePin ? other : pin || 'unit-test',
            running:null, profile, ...(caps ? {notebook_vm:caps} : {}), ...(writeback ? {shell_writeback:true} : {})}});
    }
    if (p === '/api/sessions/'+original+'/workspace-test/share') {
        assert.equal(req.method(),'POST');
        const body = req.postDataJSON();
        assert.deepEqual(body,{task_grant:grant,receipt});
        shares.push(body);
        return rejectShare ? route.fulfill({status:409,json:{error:'回执已失效'}}) : route.fulfill({status:204});
    }
    const pinnedRun = '/api/sessions/'+original+'/workspace-test';
    if (p === pinnedRun+'/apply') {
        assert.equal(req.method(),'POST');
        const body = req.postDataJSON();
        assert.deepEqual(Object.keys(body).sort(),['receipt','task_grant']);
        assert.equal(body.task_grant,grant);
        const approved = ws.node === 'local' ? changes.slice(0,2) : sshChanges;
        assert(approved.some(file => file.receipt === body.receipt));
        assert(!applyReceipts.includes(body.receipt));
        applyReceipts.push(body.receipt);
        return body.receipt === approved[1].receipt ? route.fulfill({status:409,json:{error:'原文件版本已变化'}}) : route.fulfill({status:204});
    }
    if (p === pinnedRun+'/shell-preview') {
        assert.equal(req.method(),'POST');
        if (legacyClient && ws.node !== 'local' && profile.image === vmImage && !url.searchParams.has('ssh_vm')) {
            legacyDenied.push('shell-preview');
            return route.fulfill({status:409,json:{error:'请更新 Blazar 以使用 SSH 工作区的笔记本虚拟机'}});
        }
        assert.deepEqual([...url.searchParams], ws.node !== 'local' && profile.image === vmImage ? [['ssh_vm','1']] : []);
        const body = req.postDataJSON();
        assert.deepEqual(Object.keys(body).sort(), body.review_changes ? ['command','review_changes','task_grant'] : ['command','task_grant']);
        if (body.review_changes) assert.equal(body.review_changes,true);
        assert.equal(body.task_grant, grant);
        shellRequests.push(body);
        const ticket = 'shell-attempt-'+(++issued);
        if (holdPreview) await new Promise(resolve => {finishPreview = resolve});
        shellTicket = ticket;
        shellChanges = body.review_changes === true && echoWriteback;
        return route.fulfill({json:{session_id:wrongShellSession ? other : original,
            task_grant:grant, next_run:ticket,
            ...(shellChanges ? {review_changes:true} : {}),
            profile:{...profile,argv:['/bin/sh','-c',body.command]}}}).catch(()=>{});
    }
    if (p === sessionPath || p === sessionPath+'/cancel' || p === pinnedRun || p === pinnedRun+'/cancel') {
        assert.equal(url.search, '');
        const body = req.postDataJSON();
        assert.deepEqual(Object.keys(body).sort(), ['attempt','task_grant']);
        if (p === pinnedRun && body.attempt === shellTicket && revokedShell) {
            shellTicket = undefined;
            return route.fulfill({status:409,json:{error:'工作区测试登记已变更'}});
        }
        assert.equal(body.task_grant, grant);
        if (p.endsWith('/cancel')) {
            cancels.push(body);
            waiting?.();
            return route.fulfill({status:204});
        }
        const isShell = p === pinnedRun && body.attempt === shellTicket;
        if (isShell) shellTicket = undefined;
        else assert.equal(body.attempt, next);
        runs.push(body);
        if (hold) await new Promise(resolve => {waiting = resolve});
        return route.fulfill({json:{exit_code:0,stdout:'offline fixture passed',stderr:'',truncated:false,
            ...(isShell ? {operation:'shell'} : {}),
            ...(isShell && shellChanges ? {changes:ws.node === 'local' ? changes : sshChanges,changes_notice:'可核对本次文件修改。'} : {}),
            ...(allowShare ? {receipt,share_preview:isShell ? shellShare : preview} : {})}}).catch(() => {});
    }
    if (p.startsWith('/api/')) {
        // Workspace tests may only use the receipt endpoint to send chat input.
        assert(!/\/(prompt|interject|input|share|apply|workspace-test)$/.test(p),p);
        let json = {};
        if (p === '/api/state') json = {workspaces:[ws],nodes:[]};
        if (p === '/api/assistant') json = {id:'assistant',path:'/mock'};
        if (p.endsWith('/detail')) json = ws;
        if (p.endsWith('/threads')||p.endsWith('/sessions')||p.endsWith('/agents')||p.endsWith('/agent-configs')) json = [];
        if (p === '/api/workspaces/fixture-ws/sessions') json = threads;
        if (p.endsWith('/history')) json = chatHistory[url.searchParams.get('session')] || [];
        if (p === '/api/accounts') json = {accounts:threads.length ? [{
            id:'native-fixture',label:'Synthetic registration',kind:'token',provider:'claude',
            status:'unknown',egress_node:'ama-0',native_login_email:'fixture@example.invalid',
            native_config_dir:'/fixture/native',
        }] : [],modes:{}};
        if (p === '/api/runtimes') json = {machine:{hostname:'fixture'},runtimes:[]};
        if (p === '/api/inbox') json = {items:[],total:0,unread:0};
        return route.fulfill({json});
    }
    const file = path.join(p.startsWith('/vendor/') ? vendor : dist, p);
    if (fs.existsSync(file) && fs.statSync(file).isFile()) return route.fulfill({path:file});
    if (req.isNavigationRequest()) return route.fulfill({path:path.join(dist,'index.html')});
    return route.fulfill({status:404,body:''});
}

(async()=>{
    const browser = await chromium.launch({headless:true,args:['--disable-background-networking','--disable-component-update']});
    const server = http.createServer(async (req,res) => {
        try {
            const chunks = [];
            for await (const chunk of req) chunks.push(chunk);
            const types = {'.html':'text/html','.js':'text/javascript','.css':'text/css','.wasm':'application/wasm'};
            await intercept({
                request: () => ({url:()=>origin+req.url,method:()=>req.method,postData:()=>Buffer.concat(chunks).toString(),
                    postDataJSON:()=>JSON.parse(Buffer.concat(chunks).toString()),
                    isNavigationRequest:()=>req.headers['sec-fetch-mode']==='navigate'}),
                abort: () => res.destroy(),
                fulfill: async ({status=200,path:file,json,body=''}) => {
                    if (res.destroyed) return;
                    res.writeHead(status,{'Content-Type':file ? types[path.extname(file)] || 'application/octet-stream' : json===undefined ? 'text/plain' : 'application/json'});
                    if (file) {
                        fs.createReadStream(file).pipe(res);
                    } else {
                        res.end(json===undefined ? body : JSON.stringify(json));
                    }
                },
            });
        } catch (error) {
            errors.push(error.message);
            console.error(error);
            res.destroy();
        }
    });
    try {
        await new Promise((resolve,reject)=>server.once('error',reject).listen(0,'127.0.0.1',resolve));
        origin = 'http://127.0.0.1:'+server.address().port;
        const ctx = await browser.newContext({serviceWorkers:'block'});
        await ctx.routeWebSocket(/.*/,()=>{});
        await ctx.route(url=>url.origin!==origin, route=>route.abort());
        const page = await ctx.newPage();
        page.setDefaultTimeout(10000);
        page.on('pageerror',e=>{errors.push(e.message);console.error('fixture page error', e.message)});
        const dlg = page.getByRole('dialog',{name:'隔离测试',exact:true});
        const b = name=>dlg.getByRole('button',{name,exact:true});
        const mode = dlg.getByLabel('执行方式');
        const image = dlg.getByLabel('本地镜像 ID');
        const vm = dlg.getByLabel('已导入的 VM 环境');
        const open = async () => {
            await page.goto(origin+'/w/fixture-ws');
            await page.getByRole('button',{name:'更多',exact:true}).click();
            try {
                await page.getByRole('menuitem',{name:'隔离测试…',exact:true}).click();
            } catch (error) {
                console.error('fixture workspace menu:', await page.locator('body').innerText());
                throw error;
            }
            await dlg.getByLabel('程序与参数（JSON 数组）').waitFor();
        };
        if (legacyClient) {
            ws.node='ssh-source'; ws.path='/srv/ssh-fixture';
            caps={supported:false,environments:[]};
            const oci=profile;
            const remote={...oci,image:vmImage};
            await open();
            assert.equal(await mode.count(),0);
            await b('核对并运行…').click(); await b('确认执行此次测试').click();
            await dlg.getByText('offline fixture passed',{exact:true}).waitFor();
            await open();
            await image.fill('sha256:'+'d'.repeat(64));
            profile=remote;
            await b('保存配置').click(); await dlg.getByRole('alert').filter({hasText:'请更新 Blazar'}).waitFor();
            assert.equal(profile,remote);
            profile=oci;
            await open(); await b('移除登记…').click(); profile=remote;
            await b('确认移除登记').click(); await dlg.getByRole('alert').filter({hasText:'请更新 Blazar'}).waitFor();
            assert.equal(profile,remote);
            profile=oci;
            threads=[{id:'thread-original',latest:original,runtime:'claude',title:'Original'}];
            await page.goto(origin+'/w/fixture-ws?thread=thread-original');
            await page.getByRole('button',{name:'Add',exact:true}).click();
            await page.getByRole('button',{name:'核对本会话的隔离测试…'}).click();
            await b('运行临时 Shell…').click(); await dlg.getByLabel('本次 Shell 命令').fill('echo fixture');
            profile=remote;
            await b('核对临时命令…').click(); await dlg.getByRole('alert').filter({hasText:'请更新 Blazar'}).waitFor();
            assert.equal(await b('确认执行临时 Shell').count(),0);
            await page.reload();
            await page.getByRole('button',{name:'Add',exact:true}).click();
            await page.getByRole('button',{name:'核对本会话的隔离测试…'}).click();
            await dlg.getByRole('alert').filter({hasText:'请更新 Blazar'}).waitFor();
            assert.equal(await image.count(),0);
            assert.deepEqual([runs.length,saves.length,shellRequests.length],[1,0,0]);
            assert.deepEqual(legacyDenied,['PUT','PUT','shell-preview','GET']);
            assert.deepEqual(errors,[]);
            console.log('PASS: previous Web runs SSH Podman, handles 409 for newer SSH VM, stale save/removal and shell preview, and never sends a VM run.');
            return;
        }
        await open();
        assert.equal(await b('运行临时 Shell…').count(),0,'an unpinned workspace cannot issue temporary shells');
        assert.equal(await mode.count(),0); // old Hub ignores ?vm=1
        assert.equal(await image.inputValue(),sourceImage);
        caps = {supported:true,environments:[env]};
        ws.node = 'ssh-source';
        await open();
        assert.equal(await mode.count(),0); // old Hub advertises VM environments only for notebook sources
        ws.node = 'local';
        await open();
        assert.equal(await mode.inputValue(),'source');
        await mode.selectOption('vm');
        assert.equal(await vm.inputValue(),'');
        await vm.selectOption(vmImage);
        assert.equal(await b('核对并运行…').isEnabled(),false);
        await mode.selectOption('source');
        assert.equal(await image.inputValue(),sourceImage);
        await mode.selectOption('vm');
        assert.equal(await vm.inputValue(),vmImage);
        await b('保存配置').click();
        await dlg.getByText('测试配置已保存。',{exact:true}).waitFor();
        assert.deepEqual(saves,[{image:vmImage,argv:['/usr/bin/check','a b',''],files:['src/a b']}]);
        await b('核对并运行…').click();
        const review = await dlg.innerText();
        assert(review.includes(ws.path) && review.includes('local') && review.includes('笔记本离线 Linux VM · Linux fixtures') && review.includes(vmImage));
        assert.deepEqual(JSON.parse(await dlg.getByLabel('将执行的程序与参数').inputValue()),profile.argv);
        assert.equal(runs.length,0);
        await b('确认执行此次测试').click();
        const result = dlg.getByRole('region',{name:'测试结果'});
        await result.getByText(vmImage,{exact:true}).waitFor();
        assert((await result.innerText()).includes(env.label));
        assert.equal(await b('将以上内容发回原会话').count(),0,'workspace-only tickets may never share');
        hold = true;
        await b('核对并运行…').click();
        await b('确认执行此次测试').click();
        const deadline = Date.now() + 8000;
        while (!waiting && Date.now() < deadline) await new Promise(resolve => setTimeout(resolve, 20));
        assert(waiting, 'the second attempt reached the mock runner');
        await b('取消本次测试').click();
        await dlg.getByText('后台已确认取消。',{exact:true}).waitFor();
        assert.deepEqual(cancels,[runs[1]]);
        caps = {supported:true,environments:[]};
        await open();
        assert.equal(await mode.inputValue(),'vm');
        await dlg.getByText(/已登记的 VM 环境当前不可用/).waitFor();
        assert.equal(await b('核对并运行…').isEnabled(),false);
        assert((await dlg.innerText()).includes('blazar test-env import --kernel'));
        assert.equal(saves.length,1);
        assert.equal(runs.length,2);

        caps = {supported:true,environments:[env]};
        threads = [
            {id:'thread-new',latest:other,runtime:'claude',title:'Other'},
            {id:'thread-original',latest:original,runtime:'claude',title:'Original'},
        ];
        const openChat = async () => {
            await page.goto(origin+'/w/fixture-ws?thread=thread-original');
            try {
                await page.getByRole('button',{name:'Add',exact:true}).click();
            } catch(error) {
                console.error('fixture chat page:', (await page.locator('body').innerText()).slice(-3200),
                    await page.locator('.cb-add').evaluateAll(els=>els.map(e=>({html:e.outerHTML,box:e.getBoundingClientRect().toJSON()}))));
                throw error;
            }
            await page.getByRole('button',{name:'核对本会话的隔离测试…',exact:true}).click();
            await dlg.getByLabel('程序与参数（JSON 数组）').waitFor();
            assert.equal(pins.at(-1),original,'pin to the viewed session, not the thread or newest session');
        };
        const finish = async () => {
            await b('核对并运行…').click();
            assert((await dlg.innerText()).includes(original));
            await b('确认执行此次测试').click();
            await result.getByText('offline fixture passed',{exact:true}).waitFor();
        };
        hold = false;
        ignorePin = true; // old Hub answers the wrong session
        await openChat();
        assert.equal(await b('核对并运行…').isEnabled(),false);
        assert.equal(runs.length,2);
        ignorePin = false;
        allowShare = false; // compatible old Hub report is local-only
        await openChat(); await finish();
        assert.equal(await b('将以上内容发回原会话').count(),0);
        allowShare = true;
        await openChat(); await finish();
        const region = result.getByRole('region',{name:'发回原会话的内容'});
        assert.equal(await region.locator('pre').textContent(),preview);
        assert(!await page.evaluate(value=>document.documentElement.outerHTML.includes(value),receipt));
        assert.equal(shares.length,0,'finishing a test never sends a message');
        await region.locator('pre').evaluate(el=>el.textContent='edited DOM preview is not an input');
        await b('将以上内容发回原会话').evaluate(button => { button.click(); button.click(); });
        await result.getByText('已发回原会话。',{exact:true}).waitFor();
        assert.equal(shares.length,1);
        assert.equal(await b('将以上内容发回原会话').count(),0);

        // Workspace menu uses the same pinned current conversation.
        await b('关闭').click();
        await page.getByRole('button',{name:'更多',exact:true}).click();
        await page.getByRole('menuitem',{name:'隔离测试…',exact:true}).click();
        await dlg.getByLabel('程序与参数（JSON 数组）').waitFor();
        assert.equal(pins.at(-1),original);
        await finish();
        rejectShare = true;
        await b('将以上内容发回原会话').click();
        await dlg.getByText(/未收到原会话的发送确认/).waitFor();
        assert.equal(shares.length,2);
        assert.equal(await b('将以上内容发回原会话').count(),0);
        rejectShare = false;
        await openChat(); await finish();
        await page.evaluate(() => {
            history.pushState({},'', '/w/fixture-ws?thread=thread-new');
            dispatchEvent(new PopStateEvent('popstate'));
        });
        await dlg.waitFor({state:'detached'});
        assert.equal(shares.length,2,'changing conversation discards the previous receipt');
        const command = "printf '%s\\n' \"$PWD\"\ncat 'src/a b'";
        const shellEditor = dlg.getByLabel('本次 Shell 命令');
        const beforeShell = {saves:saves.length,runs:runs.length,shares:shares.length};
        await openChat();
        await b('运行临时 Shell…').click();
        await shellEditor.fill(command);
        assert.equal(await dlg.getByLabel('预览文件修改').count(),0,'missing capability never offers writeback');
        holdPreview = true;
        await b('核对临时命令…').click();
        const deadlinePreview = Date.now()+5000;
        while (!finishPreview && Date.now()<deadlinePreview) await new Promise(r=>setTimeout(r,10));
        assert(finishPreview);
        await shellEditor.fill('echo changed');
        const staleResponse = page.waitForResponse(r=>r.url().endsWith('/shell-preview'));
        holdPreview=false; finishPreview();
        await (await staleResponse).finished();
        assert.equal(await b('确认执行临时 Shell').count(),0,'editing invalidates the pending preview');
        await shellEditor.fill(command);
        wrongShellSession = true;
        await b('核对临时命令…').click();
        await dlg.getByText(/命令、会话或登记范围与预览不符/).waitFor();
        assert.equal(await b('确认执行临时 Shell').count(),0);
        wrongShellSession = false;
        await openChat();
        await b('运行临时 Shell…').click();
        assert.equal(await shellEditor.inputValue(),'');
        await shellEditor.fill('echo stale');
        await b('核对临时命令…').click();
        revokedShell = true;
        await b('确认执行临时 Shell').click();
        await dlg.getByText(/工作区测试登记已变更/).waitFor();
        revokedShell = false;
        assert.equal(runs.length,beforeShell.runs);
        assert.equal(await b('确认执行临时 Shell').count(),0);
        await openChat();
        await b('运行临时 Shell…').click();
        await shellEditor.fill(command);
        await b('核对临时命令…').click();
        const confirmShell = b('确认执行临时 Shell');
        await confirmShell.waitFor();
        assert.deepEqual(JSON.parse(await dlg.getByLabel('将执行的程序与参数').inputValue()),['/bin/sh','-c',command]);
        assert.equal(await dlg.getByLabel('将复制的文件').inputValue(),profile.files.join('\n'));
        assert((await dlg.innerText()).includes(vmImage));
        assert.deepEqual(shellRequests.at(-1),{task_grant:grant,command});
        assert.equal(runs.length,beforeShell.runs,'preview does not run');
        await b('返回修改').click();
        assert.equal(await shellEditor.inputValue(),command);
        assert.equal(await confirmShell.count(),0);
        await b('核对临时命令…').click();
        await confirmShell.click();
        await result.getByText('offline fixture passed',{exact:true}).waitFor();
        await result.getByRole('heading',{name:'临时 Shell 结果 · 退出码 0',exact:true}).waitFor();
        assert.deepEqual(profile.argv,['/usr/bin/check','a b','']);
        assert.equal(saves.length,beforeShell.saves,'ephemeral commands do not edit the registration');
        assert.equal(shares.length,beforeShell.shares,'the result stays on the notebook');
        assert.equal(await result.getByRole('region',{name:'发回原会话的内容'}).locator('pre').textContent(),shellShare);
        await b('将以上内容发回原会话').click();
        await result.getByText('已发回原会话。',{exact:true}).waitFor();
        assert.equal(shares.length,beforeShell.shares+1);
        await b('运行临时 Shell…').click();
        await shellEditor.fill('echo cancelled');
        await b('核对临时命令…').click();
        hold=true; waiting=null;
        await confirmShell.click();
        const cancellationDeadline=Date.now()+5000;
        while (!waiting && Date.now()<cancellationDeadline) await new Promise(r=>setTimeout(r,10));
        assert(waiting);
        await b('取消本次测试').click();
        await dlg.getByText('后台已确认取消。',{exact:true}).waitFor();
        assert.deepEqual(cancels.at(-1), runs.at(-1));
        hold=false;
        writeback=true;
        const originalProfile=profile;
        const options=dlg.getByLabel('预览文件修改',{exact:true});
        profile={...originalProfile,image:sourceImage};
        await openChat(); await b('运行临时 Shell…').click();
        assert.equal(await options.count(),0,'the Linux-source runner cannot offer file changes');
        profile={...originalProfile,files:changes.map(c=>c.path)};
        await openChat(); await b('运行临时 Shell…').click();
        assert.equal(await options.isChecked(),false);
        await shellEditor.fill('printf changed');
        await options.check();
        echoWriteback=false;
        await b('核对临时命令…').click();
        await dlg.getByText(/命令、会话或登记范围与预览不符/).waitFor();
        assert.equal(await confirmShell.count(),0);
        echoWriteback=true;
        await page.evaluate(key=>localStorage.setItem(key,JSON.stringify({text:'unsaved notebook edit'})),
            'blazar.unsaved.fixture-ws.src/dirty');
        await openChat(); await b('运行临时 Shell…').click();
        assert.equal(await options.isChecked(),false);
        await shellEditor.fill('printf changed');
        await options.check(); await b('核对临时命令…').click();
        await dlg.getByText('已选择预览文件修改，运行后逐文件确认应用。',{exact:true}).waitFor();
        assert.deepEqual(shellRequests.at(-1),{task_grant:grant,command:'printf changed',review_changes:true});
        await confirmShell.click();
        const files=result.getByRole('region',{name:'文件修改预览'});
        await files.getByText('可核对本次文件修改。').waitFor();
        const item = path => files.locator('details').filter({has:page.locator('summary code',{hasText:path})});
        const first=item(changes[0].path);
        assert.equal(await first.locator('pre').nth(0).textContent(),changes[0].before);
        assert.equal(await first.locator('pre').nth(1).textContent(),changes[0].after);
        assert.equal(await first.locator('em').count(),0);
        await first.getByText('查看转义文本（含空白和控制字符）',{exact:true}).click();
        assert.equal(JSON.parse(await first.locator('pre').nth(2).textContent()),changes[0].before);
        assert.equal(JSON.parse(await first.locator('pre').nth(3).textContent()),changes[0].after);
        await first.getByText(/修改前 · 末尾 CRLF/).waitFor();
        assert.deepEqual(applyReceipts,[]);
        const beforeApplyShares=shares.length;
        const dirty=item(changes[2].path);
        await dirty.getByText(/未保存的修改/).waitFor();
        assert.equal(await dirty.getByRole('button',{name:'应用此文件'}).isEnabled(),false);
        await first.locator('pre').nth(1).evaluate(e=>e.textContent='tampered edit');
        await first.getByRole('button',{name:'应用此文件'}).evaluate(button=>{button.click();button.click();});
        await first.getByText('已应用到工作区。',{exact:true}).waitFor();
        const conflicting=item(changes[1].path);
        await conflicting.getByRole('button',{name:'应用此文件'}).click();
        await conflicting.getByRole('alert').filter({hasText:'原文件版本已变化'}).waitFor();
        assert.equal(await conflicting.getByRole('button',{name:'应用此文件'}).count(),0);
        assert.deepEqual(applyReceipts,changes.slice(0,2).map(c=>c.receipt));
        assert.equal(await result.getByRole('region',{name:'发回原会话的内容'}).locator('pre').textContent(),shellShare);
        assert.equal(shares.length,beforeApplyShares);
        await b('将以上内容发回原会话').click();
        await result.getByText('已发回原会话。',{exact:true}).waitFor();
        assert.equal(shares.length,beforeApplyShares+1);
        profile=originalProfile;
        threads[1].runtime = 'claude_cli';
        await openChat();
        assert.equal(await b('核对并运行…').isEnabled(),true,'legacy Claude runtime aliases also pin to the session');
        await require('./workspace_shell_blocks.cjs')({
            page, origin, original, other, threads, chatHistory,
            counts: () => [shellRequests.length, runs.length, shares.length],
        });
        delete chatHistory['thread-original']; // start the following SSH fixture in its ordinary interactive mode
        ws.node='ssh-source'; ws.path='/srv/ssh-fixture';
        await openChat();
        assert.equal(await b('核对并运行…').isEnabled(),false,'a saved remote VM cannot run against a Hub without SSH VM capability');
        await mode.selectOption('source');
        await image.fill(sourceImage); await b('保存配置').click();
        await dlg.getByText('测试配置已保存。',{exact:true}).waitFor();
        assert.equal(profile.image,sourceImage,'old remote source Podman remains configurable');
        await finish();
        caps={supported:true,ssh_source:true,environments:[env]};
        await openChat();
        await mode.selectOption('vm'); await vm.selectOption(vmImage);
        const sshCopy=/SSH 主机 ssh-source 把清单中的文件快照传至笔记本/;
        const sshWrite=/写回 SSH 主机 ssh-source 的工作区 \/srv\/ssh-fixture/;
        await dlg.getByText(sshCopy).waitFor();
        assert((await dlg.innerText()).includes('新版 Blazar 助手'));
        await dlg.getByLabel('允许复制的文件（每行一个相对路径）').fill(sshChanges.map(file=>file.path).join('\n'));
        await b('保存配置').click();
        await dlg.getByText('测试配置已保存。',{exact:true}).waitFor();
        assert.equal(profile.image,vmImage);
        await b('核对并运行…').click();
        await dlg.getByText(sshCopy).waitFor();
        assert((await dlg.innerText()).includes('执行环境 笔记本离线 Linux VM'));
        await b('确认执行此次测试').click();
        await result.getByText('offline fixture passed',{exact:true}).waitFor();
        await b('运行临时 Shell…').click();
        await dlg.getByText(sshCopy).waitFor();
        assert.equal(await options.isChecked(),false);
        await shellEditor.fill('printf ssh-fixture'); await options.check();
        await b('核对临时命令…').click();
        await dlg.getByText(sshWrite).waitFor();
        await dlg.getByText(sshCopy).waitFor();
        const beforeSshApply=applyReceipts.length;
        await confirmShell.click();
        await files.getByText(sshWrite).waitFor();
        assert.equal(applyReceipts.length,beforeSshApply);
        const [fileA,fileB]=sshChanges.map(file=>item(file.path));
        await fileB.getByRole('button',{name:'应用此文件'}).click();
        await fileB.getByRole('alert').filter({hasText:'原文件版本已变化'}).waitFor();
        assert.deepEqual(applyReceipts.slice(beforeSshApply),[sshChanges[1].receipt]);
        assert.equal(await fileB.getByRole('button',{name:'应用此文件'}).count(),0);
        await fileA.getByRole('button',{name:'应用此文件'}).click();
        await fileA.getByText('已应用到工作区。',{exact:true}).waitFor();
        await fileB.getByRole('alert').filter({hasText:'原文件版本已变化'}).waitFor();
        assert.deepEqual(applyReceipts.slice(beforeSshApply),[sshChanges[1].receipt,sshChanges[0].receipt]);
        assert.deepEqual(errors,[]);
        console.log('PASS: local OCI/VM, SSH source VM registration/run/shell/apply, scope and origin copy, legacy Podman fallback, full file preview, one-time share/apply, cancellation, conflicts and navigation.');
    } finally {
        await browser.close();
        server.closeAllConnections();
        server.close();
    }
})().catch(e=>{console.error(e);process.exitCode=1});
