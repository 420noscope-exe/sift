//! Background jobs (crawls and dump imports): status, cancellation, and
//! on-disk checkpoints so a job interrupted by a restart, a storage limit or
//! a cancel can be resumed where it stopped.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    #[default]
    Crawl,
    Import,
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
    /// Was running when the daemon stopped.
    Interrupted,
}

impl JobState {
    /// States a job can be resumed from (when it has a checkpoint).
    pub fn resumable(self) -> bool {
        matches!(self, JobState::Cancelled | JobState::StorageFull | JobState::Failed | JobState::Interrupted)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatus {
    pub id: u64,
    #[serde(default)]
    pub kind: JobKind,
    /// Crawl: seed URLs. Import: the source as given.
    pub seeds: Vec<String>,
    pub max_depth: u32,
    /// Crawl: cap on pages for the whole crawl (0 = none). Import: max articles (0 = all).
    pub max_pages: usize,
    /// Crawl: cap per site, if any.
    #[serde(default)]
    pub max_pages_per_site: Option<usize>,
    pub same_domain: bool,
    pub state: JobState,
    /// Crawl: pages fetched. Import: documents read.
    pub fetched: usize,
    pub indexed: usize,
    /// Crawl: robots-blocked, non-HTML, too large, noindex. Import: empty or non-article.
    pub skipped: usize,
    pub errors: usize,
    /// Crawl: URLs waiting. Import: files not finished.
    pub queued: usize,
    /// Import: share of the input read so far, 0..1 (null when unknown).
    #[serde(default)]
    pub progress: Option<f64>,
    pub last_url: Option<String>,
    pub last_error: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    /// A checkpoint exists, so `POST /api/v1/crawl/{id}/resume` works.
    #[serde(default)]
    pub resumable: bool,
    /// Pages (crawl) or documents (import) indexed per minute, over the last minute.
    #[serde(default)]
    pub per_minute: f64,
    /// Crawl: distinct sites with URLs waiting. Each site gets one request per
    /// `delay_ms`, so a crawl of few sites is limited by the delay.
    #[serde(default)]
    pub sites_queued: usize,
    /// Crawl: delay between requests to the same site, in ms.
    #[serde(default)]
    pub delay_ms: u64,
    /// Why a finished crawl stopped where it did (a page cap), if a cap ended it.
    #[serde(default)]
    pub note: Option<String>,
}

impl JobStatus {
    pub fn new(id: u64, kind: JobKind, seeds: Vec<String>) -> Self {
        Self {
            id,
            kind,
            seeds,
            max_depth: 0,
            max_pages: 0,
            max_pages_per_site: None,
            same_domain: false,
            state: JobState::Running,
            fetched: 0,
            indexed: 0,
            skipped: 0,
            errors: 0,
            queued: 0,
            progress: None,
            last_url: None,
            last_error: None,
            started_at: now(),
            finished_at: None,
            resumable: false,
            per_minute: 0.0,
            sites_queued: 0,
            delay_ms: 0,
            note: None,
        }
    }
}

/// What a job file holds: status, the request that started it, and where it got to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobFile {
    pub status: JobStatus,
    pub spec: Value,
    #[serde(default)]
    pub checkpoint: Option<Value>,
}

pub struct Job {
    pub status: Mutex<JobStatus>,
    pub cancel: AtomicBool,
    /// Stopped because the daemon is shutting down: ends as `Interrupted`.
    pub interrupted: AtomicBool,
    /// The request (JobSpec or ImportSpec) as JSON.
    pub spec: Value,
    /// Where the job file lives (None in tests without persistence).
    file: Option<PathBuf>,
    last_save: Mutex<Option<Instant>>,
}

/// Events per minute over a sliding one-minute window.
#[derive(Default)]
pub struct Rate {
    times: std::collections::VecDeque<Instant>,
    started: Option<Instant>,
}

impl Rate {
    pub fn tick(&mut self, n: usize) -> f64 {
        let now = Instant::now();
        self.started.get_or_insert(now);
        for _ in 0..n.min(100_000) {
            self.times.push_back(now);
        }
        self.rate()
    }

    pub fn rate(&mut self) -> f64 {
        let now = Instant::now();
        while self.times.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60)) {
            self.times.pop_front();
        }
        // Before a full minute has passed, scale up from the time so far.
        let window = self.started.map_or(60.0, |s| now.duration_since(s).as_secs_f64().clamp(5.0, 60.0));
        self.times.len() as f64 * 60.0 / window
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl Job {
    pub fn new(status: JobStatus, spec: Value, jobs_dir: Option<&Path>) -> Arc<Self> {
        let file = jobs_dir.map(|d| d.join(format!("{}.json", status.id)));
        Arc::new(Self { status: Mutex::new(status), cancel: AtomicBool::new(false), interrupted: AtomicBool::new(false), spec, file, last_save: Mutex::new(None) })
    }

    pub fn id(&self) -> u64 {
        self.status.lock().unwrap().id
    }

    pub fn snapshot(&self) -> JobStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn update(&self, f: impl FnOnce(&mut JobStatus)) {
        f(&mut self.status.lock().unwrap());
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Write the job file. `checkpoint` None keeps the job's history but makes it
    /// non-resumable. Throttled to once per 20 s unless `force`.
    pub fn save(&self, checkpoint: Option<Value>, force: bool) {
        let Some(path) = &self.file else { return };
        {
            let mut last = self.last_save.lock().unwrap();
            if !force && last.is_some_and(|t| t.elapsed() < Duration::from_secs(20)) {
                return;
            }
            *last = Some(Instant::now());
        }
        self.update(|s| s.resumable = checkpoint.is_some());
        let file = JobFile { status: self.snapshot(), spec: self.spec.clone(), checkpoint };
        let write = || -> anyhow::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec(&file)?)?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        };
        if let Err(e) = write() {
            tracing::warn!("saving job {}: {e:#}", path.display());
        }
    }

    /// The saved checkpoint, if any.
    pub fn checkpoint(&self) -> Option<Value> {
        let path = self.file.as_ref()?;
        let f: JobFile = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        f.checkpoint
    }

    pub fn delete_file(&self) {
        if let Some(p) = &self.file {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Jobs saved in `dir`, oldest first. Jobs that were running are marked interrupted.
    pub fn load_all(dir: &Path) -> Vec<Arc<Job>> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else { return out };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let Ok(mut f) = std::fs::read(&p).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<JobFile>(&b)?)) else {
                tracing::warn!("ignoring unreadable job file {}", p.display());
                continue;
            };
            if f.status.state == JobState::Running {
                f.status.state = JobState::Interrupted;
            }
            f.status.resumable = f.checkpoint.is_some();
            out.push(Job::new(f.status, f.spec, Some(dir)));
        }
        out.sort_by_key(|j| j.id());
        out
    }
}
