//! local-search core: config, index, crawler, and the [`Engine`] that ties
//! them together for the daemon.

pub mod config;
pub mod crawler;
pub mod extract;
pub mod import;
pub mod index;
pub mod jobs;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

pub use config::Config;
pub use config::Schedule;
pub use crawler::JobSpec;
pub use import::{ImportMode, ImportSpec};
pub use jobs::{Job, JobKind, JobState, JobStatus};
pub use index::{Hit, IndexStats, Page, SearchIndex, SearchResults};

/// Shared daemon state. The index sits behind an `Option` so it can be closed
/// and reopened elsewhere when the storage location changes.
pub struct Engine {
    config_path: PathBuf,
    config: RwLock<Config>,
    index: RwLock<Option<Arc<SearchIndex>>>,
    jobs: Mutex<Vec<Arc<Job>>>,
    next_job: AtomicU64,
    /// Job files (status + checkpoint), next to the config file.
    jobs_dir: PathBuf,
    /// `POST /api/v1/shutdown` asks the daemon to stop gracefully.
    pub stop_requested: tokio::sync::Notify,
}

/// What `update_config` changed that needs a daemon restart.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConfigUpdate {
    pub restart_required: bool,
    pub moved_storage: bool,
}

impl Engine {
    pub fn open(config_path: PathBuf) -> Result<Arc<Self>> {
        let config = Config::load(&config_path)?;
        let index = SearchIndex::open(&config.index_dir(), config.storage.writer_memory_mb, config.storage.max_stored_chars)?;
        let jobs_dir = config_path.parent().map(|d| d.join("jobs")).unwrap_or_else(|| "jobs".into());
        let jobs = Job::load_all(&jobs_dir);
        let next = jobs.iter().map(|j| j.id()).max().unwrap_or(0) + 1;
        Ok(Arc::new(Self {
            config_path,
            config: RwLock::new(config),
            index: RwLock::new(Some(Arc::new(index))),
            jobs: Mutex::new(jobs),
            next_job: AtomicU64::new(next),
            jobs_dir,
            stop_requested: tokio::sync::Notify::new(),
        }))
    }

