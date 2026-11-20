const assert = require('node:assert/strict');

module.exports = async function checkShellBlocks({page, origin, original, other, threads, chatHistory, counts}) {
    const row = (session_id, seq, kind) => ({session_id, seq, kind});
    const init = mode => ({type:'session_started', provider_session_id:'fixture-provider',
        model:'fixture', permission_mode:mode, cwd:'/fixture', mcp_servers:[]});
    const sh = "printf '%s\\n' 'a  b'\n\tprintf '%s' '<&>'\n";
    const fence = (lang, text) => '```'+lang+'\n'+text+'```';
    const poison = fence('sh','echo other-source\n');
    for (const t of threads) {
        t.account = 'native-fixture';
        t.status = 'idle';
    }
    const visibleText = ['Assistant shell block fixture.',fence('bash','echo bash-only\n'),
        fence('sh extra','echo extra\n'),fence('sh',sh),'```sh\nunclosed fence'].join('\n\n');
    chatHistory['thread-original'] = [
        row('older-session',1,init('default')),
        row('older-session',2,{type:'assistant_message',text:poison}),
        row(original,1,init('default')),row(original,2,{type:'user_message',text:poison}),
        row(original,3,{type:'assistant_message',text:visibleText}),
    ];
    chatHistory['thread-new'] = [row(other,1,init('default')),
        row(other,2,{type:'assistant_message',text:'Separate visible conversation.'})];
    const url = origin+'/w/fixture-ws?thread=thread-original';
    const button = page.getByRole('button',{name:'核对这段 Shell 命令…',exact:true});
    const dlg = page.getByRole('dialog');
    const editor = dlg.getByLabel('本次 Shell 命令');
    const before = counts();
    await page.goto(url);
    await button.waitFor();
    assert.equal(await button.count(),1,'only a finished exact sh fence in the current assistant reply');
    const code = button.locator('..').locator('pre > code');
    assert.equal(await code.textContent(),sh);
    await code.evaluate(el => { el.textContent = 'a different displayed command'; });
    await button.click();
    assert.equal(await dlg.count(),0,'changed DOM text must not open an original draft');
    await code.evaluate((el, text) => { el.textContent = text; },sh);
    await button.click();
    await editor.waitFor();
    assert.equal(await editor.inputValue(),sh,'the original whitespace and trailing newline survive');
    await editor.fill('edited only in the notebook');
    assert.deepEqual(counts(),before,'opening or editing a draft sends no preview, run or share');
    await page.evaluate(() => {
        history.pushState({},'', '/w/fixture-ws?thread=thread-new');
        dispatchEvent(new PopStateEvent('popstate'));
    });
    await dlg.waitFor({state:'detached'});
    await page.getByText('Separate visible conversation.', {exact:true}).waitFor();
    assert.equal(await button.count(),0);
    chatHistory['thread-original'][2].kind = init('plan');
    await page.goto(url);
    await page.getByText('Assistant shell block fixture.',{exact:true}).waitFor();
    assert.equal(await button.count(),0,'plan-mode history cannot offer a shell action');
    assert.deepEqual(counts(),before);
};
