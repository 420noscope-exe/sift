//! Polite breadth-first crawler: seeds (+ their sitemaps) → fetch → extract →
//! index → follow links.
//!
//! Per host: robots.txt is honoured (when enabled) and requests are spaced by
//! `per_host_delay_ms`. Across hosts, up to `concurrency` fetches run at once.
//! The frontier is checkpointed to the job file, so a crawl can be resumed.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use url::Url;

use crate::config::{CrawlConfig, StorageConfig};
use crate::extract::extract;
use crate::index::{Page, SearchIndex, domain_of};
use crate::jobs::{Job, JobKind, JobState, JobStatus, now};

/// What to crawl. Missing options take the configured defaults.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobSpec {
    pub seeds: Vec<String>,
    #[serde(default)]
    pub max_depth: Option<u32>,
    /// Cap on pages for the whole crawl, across all sites
    /// (default `crawl.default_max_total`; 0 = none).
    #[serde(default)]
    pub max_pages: Option<usize>,
    /// Only follow links whose domain matches one of the seeds.
    #[serde(default)]
    pub same_domain: Option<bool>,
    /// Also queue the URLs listed in the seed sites' sitemaps.
    #[serde(default)]
    pub use_sitemaps: Option<bool>,
    /// Delay between requests to the same site for this crawl, in ms
    /// (default `crawl.per_host_delay_ms`). A robots.txt `Crawl-delay` that is
    /// longer wins when robots.txt is respected.
    #[serde(default)]
    pub delay_ms: Option<u64>,
    /// Pages to take from each site (default `crawl.default_max_pages`; 0 = no cap).
    #[serde(default)]
    pub max_pages_per_site: Option<usize>,
}

/// Where a crawl got to.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Checkpoint {
    frontier: Vec<(String, u32)>,
    seen: Vec<String>,
    started: usize,
}

/// Validate a spec and build the new job's status.
pub fn new_status(id: u64, spec: &JobSpec, cfg: &CrawlConfig) -> Result<JobStatus> {
    let seeds: Vec<String> = spec.seeds.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).map(normalize_seed).collect::<Result<_>>()?;
    if seeds.is_empty() {
        bail!("no seed URLs");
    }
    let mut s = JobStatus::new(id, JobKind::Crawl, seeds);
    s.max_depth = spec.max_depth.unwrap_or(cfg.default_max_depth);
    s.max_pages = spec.max_pages.unwrap_or(cfg.default_max_total);
    s.same_domain = spec.same_domain.unwrap_or(cfg.default_same_domain);
    s.delay_ms = spec.delay_ms.unwrap_or(cfg.per_host_delay_ms);
    s.max_pages_per_site = Some(spec.max_pages_per_site.unwrap_or(cfg.default_max_pages)).filter(|n| *n > 0);
    if s.max_pages == 0 && s.max_pages_per_site.is_none() {
        bail!("set pages per site or a total cap: a crawl with neither would never end");
    }
    Ok(s)
}

/// Accepts `example.com` as well as full URLs.
fn normalize_seed(s: &str) -> Result<String> {
    let with_scheme = if s.contains("://") { s.to_string() } else { format!("https://{s}") };
    let mut u = Url::parse(&with_scheme).map_err(|e| anyhow::anyhow!("bad seed URL {s:?}: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") {
        bail!("seed {s:?} is not http(s)");
    }
    u.set_fragment(None);
    Ok(u.into())
}

/// File extensions that are never HTML pages.
const BINARY: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".gif", ".webp", ".svg", ".ico", ".pdf", ".zip", ".gz", ".tar", ".xz", ".7z", ".exe", ".dmg", ".iso", ".mp3",
    ".mp4", ".webm", ".avi", ".mov", ".css", ".js", ".woff", ".woff2", ".ttf", ".json", ".xml", ".rss",
];

