//! Unit tests for the crawl/map plan builders.
//!
//! These exercise the mapping from a tenant request onto the crawler's own
//! [`CrawlPlan`] config — bounds resolution, filter pass-through, host-scope
//! mapping and the ceilings the crawler enforces — without a live server or
//! network, so they run in the fast unit-test path.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use tokio::runtime::Builder as TokioBuilder;

use super::{build_crawl_plan, build_map_plan, CrawlJobRunner};
use crate::config::{Config, ManagedApiCfg};
use crate::crawl::{Admit, CrawlError, Skip};
use crate::metrics::Metrics;
use crate::scrape_api::jobs::JobRecord;
use crate::scrape_api::models::{
    CrawlRequest, JobKind, JobState, MapRequest, OutputFormat, ScrapeRequest,
};
use crate::scrape_api::{App, AppInputs};
use crate::tenancy::limits::KeyLimits;
use crate::usage::ledger::RenderMode;

fn cfg() -> Config {
    Config::default()
}

fn crawl_req(url: &str) -> CrawlRequest {
    CrawlRequest {
        url: url.to_string(),
        max_pages: None,
        max_depth: None,
        include: Vec::new(),
        exclude: Vec::new(),
        allow_subdomains: false,
        format: OutputFormat::Html,
        render: RenderMode::None,
        webhook_url: None,
        idempotency_key: None,
    }
}

fn map_req(url: &str) -> MapRequest {
    MapRequest {
        url: url.to_string(),
        max_urls: None,
        max_depth: None,
        include: Vec::new(),
        exclude: Vec::new(),
        allow_subdomains: false,
        webhook_url: None,
        idempotency_key: None,
    }
}

#[test]
fn crawl_plan_builds_from_default_request() {
    let plan = build_crawl_plan(&cfg(), &crawl_req("https://example.com/start"))
        .expect("a well-formed request builds a plan");
    let cfg = plan.cfg();
    assert_eq!(
        cfg.start_urls,
        vec!["https://example.com/start".to_string()]
    );
    // Omitted bounds fall back to the operator ceilings.
    assert_eq!(cfg.max_pages, cfg_default_crawl().max_pages_ceiling);
    assert_eq!(cfg.max_depth, cfg_default_crawl().max_depth_ceiling);
    // Host scope stays on the start host by default.
    assert!(cfg.discovery.same_host_only);
}

#[test]
fn crawl_plan_honors_explicit_bounds_and_filters() {
    let mut req = crawl_req("https://example.com/start");
    req.max_pages = Some(5);
    req.max_depth = Some(2);
    req.include = vec!["/docs/".to_string()];
    req.exclude = vec!["/private/".to_string()];
    let plan = build_crawl_plan(&cfg(), &req).expect("explicit bounds build");
    let cfg = plan.cfg();
    assert_eq!(cfg.max_pages, 5);
    assert_eq!(cfg.max_depth, 2);
    assert_eq!(cfg.include, vec!["/docs/".to_string()]);
    assert_eq!(cfg.exclude, vec!["/private/".to_string()]);
}

#[test]
fn crawl_plan_allow_subdomains_opens_host_scope() {
    let mut req = crawl_req("https://example.com/start");
    req.allow_subdomains = true;
    let plan = build_crawl_plan(&cfg(), &req).expect("subdomain crawl builds");
    assert!(!plan.cfg().discovery.same_host_only);
}

#[test]
fn crawl_plan_rejects_invalid_start_url() {
    let err = build_crawl_plan(&cfg(), &crawl_req("not-a-url"))
        .expect_err("a non-URL start must be rejected");
    assert_eq!(err, CrawlError::InvalidStartUrl("not-a-url".to_string()));
}

#[test]
fn crawl_plan_rejects_depth_over_hard_ceiling() {
    // `CrawlPlan::new` enforces the crawler's hard ceilings independently of
    // the operator's (possibly looser) request-level ceiling.
    let mut req = crawl_req("https://example.com/start");
    req.max_depth = Some(crate::crawl::MAX_DEPTH_CEILING + 1);
    let err =
        build_crawl_plan(&cfg(), &req).expect_err("a depth over the hard ceiling must be rejected");
    assert!(matches!(err, CrawlError::DepthTooLarge { .. }));
}

#[test]
fn crawl_plan_rejects_pages_over_hard_ceiling() {
    let mut req = crawl_req("https://example.com/start");
    req.max_pages = Some(crate::crawl::MAX_PAGES_CEILING + 1);
    let err = build_crawl_plan(&cfg(), &req)
        .expect_err("a page budget over the hard ceiling must be rejected");
    assert!(matches!(err, CrawlError::PageBudgetTooLarge { .. }));
}

#[test]
fn map_plan_builds_and_seeds_start_url() {
    let mut plan = build_map_plan(&cfg(), &map_req("https://example.com/"))
        .expect("a well-formed map builds a plan");
    // `build_map_plan` seeds the start URL into the frontier itself; the plan
    // therefore starts with exactly one pending request, the start.
    assert_eq!(plan.pending(), 1);
    let urls = plan.next(1);
    assert_eq!(urls.len(), 1);
    assert_eq!(urls[0].url, "https://example.com/");
    assert_eq!(urls[0].source, crate::document::DiscoverySource::Start);
}

