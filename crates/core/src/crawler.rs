//! Polite breadth-first crawler: seeds → fetch → extract → index → follow links.
//!
//! Per host: robots.txt is honoured (when enabled) and requests are spaced by
//! `per_host_delay_ms`. Across hosts, up to `concurrency` fetches run at once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use url::Url;

use crate::config::{CrawlConfig, StorageConfig};
use crate::extract::extract;
use crate::index::{Page, SearchIndex, domain_of};

/// What to crawl. Missing limits take the configured defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSpec {
    pub seeds: Vec<String>,
    #[serde(default)]
    pub max_depth: Option<u32>,
    #[serde(default)]
    pub max_pages: Option<usize>,
    /// Only follow links whose domain matches one of the seeds.
    #[serde(default)]
    pub same_domain: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Done,
    Cancelled,
    /// Stopped by the index size or free-space limit.
    StorageFull,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    pub id: u64,
    pub seeds: Vec<String>,
    pub max_depth: u32,
    pub max_pages: usize,
    pub same_domain: bool,
    pub state: JobState,
    /// Pages fetched (any status).
    pub fetched: usize,
    pub indexed: usize,
    /// Robots-blocked, non-HTML, too large, noindex.
    pub skipped: usize,
    pub errors: usize,
    pub queued: usize,
    pub last_url: Option<String>,
    pub last_error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

pub struct Job {
    pub status: Mutex<JobStatus>,
    pub cancel: AtomicBool,
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl Job {
    pub fn new(id: u64, spec: &JobSpec, cfg: &CrawlConfig) -> Result<Arc<Self>> {
        let seeds: Vec<String> = spec.seeds.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).map(normalize_seed).collect::<Result<_>>()?;
        if seeds.is_empty() {
            bail!("no seed URLs");
        }
        Ok(Arc::new(Self {
            status: Mutex::new(JobStatus {
                id,
                seeds,
                max_depth: spec.max_depth.unwrap_or(cfg.default_max_depth),
                max_pages: spec.max_pages.unwrap_or(cfg.default_max_pages).max(1),
                same_domain: spec.same_domain.unwrap_or(cfg.default_same_domain),
                state: JobState::Running,
                fetched: 0,
                indexed: 0,
                skipped: 0,
                errors: 0,
                queued: 0,
                last_url: None,
                last_error: None,
                started_at: now(),
                finished_at: None,
            }),
            cancel: AtomicBool::new(false),
        }))
    }

    pub fn snapshot(&self) -> JobStatus {
        self.status.lock().unwrap().clone()
    }

    fn update(&self, f: impl FnOnce(&mut JobStatus)) {
        f(&mut self.status.lock().unwrap());
    }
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

/// Run a job to completion. Commits to the index every 50 pages and at the end.
pub async fn run(job: Arc<Job>, index: Arc<SearchIndex>, cfg: CrawlConfig, storage: StorageConfig) {
    let result = crawl(&job, &index, &cfg, &storage).await;
    let commit = index.commit();
    job.update(|s| {
        s.finished_at = Some(now());
        s.queued = 0;
        s.state = if job.cancel.load(Ordering::Relaxed) {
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
}

async fn crawl(job: &Arc<Job>, index: &Arc<SearchIndex>, cfg: &CrawlConfig, storage: &StorageConfig) -> Result<()> {
    let spec = job.snapshot();
    crate::init_tls();
    let client = reqwest::Client::builder()
        .user_agent(&cfg.user_agent)
        .timeout(Duration::from_secs(cfg.request_timeout_secs))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()?;
    let domains: HashSet<String> = spec.seeds.iter().map(|s| domain_of(s)).collect();
    let mut frontier: VecDeque<(Url, u32)> = VecDeque::new();
    let mut seen: HashSet<String> = HashSet::new();
    for s in &spec.seeds {
        if seen.insert(s.clone()) {
            frontier.push_back((Url::parse(s)?, 0));
        }
    }
    let mut robots: HashMap<String, Option<Arc<texting_robots::Robot>>> = HashMap::new();
    let mut next_ok: HashMap<String, Instant> = HashMap::new();
    let delay = Duration::from_millis(cfg.per_host_delay_ms);
    let mut tasks: JoinSet<(u32, String, Result<Fetched>)> = JoinSet::new();
    let mut started = 0usize;
    let mut since_commit = 0usize;

    loop {
        if job.cancel.load(Ordering::Relaxed) {
            tasks.abort_all();
            return Ok(());
        }
        // Start fetches for hosts that are ready, up to the concurrency limit.
        let mut i = 0;
        while tasks.len() < cfg.concurrency.max(1) && started < spec.max_pages && i < frontier.len() {
            let host = frontier[i].0.host_str().unwrap_or_default().to_string();
            if next_ok.get(&host).is_some_and(|t| *t > Instant::now()) {
                i += 1;
                continue;
            }
            let (url, depth) = frontier.remove(i).unwrap();
            if cfg.respect_robots {
                if !robots.contains_key(&host) {
                    let r = fetch_robots(&client, &url, &cfg.user_agent).await;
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
            started += 1;
            let client = client.clone();
            let max = cfg.max_page_bytes;
            job.update(|s| s.last_url = Some(url.to_string()));
            tasks.spawn(async move {
                let u = url.to_string();
                (depth, u, fetch(&client, url, max).await)
            });
        }
        job.update(|s| s.queued = frontier.len());

        if tasks.is_empty() {
            if frontier.is_empty() || started >= spec.max_pages {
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
                        if seen.insert(l.to_string()) {
                            frontier.push_back((l, depth + 1));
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
            // Size is measured on disk, so check right after a commit.
            if let Some(why) = crate::storage_limit(index, storage) {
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

async fn fetch_robots(client: &reqwest::Client, url: &Url, agent: &str) -> Option<Arc<texting_robots::Robot>> {
    let robots_url = url.join("/robots.txt").ok()?;
    let resp = client.get(robots_url).send().await.ok()?;
    if !resp.status().is_success() {
        return None; // No robots.txt: everything allowed.
    }
    let body = resp.bytes().await.ok()?;
    texting_robots::Robot::new(agent, &body).ok().map(Arc::new)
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
