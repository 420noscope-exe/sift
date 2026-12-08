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
    #[serde(default)]
    pub max_pages: Option<usize>,
    /// Only follow links whose domain matches one of the seeds.
    #[serde(default)]
    pub same_domain: Option<bool>,
    /// Also queue the URLs listed in the seed sites' sitemaps.
    #[serde(default)]
    pub use_sitemaps: Option<bool>,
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
    s.max_pages = spec.max_pages.unwrap_or(cfg.default_max_pages).max(1);
    s.same_domain = spec.same_domain.unwrap_or(cfg.default_same_domain);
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
    let mut state = Crawl::default();
    let result = state.crawl(&job, &index, &cfg, &storage, resume, use_sitemaps).await;
    let commit = index.commit();
    let cp = serde_json::to_value(state.checkpoint()).ok();
    job.update(|s| s.queued = state.frontier.len() + state.in_flight.len());
    finish(&job, result, commit, cp);
}

#[derive(Default)]
struct Crawl {
    frontier: VecDeque<(Url, u32)>,
    seen: HashSet<String>,
    /// Fetches started but not finished: re-queued in checkpoints.
    in_flight: HashMap<String, u32>,
    started: usize,
}

impl Crawl {
    fn checkpoint(&self) -> Checkpoint {
        let mut frontier: Vec<(String, u32)> = self.in_flight.iter().map(|(u, d)| (u.clone(), *d)).collect();
        frontier.extend(self.frontier.iter().map(|(u, d)| (u.to_string(), *d)));
        Checkpoint { frontier, seen: self.seen.iter().cloned().collect(), started: self.started.saturating_sub(self.in_flight.len()) }
    }

    async fn crawl(&mut self, job: &Arc<Job>, index: &Arc<SearchIndex>, cfg: &CrawlConfig, storage: &StorageConfig, resume: bool, use_sitemaps: bool) -> Result<()> {
        let spec = job.snapshot();
        crate::init_tls();
        let client = reqwest::Client::builder()
            .user_agent(&cfg.user_agent)
            .timeout(Duration::from_secs(cfg.request_timeout_secs))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()?;
        let domains: HashSet<String> = spec.seeds.iter().map(|s| domain_of(s)).collect();

        let restored = if resume { job.checkpoint().and_then(|v| serde_json::from_value::<Checkpoint>(v).ok()) } else { None };
        if let Some(cp) = restored {
            self.seen = cp.seen.into_iter().collect();
            self.frontier = cp.frontier.into_iter().filter_map(|(u, d)| Some((Url::parse(&u).ok()?, d))).collect();
            self.started = cp.started;
        } else {
            for s in &spec.seeds {
                if self.seen.insert(s.clone()) {
                    self.frontier.push_back((Url::parse(s)?, 0));
                }
            }
            if use_sitemaps && spec.max_depth > 0 {
                for seed in &spec.seeds {
                    let Ok(seed) = Url::parse(seed) else { continue };
                    let urls = sitemap_urls(&client, &seed, spec.max_pages * 2).await;
                    let n = urls.len();
                    for u in urls {
                        if spec.same_domain && !domains.contains(&domain_of(u.as_str())) {
                            continue;
                        }
                        if self.seen.insert(u.to_string()) {
                            self.frontier.push_back((u, 1));
                        }
                    }
                    if n > 0 {
                        tracing::info!("sitemap of {seed}: {n} URLs");
                    }
                }
            }
        }
        job.save(serde_json::to_value(self.checkpoint()).ok(), true);

        let mut robots: HashMap<String, Option<Arc<texting_robots::Robot>>> = HashMap::new();
        let mut next_ok: HashMap<String, Instant> = HashMap::new();
        let delay = Duration::from_millis(cfg.per_host_delay_ms);
        let mut tasks: JoinSet<(u32, String, Result<Fetched>)> = JoinSet::new();
        let mut since_commit = 0usize;

        loop {
            if job.cancelled() {
                tasks.abort_all();
                return Ok(());
            }
            // Start fetches for hosts that are ready, up to the concurrency limit.
            let mut i = 0;
            while tasks.len() < cfg.concurrency.max(1) && self.started < spec.max_pages && i < self.frontier.len() {
                let host = self.frontier[i].0.host_str().unwrap_or_default().to_string();
                if next_ok.get(&host).is_some_and(|t| *t > Instant::now()) {
                    i += 1;
                    continue;
                }
                let (url, depth) = self.frontier.remove(i).unwrap();
                if cfg.respect_robots {
                    if !robots.contains_key(&host) {
                        let r = fetch_robots(&client, &url, &cfg.user_agent).await.map(Arc::new);
                        robots.insert(host.clone(), r);
                    }
                    if let Some(Some(r)) = robots.get(&host) {
                        if !r.allowed(url.as_str()) {
                            job.update(|s| s.skipped += 1);
                            continue;
                        }
                    }
                }
                next_ok.insert(host, Instant::now() + delay);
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
            job.update(|s| s.queued = self.frontier.len());

            if tasks.is_empty() {
                if self.frontier.is_empty() || self.started >= spec.max_pages {
                    return Ok(());
                }
                // Every queued host is waiting out its delay.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            // Wait for one fetch, or briefly so delayed hosts can start.
            let joined = tokio::select! {
                r = tasks.join_next() => r,
                _ = tokio::time::sleep(Duration::from_millis(100)) => None,
            };
            let Some(joined) = joined else { continue };
            let Ok((depth, url, result)) = joined else { continue };
            self.in_flight.remove(&url);
            job.update(|s| s.fetched += 1);
            match result {
                Ok(Fetched::Page { page, links, follow }) => {
                    index.upsert(&page)?;
                    job.update(|s| s.indexed += 1);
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
                                self.frontier.push_back((l, depth + 1));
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
            if since_commit >= 50 {
                index.commit()?;
                since_commit = 0;
                job.save(serde_json::to_value(self.checkpoint()).ok(), false);
                // Size is measured on disk, so check right after a commit.
                if let Some(why) = crate::storage_limit(index, storage) {
                    // Unfinished fetches stay in `in_flight`, so a resume retries them.
                    tasks.abort_all();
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
    let body = get_bytes(client, url.join("/robots.txt").ok()?, 512 * 1024).await?; // None: everything allowed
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