#[test]
fn map_plan_cap_follows_request_max_urls() {
    let mut req = map_req("https://example.com/");
    req.max_urls = Some(3);
    let plan = build_map_plan(&cfg(), &req).expect("explicit map cap builds");
    // The plan budget covers the start page plus the `max_urls` discovered
    // URLs the map may return, so it is `max_urls + 1`.
    assert_eq!(plan.cfg().max_pages, 4);
}

#[test]
fn map_plan_rejects_invalid_start_url() {
    let err = build_map_plan(&cfg(), &map_req("ftp://example.com/"))
        .expect_err("a non-http(s) start must be rejected");
    assert_eq!(
        err,
        CrawlError::InvalidStartUrl("ftp://example.com/".to_string())
    );
}

/// The default crawl bounds, read back through a fresh config so the test
/// asserts against the same values the builders see.
fn cfg_default_crawl() -> crate::config::CrawlBoundsCfg {
    cfg().managed_api.crawl
}

#[test]
fn crawl_request_deserializes_from_a_minimal_body() {
    let v: CrawlRequest = serde_json::from_value(serde_json::json!({
        "url": "https://example.com/",
        "max_pages": 4,
        "max_depth": 1,
    }))
    .expect("a minimal crawl body deserializes");
    assert_eq!(v.url, "https://example.com/");
    assert_eq!(v.max_pages, Some(4));
}

#[test]
fn map_request_deserializes_from_a_minimal_body() {
    let v: MapRequest = serde_json::from_value(serde_json::json!({
        "url": "https://example.com/",
        "max_urls": 10,
    }))
    .expect("a minimal map body deserializes");
    assert_eq!(v.url, "https://example.com/");
    assert_eq!(v.max_urls, Some(10));
}

// ------------------------------------------------------- runner-level safety
//
// The plan-builder tests above cover bounds, host scope and the ceilings
// without a network. The tests below drive `CrawlJobRunner` itself against a
// real `App` and a real local origin, so cancellation, quota and the deadline
// are exercised through the same service, limiter and ledger the HTTP layer
// uses — not a mock.

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "harvest-crawl-unit-{tag}-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let _ = std::fs::create_dir_all(&p);
        Self(p)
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

