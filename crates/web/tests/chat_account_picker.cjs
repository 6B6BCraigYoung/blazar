// Exercise the built Web client with synthetic HTTP responses and an empty browser profile.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {chromium} = require(process.argv[3] || 'playwright-core');
const dist = path.resolve(process.argv[2]);
const vendor = path.resolve(__dirname, '../../hub/static');
const origin = 'http://127.0.0.1:9844';
const workspaces = ['first','second'].map(id => ({id,name:id,node:'local',path:'/fixture/'+id,activity:'idle'}));
const native = (id,node) => ({
    id,label:'Fixture '+id,provider:'claude',kind:'token',status:'unknown',egress_node:node,egress_ama:true,
    native_config_dir:'/fixture/'+id,native_login_email:id+'@example.test',
});
const a=native('account-A','ama-0'), b=native('account-B','ama-1');
const agents = [{id:'claude',label:'Claude Code',installed:false,remote_hands:true},
    {id:'codex',label:'Codex',installed:true,remote_hands:true}];
const claudeProfile = {id:'reviewer',name:'Fixture reviewer',runtime:'claude',runtime_label:'Claude',account:a.id};
const historical = {id:'history',latest:'last',runtime:'claude',title:'Fixture thread',account:a.id,status:'done'};
const archived = {...historical,id:'past',title:'Older fixture'};
const writes=[], exact=[], errors=[];
let queued=[], rejectSteer=true;
let accounts=[a,b], pages={first:[historical],second:[]}, fallbackOldHub=false, delayedPrompt, delayedList;
function gate() {
    let arrived, resume;
    const entered=new Promise(resolve=>{arrived=resolve});
    const release=new Promise(resolve=>{resume=resolve});
    return {entered, resume, wait:async()=>{arrived(); await release}};
}
async function intercept(route) {
    const req=route.request(), url=new URL(req.url()), p=url.pathname;
    if(url.origin!==origin) return route.abort();
    if(!p.startsWith('/api/')) {
        const file=path.join(p.startsWith('/vendor/') ? vendor:dist,p);
        if(fs.existsSync(file)&&fs.statSync(file).isFile()) return route.fulfill({path:file});
        if(req.isNavigationRequest()) return route.fulfill({path:path.join(dist,'index.html')});
        return route.fulfill({status:404,body:''});
    }
    let json={};
    if(req.method()!=='GET') {
        writes.push({p,body:req.postDataJSON(),method:req.method()});
        if(p==='/api/workspaces/first/queue/q-one/steer') {
            assert.deepEqual(req.postDataJSON(),{session_id:'last'});
            if(rejectSteer) return route.fulfill({status:409,json:{error:'排队时选择的账号已变更'}});
            queued=[];
            return route.fulfill({json:{accepted:true}});
        }
        if(p.endsWith('/prompt') && delayedPrompt) {
            const hold=delayedPrompt; delayedPrompt=null; await hold.wait();
            pages.first=[historical,{...historical,id:'created',title:'Created fixture',account:b.id}];
            json={session_id:'created',thread_id:'created',activity:{started:true}};
        }
        return route.fulfill({json});
    }
    if(p==='/api/state') json={workspaces,nodes:[]};
    if(p==='/api/assistant') json={id:'fixture-assistant',path:'/fixture/assistant'};
    if(p==='/api/accounts') json={accounts,modes:{claude:a.id}};
    if(p==='/api/routing') json={enabled:true};
    if(p==='/api/inbox') json={items:[],total:0,unread:0};
    if(p==='/api/runtimes') json={machine:{hostname:'fixture'},runtimes:agents};
    if(p==='/api/agents') json=agents;
    if(p==='/api/agent-profiles') json=[claudeProfile];
    if(p==='/api/agent-configs'||p.endsWith('/threads')||p.endsWith('/history')||p.endsWith('/queue')) json=[];
    const w=workspaces.find(w=>p.startsWith('/api/workspaces/'+w.id+'/'));
    if(w&&p.endsWith('/detail')) json=w;
    if(w&&p.endsWith('/queue')&&queued.length) {
        assert.equal(url.searchParams.get('bound'),'1');
        json=queued;
    }
    if(w&&p.endsWith('/history')&&url.searchParams.get('session')==='history') {
        json=[{session_id:'last',seq:1,kind:{type:'session_started',provider_session_id:'mock-provider',
            model:'fixture',permission_mode:'default',cwd:'/fixture',mcp_servers:[]}}];
    }
    if(w&&p.endsWith('/sessions')) {
        const target=url.searchParams.get('thread');
        if(target) exact.push([w.id,target]);
        if(!target&&delayedList) {
            const hold=delayedList; delayedList=null; await hold.wait();
        }
        json=target&&!fallbackOldHub
            ? [...pages[w.id],...(w.id==='first'?[archived]:[])].filter(t=>t.id===target)
            : pages[w.id];
    }
    return route.fulfill({json});
}
(async()=>{
    const browser=await chromium.launch({headless:true,args:['--disable-background-networking','--disable-component-update']});
    try {
        const ctx=await browser.newContext({serviceWorkers:'block'});
        await ctx.route('**/*',intercept);
        await ctx.routeWebSocket(/.*/,()=>{});
        const page=await ctx.newPage(); page.setDefaultTimeout(12000);
        page.on('pageerror',e=>errors.push(e.message));
        const picker=page.getByRole('button',{name:'Agent and runtime',exact:true});
        const input=page.getByRole('textbox',{name:'Message',exact:true});
        const send=page.locator('button.cb-send');
        const go=(ws,id)=>page.goto(origin+'/w/'+ws+(id ? '?thread='+id:''));
        const pick=async label=>{
            await picker.click();
            await page.locator('.cp-row').filter({has:page.locator('b',{hasText:new RegExp('^'+label+'$')})}).click();
        };
        const created=page.locator('.ws-thread-btn',{hasText:'Created fixture'});
        const fresh=async()=>{
            await page.locator('.ws-thread-btn').click();
            await page.getByRole('menuitem',{name:/新对话/}).last().click();
        };
        const expected=async (text,fields,ws='first')=>{
            const req=page.waitForRequest(req=>req.url()===origin+'/api/workspaces/'+ws+'/prompt'&&req.method()==='POST');
            await input.fill(text); await send.click();
            const body=(await req).postDataJSON();
            for(const [key,value] of Object.entries(fields)) assert.deepEqual(body[key],value,key+' for '+text);
            assert.equal(body.text,text);
        };
        const held=async reason=>{
            await page.getByRole('status').filter({hasText:reason}).waitFor();
            assert(await send.isDisabled());
            const before=writes.filter(x=>x.p.endsWith('/prompt')).length;
            await input.fill('keep my draft'); await input.press('Enter'); await page.waitForTimeout(75);
            assert.equal(await input.inputValue(),'keep my draft');
            assert.equal(writes.filter(x=>x.p.endsWith('/prompt')).length,before);
        };
        await go('first','history');
        await page.locator('.ws-thread-btn',{hasText:'Fixture thread'}).waitFor();
        await pick('Auto');
        await pick(b.label);
        await expected('pin after Auto in a historic thread',{agent:'claude',account:b.id,resume_session:'history'});
        await pick('Fixture reviewer · Claude');
        await pick(b.label);
        await expected('a profiled instruction with another explicit account',{agent:null,profile:'reviewer',account:b.id});
        await page.reload();
        await expected('profile and pick survive reload',{agent:null,profile:'reviewer',account:b.id,resume_session:'history'});

        for(const [row,reason] of [
            [{...b,disabled:true},/已停用/],[{...b,status:'logged_out'},/当前不可用/],
            [{...b,provider:'codex'},/提供方已变化/],[null,/已移除/],
        ]) {
            accounts=row ? [a,row] : [a];
            await page.reload();
            await held(reason);
        }
        accounts=[a,{...b,provider:'codex'}];
        await page.evaluate(id=>localStorage.setItem('blazar.acc.first.history',id),b.id);
        await page.reload(); await held(/提供方已变化/);
        await page.evaluate(()=>localStorage.removeItem('blazar.acc.first.history'));
        accounts=[a,b]; await page.reload(); await pick('Fixture reviewer · Claude'); await pick(a.label);
        await expected('user explicitly recovered with A',{profile:'reviewer',account:a.id});
        await fresh();
        await pick(b.label);
        const hold=gate(); delayedPrompt=hold;
        await expected('new draft selected B',{agent:'claude',account:b.id,profile:null,resume_session:null});
        await hold.entered; await pick(a.label); hold.resume();
        await created.waitFor();
        await expected('ack retains the original B on created thread',{agent:'claude',account:b.id,resume_session:'created'});
        await fresh();
        await expected('replacement draft choice remains A',{agent:'claude',account:a.id,resume_session:null});
        await go('second');
        await expected('new workspace has no first-workspace account',{agent:'auto',account:null,resume_session:null},'second');
        await go('first','created');
        await expected('return to the thread preserves B',{agent:'claude',account:b.id,resume_session:'created'});

        const loading=gate(); delayedList=loading;
        await go('first','past');
        await loading.entered;
        await held(/正在读取会话/);
        loading.resume();
        await page.locator('.ws-thread-btn',{hasText:'Older fixture'}).waitFor();
        await expected('older thread retains exact id',{agent:'claude',account:null,resume_session:'past'});
        assert(exact.some(([w,id])=>w==='first'&&id==='past'));
        fallbackOldHub=true;
        await go('first','absent');
        await held(/找不到指定的历史会话/);
        await fresh(); await pick(b.label);
        await expected('manually selected new conversation after invalid link',{agent:'claude',account:b.id,resume_session:null});
        fallbackOldHub=false;
        await go('second','past'); await held(/找不到指定的历史会话/);
        assert(exact.some(([w,id])=>w==='second'&&id==='past'));
        historical.status='running'; queued=[{id:'q-one',thread_id:'history',text:'sensitive-queue-text',images:1,
            request:{text:'sensitive-queue-text',account:b.id,images:[{data:'sensitive-image-data'}]}}];
        await go('first','history');
        const steer=page.getByRole('button',{name:'Send now',exact:true});
        const queueSteer=()=>page.waitForResponse(r=>r.url().endsWith('/queue/q-one/steer'));
        let steered=queueSteer(); await steer.click(); assert.equal((await steered).status(),409);
        await page.locator('.cb-band.queue').getByText('sensitive-queue-text').waitFor();
        rejectSteer=false;
        steered=queueSteer(); await steer.click(); assert.equal((await steered).status(),200);
        await steer.waitFor({state:'hidden'});
        await ctx.addInitScript(()=>{
            const original=Storage.prototype.setItem;
            Storage.prototype.setItem=function(key,value){
                if(key.startsWith('blazar.acc.')) throw new DOMException('Fixture storage denied','SecurityError');
                return original.call(this,key,value);
            };
        });
        await go('second');
        await pick(b.label);
        await expected('account when durable storage is denied',{agent:'claude',account:b.id,resume_session:null},'second');
        assert(!writes.some(x=>x.p.endsWith('/input') || x.method==='DELETE' ||
            /sensitive-queue-text|sensitive-image-data/.test(JSON.stringify(x.body))));
        assert(!writes.some(x=>/\/(login|token|install)$/.test(x.p)), 'unexpected account action');
        assert.deepEqual(errors,[]);
        console.log('PASS: explicit account on historic Auto, profile override, unavailable/deleted/changed accounts keep drafts, new-thread acknowledgement race, workspace isolation, exact older thread, loading / missing / foreign history, legacy Hub ignoring query, queue steer conflict and success without retransmitting content');
    } finally {await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1});
