//! Managed tenant-facing crawl and map.
//!
//! Two request shapes share one engine, and neither shape invented new
//! machinery:
//!
//! * **crawl** (`POST /v1/crawl`) runs as a managed job. The job engine is a
//!   [`CrawlJobRunner`] that drives a [`crawl::CrawlPlan`] across the frontier
//!   and delegates each URL's compliance work — SSRF, robots, politeness,
//!   redirect re-checking — to the *existing*
//!   [`ScrapeService::run`](crate::scrape_api::service::ScrapeService::run).
//!   Nothing about a single page's safety is re-implemented here, so a crawl
//!   page is exactly as guarded as a single-URL scrape.
//!
//! * **map** (`POST /v1/map`) is the bounded, synchronous sibling: it admits
//!   the start URL, fetches only *that* URL through the same `run()` path, and
//!   returns the discovered URL frontier it produced. It is a one-shot
//!   discovery, never a crawl: the frontier is returned, not followed.
//!
//! Both are hard-bounded. The ceilings in
//! [`config::CrawlBoundsCfg`](crate::config::CrawlBoundsCfg) cap the request,
//! and the request is rejected before a job is created when it would exceed
//! them. Filters, sitemap seeding and robots handling are the crawler's own
//! [`CrawlPlan`], reused as-is rather than duplicated.

#[cfg(test)]
mod tests;

use std::time::{Duration, Instant, SystemTime};

use crate::config::Config;
use crate::crawl::discovery::DiscoveryCfg;
use crate::crawl::{CrawlCfg, CrawlError, CrawlPlan};
use crate::scrape_api::handlers::{meter, metered_error, outcome_class};
use crate::scrape_api::models::{CrawlRequest, JobState, MapRequest, ScrapeRequest};
use crate::scrape_api::service::{ScrapeError, ScrapeOutcome};
use crate::scrape_api::App;
use crate::tenancy::limits::KeyLimits;
use crate::usage::ledger::RenderMode;

/// Unix milliseconds for the `fetched_ts` the plan's `expand` records.
fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// The outcome of driving one crawl job to a terminal state.
///
/// The handler maps this onto the job-status poll shape; keeping the mapping
/// here means the runner owns the decision of *when* a crawl is finished and
/// why, and the handler only serializes.
#[derive(Debug, Clone)]
pub(crate) struct CrawlOutcome {
    pub status: String,
    pub pages_fetched: u64,
    pub pages_skipped: u64,
    pub bytes: u64,
    /// The metered units for the whole crawl (the sum of its pages), which the
    /// handler writes to the ledger as one row and echoes in the response.
    pub usage_units: u32,
    pub stop_reason: String,
}

/// The outcome of one synchronous map request.
#[derive(Debug, Clone)]
pub(crate) struct MapOutcome {
    pub urls: Vec<String>,
    pub pages_fetched: u64,
    pub pages_skipped: u64,
    pub bytes: u64,
    /// The metered units for the map request.
    pub usage_units: u32,
}

/// A map-specific failure that the handler maps onto an error code.
#[derive(Debug)]
pub(crate) enum MapError {
    /// The start URL failed its compliance path (SSRF, robots, limits, …).
    Scrape(ScrapeError),
}

impl From<ScrapeError> for MapError {
    fn from(e: ScrapeError) -> Self {
        MapError::Scrape(e)
    }
}

/// Build the [`CrawlPlan`] a crawl request drives.
///
/// The request's filters, depth, page budget and subdomain policy are mapped
/// onto the crawler's own config; everything else (content types, response
/// caps, document caps, discovery defaults) comes from [`CrawlCfg::default`].
/// The operator's `max_links_per_page` ceiling is applied here, so a request
/// can never widen the per-page link budget beyond what the operator set.
pub(crate) fn build_crawl_plan(
    config: &Config,
    req: &CrawlRequest,
) -> Result<CrawlPlan, CrawlError> {
    let bounds = &config.managed_api.crawl;
    // Omitted bounds fall back to the operator's ceiling: the validate step
    // already rejected any provided value above it, and the crawl's wall-clock
    // deadline and byte cap keep a ceiling-sized crawl bounded.
    let max_pages = req.max_pages.unwrap_or(bounds.max_pages_ceiling).max(1);
    let max_depth = req.max_depth.unwrap_or(bounds.max_depth_ceiling);
    let cfg = CrawlCfg {
        start_urls: vec![req.url.clone()],
        max_depth,
        max_pages,
        max_links_per_page: bounds.max_links_per_page,
        include: req.include.clone(),
        exclude: req.exclude.clone(),
        discovery: DiscoveryCfg {
            // `allow_subdomains` is the request's host-scope toggle. The plan
            // expresses host scope as `same_host_only`: off means the frontier
            // may leave the start host (which includes its subdomains).
            same_host_only: !req.allow_subdomains,
            ..DiscoveryCfg::default()
        },
        ..CrawlCfg::default()
    };
    let mut plan = CrawlPlan::new(cfg)?;
    // Seed the start URL into the frontier; without this the runner's first
    // `next()` is empty and the crawl would fetch nothing.
    plan.seed();
    Ok(plan)
}

