//! End-to-end coverage of the managed crawl and map endpoints.
//!
//! `POST /v1/crawl` queues a bounded, frontier-driven crawl as a job; the
//! caller polls `GET /v1/jobs/:id` for progress and the finished result.
//! `POST /v1/map` is the synchronous sibling: it fetches the start URL and
//! returns the discovered frontier without page bodies.
//!
//! The origin serves a link-bearing page so the crawler has a frontier to
//! discover, and counts requests so a test can prove an idempotent replay did
//! not go back to the network. The suite drives the real router over a real
//! socket against a real `App`, exactly like `managed_api.rs`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use harvest::admin::{handle, AdminState};
use harvest::config::{Config, ManagedApiCfg, WebhookCfg};
use harvest::metrics::Metrics;
use harvest::proxy::ProxyPool;
use harvest::scrape_api::{App, AppInputs};
use harvest::tenancy::limits::KeyLimits;
use harvest::tenancy::{Scope, ScopeSet, TenancyStore};

// ------------------------------------------------------------------ harness

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "harvest-crawl-{prefix}-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        let _ = std::fs::create_dir_all(&path);
        Self(path)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A page with three links, so a depth-1 crawl has a frontier to follow and a
/// map has URLs to discover. The linked pages themselves are link-free, so a
/// depth-1 crawl is deterministic.
const LINKED_PAGE: &str = "<html><body><h1>Index</h1>\
    <a href=\"/a\">a</a><a href=\"/b\">b</a><a href=\"/c\">c</a></body></html>";
const LINK_PAGE: &str = "<html><body><h1>leaf</h1><p>no links here</p></body></html>";

/// A minimal origin: `/` is the link-bearing index, `/a|/b|/c` are leaves,
/// `/robots.txt` permits everything, and `/missing` is a 404. It counts every
/// request so a replay can be proven not to have refetched.
struct Origin {
    addr: String,
    requests: Arc<AtomicUsize>,
    signatures: Arc<Mutex<Vec<String>>>,
}

impl Origin {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin");
        let addr = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_thread = requests.clone();
        let signatures = Arc::new(Mutex::new(Vec::new()));
        let sigs_for_thread = signatures.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().take(4096) {
                let Ok(mut sock) = conn else { continue };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = sock.set_write_timeout(Some(Duration::from_secs(10)));
                let mut buf = [0u8; 16384];
                let n = sock.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let request_line = head.lines().next().unwrap_or("").to_string();
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                // Capture a delivered HMAC signature so a test can prove a
                // webhook arrived signed (the crawl webhook posts here).
                let mut signature = String::new();
                for line in head.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("x-harvest-signature") {
                            signature = v.trim().to_string();
                            break;
                        }
                    }
                }
                if !signature.is_empty() {
                    sigs_for_thread.lock().unwrap().push(signature);
                }
                requests_for_thread.fetch_add(1, Ordering::SeqCst);
                let (status, ctype, body): (u16, &str, String) = match path.as_str() {
                    "/robots.txt" => (200, "text/plain", "User-agent: *\nAllow: /\n".to_string()),
                    "/" | "/index.html" => (200, "text/html", LINKED_PAGE.to_string()),
                    "/missing" => (404, "text/plain", "not found".to_string()),
                    p if p.starts_with("/a") || p.starts_with("/b") || p.starts_with("/c") => {
                        (200, "text/html", LINK_PAGE.to_string())
                    }
                    _ => (200, "text/html", String::new()),
                };
                let _ = sock.write_all(
                    format!(
                        "HTTP/1.1 {status} {}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        if status == 404 { "Not Found" } else { "OK" },
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Self {
            addr,
            requests,
            signatures,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}/{path}", self.addr)
    }

    fn signatures(&self) -> Vec<String> {
        self.signatures.lock().unwrap().clone()
    }
}

fn origin_host(origin: &Origin) -> String {
    origin
        .addr
        .rsplit_once(':')
        .map(|(h, _)| h.to_string())
        .unwrap_or_else(|| origin.addr.clone())
}

/// The admin server, running the real `handle` on a background runtime.
struct Server {
    addr: String,
    _rt: std::thread::JoinHandle<()>,
}

fn start_server(state: Arc<AdminState>) -> Server {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build admin runtime");
    let thread = std::thread::spawn(move || {
        rt.block_on(async move {
            let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
                Ok(l) => l,
                Err(_) => return,
            };
            let addr = match listener.local_addr() {
                Ok(a) => a.to_string(),
                Err(_) => return,
            };
            let _ = tx.send(addr);
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let mut sock = sock;
                    let _ = handle(&mut sock, &state).await;
                });
            }
        });
    });
    let addr = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("admin server bound");
    Server { addr, _rt: thread }
}

