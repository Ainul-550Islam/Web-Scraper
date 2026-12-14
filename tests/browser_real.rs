//! Opt-in integration test for the WebDriver-backed browser runtime.
//!
//! This drives the real [`harvest::browser::api::BrowserApi`] against a real
//! WebDriver endpoint. It is **skipped by default**: set `HARVEST_TEST_BROWSER=1`
//! and point the runtime at a chromedriver — either with
//! `HARVEST_TEST_WEBDRIVER_URL` (a remote/operated endpoint) or
//! `HARVEST_TEST_CHROMEDRIVER` (a local driver executable, default
//! `chromedriver`) — and it will run.
//!
//! What it proves: a page whose DOM is built by JavaScript is rendered by the
//! browser, the rendered visible text is extracted, and a screenshot is
//! captured and its bytes start with the PNG signature. Nothing about the
//! default HTTP-only build changes; the file is empty unless the `browser`
//! feature is compiled in.
//!
//! ```text
//! HARVEST_TEST_BROWSER=1 HARVEST_TEST_CHROMEDRIVER=/usr/bin/chromedriver \
//!     cargo test --all-features --test browser_real
//! ```

#![cfg(feature = "browser")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harvest::browser::api::BrowserApi;
use harvest::browser::api_models::BrowserPreviewRequest;
use harvest::browser::config::BrowserConfig;
use harvest::browser::repository::BrowserRepository;
use harvest::browser::workflow::Workflow;

/// The marker the page's JavaScript writes into the DOM. If the renderer did
/// not execute the script, this text would be absent from the extracted text.
const JS_MARKER: &str = "JS-BUILT-MARKER-42";

const PAGE: &str = "<!doctype html><html><body>\
<div id=\"root\"></div>\
<script>document.getElementById('root').textContent = 'JS-BUILT-MARKER-42';</script>\
</body></html>";

/// A one-shot local origin that serves the JS-built page. It is loopback only
/// and never touches the network.
fn start_page_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the JS page origin");
    let addr = listener
        .local_addr()
        .expect("page origin address")
        .to_string();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut sock) = conn else { continue };
            let _ = sock.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = sock.set_write_timeout(Some(Duration::from_secs(10)));
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]);
            let path = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_string();
            let body = if path.starts_with("/robots.txt") {
                "User-agent: *\nAllow: /\n".to_string()
            } else {
                PAGE.to_string()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(response.as_bytes());
            let _ = sock.flush();
        }
    });
    addr
}

/// Skip (with a printed notice) unless the operator asked for a real browser
/// and a WebDriver endpoint is configured.
fn browser_config() -> Option<BrowserConfig> {
    if std::env::var("HARVEST_TEST_BROWSER").ok().as_deref() != Some("1") {
        eprintln!(
            "skipping browser_real: set HARVEST_TEST_BROWSER=1 (plus \
             HARVEST_TEST_WEBDRIVER_URL or HARVEST_TEST_CHROMEDRIVER) to run"
        );
        return None;
    }
    let webdriver_url = std::env::var("HARVEST_TEST_WEBDRIVER_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    let driver_executable = std::env::var("HARVEST_TEST_CHROMEDRIVER")
        .ok()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from("chromedriver")));

    if webdriver_url.is_none()
        && driver_executable
            .as_ref()
            .is_some_and(|path| !path.is_file())
    {
        eprintln!(
            "skipping browser_real: no HARVEST_TEST_WEBDRIVER_URL and no driver at {driver_executable:?}"
        );
        return None;
    }
    Some(BrowserConfig {
        enabled: true,
        headless: true,
        allow_javascript: true,
        webdriver_url,
        driver_executable,
        ..BrowserConfig::default()
    })
}

#[test]
fn browser_render_extracts_js_text_and_screenshot() {
    let Some(cfg) = browser_config() else {
        return;
    };

    let base = start_page_server();
    let url = format!("http://{base}/");

    let dir = std::env::temp_dir().join(format!(
        "harvest-browser-real-{}-{:?}",
        std::process::id(),
        Instant::now()
    ));
    std::fs::create_dir_all(&dir).expect("create browser test dir");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build the browser test runtime");

    let outcome = runtime.block_on(async {
        let repository = Arc::new(BrowserRepository::new(dir.join("repository")));
        let api = BrowserApi::launch(cfg.clone(), repository, dir.join("artifacts")).await?;
        let preview = BrowserPreviewRequest {
            request_id: "browser-real-test".to_string(),
            target_id: "browser-real".to_string(),
            target_url: url.clone(),
            session_id: None,
            allowed_hosts: vec![base.clone()],
            workflow: Workflow::default(),
            selector_tree: None,
            capture_screenshot: true,
        };
        let response = api.preview(preview).await?;
        let screenshot = response
            .artifacts
            .iter()
            .find(|artifact| artifact.kind == "screenshot")
            .cloned();
        // Read the artifact back through the store the api owns. The read is
        // synchronous and bounded by the configured screenshot cap.
        let bytes = match &screenshot {
            Some(artifact) => Some(
                api.artifacts()
                    .read(&artifact.id, cfg.max_screenshot_bytes as u64)?,
            ),
            None => None,
        };
        Ok::<_, harvest::browser::BrowserError>((response.page, screenshot, bytes))
    });

    let (page, screenshot, bytes) = match outcome {
        Ok(value) => value,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&dir);
            panic!("browser preview failed: {error}");
        }
    };

    // The DOM was built by JavaScript; the extracted visible text must contain
    // the marker. Without a real renderer this text would be absent.
    let text = page.visible_text.clone().unwrap_or_default();
    assert!(
        text.contains(JS_MARKER),
        "the JS-built text was not extracted; got: {text:?}"
    );
    assert!(
        page.html.as_deref().unwrap_or("").contains(JS_MARKER),
        "the rendered DOM does not contain the marker"
    );

    // The screenshot artifact exists and its bytes are a PNG.
    let Some(artifact) = screenshot else {
        let _ = std::fs::remove_dir_all(&dir);
        panic!("no screenshot artifact was captured");
    };
    let Some(bytes) = bytes else {
        let _ = std::fs::remove_dir_all(&dir);
        panic!("screenshot artifact {artifact:?} could not be read back");
    };
    assert!(
        bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "screenshot bytes do not start with the PNG signature"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
