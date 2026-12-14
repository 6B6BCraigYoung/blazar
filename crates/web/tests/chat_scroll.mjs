// node --test tests/chat_scroll.mjs
import assert from 'node:assert/strict';
import test from 'node:test';
import { holdBottom, holdTail, keepScroll } from '../js/scroll.js';

function log(t, height) {
  const watchers = new Set();
  const flow = {};
  let top = 0;
  let scroll;
  const el = {
    clientWidth: 500, clientHeight: 400, scrollHeight: height,
    get scrollTop() { return top; },
    set scrollTop(y) { top = Math.max(0, Math.min(y, this.scrollHeight - this.clientHeight)); },
    addEventListener(type, callback) {
      assert.equal(type, 'scroll');
      scroll = callback;
    },
    querySelector: () => flow,
  };
  const original = globalThis.ResizeObserver;
  globalThis.ResizeObserver = class {
    constructor(fn) { this.fn = fn; }
    observe() { watchers.add(this); }
    disconnect() { watchers.delete(this); }
  };
  const originalFrame = globalThis.requestAnimationFrame;
  globalThis.requestAnimationFrame = () => {};
  t.after(() => {
    globalThis.ResizeObserver = original;
    globalThis.requestAnimationFrame = originalFrame;
  });
  keepScroll(el);
  return {
    el,
    resize() { watchers.forEach(w => w.fn()); },
    scrollTo(top) { el.scrollTop = top; scroll(); },
  };
}

for (const height of [400, 435]) {
  test(`expanding a ${height}px page of read summaries does not jump to the end`, t => {
    const { el, resize, scrollTo } = log(t, height);
    holdBottom(el);
    holdTail(el);
    el.scrollHeight = 1800;
    resize();
    assert.equal(el.scrollTop, 0);
    el.clientHeight = 300;
    resize();
    assert.equal(el.scrollTop, 0);
    // A deliberate return to the bottom restores following across resizes.
    scrollTo(1500);
    el.clientHeight = 280;
    resize();
    assert.equal(el.scrollTop, el.scrollHeight - el.clientHeight);
  });
}

test('prepending a full page preserves the reading position until a manual scroll', t => {
  const { el, resize, scrollTo } = log(t, 800);
  holdTail(el);
  el.scrollHeight += 700;
  resize();
  assert.equal(el.scrollTop, 700);
  scrollTo(450);
  el.scrollHeight += 100;
  resize();
  assert.equal(el.scrollTop, 450);
});
