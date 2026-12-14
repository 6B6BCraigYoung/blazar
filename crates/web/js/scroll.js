const offset = (el, n) => n.getBoundingClientRect().top - el.getBoundingClientRect().top;
const pauseFollowing = new WeakMap();

export function keepScroll(el) {
  let width = el.clientWidth;
  let height = el.clientHeight;
  let last = el.scrollTop;
  let bottom = true;
  let anchor = null;
  let queued = false;
  pauseFollowing.set(el, () => {
    bottom = false;
    anchor = null;
  });
  const sticky = n => getComputedStyle(n).position === 'sticky';
  const firstVisible = (nodes, top) => {
    for (const n of nodes) {
      const r = n.getBoundingClientRect();
      if (r.height > 0 && r.bottom > top && !sticky(n)) return [n, r.top - top];
    }
    return null;
  };
  const record = () => {
    queued = false;
    anchor = null;
    if (bottom) return;
    const top = el.getBoundingClientRect().top;
    const flow = el.querySelector(':scope > .cc-flow') ?? el;
    const rows = [...flow.children].flatMap(n => n.classList.contains('cc-turn') ? [...n.children] : [n]);
    const row = firstVisible(rows, top);
    if (!row) return;
    anchor = firstVisible(row[0].querySelectorAll('.cc-md > *'), top) || row;
  };
  el.addEventListener('scroll', () => {
    const top = el.scrollTop;
    if (el.clientWidth !== width || el.clientHeight !== height) {
      last = top;
      return;
    }
    // A trimmed page can decrease scrollTop without the reader scrolling up.
    const gap = el.scrollHeight - top - el.clientHeight;
    if (gap <= 1) bottom = true;
    else if (top + 1 < last) bottom = false;
    else if (gap < 80) bottom = true;
    last = top;
    if (queued) return;
    queued = true;
    requestAnimationFrame(record);
  }, { passive: true });
  new ResizeObserver(() => {
    if (el.clientWidth === width && el.clientHeight === height) return;
    width = el.clientWidth;
    height = el.clientHeight;
    if (bottom) el.scrollTop = el.scrollHeight;
    else if (anchor && anchor[0].isConnected) el.scrollTop += offset(el, anchor[0]) - anchor[1];
    last = el.scrollTop;
  }).observe(el);
}

export function holdTail(el) {
  bottoms.get(el)?.();
  pauseFollowing.get(el)?.();
  // A page of collapsed reads can be shorter than the viewport. Preserving
  // that tail would scroll to the bottom and immediately discard the new page.
  const tail = el.scrollHeight - el.scrollTop;
  if (tail - el.clientHeight < 80) return;
  const flow = el.querySelector(':scope > .cc-flow') ?? el;
  let expected = el.scrollTop;
  const watch = new ResizeObserver(() => {
    if (Math.abs(el.scrollTop - expected) > 4) return watch.disconnect();
    el.scrollTop = el.scrollHeight - tail;
    expected = el.scrollTop;
  });
  watch.observe(flow);
  setTimeout(() => watch.disconnect(), 1000);
}

const bottoms = new WeakMap();

export function holdBottom(el) {
  bottoms.get(el)?.();
  const flow = el.querySelector(':scope > .cc-flow') ?? el;
  let pinned = -Infinity;
  const watch = new ResizeObserver(() => {
    if (el.scrollTop < pinned - 4) return stop();
    el.scrollTop = el.scrollHeight;
    pinned = el.scrollTop;
  });
  const timer = setTimeout(() => stop(), 1000);
  const stop = () => {
    watch.disconnect();
    clearTimeout(timer);
    bottoms.delete(el);
  };
  bottoms.set(el, stop);
  watch.observe(flow);
}