    pub fn config(&self) -> Config {
        self.config.read().unwrap().clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// The open index; errors only while the index is being moved.
    pub fn index(&self) -> Result<Arc<SearchIndex>> {
        self.index.read().unwrap().clone().ok_or_else(|| anyhow!("index is being moved, try again shortly"))
    }

    /// Replace the settings and save them. A changed `storage.data_dir` moves
    /// the index there; server bind/port changes apply after a restart.
    pub fn update_config(&self, new: Config) -> Result<ConfigUpdate> {
        let old = self.config();
        let mut out = ConfigUpdate { restart_required: old.server != new.server, moved_storage: false };
        if new.storage.data_dir != old.storage.data_dir {
            let target = new.storage.data_dir.clone().unwrap_or_else(|| {
                let mut d = new.clone();
                d.storage.data_dir = None;
                d.data_dir()
            });
            self.move_storage(&target)?;
            out.moved_storage = true;
        }
        let mut cfg = new;
        cfg.storage.data_dir = self.config().storage.data_dir; // as set by move_storage
        out.restart_required |= old.storage.writer_memory_mb != cfg.storage.writer_memory_mb;
        cfg.save(&self.config_path)?;
        *self.config.write().unwrap() = cfg;
        Ok(out)
    }

    /// Move the index to `<data_dir>/index` on another path (e.g. another
    /// drive) and keep using it from there. Refused while a crawl runs. The
    /// target must not already hold an index.
    pub fn move_storage(&self, data_dir: &Path) -> Result<()> {
        if std::env::var_os("LSEARCH_DATA").is_some() {
            bail!("$LSEARCH_DATA is set and overrides the storage location; unset it first");
        }
        if self.jobs().iter().any(|j| j.state == JobState::Running) {
            bail!("a crawl is running; cancel it or wait for it to finish first");
        }
        let data_dir = absolute(data_dir)?;
        let cfg = self.config();
        let from = cfg.index_dir();
        let to = data_dir.join("index");
        if absolute(&from)? == to {
            return Ok(());
        }
        if std::fs::read_dir(&to).is_ok_and(|mut d| d.next().is_some()) {
            bail!("{} is not empty", to.display());
        }
        std::fs::create_dir_all(&data_dir).with_context(|| format!("creating {}", data_dir.display()))?;

        // Close the index: take it out of the slot and wait for in-flight
        // searches to drop their handles so the writer lock is released.
        let mut slot = self.index.write().unwrap();
        let mut idx = slot.take().ok_or_else(|| anyhow!("index is already being moved"))?;
        idx.commit()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let closed = loop {
            match Arc::try_unwrap(idx) {
                Ok(i) => break Ok(i),
                Err(shared) if Instant::now() < deadline => {
                    idx = shared;
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(shared) => break Err(shared),
            }
        };
        let closed = match closed {
            Ok(i) => i,
            Err(shared) => {
                *slot = Some(shared);
                bail!("index is busy; try again");
            }
        };
        drop(closed);

        let moved = move_dir(&from, &to);
        let open_at = if moved.is_ok() { &to } else { &from };
        let reopened = SearchIndex::open(open_at, cfg.storage.writer_memory_mb, cfg.storage.max_stored_chars)?;
        *slot = Some(Arc::new(reopened));
        drop(slot);
        moved?;

        let mut c = self.config.write().unwrap();
        c.storage.data_dir = Some(data_dir);
        c.save(&self.config_path)?;
        Ok(())
    }

    fn check_room(&self, index: &SearchIndex, cfg: &Config) -> Result<()> {
        if let Some(why) = storage_limit(index, &cfg.storage) {
            bail!("{why}; raise the limit in Settings or free some space");
        }
        Ok(())
    }

    fn spawn(&self, job: Arc<Job>, resume: bool) -> Result<()> {
        let cfg = self.config();
        let index = self.index()?;
        self.check_room(&index, &cfg)?;
        match job.snapshot().kind {
            JobKind::Crawl => {
                tokio::spawn(crawler::run(job, index, cfg.crawl, cfg.storage, resume));
            }
            JobKind::Import => {
                let ua = cfg.crawl.user_agent.clone();
                tokio::task::spawn_blocking(move || import::run(job, index, cfg.storage, ua, resume));
            }
        }
        Ok(())
    }

    pub fn start_crawl(&self, spec: &JobSpec) -> Result<JobStatus> {
        let cfg = self.config();
        self.check_room(&*self.index()?, &cfg)?;
        let status = crawler::new_status(self.next_job.fetch_add(1, Ordering::Relaxed), spec, &cfg.crawl)?;
        let job = Job::new(status, serde_json::to_value(spec)?, Some(&self.jobs_dir));
        self.jobs.lock().unwrap().push(job.clone());
        self.spawn(job.clone(), false)?;
        Ok(job.snapshot())
    }

    /// Import a Wikimedia dump (see [`import`]).
    pub fn start_import(&self, spec: &ImportSpec) -> Result<JobStatus> {
        let cfg = self.config();
        self.check_room(&*self.index()?, &cfg)?;
        let status = import::new_status(self.next_job.fetch_add(1, Ordering::Relaxed), spec)?;
        let job = Job::new(status, serde_json::to_value(spec)?, Some(&self.jobs_dir));
        self.jobs.lock().unwrap().push(job.clone());
        self.spawn(job.clone(), false)?;
        Ok(job.snapshot())
    }

    /// Continue a stopped job from its checkpoint.
    pub fn resume_job(&self, id: u64) -> Result<JobStatus> {
        let job = self.jobs.lock().unwrap().iter().find(|j| j.id() == id).cloned().ok_or_else(|| anyhow!("no job {id}"))?;
        let s = job.snapshot();
        if !s.state.resumable() || !s.resumable {
            bail!("job {id} is {:?} and cannot be resumed", s.state);
        }
        if self.move_in_progress() {
            bail!("index is being moved");
        }
        job.cancel.store(false, Ordering::Relaxed);
        job.interrupted.store(false, Ordering::Relaxed);
        job.update(|s| {
            s.state = JobState::Running;
            s.finished_at = None;
            s.last_error = None;
        });
        if let Err(e) = self.spawn(job.clone(), true) {
            job.update(|st| {
                st.state = s.state;
                st.finished_at = s.finished_at;
            });
            return Err(e);
        }
        Ok(job.snapshot())
    }

    fn move_in_progress(&self) -> bool {
        self.index.read().unwrap().is_none()
    }

    /// All jobs, newest first.
    pub fn jobs(&self) -> Vec<JobStatus> {
        self.jobs.lock().unwrap().iter().rev().map(|j| j.snapshot()).collect()
    }

    pub fn job(&self, id: u64) -> Option<JobStatus> {
        self.jobs.lock().unwrap().iter().find(|j| j.id() == id).map(|j| j.snapshot())
    }

    pub fn cancel_job(&self, id: u64) -> bool {
        let jobs = self.jobs.lock().unwrap();
        let Some(j) = jobs.iter().find(|j| j.id() == id) else { return false };
        j.cancel.store(true, Ordering::Relaxed);
        true
    }

    /// Forget finished jobs (and their checkpoints).
    pub fn clear_finished_jobs(&self) {
        self.jobs.lock().unwrap().retain(|j| {
            let running = j.snapshot().state == JobState::Running;
            if !running {
                j.delete_file();
            }
            running
        });
    }

    /// Save running jobs' state before the daemon exits, so they show as
    /// interrupted (and resumable) next time.
    pub fn shutdown(&self) {
        let running: Vec<Arc<Job>> = self.jobs.lock().unwrap().iter().filter(|j| j.snapshot().state == JobState::Running).cloned().collect();
        for j in &running {
            j.interrupted.store(true, Ordering::Relaxed);
            j.cancel.store(true, Ordering::Relaxed);
        }
        // Give them a moment to write their checkpoints.
        let deadline = Instant::now() + Duration::from_secs(15);
        while running.iter().any(|j| j.snapshot().state == JobState::Running) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Resume jobs that were running when the daemon last stopped
    /// (`crawl.resume_on_start`). Returns their ids.
    pub fn resume_interrupted(&self) -> Vec<u64> {
        if !self.config().crawl.resume_on_start {
            return Vec::new();
        }
        let ids: Vec<u64> = self.jobs().iter().filter(|j| j.state == JobState::Interrupted && j.resumable).map(|j| j.id).collect();
        ids.into_iter()
            .filter(|id| match self.resume_job(*id) {
                Ok(_) => true,
                Err(e) => {
                    tracing::warn!("resuming job {id}: {e:#}");
                    false
                }
            })
            .collect()
    }

    // ---- schedules ----

    fn schedule_state_path(&self) -> PathBuf {
        self.jobs_dir.join("schedules.json")
    }

    /// Last start time (unix seconds) per schedule name.
    pub fn schedule_runs(&self) -> std::collections::HashMap<String, i64> {
        std::fs::read(self.schedule_state_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Start every enabled schedule that is due and not already running.
    /// Returns the names started. Called every minute by the daemon.
    pub fn run_due_schedules(&self) -> Vec<String> {
        let cfg = self.config();
        let mut runs = self.schedule_runs();
        let now = jobs::now();
        let mut started = Vec::new();
        for s in cfg.schedules.iter().filter(|s| s.enabled && s.every_hours > 0.0) {
            let due = runs.get(&s.name).is_none_or(|last| (now - last) as f64 >= s.every_hours * 3600.0);
            if !due {
                continue;
            }
            let busy = self.jobs().iter().any(|j| j.state == JobState::Running && j.kind == JobKind::Crawl && j.seeds == normalized(&s.seeds));
            if busy {
                continue;
            }
            match self.start_crawl(&s.spec()) {
                Ok(_) => {
                    runs.insert(s.name.clone(), now);
                    started.push(s.name.clone());
                }
                Err(e) => tracing::warn!("schedule {:?}: {e:#}", s.name),
            }
        }
        if !started.is_empty() {
            let _ = std::fs::create_dir_all(&self.jobs_dir);
            let _ = std::fs::write(self.schedule_state_path(), serde_json::to_vec(&runs).unwrap_or_default());
        }
        started
    }
}

fn normalized(seeds: &[String]) -> Vec<String> {
    crawler::new_status(0, &JobSpec { seeds: seeds.to_vec(), ..Default::default() }, &Default::default()).map(|s| s.seeds).unwrap_or_default()
}

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Why the index may not grow any more, if a storage limit is reached.
pub fn storage_limit(index: &SearchIndex, s: &config::StorageConfig) -> Option<String> {
    if s.max_index_gb > 0.0 {
        let size = index::dir_size(index.dir()) as f64;
        if size >= s.max_index_gb * GB {
            return Some(format!("index size limit reached ({:.2} GB of {} GB)", size / GB, s.max_index_gb));
        }
    }
    if s.min_free_gb > 0.0 {
        if let Some(free) = free_bytes(index.dir()) {
            if (free as f64) < s.min_free_gb * GB {
                return Some(format!("drive almost full ({:.2} GB free, minimum {} GB)", free as f64 / GB, s.min_free_gb));
            }
        }
    }
    None
}

/// Install the TLS crypto provider (ring). Call before building any HTTP client.
pub fn init_tls() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // ring is deprecated in rustls only for lacking post-quantum key exchange,
    // which a crawler of public pages does not need; it builds on Windows with
    // plain MSVC, unlike aws-lc.
    #[allow(deprecated)]
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Free space on the drive holding `dir` (Linux and Windows).
pub fn free_bytes(dir: &Path) -> Option<u64> {
    let mut p = dir;
    while !p.exists() {
        p = p.parent()?;
    }
    fs4::available_space(p).ok()
}

fn absolute(p: &Path) -> Result<PathBuf> {
    Ok(if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir()?.join(p) })
}

/// Rename when on the same filesystem, else copy then delete the source.
fn move_dir(from: &Path, to: &Path) -> Result<()> {
    if !from.exists() {
        std::fs::create_dir_all(to)?;
        return Ok(());
    }
    let _ = std::fs::remove_dir(to); // empty placeholder, if any
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    copy_dir(from, to).with_context(|| format!("copying {} to {}", from.display(), to.display())).inspect_err(|_| {
        let _ = std::fs::remove_dir_all(to);
    })?;
    std::fs::remove_dir_all(from).with_context(|| format!("removing old index {}", from.display()))
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dst = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dst)?;
        } else {
            std::fs::copy(e.path(), &dst)?;
        }
    }
    // Make sure the copy is on disk before the source is deleted.
    for e in std::fs::read_dir(to)? {
        let e = e?;
        if e.file_type()?.is_file() {
            std::fs::File::open(e.path())?.sync_all()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_storage_keeps_documents() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        let mut cfg = Config::default();
        cfg.storage.data_dir = Some(tmp.path().join("a"));
        cfg.save(&cfg_path).unwrap();
        let eng = Engine::open(cfg_path.clone()).unwrap();
        let idx = eng.index().unwrap();
        idx.upsert(&Page { url: "https://x.org/".into(), title: "X".into(), text: "hello drive".into(), crawled_at: 1 }).unwrap();
        idx.commit().unwrap();
        drop(idx);

        eng.move_storage(&tmp.path().join("b")).unwrap();
        assert!(!tmp.path().join("a/index").exists());
        assert_eq!(eng.index().unwrap().search("drive", 10, 0).unwrap().total, 1);
        assert_eq!(Config::load(&cfg_path).unwrap().storage.data_dir, Some(tmp.path().join("b")));

        // Same move through a settings update.
        let mut c = eng.config();
        c.storage.data_dir = Some(tmp.path().join("c"));
        assert!(eng.update_config(c).unwrap().moved_storage);
        assert_eq!(eng.index().unwrap().stats().unwrap().documents, 1);

        // A non-empty target is refused and the index stays usable.
        std::fs::create_dir_all(tmp.path().join("d/index")).unwrap();
        std::fs::write(tmp.path().join("d/index/junk"), "x").unwrap();
        assert!(eng.move_storage(&tmp.path().join("d")).is_err());
        assert_eq!(eng.index().unwrap().stats().unwrap().documents, 1);
    }
}