/// Build the plan a map request drives. A map admits the start URL and seeds
/// it; the discovered frontier is read back after the single fetch.
pub(crate) fn build_map_plan(config: &Config, req: &MapRequest) -> Result<CrawlPlan, CrawlError> {
    let bounds = &config.managed_api.crawl;
    let max_urls = req.max_urls.unwrap_or(bounds.map_max_urls).max(1);
    let max_depth = req.max_depth.unwrap_or(bounds.max_depth_ceiling);
    // A map always fetches the start page and then returns up to `max_urls`
    // discovered URLs. The plan's page budget therefore has to cover the start
    // page *plus* the discovered frontier: setting it to `max_urls` alone would
    // let the start fetch consume the whole budget and deny every discovered
    // link (the admission gate rejects once `visited + frontier >= max_pages`).
    let max_pages = max_urls + 1;
    let cfg = CrawlCfg {
        start_urls: vec![req.url.clone()],
        max_depth,
        max_pages,
        max_links_per_page: bounds.max_links_per_page,
        include: req.include.clone(),
        exclude: req.exclude.clone(),
        discovery: DiscoveryCfg {
            same_host_only: !req.allow_subdomains,
            ..DiscoveryCfg::default()
        },
        ..CrawlCfg::default()
    };
    let mut plan = CrawlPlan::new(cfg)?;
    plan.seed();
    Ok(plan)
}

/// Drive one crawl job across its frontier until it finishes or its deadline
/// expires.
///
/// The runner is deliberately a thin loop: it pulls admitted URLs from the
/// plan, fetches each through [`ScrapeService::run`], feeds the response back
/// to [`CrawlPlan::expand`], and repeats. Safety, robots and metering are the
/// service's job; the runner's job is the frontier, the budget and the clock.
pub(crate) struct CrawlJobRunner<'a> {
    app: &'a App,
    plan: CrawlPlan,
    /// The job id this runner is driving. The registry is keyed by job id, so
    /// the cancel check below reads the record by this — not by the per-page
    /// request id, which is only a metering label.
    job_id: String,
    request_id: String,
    render: RenderMode,
    deadline: Instant,
    pages_fetched: u64,
    pages_skipped: u64,
    bytes: u64,
    usage_units: u32,
}

impl<'a> CrawlJobRunner<'a> {
    pub(crate) fn new(
        app: &'a App,
        plan: CrawlPlan,
        job_id: String,
        request_id: String,
        render: RenderMode,
        deadline_secs: u64,
    ) -> Self {
        Self {
            app,
            plan,
            job_id,
            request_id,
            render,
            deadline: Instant::now() + Duration::from_secs(deadline_secs.max(1)),
            pages_fetched: 0,
            pages_skipped: 0,
            bytes: 0,
            usage_units: 0,
        }
    }

