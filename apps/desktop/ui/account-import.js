(() => {
  'use strict';
  const byId = id => document.getElementById(id);
  const entry = byId('entry');
  const fields = byId('fields');
  const label = byId('label');
  const source = byId('source');
  const secret = byId('secret');
  const save = byId('save');
  const status = byId('status');
  let context;
  let busy = false;
  let finished = false;

  const isAma = value => value === 'ama-0' || value === 'ama-1';
  function report(text, error = false) {
    status.textContent = text;
    status.toggleAttribute('data-error', error);
  }
  function validLabel(text) {
    return text.length > 0 && Array.from(text).length <= 40
      && !/[\u0000-\u001f\u007f-\u009f]/u.test(text) && !text.includes('sk-ant-oat');
  }
  function update() {
    const ready = context && !busy && !finished;
    fields.disabled = !ready;
    save.disabled = !ready || !secret.value.trim()
      || (context.mode === 'create' && !(validLabel(label.value.trim()) && isAma(source.value)));
  }
  function done() {
    finished = true;
    secret.value = '';
    fields.disabled = true;
    save.disabled = true;
    entry.hidden = true;
  }
  window.addEventListener('pagehide', done);

  async function persist() {
    if (!context || busy || finished || save.disabled) return;
    const token = secret.value.trim();
    if (token.length > 512 || !/^sk-ant-oat[a-zA-Z0-9._-]+$/u.test(token)) {
      report('请粘贴完整的 setup-token，应以 sk-ant-oat 开头。', true);
      secret.focus();
      return;
    }
    busy = true;
    update();
    report('正在保存到笔记本…');
    try {
      const create = context.mode === 'create';
      await window.__TAURI__.core.invoke('save_account_import', {
        token,
        label: create ? label.value.trim() : null,
        egressNode: create ? source.value : null,
      });
      done();
      byId('title').textContent = create ? '账号已导入' : 'setup-token 已更新';
      byId('note').textContent = create
        ? '请关闭这个窗口，回到「账号与额度」，为此账号登记原 AMA 的 CLI 配置目录和登录邮箱。'
        : '你可以关闭这个窗口，回到「账号与额度」查看此账号。';
      report('');
    } catch {
      // The native error may include private data. Keep transient failures retryable.
      if (!finished) report('未能保存。请核对账号信息，并确认笔记本的本地 Hub 正在运行。', true);
    } finally {
      busy = false;
      update();
    }
  }
  async function initialize() {
    if (window.top !== window.self || typeof window.__TAURI__?.core?.invoke !== 'function') {
      byId('note').textContent = '请从笔记本 Blazar.app 的「账号」菜单打开此窗口。';
      return;
    }
    try {
      const current = await window.__TAURI__.core.invoke('account_import_context');
      if (finished) return;
      if (!current || !['create', 'replace'].includes(current.mode)
          || (current.mode === 'replace' && (typeof current.label !== 'string' || !current.label.trim()))) {
        throw new Error();
      }
      context = current;
      const create = current.mode === 'create';
      byId('title').textContent = create ? '在本机导入 Claude 账号' : '更换账号的 setup-token';
      byId('note').textContent = create
        ? '使用此账号在原 AMA 上签发的 setup-token。'
        : '请使用下面这个账号在原 AMA 上签发的新 setup-token。';
      byId('create').hidden = !create;
      byId('replace').hidden = create;
      if (!create) {
        byId('account-label').textContent = current.label;
        byId('account-source').textContent = isAma(current.egressNode) ? current.egressNode : '尚未登记';
        byId('account-email').textContent = current.email || '尚未登记';
        save.textContent = '更新此账号';
      }
      entry.hidden = false;
      update();
      (create ? label : secret).focus();
    } catch {
      byId('note').textContent = '无法读取本地账号信息。请确认 Blazar 使用笔记本的本地 Hub，然后从「账号」菜单重新打开。';
    }
  }
  for (const input of [label, source, secret]) input.addEventListener('input', update);
  source.addEventListener('change', update);
  save.addEventListener('click', persist);
  secret.addEventListener('keydown', event => {
    if (event.key === 'Enter' && !event.isComposing && !event.repeat) {
      event.preventDefault();
      persist();
    }
  });
  initialize();
})();
