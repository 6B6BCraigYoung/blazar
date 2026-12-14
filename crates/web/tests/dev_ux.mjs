// node --test tests/dev_ux.mjs tests/heartbeat.mjs
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { runInNewContext } from 'node:vm';

const source = await readFile(new URL('../js/client_log.js', import.meta.url), 'utf8');
const zero = {
  clicks: 0, inputs: 0, scrollBatches: 0, repeatClickCandidates: 0,
  samples: 0, totalMs: 0, maxMs: 0, slowSamples: 0, timeouts: 0, hiddenBatches: 0,
};

function fixture(flag = '1', blocked = false) {
  let now = 0, serial = 0, summary, writes = 0;
  const frames = new Map(), timers = new Map(), listeners = new Map();
  const globals = new Map();
  const network = () => assert.fail('unexpected post to Hub');
  const shell = {
    addEventListener(name, fn, options) {
      assert.ok(options.capture && options.passive);
      assert.ok(!listeners.has(name));
      listeners.set(name, fn);
    },
    removeEventListener(name, fn, capture) {
      assert.ok(capture);
      assert.equal(listeners.get(name), fn);
      listeners.delete(name);
    },
  };
  const addEventListener = (kind, fn) => globals.set(kind, fn);
  const document = {
    visibilityState: 'visible', addEventListener,
    querySelector: selector => {
      assert.equal(selector, '.shell');
      return shell;
    },
  };
  const window = {
    addEventListener, fetch: network,
    requestAnimationFrame(fn) { frames.set(++serial, fn); return serial; },
    cancelAnimationFrame(id) { frames.delete(id); },
    localStorage: {
      getItem(key) {
        assert.equal(key, 'blazar.dev.ux');
        if (flag instanceof Error) throw flag;
        return flag;
      },
    },
    sessionStorage: {
      setItem(key, value) {
        if (blocked) throw new Error('storage unavailable');
        assert.equal(key, 'blazar.dev.ux.summary');
        summary = JSON.parse(value);
        writes++;
      },
    },
  };
  const env = {
    window, document, navigator: {sendBeacon: network}, fetch: network,
    history: {pushState() {}, replaceState() {}}, location: {pathname: '/private'},
    performance: {now: () => now}, setInterval() {},
    setTimeout(fn, delay) { timers.set(++serial, {fn, at: now + delay}); return serial; },
    clearTimeout(id) { timers.delete(id); },
  };
  // Isolate each installation, including the existing console and fetch hooks.
  runInNewContext(source.replace(/^export /gm, '') + '\ninstall(); install();', env);
  for (const kind of ['click', 'input', 'scroll']) assert.ok(!globals.has(kind));
  return {
    frames, timers, listeners, globals,
    get summary() { return summary; }, get writes() { return writes; },
    disable() { flag = null; },
    hide() { document.visibilityState = 'hidden'; globals.get('visibilitychange')(); },
    show() { document.visibilityState = 'visible'; globals.get('visibilitychange')(); },
    event(type, detail = 1, isTrusted = true) {
      const event = new Proxy({type, detail, isTrusted}, {
        get(obj, field) {
          assert.ok(Object.hasOwn(obj, field), 'no DOM, input value, keys or coordinates');
          return obj[field];
        },
      });
      listeners.get(type)?.(event);
    },
    frame(ms = 0) {
      now += ms;
      for (const [id, fn] of [...frames]) if (frames.delete(id)) fn(now);
    },
    advance(ms) {
      now += ms;
      for (const [id, job] of [...timers]) {
        if (job.at <= now && timers.delete(id)) job.fn();
      }
    },
  };
}

test('disabled, inaccessible or non-exact flags do not install a monitor', () => {
  for (const flag of [null, '0', 'true', 1, new Error('denied')]) {
    const f = fixture(flag);
    assert.equal(f.frames.size + f.timers.size + f.listeners.size + f.writes, 0);
  }
  const blocked = fixture('1', true);
  blocked.frame();
  assert.equal(blocked.listeners.size + blocked.writes, 0);
});

test('trusted shell interactions share frame batches and only persist fixed counters', () => {
  const f = fixture();
  f.frame();
  assert.deepEqual(f.summary, zero);
  f.event('click', 1, false);
  assert.equal(f.frames.size, 0);
  f.event('click');
  f.frame(16);
  f.event('input');
  f.event('click', 2);
  f.frame(16);
  f.event('scroll');
  f.frame(100);
  f.event('scroll');
  f.frame(120);
  f.advance(151);
  f.event('scroll');
  f.frame(12);
  f.frame(12);
  assert.equal(f.writes, 1);
  f.advance(1000);
  assert.equal(f.writes, 2);
  assert.deepEqual(f.summary, {
    ...zero, clicks: 2, inputs: 1, scrollBatches: 2, repeatClickCandidates: 1,
    samples: 3, totalMs: 276, maxMs: 220, slowSamples: 1,
  });
  f.globals.get('pagehide')();
});

test('timeouts and hidden frames never inflate the completed duration counters', () => {
  const f = fixture();
  f.frame();
  f.event('click');
  f.advance(2000);
  assert.equal(f.frames.size, 0);
  f.event('click', 2);
  f.frame(30);
  f.hide();
  f.event('input');
  f.advance(60000);
  f.show();
  f.event('input');
  f.frame(10);
  f.frame(12);
  f.globals.get('pagehide')();
  assert.deepEqual(f.summary, {
    ...zero, clicks: 2, inputs: 1, samples: 1, maxMs: 22, totalMs: 22,
    timeouts: 1, hiddenBatches: 1,
  });
});

test('removing the flag detaches listeners and cancels pending work', () => {
  const f = fixture();
  f.frame();
  f.event('click');
  f.disable();
  f.event('input');
  assert.equal(f.frames.size + f.timers.size + f.listeners.size, 0);
  f.advance(6000);
  assert.deepEqual(f.summary, zero);
});