enum Fetched {
    Page { page: Page, links: Vec<Url>, follow: bool },
    Skipped(&'static str),
}

/// Mark a finished job's final state and save it. `checkpoint` keeps it resumable.
pub(crate) fn finish(job: &Job, result: Result<()>, commit: Result<()>, checkpoint: Option<serde_json::Value>) {
    job.update(|s| {
        s.finished_at = Some(now());
        s.state = if job.interrupted.load(std::sync::atomic::Ordering::Relaxed) {
            JobState::Interrupted
        } else if job.cancelled() {
            JobState::Cancelled
        } else if s.state == JobState::StorageFull {
            JobState::StorageFull
        } else {
            JobState::Done
        };
        if let Err(e) = result.and(commit) {
            s.state = JobState::Failed;
            s.last_error = Some(format!("{e:#}"));
        }
    });
    let keep = job.snapshot().state != JobState::Done;
    job.save(if keep { checkpoint } else { None }, true);
}

/// Run (or resume, when `resume`) a crawl job. Commits every 50 pages and at the end.
pub async fn run(job: Arc<Job>, index: Arc<SearchIndex>, cfg: CrawlConfig, storage: StorageConfig, resume: bool) {
    let spec: JobSpec = serde_json::from_value(job.spec.clone()).unwrap_or_default();
    let use_sitemaps = spec.use_sitemaps.unwrap_or(cfg.use_sitemaps);
    let mut state = Crawl { per_site_cap: job.snapshot().max_pages_per_site, ..Default::default() };
    let result = state.crawl(&job, &index, &cfg, &storage, resume, use_sitemaps).await;
    let idx = index.clone();
    let commit = tokio::task::spawn_blocking(move || idx.commit()).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
    let cp = serde_json::to_value(state.checkpoint()).ok();
    job.update(|s| {
        s.queued = state.queued + state.in_flight.len();
        // Say which limit ended the crawl, so "done" is never a mystery.
        let mut notes = Vec::new();
        if s.max_pages > 0 && state.started >= s.max_pages && state.queued > 0 {
            notes.push(format!("stopped at the total cap of {} pages with {} URLs not crawled", s.max_pages, state.queued));
        }
        if !state.capped_sites.is_empty() {
            notes.push(format!(
                "{} site(s) reached the {}-page per-site cap ({} URLs skipped)",
                state.capped_sites.len(),
                state.per_site_cap.unwrap_or(0),
                state.left_at_cap
            ));
        }
        s.note = (!notes.is_empty()).then(|| notes.join("; "));
    });
    finish(&job, result, commit, cp);
}

/// Crawl state. URLs wait in one queue per site, and sites take turns, so a
/// crawl of many sites fetches from all of them in parallel and no site's
/// backlog holds up the others.
#[derive(Default)]
struct Crawl {
    queues: HashMap<String, VecDeque<(Url, u32)>>,
    /// Sites with URLs waiting, in turn order.
    order: VecDeque<String>,
    queued: usize,
    seen: HashSet<String>,
    /// Fetches started but not finished: re-queued in checkpoints.
    in_flight: HashMap<String, u32>,
    started: usize,
    /// Pages started per domain, for `max_pages_per_site`.
    per_site: HashMap<String, usize>,
    per_site_cap: Option<usize>,
    /// Sites that reached the per-site cap, and the URLs dropped because of it.
    capped_sites: HashSet<String>,
    left_at_cap: usize,
}

impl Crawl {
    fn push(&mut self, url: Url, depth: u32) {
        let host = url.host_str().unwrap_or_default().to_string();
        let q = self.queues.entry(host.clone()).or_default();
        if q.is_empty() {
            self.order.push_back(host);
        }
        q.push_back((url, depth));
        self.queued += 1;
    }

    fn checkpoint(&self) -> Checkpoint {
        let mut frontier: Vec<(String, u32)> = self.in_flight.iter().map(|(u, d)| (u.clone(), *d)).collect();
        for host in &self.order {
            frontier.extend(self.queues[host].iter().map(|(u, d)| (u.to_string(), *d)));
        }
        Checkpoint { frontier, seen: self.seen.iter().cloned().collect(), started: self.started.saturating_sub(self.in_flight.len()) }
    }

