// Run from any directory with node --test account_import_window.cjs.
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

function windowFixture(mode) {
  const elements = new Map();
  function element(id) {
    if (!elements.has(id)) {
      elements.set(id, {
        value: '', focus() {}, toggleAttribute() {},
        addEventListener(name, handler) { this[name] = handler; },
      });
    }
    return elements.get(id);
  }
  const saves = [];
  let fail = true;
  const window = {
    addEventListener(name, handler) { this[name] = handler; },
    __TAURI__: { core: { async invoke(command, args) {
      if (command === 'account_import_context') return { mode, label: 'Fixture' };
      assert.equal(command, 'save_account_import');
      saves.push(args);
      if (fail) throw Error('private diagnostic');
    } } },
  };
  window.self = window.top = window;
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, '../ui/account-import.js'), 'utf8'), {
    window, document: { getElementById: element },
  });
  return { window, element, saves, permitSave() { fail = false; } };
}

for (const mode of ['create', 'replace']) {
  test(mode + ' rejects bare prefix, allows retry and clears the field', async () => {
    const { element, saves, permitSave } = windowFixture(mode);
    await new Promise(setImmediate);
    element('label').value = 'Fixture';
    element('source').value = 'ama-1';
    const secret = element('secret');
    secret.value = 'sk-ant-oat';
    secret.input();
    await element('save').click();
    assert.equal(saves.length, 0);
    secret.value = 'sk-ant-oat01-fixture';
    secret.input();
    await element('save').click();
    assert.equal(saves.length, 1);
    assert.equal(secret.value, 'sk-ant-oat01-fixture');
    assert.doesNotMatch(element('status').textContent, /private diagnostic|sk-ant-oat/);
    permitSave();
    await element('save').click();
    assert.equal(saves.length, 2);
    assert.equal(secret.value, '');
    assert.equal(element('save').disabled, true);
  });
}

test('leaving with an unsaved token clears it without submitting', async () => {
  const { window, element, saves } = windowFixture('replace');
  await new Promise(setImmediate);
  element('secret').value = 'sk-ant-oat01-fixture';
  window.pagehide();
  await element('save').click();
  assert.equal(element('secret').value, '');
  assert.equal(saves.length, 0);
});