    /// Run the frontier to completion or the deadline.
    pub(crate) async fn run(
        &mut self,
        tenant_id: &str,
        key_id: &str,
        limits: &KeyLimits,
    ) -> CrawlOutcome {
        while Instant::now() < self.deadline && !self.is_cancelled(tenant_id) {
            let Some(url) = self.plan.next(1).into_iter().next() else {
                break;
            };
            match self.fetch_page(tenant_id, key_id, limits, &url).await {
                Ok(outcome) => {
                    self.pages_fetched += 1;
                    self.bytes += outcome.bytes;
                    self.usage_units += self
                        .app
                        .pricing()
                        .crawl_page_units(self.render, outcome.bytes);
                    // Feed the response back so the plan discovers this page's
                    // links and admits them into the frontier.
                    let _ = self.plan.expand(
                        &url.url,
                        outcome.body.as_bytes(),
                        Some(outcome.content_type.as_str()),
                        url.depth,
                        now_millis(),
                    );
                }
                Err(_) => {
                    // A page that fails its compliance path is counted as
                    // skipped rather than aborting the whole crawl: one bad
                    // link should not sink the frontier.
                    self.pages_skipped += 1;
                }
            }
        }

        let status = if self.is_cancelled(tenant_id) {
            "cancelled"
        } else if Instant::now() >= self.deadline && self.plan.pending() > 0 {
            "deadline_exceeded"
        } else if self.plan.pending() > 0 {
            "completed_budget_limited"
        } else {
            "completed"
        };

        let stop_reason = match status {
            "completed" => "frontier_drained",
            "deadline_exceeded" => "deadline_exceeded",
            "completed_budget_limited" => "page_budget_reached",
            _ => "cancelled",
        }
        .to_string();

        CrawlOutcome {
            status: status.to_string(),
            pages_fetched: self.pages_fetched,
            pages_skipped: self.pages_skipped,
            bytes: self.bytes,
            usage_units: self.usage_units,
            stop_reason,
        }
    }

    /// Fetch one URL through the shared compliance path, with its own
    /// rate-limit permit and its own ledger entry.
    ///
    /// The page is fetched with its own derived request id, so the ledger (and
    /// any webhook) can tell pages apart even though they share a job. Each
    /// page acquires the key's rps/burst/concurrency/monthly-quota permit and
    /// is metered exactly like a single scrape — one ledger entry per page, and
    /// a refusal or skip metered like a scrape refusal — so a crawl cannot
    /// burst through the same limits a one-URL scrape obeys.
    async fn fetch_page(
        &self,
        tenant_id: &str,
        key_id: &str,
        limits: &KeyLimits,
        url: &crate::crawl::PlannedUrl,
    ) -> Result<ScrapeOutcome, ScrapeError> {
        let page_request_id = format!(
            "{}-{}",
            self.request_id,
            self.pages_fetched + self.pages_skipped
        );
        let req = ScrapeRequest {
            url: url.url.clone(),
            render: self.render,
            proxy_region: None,
            session_key: None,
            extract: Default::default(),
            format: Default::default(),
            screenshot: false,
            wait: Default::default(),
            webhook_url: None,
            idempotency_key: None,
        };

        // Per-page monthly-quota check, then the rate/concurrency permit —
        // each acquired exactly as a single-URL scrape acquires them, so a
        // crawl cannot burst through the key's monthly quota page by page.
        if let Err(e) = self.app.limiter().check_quota_for(key_id, limits) {
            self.app.metrics().note_quota_denied();
            meter(
                self.app,
                tenant_id,
                key_id,
                &page_request_id,
                0,
                self.render,
                false,
                None,
                outcome_class(429),
                429,
                0,
                0,
            );
            return Err(ScrapeError::TooManyRequests(metered_error(e)));
        }

        let permit = match self.app.limiter().acquire(key_id, limits) {
            Ok(p) => p,
            Err(e) => {
                self.app.metrics().note_rate_limited();
                // A permit refusal is metered like any other refusal.
                meter(
                    self.app,
                    tenant_id,
                    key_id,
                    &page_request_id,
                    0,
                    self.render,
                    false,
                    None,
                    outcome_class(429),
                    429,
                    0,
                    0,
                );
                return Err(ScrapeError::TooManyRequests(metered_error(e)));
            }
        };

        let started = std::time::Instant::now();
        let outcome = match self
            .app
            .service()
            .run(&req, &page_request_id, limits, tenant_id, key_id)
            .await
        {
            Ok(o) => o,
            Err(e) => {
                drop(permit);
                // A refusal is metered like any other request: the tenant asked,
                // and the site or the policy declined.
                meter(
                    self.app,
                    tenant_id,
                    key_id,
                    &page_request_id,
                    0,
                    self.render,
                    false,
                    None,
                    outcome_class(e.status()),
                    e.status(),
                    0,
                    started.elapsed().as_millis() as u64,
                );
                self.app.metrics().note_managed_request(e.status());
                return Err(e);
            }
        };
        drop(permit);

        // Success: meter this page as its own ledger entry and charge its
        // units, mirroring the single-URL scrape handler.
        let units = self
            .app
            .pricing()
            .crawl_page_units(self.render, outcome.bytes);
        self.app.limiter().note_usage(key_id, units as u64);
        self.app.metrics().note_usage_units(units);
        self.app.metrics().note_managed_request(200);
        meter(
            self.app,
            tenant_id,
            key_id,
            &outcome.request_id,
            units,
            outcome.render,
            outcome.screenshot.is_some(),
            None,
            "ok",
            outcome.status,
            outcome.bytes,
            outcome.latency_ms,
        );
        Ok(outcome)
    }