/// A minimal origin: `/robots.txt` allows everything, `/` links to `leaves`
/// leaf pages, and every response is delayed by `delay_ms` so a crawl can be
/// caught in flight. Returns `(addr, host)`.
fn start_origin(delay_ms: u64, leaves: usize) -> (String, String) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin");
    let addr = listener.local_addr().unwrap().to_string();
    let host = addr
        .rsplit_once(':')
        .map(|(h, _)| h.to_string())
        .unwrap_or_else(|| addr.clone());
    let mut hrefs = String::new();
    for i in 0..leaves {
        hrefs.push_str(&format!("<a href=\"/leaf{i}\">l</a>"));
    }
    let index = format!("<html><body><h1>Index</h1>{hrefs}</body></html>");
    std::thread::spawn(move || {
        for conn in listener.incoming().take(4096) {
            let Ok(mut sock) = conn else { continue };
            let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(10)));
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_string();
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            let (status, ctype, body): (u16, &str, String) = match path.as_str() {
                "/robots.txt" => (200, "text/plain", "User-agent: *\nAllow: /\n".to_string()),
                "/" | "/index.html" => (200, "text/html", index.clone()),
                _ => (
                    200,
                    "text/html",
                    "<html><body><h1>leaf</h1></body></html>".to_string(),
                ),
            };
            let _ = sock.write_all(
                format!(
                    "HTTP/1.1 {status} OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    (addr, host)
}

fn build_app(dir: &std::path::Path) -> App {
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
        data_dir: Some(dir.join("managed")),
        ..ManagedApiCfg::default()
    };
    let metrics = Arc::new(Metrics::default());
    let managed = cfg.managed_api.clone();
    let inputs = AppInputs::from_config(Arc::new(cfg), managed, metrics).expect("build app inputs");
    App::new(inputs).expect("start app")
}

fn key_limits(host: &str, monthly_quota: u64) -> KeyLimits {
    KeyLimits {
        allowed_domains: vec![host.to_string()],
        rps: 50.0,
        burst: 50,
        monthly_quota,
        ..KeyLimits::default()
    }
}

fn job_record(id: &str) -> JobRecord {
    JobRecord {
        id: id.to_string(),
        request: ScrapeRequest {
            url: String::new(),
            render: RenderMode::None,
            proxy_region: None,
            session_key: None,
            extract: Default::default(),
            format: Default::default(),
            screenshot: false,
            wait: Default::default(),
            webhook_url: None,
            idempotency_key: None,
        },
        schedule: Default::default(),
        tenant_id: "tenant".to_string(),
        key_id: "key".to_string(),
        key_hash: String::new(),
        state: JobState::Queued,
        request_id: "req".to_string(),
        created_at_ms: 0,
        started_at_ms: None,
        finished_at_ms: None,
        kind: JobKind::Crawl,
        response: None,
        records: Vec::new(),
        artifacts: Vec::new(),
        error: None,
        attempts: 0,
        runs_completed: 0,
        cancelled: false,
        idempotency_key: None,
        pages_fetched: 0,
        pages_skipped: 0,
        bytes: 0,
        stop_reason: None,
    }
}

#[test]
fn crawl_plan_skips_a_robots_denied_url() {
    // The planner's own robots handling: once robots is loaded, a disallowed
    // path is denied at admission — it never reaches the fetch path.
    let mut plan =
        build_crawl_plan(&cfg(), &crawl_req("https://example.com/start")).expect("a plan builds");
    plan.set_robots_text("User-agent: *\nDisallow: /private\n", "harvest");
    assert!(matches!(
        plan.admit("https://example.com/public", 0),
        Admit::Allow
    ));
    assert!(matches!(
        plan.admit("https://example.com/private", 0),
        Admit::Deny(Skip::Robots)
    ));
}

#[test]
fn runner_stops_between_pages_when_the_job_is_cancelled() {
    // Cancellation is cooperative and checked between pages. The runner must
    // read the job by its job id (the registry key) and stop — not run the
    // whole frontier and only flip the state afterwards.
    let dir = TempDir::new("cancel");
    let (addr, host) = start_origin(500, 5); // 6-page frontier, 500ms/page
    let app = build_app(dir.path());
    app.jobs()
        .create(job_record("job-cancel"))
        .expect("create job");
    let req = crawl_req(&format!("http://{addr}/"));
    let plan = build_crawl_plan(app.config(), &req).expect("a plan builds");
    let limits = key_limits(&host, 10_000);

    let rt = TokioBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    // `App` owns a tokio runtime; it must not be dropped from inside an async
    // context. Hold a clone across the async block so the runtime is only
    // dropped (in sync context) when this test function returns.
    let _app_keep = app.clone();
    rt.block_on(async {
        let app_task = app.clone();
        let run = tokio::spawn({
            let app = app_task;
            let plan = plan;
            let limits = limits;
            async move {
                let mut runner = CrawlJobRunner::new(
                    &app,
                    plan,
                    "job-cancel".to_string(),
                    "req-cancel".to_string(),
                    RenderMode::None,
                    600,
                );
                runner.run("tenant", "key", &limits).await
            }
        });
        // Let the first page complete, then cancel while the crawl is in flight.
        tokio::time::sleep(Duration::from_millis(600)).await;
        app.jobs().cancel("job-cancel");
        let outcome = run.await.expect("the runner task finished");
        assert_eq!(outcome.status, "cancelled");
        assert_eq!(outcome.stop_reason, "cancelled");
        assert!(
            outcome.pages_fetched >= 1 && outcome.pages_fetched < 6,
            "cancel must stop the crawl between pages, fetched {}",
            outcome.pages_fetched
        );
    });
}

#[test]
fn runner_stops_when_the_monthly_quota_runs_out() {
    // One unit of monthly quota: the first page is charged, every later page
    // is refused by the per-page quota check and counted as skipped.
    let dir = TempDir::new("quota");
    let (addr, host) = start_origin(0, 5); // fast origin, 6-page frontier
    let app = build_app(dir.path());
    let req = crawl_req(&format!("http://{addr}/"));
    let plan = build_crawl_plan(app.config(), &req).expect("a plan builds");
    let limits = key_limits(&host, 1);

    let rt = TokioBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let outcome = rt.block_on(async {
        let mut runner = CrawlJobRunner::new(
            &app,
            plan,
            "job-quota".to_string(),
            "req-quota".to_string(),
            RenderMode::None,
            600,
        );
        runner.run("tenant", "key", &limits).await
    });
    assert_eq!(outcome.pages_fetched, 1);
    assert!(
        outcome.pages_skipped >= 1,
        "quota refusals must be counted: {}",
        outcome.pages_skipped
    );
}

#[test]
fn runner_stops_at_the_deadline_with_pages_pending() {
    // A 1s deadline against a slow origin: the crawl cannot finish in time, so
    // it stops with pages still pending and reports the deadline as the cause.
    let dir = TempDir::new("deadline");
    let (addr, host) = start_origin(500, 4); // 5-page frontier, 500ms/page
    let app = build_app(dir.path());
    let req = crawl_req(&format!("http://{addr}/"));
    let plan = build_crawl_plan(app.config(), &req).expect("a plan builds");
    let limits = key_limits(&host, 10_000);

    let rt = TokioBuilder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let outcome = rt.block_on(async {
        let mut runner = CrawlJobRunner::new(
            &app,
            plan,
            "job-deadline".to_string(),
            "req-deadline".to_string(),
            RenderMode::None,
            1,
        );
        runner.run("tenant", "key", &limits).await
    });
    assert_eq!(outcome.status, "deadline_exceeded");
    assert_eq!(outcome.stop_reason, "deadline_exceeded");
    assert!(
        outcome.pages_fetched < 5,
        "the deadline must stop with pages pending: {}",
        outcome.pages_fetched
    );
}