    async fn crawl(&mut self, job: &Arc<Job>, index: &Arc<SearchIndex>, cfg: &CrawlConfig, storage: &StorageConfig, resume: bool, use_sitemaps: bool) -> Result<()> {
        let spec = job.snapshot();
        crate::init_tls();
        let client = reqwest::Client::builder()
            .user_agent(&cfg.user_agent)
            .timeout(Duration::from_secs(cfg.request_timeout_secs))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()?;
        let domains: HashSet<String> = spec.seeds.iter().map(|s| domain_of(s)).collect();
        // 0 = no total cap (only the per-site cap).
        let total_cap = if spec.max_pages == 0 { usize::MAX } else { spec.max_pages };
        let restored = if resume { job.checkpoint().and_then(|v| serde_json::from_value::<Checkpoint>(v).ok()) } else { None };
        let fresh = restored.is_none();
        if let Some(cp) = restored {
            self.seen = cp.seen.into_iter().collect();
            for (u, d) in cp.frontier {
                if let Ok(u) = Url::parse(&u) {
                    self.push(u, d);
                }
            }
            self.started = cp.started;
        } else {
            for s in &spec.seeds {
                if self.seen.insert(s.clone()) {
                    self.push(Url::parse(s)?, 0);
                }
            }
        }
        // Saved before anything slow happens, so a restart never loses the job.
        job.save(serde_json::to_value(self.checkpoint()).ok(), true);

        // Sitemaps are read in the background, 16 sites at a time, and their
        // URLs join the queues as they arrive: fetching starts right away.
        let mut sitemap_tasks: JoinSet<Vec<Url>> = JoinSet::new();
        if fresh && use_sitemaps && spec.max_depth > 0 {
            let limit = Arc::new(tokio::sync::Semaphore::new(16));
            let per_seed = self.per_site_cap.unwrap_or(total_cap).min(total_cap).saturating_mul(2).clamp(10, 100_000);
            for seed in &spec.seeds {
                let Ok(seed) = Url::parse(seed) else { continue };
                let (client, limit) = (client.clone(), limit.clone());
                sitemap_tasks.spawn(async move {
                    let _permit = limit.acquire_owned().await;
                    // A slow or huge sitemap must not hold the crawl's end forever.
                    tokio::time::timeout(Duration::from_secs(120), sitemap_urls(&client, &seed, per_seed)).await.unwrap_or_default()
                });
            }
        }

        // robots.txt is fetched in the background per site; a site waits until it arrives.
        let mut robots: HashMap<String, Option<Arc<texting_robots::Robot>>> = HashMap::new();
        let mut robots_tasks: JoinSet<(String, Option<texting_robots::Robot>)> = JoinSet::new();
        let mut robots_pending: HashSet<String> = HashSet::new();
        let mut next_ok: HashMap<String, Instant> = HashMap::new();
        // Old job files have no delay: use the current setting.
        let delay_ms = if job.spec.get("delay_ms").is_some_and(|v| !v.is_null()) { spec.delay_ms } else { cfg.per_host_delay_ms };
        job.update(|s| s.delay_ms = delay_ms);
        let delay = Duration::from_millis(delay_ms);
        let mut rate = crate::jobs::Rate::default();
        let mut tasks: JoinSet<(u32, String, Result<Fetched>)> = JoinSet::new();
        let mut since_commit = 0usize;
        let concurrency = cfg.concurrency.max(1);

        loop {
            if job.cancelled() {
                tasks.abort_all();
                sitemap_tasks.abort_all();
                robots_tasks.abort_all();
                return Ok(());
            }
            // Give each site with a URL waiting a turn, up to the concurrency limit.
            let now = Instant::now();
            for _ in 0..self.order.len() {
                if tasks.len() >= concurrency || self.started >= total_cap {
                    break;
                }
                let Some(host) = self.order.pop_front() else { break };
                if cfg.respect_robots && !robots.contains_key(&host) {
                    if robots_pending.insert(host.clone()) {
                        let (client, agent, h) = (client.clone(), cfg.user_agent.clone(), host.clone());
                        let probe = self.queues[&host].front().map(|(u, _)| u.clone());
                        robots_tasks.spawn(async move {
                            let r = match probe {
                                Some(u) => fetch_robots(&client, &u, &agent).await,
                                None => None,
                            };
                            (h, r)
                        });
                    }
                    self.order.push_back(host);
                    continue;
                }
                if next_ok.get(&host).is_some_and(|t| *t > now) {
                    self.order.push_back(host);
                    continue;
                }
                let q = self.queues.get_mut(&host).unwrap();
                let (url, depth) = q.pop_front().unwrap();
                self.queued -= 1;
                let empty = q.is_empty();
                if empty {
                    self.queues.remove(&host);
                } else {
                    self.order.push_back(host.clone());
                }
                let robot = robots.get(&host).cloned().flatten();
                if let Some(r) = &robot {
                    if !r.allowed(url.as_str()) {
                        job.update(|s| s.skipped += 1);
                        continue;
                    }
                }
                let domain = domain_of(url.as_str());
                if let Some(cap) = self.per_site_cap {
                    let n = self.per_site.entry(domain.clone()).or_default();
                    if *n >= cap {
                        // This site is done: drop its backlog.
                        if let Some(q) = self.queues.remove(&host) {
                            self.queued -= q.len();
                            self.left_at_cap += q.len() + 1;
                            self.order.retain(|h| h != &host);
                        } else {
                            self.left_at_cap += 1;
                        }
                        self.capped_sites.insert(domain);
                        continue;
                    }
                    *n += 1;
                }
                // robots.txt Crawl-delay (seconds) can only make it slower.
                let host_delay = robot.as_ref().and_then(|r| r.delay).map_or(delay, |d| delay.max(Duration::from_secs_f32(d.clamp(0.0, 60.0))));
                next_ok.insert(host, now + host_delay);
                self.started += 1;
                self.in_flight.insert(url.to_string(), depth);
                let client = client.clone();
                let max = cfg.max_page_bytes;
                job.update(|s| s.last_url = Some(url.to_string()));
                tasks.spawn(async move {
                    let u = url.to_string();
                    (depth, u, fetch(&client, url, max).await)
                });
            }
            let per_minute = rate.rate();
            job.update(|s| {
                s.queued = self.queued;
                s.per_minute = per_minute;
                s.sites_queued = self.queues.len();
            });

            let budget_left = self.started < total_cap;
            if tasks.is_empty() && (self.queued == 0 || !budget_left) && (sitemap_tasks.is_empty() || !budget_left) && robots_tasks.is_empty() {
                sitemap_tasks.abort_all();
                return Ok(());
            }
            // Wait for a fetch, a sitemap, a robots.txt, or a short tick so delayed sites can go.
            tokio::select! {
                Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                    let Ok((depth, url, result)) = joined else { continue };
                    self.in_flight.remove(&url);
                    job.update(|s| s.fetched += 1);
                    match result {
                        Ok(Fetched::Page { page, links, follow }) => {
                            index.upsert(&page)?;
                            let r = rate.tick(1);
                            job.update(|s| {
                                s.indexed += 1;
                                s.per_minute = r;
                            });
                            since_commit += 1;
                            if follow && depth < spec.max_depth {
                                for l in links {
                                    if BINARY.iter().any(|ext| l.path().to_ascii_lowercase().ends_with(ext)) {
                                        continue;
                                    }
                                    if spec.same_domain && !domains.contains(&domain_of(l.as_str())) {
                                        continue;
                                    }
                                    if self.seen.insert(l.to_string()) {
                                        self.push(l, depth + 1);
                                    }
                                }
                            }
                        }
                        Ok(Fetched::Skipped(_why)) => job.update(|s| s.skipped += 1),
                        Err(e) => job.update(|s| {
                            s.errors += 1;
                            s.last_error = Some(format!("{url}: {e:#}"));
                        }),
                    }
                }
                Some(joined) = sitemap_tasks.join_next(), if !sitemap_tasks.is_empty() => {
                    if let Ok(urls) = joined {
                        for u in urls {
                            if spec.same_domain && !domains.contains(&domain_of(u.as_str())) {
                                continue;
                            }
                            if self.seen.insert(u.to_string()) {
                                self.push(u, 1);
                            }
                        }
                    }
                }
                Some(joined) = robots_tasks.join_next(), if !robots_tasks.is_empty() => {
                    if let Ok((host, r)) = joined {
                        robots_pending.remove(&host);
                        robots.insert(host, r.map(Arc::new));
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            if since_commit >= 50 {
                // Commit off the async threads so fetches keep flowing.
                let idx = index.clone();
                tokio::task::spawn_blocking(move || idx.commit()).await??;
                since_commit = 0;
                job.save(serde_json::to_value(self.checkpoint()).ok(), false);
                // Size is measured on disk, so check right after a commit.
                if let Some(why) = crate::storage_limit(index, storage) {
                    // Unfinished fetches stay in `in_flight`, so a resume retries them.
                    tasks.abort_all();
                    sitemap_tasks.abort_all();
                    robots_tasks.abort_all();
                    job.update(|s| {
                        s.state = JobState::StorageFull;
                        s.last_error = Some(why);
                    });
                    return Ok(());
                }
            }
        }
    }
}

async fn get_bytes(client: &reqwest::Client, url: Url, max: usize) -> Option<Vec<u8>> {
    let mut resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > max {
            return None;
        }
    }
    Some(body)
}

async fn fetch_robots(client: &reqwest::Client, url: &Url, agent: &str) -> Option<texting_robots::Robot> {
    let get = get_bytes(client, url.join("/robots.txt").ok()?, 512 * 1024);
    let body = tokio::time::timeout(Duration::from_secs(15), get).await.ok()??; // None: everything allowed
    texting_robots::Robot::new(agent, &body).ok()
}

/// Page URLs from a site's sitemaps: those named in robots.txt, else
/// `/sitemap.xml`. Follows sitemap indexes (up to 20 sitemap files) and
/// reads gzipped sitemaps. Stops at `max` URLs.
async fn sitemap_urls(client: &reqwest::Client, seed: &Url, max: usize) -> Vec<Url> {
    let mut queue: VecDeque<Url> = VecDeque::new();
    if let Ok(robots) = seed.join("/robots.txt") {
        if let Some(body) = get_bytes(client, robots, 512 * 1024).await {
            for line in String::from_utf8_lossy(&body).lines() {
                let line = line.trim();
                if line.len() > 8 && line.is_char_boundary(8) && line[..8].eq_ignore_ascii_case("sitemap:") {
                    if let Ok(u) = Url::parse(line[8..].trim()) {
                        queue.push_back(u);
                    }
                }
            }
        }
    }
    if queue.is_empty() {
        if let Ok(u) = seed.join("/sitemap.xml") {
            queue.push_back(u);
        }
    }
    let mut out = Vec::new();
    let mut files = 0;
    while let Some(sm) = queue.pop_front() {
        if files >= 20 || out.len() >= max {
            break;
        }
        files += 1;
        let Some(mut body) = get_bytes(client, sm, 50 * 1024 * 1024).await else { continue };
        if body.starts_with(&[0x1f, 0x8b]) {
            let mut plain = Vec::new();
            if flate2::read::MultiGzDecoder::new(&body[..]).take(200 * 1024 * 1024).read_to_end(&mut plain).is_err() {
                continue;
            }
            body = plain;
        }
        let xml = String::from_utf8_lossy(&body);
        let is_index = xml.contains("<sitemapindex");
        for loc in locs(&xml) {
            let Ok(u) = Url::parse(&loc) else { continue };
            if is_index {
                queue.push_back(u);
            } else if out.len() < max && matches!(u.scheme(), "http" | "https") {
                out.push(u);
            }
        }
    }
    out
}

/// Text of every `<loc>` element (namespace prefixes allowed), XML entities decoded.
fn locs(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("loc>") {
        let before = &rest[..start];
        let after = &rest[start + 4..];
        // An opening tag: `<loc>` or `<prefix:loc>`, never `</loc>`.
        let tag_start = before.rfind('<');
        let opening = tag_start.is_some_and(|i| {
            let name = &before[i + 1..];
            !name.starts_with('/') && (name.is_empty() || name.ends_with(':')) && !name.contains(|c: char| c.is_whitespace() || c == '>')
        });
        if let (true, Some(end)) = (opening, after.find("</")) {
            let mut v = after[..end].trim();
            if let Some(c) = v.strip_prefix("<![CDATA[") {
                v = c.trim_end_matches("]]>").trim();
            }
            if !v.is_empty() {
                out.push(v.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'"));
            }
        }
        rest = after;
    }
    out
}

async fn fetch(client: &reqwest::Client, url: Url, max_bytes: usize) -> Result<Fetched> {
    let mut resp = client.get(url).header("Accept", "text/html,application/xhtml+xml;q=0.9,*/*;q=0.1").send().await?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    let html = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|ct| ct.contains("html"));
    if !html {
        return Ok(Fetched::Skipped("not html"));
    }
    if resp.content_length().is_some_and(|n| n as usize > max_bytes) {
        return Ok(Fetched::Skipped("too large"));
    }
    let final_url = resp.url().clone();
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        body.extend_from_slice(&chunk);
        if body.len() > max_bytes {
            return Ok(Fetched::Skipped("too large"));
        }
    }
    let html = String::from_utf8_lossy(&body);
    let e = extract(&html, &final_url);
    if e.noindex {
        return Ok(Fetched::Skipped("noindex"));
    }
    Ok(Fetched::Page {
        page: Page { url: final_url.to_string(), title: e.title, text: e.text, crawled_at: now() },
        links: e.links,
        follow: !e.nofollow,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sitemap_locs() {
        let xml = r#"<?xml version="1.0"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
            <url><loc>https://ex.com/a?x=1&amp;y=2</loc><lastmod>2026-01-01</lastmod></url>
            <url><loc> https://ex.com/b </loc></url><url><image:loc>https://ex.com/i.png</image:loc></url>
            <url><loc><![CDATA[https://ex.com/c]]></loc></url></urlset>"#;
        assert_eq!(locs(xml), ["https://ex.com/a?x=1&y=2", "https://ex.com/b", "https://ex.com/i.png", "https://ex.com/c"]);
    }
}