    fn is_cancelled(&self, tenant_id: &str) -> bool {
        // The job store is tenant-scoped by construction, but read the record
        // through the registry so a cancelled job stops the crawl at the next
        // opportunity rather than running to the deadline.
        let _ = tenant_id;
        self.app
            .jobs()
            .get(&self.job_id)
            .map(|j| j.cancelled || j.state == JobState::Cancelled)
            .unwrap_or(false)
    }
}

/// A synchronous, bounded URL-discovery request.
///
/// Unlike a crawl, a map never follows the frontier it discovers: it fetches
/// the start URL (through the same compliance path), returns the links and
/// sitemap entries it found, and stops. It is the "give me the URLs reachable
/// from this page" primitive, bounded by `map_max_urls`.
pub(crate) struct MapService;

impl MapService {
    pub(crate) async fn run(
        app: &App,
        plan: CrawlPlan,
        tenant_id: &str,
        key_id: &str,
        limits: &KeyLimits,
        request_id: &str,
    ) -> Result<MapOutcome, MapError> {
        MapService::fetch_start(app, plan, tenant_id, key_id, limits, request_id).await
    }

    /// Fetch the start URL through the shared compliance path, then read the
    /// discovered frontier back off the plan.
    async fn fetch_start(
        app: &App,
        mut plan: CrawlPlan,
        tenant_id: &str,
        key_id: &str,
        limits: &KeyLimits,
        request_id: &str,
    ) -> Result<MapOutcome, MapError> {
        // The plan's own page budget is the discovery cap: it was set from the
        // request's `max_urls` (or the operator's `map_max_urls`), so draining
        // at most that many URLs honors both the request and the ceiling.
        let cap = plan.cfg().max_pages;

        // Pull the seeded URL out of the frontier so the compliance fetch is
        // driven through the plan, exactly like a crawl page.
        let Some(start) = plan.next(1).into_iter().next() else {
            return Ok(MapOutcome {
                urls: Vec::new(),
                pages_fetched: 0,
                pages_skipped: 0,
                bytes: 0,
                usage_units: 0,
            });
        };

        let req = ScrapeRequest {
            url: start.url.clone(),
            render: RenderMode::None,
            proxy_region: None,
            session_key: None,
            extract: Default::default(),
            format: Default::default(),
            screenshot: false,
            wait: Default::default(),
            webhook_url: None,
            idempotency_key: None,
        };
        let outcome = app
            .service()
            .run(&req, request_id, limits, tenant_id, key_id)
            .await
            .map_err(MapError::Scrape)?;

        // Feed the response back to the plan so its discovery (links,
        // sitemap references) runs and admits candidates into the frontier.
        let _ = plan.expand(
            &start.url,
            outcome.body.as_bytes(),
            Some(outcome.content_type.as_str()),
            start.depth,
            now_millis(),
        );

        // The discovered frontier is what a map returns. `next()` drains the
        // plan's queue in document order, already de-duplicated and filtered,
        // so the result is stable and bounded by the operator's cap.
        let discovered = plan.next(cap);
        let urls: Vec<String> = discovered.into_iter().map(|u| u.url).collect();

        // A map charges one base unit for the single page it fetches: no body
        // is returned to the caller, so there is no byte or render surcharge.
        let units = app.pricing().map_units();
        Ok(MapOutcome {
            urls,
            pages_fetched: 1,
            pages_skipped: 0,
            bytes: outcome.bytes,
            usage_units: units,
        })
    }
}