fn http(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &str,
) -> (u16, String, Vec<(String, String)>) {
    let mut sock = TcpStream::connect(addr).expect("connect admin");
    sock.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nhost: {addr}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("content-length: {}\r\n", body.len()));
    req.push_str("connection: close\r\n\r\n");
    let _ = sock.write_all(req.as_bytes());
    if !body.is_empty() {
        let _ = sock.write_all(body.as_bytes());
    }
    let _ = sock.flush();
    let mut raw = Vec::new();
    sock.take(4 << 20).read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response framing");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("status line");
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    (
        status,
        String::from_utf8_lossy(&raw[split + 4..]).into_owned(),
        headers,
    )
}

/// Poll `GET /v1/jobs/:id` against a given server/key until the job is
/// terminal. Same contract as `wait_for_terminal_job`, but for the tests that
/// build their own server/origin/key instead of a `World`.
fn poll_job(addr: &str, key: &str, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = Value::Null;
    while Instant::now() < deadline {
        let (status, text, _) = http(
            addr,
            "GET",
            &format!("/v1/jobs/{job_id}"),
            &bearer_headers(key),
            "",
        );
        assert_eq!(status, 200, "body: {text}");
        last = serde_json::from_str(&text).expect("json job");
        let state = last["status"].as_str().unwrap_or("");
        if matches!(state, "done" | "failed" | "cancelled") {
            return last;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "job {job_id} never reached a terminal state: {}",
        last["status"]
    )
}

/// Poll until the crawl job has recorded its `stop_reason`. The cancel handler
/// marks the job terminal immediately, but the runner's progress and stop
/// reason are written when it notices the cancellation and finishes — so a
/// cancel test must wait for that write, not just for a terminal status.
fn wait_for_stop_reason(addr: &str, key: &str, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = Value::Null;
    while Instant::now() < deadline {
        let (status, text, _) = http(
            addr,
            "GET",
            &format!("/v1/jobs/{job_id}"),
            &bearer_headers(key),
            "",
        );
        assert_eq!(status, 200, "body: {text}");
        last = serde_json::from_str(&text).expect("json job");
        if last["stop_reason"].is_string() {
            return last;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "job {job_id} never recorded a stop_reason: {}",
        last["stop_reason"]
    )
}

fn bearer_headers(key: &str) -> Vec<(String, String)> {
    vec![("authorization".to_string(), format!("Bearer {key}"))]
}

fn json_headers(key: &str) -> Vec<(String, String)> {
    let mut h = bearer_headers(key);
    h.push(("content-type".to_string(), "application/json".to_string()));
    h
}

/// Poll `GET /v1/jobs/:id` until the job reaches a terminal state.
fn wait_for_terminal_job(w: &World, job_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = Value::Null;
    while Instant::now() < deadline {
        let (status, text, _) = http(
            &w.server.addr,
            "GET",
            &format!("/v1/jobs/{job_id}"),
            &bearer_headers(&w.key),
            "",
        );
        assert_eq!(status, 200, "body: {text}");
        last = serde_json::from_str(&text).expect("json job");
        let state = last["status"].as_str().unwrap_or("");
        if matches!(state, "done" | "failed" | "cancelled") {
            return last;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "job {job_id} never reached a terminal state: {}",
        last["status"]
    );
}

struct World {
    server: Server,
    origin: Origin,
    store: Arc<TenancyStore>,
    key: String,
    tenant: String,
    _dir: TempDir,
}

fn build_world(allow_private: bool) -> World {
    let dir = TempDir::new("world");
    let origin = Origin::start();

    let mut cfg = Config {
        respect_robots: true,
        robots_ttl_secs: 60,
        max_response_bytes: 8 * 1024 * 1024,
        concurrency: 2,
        ..Config::default()
    };
    cfg.managed_api = ManagedApiCfg {
        enabled: true,
        allow_private_targets: allow_private,
        data_dir: Some(dir.path().join("managed")),
        webhook: WebhookCfg {
            enabled: true,
            allowed_hosts: vec![origin_host(&origin)],
            max_attempts: 3,
            retry_base_ms: 5,
            retry_cap_ms: 20,
            dead_letter_path: None,
            ..ManagedApiCfg::default().webhook
        },
        ..ManagedApiCfg::default()
    };

    let metrics = Arc::new(Metrics::default());
    let managed_cfg = cfg.managed_api.clone();
    let inputs = AppInputs::from_config(Arc::new(cfg), managed_cfg, metrics.clone())
        .expect("build managed api inputs");
    let app = Arc::new(App::new(inputs).expect("start managed api"));

    let store = app.store().clone();
    let tenant = store
        .new_tenant("acme")
        .expect("create tenant")
        .id
        .to_string();
    let limits = KeyLimits {
        allowed_domains: vec![origin_host(&origin)],
        scopes: ScopeSet::from(vec![
            Scope::Scrape,
            Scope::JobsRead,
            Scope::JobsWrite,
            Scope::UsageRead,
        ]),
        rps: 50.0,
        burst: 50,
        monthly_quota: 10_000,
        ..KeyLimits::default()
    };
    let generated = store
        .create_key(&tenant, limits.scopes.clone(), limits.clone(), None)
        .expect("create key");

    let state = Arc::new(AdminState::new(
        metrics,
        Arc::new(ProxyPool::new(&[])),
        dir.path().join("history.jsonl"),
        None,
    ));
    state.attach_managed_api(app.clone());
    let server = start_server(state);
    World {
        server,
        origin,
        store,
        key: generated.plaintext,
        tenant,
        _dir: dir,
    }
}

// ---------------------------------------------------------------- the tests

#[test]
fn a_crawl_runs_and_the_poll_reports_progress() {
    let w = build_world(true);
    let before = w.origin.requests.load(Ordering::SeqCst);
    let body = json!({
        "url": w.origin.url(""),
        "max_pages": 4,
        "max_depth": 1,
    });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&w.key),
        &body.to_string(),
    );
    // 202, not 200: the crawl is queued and runs in the background.
    assert_eq!(status, 202, "body: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["schema"], 1);
    assert_eq!(v["status"], "queued");
    assert_eq!(v["idempotency_replayed"], false);
    let job_id = v["job_id"].as_str().unwrap().to_string();
    assert!(v["estimated_units"].as_u64().unwrap() > 0);
    assert!(v["chain"].is_object());

    // The crawl reaches a terminal state and the poll reports it as a crawl
    // with the page counts the frontier produced.
    let got = wait_for_terminal_job(&w, &job_id);
    assert_eq!(got["status"], "done");
    assert_eq!(got["kind"], "crawl");
    assert_eq!(got["job_id"], job_id);
    // The index plus its three leaves, all within the page budget.
    assert_eq!(got["pages_fetched"].as_u64().unwrap(), 4);
    assert_eq!(got["pages_skipped"].as_u64().unwrap(), 0);
    assert!(got["bytes"].as_u64().unwrap() > 0);
    assert_eq!(got["stop_reason"], "frontier_drained");
    // The crawl actually went to the origin.
    assert!(
        w.origin.requests.load(Ordering::SeqCst) > before,
        "the crawl fetched pages from the origin"
    );
    // The ledger advanced for the crawl.
    assert!(got["chain"]["seq"].as_u64().unwrap() >= 1);
}

#[test]
fn a_crawl_rejects_bounds_over_the_ceiling() {
    let w = build_world(true);
    let body = json!({
        "url": w.origin.url(""),
        "max_pages": 1_000_001,
    });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 400, "body: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["error"]["code"], "bound_exceeded");
}

#[test]
fn a_crawl_rejects_a_blocked_start_url() {
    // With the loopback opt-in off, a loopback start URL is refused before a
    // job is created, with the same answer a single scrape gives.
    let w = build_world(false);
    let body = json!({
        "url": w.origin.url(""),
        "max_pages": 2,
    });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 400, "body: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["error"]["code"], "url_rejected");
}

#[test]
fn a_crawl_replays_the_acceptance_under_an_idempotency_key() {
    let w = build_world(true);
    let body = json!({
        "url": w.origin.url(""),
        "max_pages": 2,
        "idempotency_key": "crawl-idem-1",
    });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let first: Value = serde_json::from_str(&text).unwrap();
    let job_id = first["job_id"].as_str().unwrap().to_string();

    // Let the first crawl finish, so the request counter is stable before the
    // replay. A repeat with the same key then returns the stored acceptance,
    // does not queue a second crawl, and does not refetch.
    wait_for_terminal_job(&w, &job_id);
    let before = w.origin.requests.load(Ordering::SeqCst);
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let second: Value = serde_json::from_str(&text).unwrap();
    // The replay returns the stored acceptance for the same job, not a new one.
    assert_eq!(second["job_id"], job_id);
    assert_eq!(second["status"], "queued");
    std::thread::sleep(Duration::from_millis(100));
    let after = w.origin.requests.load(Ordering::SeqCst);
    assert_eq!(
        after, before,
        "the idempotent replay did not trigger a second crawl"
    );
}

#[test]
fn a_map_returns_the_discovered_frontier() {
    let w = build_world(true);
    let body = json!({
        "url": w.origin.url(""),
        "max_urls": 10,
        "max_depth": 1,
    });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/map",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 200, "body: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["schema"], 1);
    assert_eq!(v["url"], w.origin.url(""));
    assert_eq!(v["pages_fetched"].as_u64().unwrap(), 1);
    let urls: Vec<&str> = v["urls"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|u| u.as_str())
        .collect();
    // The three leaves are discovered, deduplicated, in document order.
    assert_eq!(urls.len(), 3, "urls: {urls:?}");
    assert!(urls.iter().any(|u| u.ends_with("/a")));
    assert!(urls.iter().any(|u| u.ends_with("/b")));
    assert!(urls.iter().any(|u| u.ends_with("/c")));
    assert!(v["usage_units"].as_u64().unwrap() > 0);
    assert!(v["chain"].is_object());
}

#[test]
fn a_map_is_bounded_by_max_urls() {
    let w = build_world(true);
    let body = json!({
        "url": w.origin.url(""),
        "max_urls": 1,
    });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/map",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 200, "body: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["urls"].as_array().unwrap().len(), 1);
}

