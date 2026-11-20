// Run against a built Web directory with a temporary browser profile and synthetic API only.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {chromium} = require(process.argv[3] || 'playwright-core');
const dist = path.resolve(process.argv[2]);
const vendor = path.resolve(__dirname, '../../hub/static');
const base = 'http://127.0.0.1:9845';
const workspace = {id:'source-oci',name:'Fixture project',path:'/fixture/project',node:'local',activity:'idle'};
const route = '/api/workspaces/source-oci/test-task';
const image = 'sha256:'+'1'.repeat(64);
const vm = 'vm-sha256:'+'2'.repeat(64);
const original = {image, argv:['/bin/sh','test.sh'], files:['test.sh']};
const events = [];
let supported = false, profile = null, version = 0;

async function respond(r) {
    const req = r.request(), url = new URL(req.url()), p = url.pathname;
    if (url.origin !== base) return r.abort();
    if (p === route) {
        assert.equal(url.searchParams.get('vm'),'1');
        assert.equal(url.searchParams.get('ssh_vm'),'1');
        if (req.method() === 'PUT') {
            const body=req.postDataJSON();
            assert.equal(body.location_grant,'fixture-location');
            assert.equal(body.task_grant,profile ? 'grant-'+version : null);
            profile=body.profile;
            events.push(profile);
            version++;
            return r.fulfill({status:204});
        }
        return r.fulfill({json:{workspace_id:workspace.id, name:workspace.name, node:workspace.node,
            path:workspace.path, location_grant:'fixture-location', task_grant:profile ? 'grant-'+version:null,
            profile, running:null, session_id:'current', next_run:'even-a-stale-ticket',
            ...(supported === undefined ? {} : {source_oci_supported:supported}),
            notebook_vm:{supported:true,ssh_source:workspace.node!=='local',environments:[{image:vm,label:'Fixture Linux'}]},
        }});
    }
    if (p.startsWith('/api/')) {
        assert(!p.includes('workspace-test'),'no action should run the test or shell');
        let json={};
        if (p === '/api/state') json={workspaces:[workspace],nodes:[]};
        if (p === '/api/assistant') json={id:'other',path:'/fixture/assistant'};
        if (p === '/api/inbox') json={items:[],unread:0,total:0};
        if (p === '/api/runtimes') json={machine:{hostname:'fixture'},runtimes:[]};
        if (p === '/api/agents'||p === '/api/agent-configs'||p.endsWith('/threads')||p.endsWith('/history')||p.endsWith('/sessions')) json=[];
        if (p === '/api/workspaces/source-oci/sessions') json=[{id:'thread',latest:'current',title:'Fixture chat',runtime:'claude',status:'idle',account:'fixture'}];
        if (p.endsWith('/detail')) json=workspace;
        if (p === '/api/accounts') json={accounts:[],modes:{}};
        return r.fulfill({json});
    }
    const file=path.join(p.startsWith('/vendor/')?vendor:dist,p);
    if(fs.existsSync(file)&&fs.statSync(file).isFile()) return r.fulfill({path:file});
    if(req.isNavigationRequest()) return r.fulfill({path:path.join(dist,'index.html')});
    return r.fulfill({status:404,body:''});
}
(async()=>{
    const browser=await chromium.launch({headless:true,args:['--disable-background-networking','--disable-component-update']});
    try {
        const errors=[], ctx=await browser.newContext({serviceWorkers:'block'});
        await ctx.routeWebSocket(/.*/,()=>{});
        await ctx.route('**/*',respond);
        const page=await ctx.newPage();
        page.setDefaultTimeout(10000);
        page.on('pageerror',e=>errors.push(e.message));
        const panel=page.getByRole('dialog',{name:'隔离测试'});
        const b=name=>panel.getByRole('button',{name,exact:true});
        const mode=panel.getByLabel('执行方式');
        const env=panel.getByLabel('已导入的 VM 环境');
        const argv=panel.getByLabel('程序与参数（JSON 数组）');
        const files=panel.getByLabel('允许复制的文件（每行一个相对路径）');
        const review=b('核对并运行…');
        const open=async()=>{
            await page.goto(base+'/w/source-oci?thread=thread');
            await page.locator('.ws-thread-btn',{hasText:'Fixture chat'}).waitFor();
            await page.getByRole('button',{name:'更多',exact:true}).click();
            await page.getByRole('menuitem',{name:'隔离测试…',exact:true}).click();
            await argv.waitFor();
        };
        const saved=async()=>{
            const done=page.waitForResponse(r=>new URL(r.url()).pathname===route && r.request().method()==='PUT');
            await b('保存配置').click();
            assert.equal((await done).status(),204);
            await b('保存配置').waitFor();
            await page.waitForFunction(()=>document.querySelector('dialog')?.textContent?.includes('测试配置已保存。') ||
                [...document.querySelectorAll('[role=status]')].some(n=>n.textContent.includes('测试配置已保存。')));
        };

        await open();
        assert.equal(await mode.inputValue(),'vm');
        assert.equal(await mode.locator('option[value=source]').count(),0);
        assert(await b('保存配置').isDisabled());
        await env.selectOption(vm);
        await argv.fill(JSON.stringify(original.argv)); await files.fill('test.sh');
        await saved();
        assert.deepEqual(events.at(-1),{...original,image:vm});

        profile=structuredClone(original); version++;
        await open();
        assert.equal(await mode.inputValue(),'source');
        await panel.getByText(/此工作区无法在来源主机运行 Podman/).waitFor();
        assert.equal(await files.inputValue(),'test.sh');
        assert.equal(await panel.getByLabel('本地镜像 ID').inputValue(),image);
        assert(await review.isDisabled()); assert(await b('运行临时 Shell…').isDisabled());
        await files.fill('test.sh\nCargo.toml'); await saved();
        assert.deepEqual(events.at(-1),{...original, files:['test.sh','Cargo.toml']});
        await mode.selectOption('vm'); await env.selectOption(vm);
        assert.deepEqual(JSON.parse(await argv.inputValue()), original.argv);
        await saved();
        assert.deepEqual(events.at(-1),{...original, image:vm, files:['test.sh','Cargo.toml']});
        await review.click();
        await panel.getByText('核对这次执行',{exact:true}).waitFor();

        profile=structuredClone(original); version++; await open();
        await b('移除登记…').click(); await b('确认移除登记').click();
        await env.waitFor(); assert.equal(profile,null); assert.equal(await mode.inputValue(),'vm');
        for (const [node,capability] of [['local',undefined],['local',true],['ssh-fixture',true]]) {
            workspace.node=node; supported=capability; profile=structuredClone(original); version++;
            await open();
            assert.equal(await mode.inputValue(),'source'); assert(await review.isEnabled());
            assert.equal(await panel.getByText(/此工作区无法在来源主机运行 Podman/).count(),0);
        }
        assert.deepEqual(errors,[]);
        console.log('PASS: macOS fresh VM default, existing OCI view/edit/delete/VM conversion, no stale OCI ticket or shell, Linux/SSH and legacy Hub compatibility');
    } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
