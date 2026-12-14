// Run with "swift scripts/perf/chat-layout.swift" from the repository root.
// Uses the system WebKit with local styles and synthetic text. No Hub is started.
import AppKit
import WebKit

let root = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
let css = try ["tokens", "app", "chat", "console"].map { name in
    try String(contentsOf: root.appendingPathComponent("crates/web/style/\(name).css"), encoding: .utf8)
}.joined(separator: "\n")

let html = """
<!doctype html><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'">
<style>\(css)
  .chat-body { width: 100%; height: 520px; flex: none }
  .composer { padding: 0 }
  .cc-box, .card { flex: none; height: 120px }
</style>
<div class="chat-body">
  <div class="cc-log"><div class="cc-flow"></div></div>
  <div class="composer"><div class="cc-box"></div><div class="card" hidden></div></div>
</div>
"""

// A time limit alone is too sensitive to machine load. Check that the flex
// ancestor cannot ask for the log's intrinsic width, then verify actual geometry.
let check = #"""
(() => {
  const body = document.querySelector('.chat-body');
  const log = body.querySelector('.cc-log');
  const box = body.querySelector('.cc-box');
  const card = body.querySelector('.card');
  const flow = log.firstElementChild;
  const assert = (ok, msg) => { if (!ok) throw Error(msg); };
  const toggle = approval => {
    box.hidden = approval;
    card.hidden = !approval;
    const types = getComputedStyle(log).contain.split(' ');
    assert(types.includes(approval ? 'inline-size' : 'size'), 'missing size isolation: '+types);
    assert(!types.includes('paint') && !types.includes('layout'), 'fixed menus must escape the log');
  };
  for (const width of [420, 804, 1200]) {
    body.style.width = width+'px';
    flow.textContent = 'One short message';
    toggle(false);
    const normal = log.clientHeight;
    toggle(true);
    assert(log.clientHeight > 0 && log.clientHeight < normal, 'short approval must hug its message');
    assert(log.scrollHeight <= log.clientHeight + 1, 'short message clipped');
    flow.innerHTML = '<div class="cc-io"><div class="cc-pre"></div></div>'
                   + '<div class="cc-out"><div class="cc-pre"></div></div>';
    flow.querySelector('.cc-io .cc-pre').textContent = 'one command\n'.repeat(120);
    flow.querySelector('.cc-out .cc-pre').textContent = 'long_json_'.repeat(3000);
    for (const approval of [false, true, false, true]) {
      toggle(approval);
      assert(log.clientWidth === width && log.scrollWidth <= width + 1, 'horizontal overflow');
      assert(log.clientHeight === normal && log.scrollHeight > normal, 'log must scroll');
      log.scrollTop = log.scrollHeight;
      assert(Math.abs(log.scrollHeight - log.clientHeight - log.scrollTop) <= 1, 'last line unreachable');
      if (approval) assert(card.getBoundingClientRect().bottom <= 521, 'approval not visible');
    }
  }
  return 'OK: normal composer, short approval, long command, single-line output, resize and scroll';
})()
"""#

class Probe: NSObject, WKNavigationDelegate {
    func webView(_ view: WKWebView, didFinish navigation: WKNavigation!) {
        view.evaluateJavaScript(check) { value, error in
            if let error = error as NSError? {
                print(error.userInfo)
                exit(1)
            }
            print(value ?? "no result")
            exit(value is String ? 0 : 1)
        }
    }
}
let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
let config = WKWebViewConfiguration()
config.websiteDataStore = .nonPersistent()
let view = WKWebView(frame: NSRect(x: 0, y: 0, width: 1280, height: 700), configuration: config)
let probe = Probe()
view.navigationDelegate = probe
view.loadHTMLString(html, baseURL: nil)
DispatchQueue.main.asyncAfter(deadline: .now() + 30) {
    print("WebKit layout check timed out")
    exit(2)
}
app.run()