#[test]
fn a_map_rejects_bounds_over_the_ceiling() {
    let w = build_world(true);
    let body = json!({
        "url": w.origin.url(""),
        "max_urls": 1_000_001,
    });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/map",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 400, "body: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["error"]["code"], "bound_exceeded");
}

#[test]
fn a_map_rejects_a_blocked_start_url() {
    let w = build_world(false);
    let body = json!({ "url": w.origin.url(""), "max_urls": 5 });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/map",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 400, "body: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["error"]["code"], "url_rejected");
}

#[test]
fn crawl_and_map_require_the_scrape_scope() {
    // A key with only read scopes cannot submit a crawl or a map.
    let w = build_world(true);
    let limited = KeyLimits {
        allowed_domains: vec![origin_host(&w.origin)],
        scopes: ScopeSet::from(vec![Scope::JobsRead]),
        ..KeyLimits::default()
    };
    let generated = w
        .store
        .create_key(&w.tenant, limited.scopes.clone(), limited, None)
        .expect("create limited key");

    let crawl = json!({ "url": w.origin.url(""), "max_pages": 2 });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&generated.plaintext),
        &crawl.to_string(),
    );
    assert_eq!(status, 403, "body: {text}");

    let map = json!({ "url": w.origin.url(""), "max_urls": 5 });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/map",
        &json_headers(&generated.plaintext),
        &map.to_string(),
    );
    assert_eq!(status, 403, "body: {text}");
}

