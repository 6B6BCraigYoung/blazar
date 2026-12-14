//! Claude traffic never goes through a proxy the hub process inherited. The
//! requests run in a child copy of this test binary whose environment carries
//! the proxy settings; the servers stay in the parent.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const CHILD: &str = "BLAZAR_PROXY_TEST_TARGET";

fn serve(listener: TcpListener, hits: Arc<AtomicUsize>, body: &'static str) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
}

/// Runs only inside the child: prints what each client got back.
#[tokio::test]
async fn child_requests() {
    let Ok(target) = std::env::var(CHILD) else {
        return;
    };
    let ordinary = reqwest::Client::new().get(&target).send().await.unwrap();
    println!("ordinary={}", ordinary.text().await.unwrap());
    let claude = blazar_hub::proxy::claude_upstream_client().unwrap();
    let r = claude.get(&target).send().await.unwrap();
    println!("claude={}", r.text().await.unwrap());
}

#[test]
fn the_claude_client_ignores_proxy_settings() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_hits = Arc::new(AtomicUsize::new(0));
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    serve(proxy, proxy_hits.clone(), "via-proxy");
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let target = format!("http://{}/v1/models", upstream.local_addr().unwrap());
    serve(upstream, upstream_hits.clone(), "direct");

    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "child_requests",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, &target)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    for k in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        child.env(k, &proxy_url);
    }
    let out = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Control: an ordinary client follows the inherited proxy, so the check
    // on the Claude client below is meaningful.
    assert!(stdout.contains("ordinary=via-proxy"), "{stdout}");
    assert!(stdout.contains("claude=direct"), "{stdout}");
    assert_eq!(
        proxy_hits.load(Ordering::SeqCst),
        1,
        "only the ordinary client used the proxy"
    );
    assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);
}