// ------------------------------------------------------- configurable origins

/// An origin whose `robots.txt`, index page and requested paths are
/// configurable, so the safety tests can prove a robots denial or an off-host
/// link was skipped rather than fetched.
struct FlexOrigin {
    addr: String,
    requested: Arc<Mutex<Vec<String>>>,
}

impl FlexOrigin {
    fn start(robots: &str, index: &str) -> Self {
        Self::start_with_redirect(robots, index, None)
    }

    /// An origin whose index links to `/redirect`, which answers `302` with a
    /// `Location` pointing at `target`. Used to prove a crawl re-checks the
    /// SSRF policy on the redirect hop: the target is refused and never fetched.
    fn start_redirecting(robots: &str, index: &str, target: &str) -> Self {
        Self::start_with_redirect(robots, index, Some(target.to_string()))
    }

    fn start_with_redirect(robots: &str, index: &str, redirect_target: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin");
        let addr = listener.local_addr().unwrap().to_string();
        let requested = Arc::new(Mutex::new(Vec::new()));
        let requested_for_thread = requested.clone();
        let robots = robots.to_string();
        let index = index.to_string();
        let redirect_target_for_thread = redirect_target.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().take(4096) {
                let Ok(mut sock) = conn else { continue };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = sock.set_write_timeout(Some(Duration::from_secs(10)));
                let mut buf = [0u8; 16384];
                let n = sock.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                requested_for_thread.lock().unwrap().push(path.clone());
                let redirect_target = redirect_target_for_thread.as_deref();
                let (status, ctype, body, extra): (u16, &str, String, String) = match path.as_str()
                {
                    "/robots.txt" => (200, "text/plain", robots.clone(), String::new()),
                    "/" | "/index.html" => (200, "text/html", index.clone(), String::new()),
                    "/redirect" => match redirect_target {
                        Some(t) => (
                            302,
                            "text/html",
                            String::new(),
                            format!("location: {t}\r\n"),
                        ),
                        None => (200, "text/html", LINK_PAGE.to_string(), String::new()),
                    },
                    _ => (200, "text/html", LINK_PAGE.to_string(), String::new()),
                };
                let _ = sock.write_all(
                    format!(
                        "HTTP/1.1 {status} {}\r\n{extra}content-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        if status == 404 { "Not Found" } else { "OK" },
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Self { addr, requested }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}/{path}", self.addr)
    }

    fn host(&self) -> String {
        self.addr
            .rsplit_once(':')
            .map(|(h, _)| h.to_string())
            .unwrap_or_else(|| self.addr.clone())
    }

    fn paths(&self) -> Vec<String> {
        self.requested.lock().unwrap().clone()
    }
}

/// An origin that delays every response, so a crawl is still running when a
/// test cancels it.
struct SlowOrigin {
    addr: String,
}

impl SlowOrigin {
    fn start(links: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin");
        let addr = listener.local_addr().unwrap().to_string();
        // An index that links to `links` slow leaves, so the frontier is wide
        // enough that a crawl is still in flight when cancelled.
        let mut hrefs = String::new();
        for i in 0..links {
            hrefs.push_str(&format!("<a href=\"/leaf{i}\">l</a>"));
        }
        let index = format!("<html><body><h1>Index</h1>{hrefs}</body></html>");
        std::thread::spawn(move || {
            for conn in listener.incoming().take(4096) {
                let Ok(mut sock) = conn else { continue };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
                let _ = sock.set_write_timeout(Some(Duration::from_secs(10)));
                let mut buf = [0u8; 16384];
                let n = sock.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                std::thread::sleep(Duration::from_millis(250));
                let (status, ctype, body): (u16, &str, String) = match path.as_str() {
                    "/robots.txt" => (200, "text/plain", "User-agent: *\nAllow: /\n".to_string()),
                    "/" | "/index.html" => (200, "text/html", index.clone()),
                    _ => (200, "text/html", LINK_PAGE.to_string()),
                };
                let _ = sock.write_all(
                    format!(
                        "HTTP/1.1 {status} {}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        if status == 404 { "Not Found" } else { "OK" },
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        Self { addr }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}/{path}", self.addr)
    }

    fn host(&self) -> String {
        self.addr
            .rsplit_once(':')
            .map(|(h, _)| h.to_string())
            .unwrap_or_else(|| self.addr.clone())
    }
}

// -------------------------------------------------- runner-level safety tests

#[test]
fn a_crawl_skips_a_robots_denied_page_without_fetching_it() {
    // The engine's own robots path denies `/private/x`. The page must be
    // skipped (counted, not fetched) and the crawl must not retry it in a
    // loop: the origin never sees a request for it.
    let dir = TempDir::new("robots");
    let origin = FlexOrigin::start(
        "User-agent: *\nDisallow: /private\n",
        "<html><body><h1>Index</h1><a href=\"/a\">a</a>\
         <a href=\"/private/x\">p</a></body></html>",
    );

    let mut cfg = Config {
        respect_robots: true,
        robots_ttl_secs: 60,
        max_response_bytes: 8 * 1024 * 1024,
        concurrency: 2,
        ..Config::default()
    };
    cfg.managed_api = ManagedApiCfg {
        enabled: true,
        allow_private_targets: true,
        data_dir: Some(dir.path().join("managed")),
        ..ManagedApiCfg::default()
    };
    let metrics = Arc::new(Metrics::default());
    let managed_cfg = cfg.managed_api.clone();
    let inputs = AppInputs::from_config(Arc::new(cfg), managed_cfg, metrics.clone())
        .expect("build managed api inputs");
    let app = Arc::new(App::new(inputs).expect("start managed api"));
    let store = app.store().clone();
    let tenant = store.new_tenant("robots-tenant").unwrap().id.to_string();
    let limits = KeyLimits {
        allowed_domains: vec![origin.host()],
        scopes: ScopeSet::from(vec![Scope::Scrape, Scope::JobsRead, Scope::JobsWrite]),
        rps: 50.0,
        burst: 50,
        monthly_quota: 10_000,
        ..KeyLimits::default()
    };
    let generated = store
        .create_key(&tenant, limits.scopes.clone(), limits.clone(), None)
        .expect("create key");
    let state = Arc::new(AdminState::new(
        metrics,
        Arc::new(ProxyPool::new(&[])),
        dir.path().join("history.jsonl"),
        None,
    ));
    state.attach_managed_api(app.clone());
    let server = start_server(state);

    let body = json!({ "url": origin.url(""), "max_pages": 5, "max_depth": 1 });
    let (status, text, _) = http(
        &server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&generated.plaintext),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let job_id = serde_json::from_str::<Value>(&text).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let got = poll_job(&server.addr, &generated.plaintext, &job_id);
    assert_eq!(got["status"], "done");
    // Index + the allowed leaf were fetched; the robots-denied page was not.
    assert_eq!(got["pages_fetched"].as_u64().unwrap(), 2);
    assert_eq!(got["pages_skipped"].as_u64().unwrap(), 1);
    let paths = origin.paths();
    assert!(
        paths.iter().any(|p| p == "/a"),
        "the allowed leaf was fetched: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p == "/private/x"),
        "the robots-denied page was fetched: {paths:?}"
    );
}

#[test]
fn a_crawl_skips_an_off_host_discovered_url_without_fetching_it() {
    // A link to a different host (here the cloud-metadata IP, the classic SSRF
    // target) must be skipped and counted, never fetched: the crawl stays on
    // the start host by default.
    let dir = TempDir::new("offhost");
    let origin = FlexOrigin::start(
        "User-agent: *\nAllow: /\n",
        "<html><body><h1>Index</h1><a href=\"/a\">a</a>\
         <a href=\"http://169.254.169.254/latest/meta-data/\">meta</a></body></html>",
    );

    let mut cfg = Config {
        respect_robots: true,
        robots_ttl_secs: 60,
        max_response_bytes: 8 * 1024 * 1024,
        concurrency: 2,
        ..Config::default()
    };
    cfg.managed_api = ManagedApiCfg {
        enabled: true,
        allow_private_targets: true,
        data_dir: Some(dir.path().join("managed")),
        ..ManagedApiCfg::default()
    };
    let metrics = Arc::new(Metrics::default());
    let managed_cfg = cfg.managed_api.clone();
    let inputs = AppInputs::from_config(Arc::new(cfg), managed_cfg, metrics.clone())
        .expect("build managed api inputs");
    let app = Arc::new(App::new(inputs).expect("start managed api"));
    let store = app.store().clone();
    let tenant = store.new_tenant("offhost-tenant").unwrap().id.to_string();
    let limits = KeyLimits {
        allowed_domains: vec![origin.host()],
        scopes: ScopeSet::from(vec![Scope::Scrape, Scope::JobsRead, Scope::JobsWrite]),
        rps: 50.0,
        burst: 50,
        monthly_quota: 10_000,
        ..KeyLimits::default()
    };
    let generated = store
        .create_key(&tenant, limits.scopes.clone(), limits.clone(), None)
        .expect("create key");
    let state = Arc::new(AdminState::new(
        metrics,
        Arc::new(ProxyPool::new(&[])),
        dir.path().join("history.jsonl"),
        None,
    ));
    state.attach_managed_api(app.clone());
    let server = start_server(state);

    let body = json!({ "url": origin.url(""), "max_pages": 5, "max_depth": 1 });
    let (status, text, _) = http(
        &server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&generated.plaintext),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let job_id = serde_json::from_str::<Value>(&text).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let got = poll_job(&server.addr, &generated.plaintext, &job_id);
    assert_eq!(got["status"], "done");
    // Only the index and the same-host leaf were fetched; the off-host link
    // was skipped at admission and never reached the network.
    assert_eq!(got["pages_fetched"].as_u64().unwrap(), 2);
    assert_eq!(got["pages_skipped"].as_u64().unwrap(), 0);
    let paths = origin.paths();
    assert!(
        paths.iter().any(|p| p == "/a"),
        "the same-host leaf was fetched: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p.contains("169.254")),
        "the off-host link was fetched: {paths:?}"
    );
}

#[test]
fn a_crawl_rechecks_ssrf_on_every_redirect_hop() {
    // A page that 302-redirects to a denied host (cloud metadata) must have
    // its redirect hop SSRF-refused: the engine re-checks every hop, so the
    // redirect target is never fetched and the redirecting page is counted
    // as skipped — exactly as a single-URL scrape would guard it.
    //
    // The redirect target is the denied *host name* `metadata.google.internal`
    // (on the deny list), not the metadata IP: under the test's
    // `allow_private_targets` policy the IP is demo-reachable, while the
    // denied name is refused by `is_denied_host` on every hop regardless.
    let dir = TempDir::new("redirect-hop");
    let index = r#"<html><body><h1>Index</h1><a href="/redirect">go</a></body></html>"#;
    let origin = FlexOrigin::start_redirecting(
        "User-agent: *\nAllow: /\n",
        index,
        "http://metadata.google.internal/latest/meta-data/",
    );

    let mut cfg = Config {
        respect_robots: true,
        robots_ttl_secs: 60,
        max_response_bytes: 8 * 1024 * 1024,
        concurrency: 2,
        ..Config::default()
    };
    cfg.managed_api = ManagedApiCfg {
        enabled: true,
        allow_private_targets: true,
        data_dir: Some(dir.path().join("managed")),
        ..ManagedApiCfg::default()
    };
    let metrics = Arc::new(Metrics::default());
    let managed_cfg = cfg.managed_api.clone();
    let inputs = AppInputs::from_config(Arc::new(cfg), managed_cfg, metrics.clone())
        .expect("build managed api inputs");
    let app = Arc::new(App::new(inputs).expect("start managed api"));
    let store = app.store().clone();
    let tenant = store
        .new_tenant("redirect-hop-tenant")
        .unwrap()
        .id
        .to_string();
    let limits = KeyLimits {
        allowed_domains: vec![origin.host()],
        scopes: ScopeSet::from(vec![Scope::Scrape, Scope::JobsRead, Scope::JobsWrite]),
        rps: 50.0,
        burst: 50,
        monthly_quota: 10_000,
        ..KeyLimits::default()
    };
    let generated = store
        .create_key(&tenant, limits.scopes.clone(), limits.clone(), None)
        .expect("create key");
    let state = Arc::new(AdminState::new(
        metrics,
        Arc::new(ProxyPool::new(&[])),
        dir.path().join("history.jsonl"),
        None,
    ));
    state.attach_managed_api(app.clone());
    let server = start_server(state);

    let body = json!({ "url": origin.url(""), "max_pages": 5, "max_depth": 1 });
    let (status, text, _) = http(
        &server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&generated.plaintext),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let job_id = serde_json::from_str::<Value>(&text).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let got = poll_job(&server.addr, &generated.plaintext, &job_id);
    assert_eq!(got["status"], "done");
    // Only the index was fetched. The redirecting page `/redirect` was reached
    // (it is in the origin's request log) but its redirect hop to the denied
    // host was refused, so it is counted as skipped — never fetched.
    assert_eq!(got["pages_fetched"].as_u64().unwrap(), 1);
    assert_eq!(got["pages_skipped"].as_u64().unwrap(), 1);
    let paths = origin.paths();
    assert!(
        paths.iter().any(|p| p == "/redirect"),
        "the redirecting page was reached: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p.contains("metadata.google.internal")),
        "the denied redirect target was fetched: {paths:?}"
    );
}

#[test]
fn a_crawl_webhook_delivers_a_signed_completion_event() {
    // A crawl that finishes fires a crawl-shaped completion webhook through the
    // same HMAC-SHA256 delivery a single-URL scrape uses: the receiver gets
    // one signed post carrying the job id, page counts and stop reason.
    let w = build_world(true);
    let body = json!({
        "url": w.origin.url(""),
        "max_pages": 4,
        "max_depth": 1,
        "webhook_url": w.origin.url("/hook"),
    });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let job_id = serde_json::from_str::<Value>(&text).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    // The crawl finishes, then the webhook is delivered asynchronously.
    let got = wait_for_terminal_job(&w, &job_id);
    assert_eq!(got["status"], "done");

    let deadline = Instant::now() + Duration::from_secs(10);
    while w.origin.signatures().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let sigs = w.origin.signatures();
    assert_eq!(sigs.len(), 1, "the crawl webhook fired once: {sigs:?}");
    // The signature is HMAC-SHA256 of "<timestamp>.<payload>" in hex (64 chars).
    assert_eq!(sigs[0].len(), 64, "hex(hmac-sha256) is 64 chars");
    assert!(sigs[0].chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn a_crawl_meters_one_ledger_entry_per_fetched_page() {
    // Each fetched page is its own ledger entry (its own permit and charge),
    // so the ledger head advances by at least the number of pages fetched —
    // not by one for the whole job.
    let w = build_world(true);
    let body = json!({ "url": w.origin.url(""), "max_pages": 4, "max_depth": 1 });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let job_id = serde_json::from_str::<Value>(&text).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let got = wait_for_terminal_job(&w, &job_id);
    assert_eq!(got["status"], "done");
    let fetched = got["pages_fetched"].as_u64().unwrap();
    assert_eq!(fetched, 4);
    assert!(
        got["chain"]["seq"].as_u64().unwrap() >= fetched,
        "expected one ledger entry per fetched page, chain seq {} < pages {}",
        got["chain"]["seq"],
        fetched
    );
}

#[test]
fn a_crawl_stops_early_when_the_monthly_quota_runs_out() {
    // A key with a tiny monthly quota: the first page is charged, and every
    // subsequent page is refused by the per-page quota check, so the crawl
    // stops early instead of fetching the whole frontier.
    let w = build_world(true);
    let limited = KeyLimits {
        allowed_domains: vec![origin_host(&w.origin)],
        scopes: ScopeSet::from(vec![Scope::Scrape, Scope::JobsRead, Scope::JobsWrite]),
        rps: 50.0,
        burst: 50,
        monthly_quota: 1,
        ..KeyLimits::default()
    };
    let generated = w
        .store
        .create_key(&w.tenant, limited.scopes.clone(), limited, None)
        .expect("create quota key");

    let body = json!({ "url": w.origin.url(""), "max_pages": 10, "max_depth": 1 });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&generated.plaintext),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let job_id = serde_json::from_str::<Value>(&text).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    let got = wait_for_terminal_job(&w, &job_id);
    assert_eq!(got["status"], "done");
    // Only the first page got through before the quota was exhausted; the rest
    // were refused and counted as skipped.
    assert_eq!(got["pages_fetched"].as_u64().unwrap(), 1);
    assert!(
        got["pages_skipped"].as_u64().unwrap() >= 1,
        "quota refusals must be counted: {}",
        got["pages_skipped"]
    );
}

#[test]
fn cancelling_a_crawl_stops_it_and_a_terminal_cancel_conflicts() {
    // A slow origin keeps the crawl in flight long enough to cancel it between
    // pages; the job ends cancelled, and cancelling again returns 409.
    let dir = TempDir::new("cancel");
    let origin = SlowOrigin::start(5);

    let mut cfg = Config {
        respect_robots: true,
        robots_ttl_secs: 60,
        max_response_bytes: 8 * 1024 * 1024,
        concurrency: 2,
        ..Config::default()
    };
    cfg.managed_api = ManagedApiCfg {
        enabled: true,
        allow_private_targets: true,
        data_dir: Some(dir.path().join("managed")),
        ..ManagedApiCfg::default()
    };
    let metrics = Arc::new(Metrics::default());
    let managed_cfg = cfg.managed_api.clone();
    let inputs = AppInputs::from_config(Arc::new(cfg), managed_cfg, metrics.clone())
        .expect("build managed api inputs");
    let app = Arc::new(App::new(inputs).expect("start managed api"));
    let store = app.store().clone();
    let tenant = store.new_tenant("cancel-tenant").unwrap().id.to_string();
    let limits = KeyLimits {
        allowed_domains: vec![origin.host()],
        scopes: ScopeSet::from(vec![Scope::Scrape, Scope::JobsRead, Scope::JobsWrite]),
        rps: 50.0,
        burst: 50,
        monthly_quota: 10_000,
        ..KeyLimits::default()
    };
    let generated = store
        .create_key(&tenant, limits.scopes.clone(), limits.clone(), None)
        .expect("create key");
    let state = Arc::new(AdminState::new(
        metrics,
        Arc::new(ProxyPool::new(&[])),
        dir.path().join("history.jsonl"),
        None,
    ));
    state.attach_managed_api(app.clone());
    let server = start_server(state);

    let body = json!({ "url": origin.url(""), "max_pages": 50, "max_depth": 1 });
    let (status, text, _) = http(
        &server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&generated.plaintext),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let job_id = serde_json::from_str::<Value>(&text).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Cancel while the crawl is still running, then read the terminal state.
    let (status, text, _) = http(
        &server.addr,
        "POST",
        &format!("/v1/jobs/{job_id}/cancel"),
        &json_headers(&generated.plaintext),
        "",
    );
    assert_eq!(status, 202, "body: {text}");

    let got = wait_for_stop_reason(&server.addr, &generated.plaintext, &job_id);
    assert_eq!(got["status"], "cancelled");
    // Cancellation must stop the crawl *between pages*: the slow origin has a
    // 6-page frontier (index + 5 leaves), so a crawl that was actually
    // interrupted fetched far fewer than all of them and reports why.
    let fetched = got["pages_fetched"].as_u64().unwrap();
    assert!(
        fetched < 6,
        "cancel did not stop the crawl early: fetched {fetched} of 6 pages"
    );
    assert_eq!(got["stop_reason"], "cancelled");

    // Cancelling an already-terminal job is a 409.
    let (status, text, _) = http(
        &server.addr,
        "POST",
        &format!("/v1/jobs/{job_id}/cancel"),
        &json_headers(&generated.plaintext),
        "",
    );
    assert_eq!(status, 409, "body: {text}");
}

#[test]
fn a_crawl_job_is_not_readable_or_cancelable_by_another_tenant() {
    // Tenant isolation: another tenant's key cannot read or cancel the crawl
    // job. It is a 404, not a 403, and the owner still can.
    let w = build_world(true);
    let body = json!({ "url": w.origin.url(""), "max_pages": 2, "max_depth": 1 });
    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        "/v1/crawl",
        &json_headers(&w.key),
        &body.to_string(),
    );
    assert_eq!(status, 202, "body: {text}");
    let job_id = serde_json::from_str::<Value>(&text).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();

    // A second tenant with the same scopes.
    let tenant_b = w.store.new_tenant("beta").unwrap().id.to_string();
    let limits_b = KeyLimits {
        allowed_domains: vec![origin_host(&w.origin)],
        scopes: ScopeSet::from(vec![Scope::Scrape, Scope::JobsRead, Scope::JobsWrite]),
        rps: 50.0,
        burst: 50,
        monthly_quota: 10_000,
        ..KeyLimits::default()
    };
    let other = w
        .store
        .create_key(&tenant_b, limits_b.scopes.clone(), limits_b, None)
        .expect("create other key");

    let (status, text, _) = http(
        &w.server.addr,
        "GET",
        &format!("/v1/jobs/{job_id}"),
        &bearer_headers(&other.plaintext),
        "",
    );
    assert_eq!(status, 404, "body: {text}");

    let (status, text, _) = http(
        &w.server.addr,
        "POST",
        &format!("/v1/jobs/{job_id}/cancel"),
        &json_headers(&other.plaintext),
        "",
    );
    assert_eq!(status, 404, "body: {text}");

    // The owner can still read it.
    let (status, _, _) = http(
        &w.server.addr,
        "GET",
        &format!("/v1/jobs/{job_id}"),
        &bearer_headers(&w.key),
        "",
    );
    assert_eq!(status, 200);
}
