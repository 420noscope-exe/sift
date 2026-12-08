//! Bulk import of Wikimedia CirrusSearch dumps (Wikipedia, Wiktionary,
//! Wikibooks, …): plain article text, no crawling needed.
//!
//! Dumps live at <https://dumps.wikimedia.org/other/cirrus_search_index/>,
//! one folder per week, then `index_name=<wiki>_content/` with
//! `<wiki>_content-<date>-NNNNN.json.bz2` parts (enwiki: ~67 parts, ~42 GB).
//! Each part is Elasticsearch bulk format: an `{"index":…}` line, then the
//! document. Parts are streamed and decompressed on the fly, several at once;
//! nothing is written to disk except the index.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::StorageConfig;
use crate::index::{Page, SearchIndex};
use crate::jobs::{Job, JobKind, JobState, JobStatus};

pub const DUMPS: &str = "https://dumps.wikimedia.org/other/cirrus_search_index/";

/// What to import.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportSpec {
    /// A wiki name (`enwiki`, `simplewiki`, `dewiki`, `enwiktionary`, …) for
    /// the latest dump; a dump file or folder URL; or a local file or folder.
    pub source: String,
    /// `full` (whole article text, default) or `intro` (first section only:
    /// roughly a tenth of the size).
    #[serde(default)]
    pub mode: ImportMode,
    /// Stop after this many articles (handy for a trial run).
    #[serde(default)]
    pub max_docs: Option<usize>,
    /// Parts read in parallel (default: half the CPU cores, 1..=8).
    #[serde(default)]
    pub parallel: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportMode {
    #[default]
    Full,
    Intro,
}

/// One input part.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Part {
    /// URL or local path.
    pub location: String,
    pub size: Option<u64>,
}

/// Where an import got to: the resolved parts, and per part the number of
/// lines fully processed (`None` = finished).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Checkpoint {
    parts: Vec<Part>,
    lines_done: Vec<Option<u64>>,
}

pub fn new_status(id: u64, spec: &ImportSpec) -> Result<JobStatus> {
    if spec.source.trim().is_empty() {
        bail!("no import source");
    }
    let mut s = JobStatus::new(id, JobKind::Import, vec![spec.source.trim().to_string()]);
    s.max_pages = spec.max_docs.unwrap_or(0);
    Ok(s)
}

fn is_wiki_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c == '_') && wiki_host(s).is_some()
}

/// `enwiki` → `en.wikipedia.org`, `simplewiki` → `simple.wikipedia.org`,
/// `enwiktionary` → `en.wiktionary.org`.
const WIKI_SUFFIXES: &[(&str, &str)] = &[
    ("wiktionary", "wiktionary.org"),
    ("wikibooks", "wikibooks.org"),
    ("wikinews", "wikinews.org"),
    ("wikiquote", "wikiquote.org"),
    ("wikisource", "wikisource.org"),
    ("wikiversity", "wikiversity.org"),
    ("wikivoyage", "wikivoyage.org"),
    ("wiki", "wikipedia.org"),
];

pub fn wiki_host(wiki: &str) -> Option<String> {
    let (suffix, domain) = WIKI_SUFFIXES.iter().find(|(s, _)| wiki.ends_with(s) && wiki.len() > s.len())?;
    let lang = wiki[..wiki.len() - suffix.len()].replace('_', "-");
    Some(format!("{lang}.{domain}"))
}

/// `href="…"` targets in an HTML directory listing.
fn listing_links(html: &str) -> Vec<String> {
    html.split("href=\"").skip(1).filter_map(|s| s.split('"').next()).map(|s| s.to_string()).collect()
}

/// Sizes from an Apache-style listing line: `name  date time  size`.
fn listing_sizes(html: &str) -> std::collections::HashMap<String, u64> {
    let mut out = std::collections::HashMap::new();
    for line in html.lines() {
        let Some(name) = line.split("href=\"").nth(1).and_then(|s| s.split('"').next()) else { continue };
        if let Some(size) = line.rsplit(|c: char| c.is_whitespace()).find(|t| !t.is_empty()).and_then(|t| t.parse().ok()) {
            out.insert(name.to_string(), size);
        }
    }
    out
}

fn is_dump_file(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".json.bz2") || n.ends_with(".json.gz") || n.ends_with(".json") || n.ends_with(".ndjson")
}

/// Turn a source into the list of parts to read.
pub fn resolve(source: &str, client: &reqwest::blocking::Client) -> Result<Vec<Part>> {
    let source = source.trim();
    let get = |url: &str| -> Result<String> {
        let r = client.get(url).send().with_context(|| format!("fetching {url}"))?;
        if !r.status().is_success() {
            bail!("{url}: HTTP {}", r.status());
        }
        Ok(r.text()?)
    };
    let list_folder = |url: &str| -> Result<Vec<Part>> {
        let url = if url.ends_with('/') { url.to_string() } else { format!("{url}/") };
        let html = get(&url)?;
        let sizes = listing_sizes(&html);
        let mut parts: Vec<Part> = listing_links(&html)
            .into_iter()
            .filter(|l| is_dump_file(l))
            .map(|l| Part { size: sizes.get(&l).copied(), location: format!("{url}{l}") })
            .collect();
        parts.sort_by(|a, b| a.location.cmp(&b.location));
        parts.dedup_by(|a, b| a.location == b.location);
        Ok(parts)
    };

    let parts = if is_wiki_name(source) {
        // Latest weekly folder that has this wiki.
        let html = get(DUMPS)?;
        let mut dates: Vec<String> = listing_links(&html).into_iter().filter(|l| l.len() == 9 && l[..8].bytes().all(|b| b.is_ascii_digit())).collect();
        dates.sort();
        let mut found = None;
        for d in dates.iter().rev().take(4) {
            let parts = list_folder(&format!("{DUMPS}{d}index_name%3D{source}_content/")).unwrap_or_default();
            if !parts.is_empty() {
                found = Some(parts);
                break;
            }
        }
        found.with_context(|| format!("no recent dump found for {source:?} under {DUMPS}"))?
    } else if source.starts_with("http://") || source.starts_with("https://") {
        if is_dump_file(source.split('?').next().unwrap_or(source)) {
            let size = client.head(source).send().ok().and_then(|r| r.content_length());
            vec![Part { location: source.to_string(), size }]
        } else {
            list_folder(source)?
        }
    } else {
        let path = PathBuf::from(source);
        if path.is_dir() {
            let mut parts = Vec::new();
            for e in std::fs::read_dir(&path)? {
                let p = e?.path();
                if p.file_name().and_then(|n| n.to_str()).is_some_and(is_dump_file) {
                    parts.push(Part { size: std::fs::metadata(&p).ok().map(|m| m.len()), location: p.display().to_string() });
                }
            }
            parts.sort_by(|a, b| a.location.cmp(&b.location));
            parts
        } else if path.is_file() {
            vec![Part { size: std::fs::metadata(&path).ok().map(|m| m.len()), location: source.to_string() }]
        } else {
            bail!("{source:?} is not a wiki name (like enwiki), a URL, or an existing file or folder");
        }
    };
    if parts.is_empty() {
        bail!("no .json, .json.bz2 or .json.gz dump files in {source}");
    }
    Ok(parts)
}

/// Counts compressed bytes read, for progress.
struct Counting<R> {
    inner: R,
    n: Arc<AtomicU64>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.n.fetch_add(k as u64, Ordering::Relaxed);
        Ok(k)
    }
}

fn open(part: &Part, client: &reqwest::blocking::Client, counter: Arc<AtomicU64>) -> Result<Box<dyn BufRead + Send>> {
    let raw: Box<dyn Read + Send> = if part.location.starts_with("http://") || part.location.starts_with("https://") {
        let r = client.get(&part.location).send().with_context(|| format!("downloading {}", part.location))?;
        if !r.status().is_success() {
            bail!("{}: HTTP {}", part.location, r.status());
        }
        Box::new(r)
    } else {
        Box::new(std::fs::File::open(&part.location).with_context(|| format!("opening {}", part.location))?)
    };
    let counted = BufReader::with_capacity(1 << 20, Counting { inner: raw, n: counter });
    let name = part.location.split('?').next().unwrap_or_default().to_ascii_lowercase();
    Ok(if name.ends_with(".bz2") {
        Box::new(BufReader::with_capacity(1 << 20, bzip2::read::MultiBzDecoder::new(counted)))
    } else if name.ends_with(".gz") {
        Box::new(BufReader::with_capacity(1 << 20, flate2::read::MultiGzDecoder::new(counted)))
    } else {
        Box::new(counted)
    })
}

/// The fields we use from a CirrusSearch document.
#[derive(Deserialize)]
struct Doc {
    title: Option<String>,
    #[serde(default)]
    namespace: Option<i64>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    opening_text: Option<String>,
    #[serde(default)]
    wiki: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
}

/// Article URL in the same form the crawler stores (percent-encoded).
pub fn article_url(host: &str, title: &str) -> Option<String> {
    url::Url::parse(&format!("https://{host}/wiki/{}", title.replace(' ', "_"))).ok().map(|u| u.to_string())
}

fn to_page(d: Doc, mode: ImportMode) -> Option<Page> {
    if d.namespace.unwrap_or(0) != 0 {
        return None;
    }
    let title = d.title?;
    let host = wiki_host(d.wiki.as_deref()?)?;
    let text = match mode {
        ImportMode::Full => d.text.filter(|t| !t.trim().is_empty())?,
        ImportMode::Intro => d.opening_text.filter(|t| !t.trim().is_empty()).or_else(|| d.text.map(|t| t.chars().take(1500).collect()))?,
    };
    let crawled_at = d
        .timestamp
        .and_then(|t| time::OffsetDateTime::parse(&t, &time::format_description::well_known::Rfc3339).ok())
        .map(|t| t.unix_timestamp())
        .unwrap_or_else(crate::jobs::now);
    Some(Page { url: article_url(&host, &title)?, title, text, crawled_at })
}

/// Shared state of a running import.
struct Run {
    job: Arc<Job>,
    index: Arc<SearchIndex>,
    storage: StorageConfig,
    spec: ImportSpec,
    parts: Vec<Part>,
    /// Committed position per part (what a resume starts from).
    lines_done: Mutex<Vec<Option<u64>>>,
    /// Lines handled per part (indexed or skipped), not necessarily committed yet.
    processed: Vec<AtomicU64>,
    finished: Vec<std::sync::atomic::AtomicBool>,
    /// Parts not yet claimed by a worker.
    next: AtomicUsize,
    read_bytes: Vec<Arc<AtomicU64>>,
    imported: AtomicUsize,
    since_commit: AtomicUsize,
    /// Documents indexed since the last commit (for the rate).
    since_commit_docs: AtomicUsize,
    stop: std::sync::atomic::AtomicBool,
    rate: Mutex<crate::jobs::Rate>,
}

const COMMIT_EVERY: usize = 5000;

impl Run {
    fn checkpoint(&self) -> serde_json::Value {
        serde_json::to_value(Checkpoint { parts: self.parts.clone(), lines_done: self.lines_done.lock().unwrap().clone() }).unwrap()
    }

    fn progress(&self) -> Option<f64> {
        let total: u64 = self.parts.iter().map(|p| p.size).sum::<Option<u64>>()?;
        let mut read = 0u64;
        for (i, p) in self.parts.iter().enumerate() {
            read += if self.finished[i].load(Ordering::Relaxed) { p.size.unwrap_or(0) } else { self.read_bytes[i].load(Ordering::Relaxed).min(p.size.unwrap_or(0)) };
        }
        Some(if total == 0 { 1.0 } else { read as f64 / total as f64 })
    }

    fn should_stop(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.job.cancelled()
    }

    /// Commit, save the checkpoint, and check storage limits.
    fn commit(&self) -> Result<()> {
        // Positions are taken before the commit: everything up to them was
        // upserted already, so it is in this commit.
        let pos: Vec<Option<u64>> = (0..self.parts.len())
            .map(|i| if self.finished[i].load(Ordering::Acquire) { None } else { Some(self.processed[i].load(Ordering::Acquire)) })
            .collect();
        self.index.commit()?;
        *self.lines_done.lock().unwrap() = pos;
        let added = self.since_commit_docs.swap(0, Ordering::Relaxed);
        let r = self.rate.lock().unwrap().tick(added);
        self.job.update(|s| s.per_minute = r);
        self.job.update(|s| s.progress = self.progress());
        self.job.save(Some(self.checkpoint()), false);
        if let Some(why) = crate::storage_limit(&self.index, &self.storage) {
            self.job.update(|s| {
                s.state = JobState::StorageFull;
                s.last_error = Some(why);
            });
            self.stop.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn worker(&self, client: &reqwest::blocking::Client) -> Result<()> {
        loop {
            if self.should_stop() {
                return Ok(());
            }
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            if i >= self.parts.len() {
                return Ok(());
            }
            let Some(skip) = self.lines_done.lock().unwrap()[i] else { continue };
            if let Err(e) = self.read_part(i, skip, client) {
                self.job.update(|s| {
                    s.errors += 1;
                    s.last_error = Some(format!("{}: {e:#}", self.parts[i].location));
                });
            }
        }
    }

    fn read_part(&self, i: usize, skip: u64, client: &reqwest::blocking::Client) -> Result<()> {
        let part = &self.parts[i];
        self.job.update(|s| s.last_url = Some(part.location.clone()));
        let reader = open(part, client, self.read_bytes[i].clone())?;
        let mut line_no = 0u64;
        for line in reader.lines() {
            let line = line.with_context(|| format!("reading line {}", line_no + 1))?;
            line_no += 1;
            if line_no <= skip {
                continue;
            }
            if self.should_stop() {
                return Ok(());
            }
            // Bulk-format action lines (`{"index":…}`) carry no document.
            if line.starts_with("{\"index\"") || line.trim().is_empty() {
                self.processed[i].store(line_no, Ordering::Release);
                continue;
            }
            self.job.update(|s| s.fetched += 1);
            match serde_json::from_str::<Doc>(&line).ok().and_then(|d| to_page(d, self.spec.mode)) {
                Some(page) => {
                    if let Some(max) = self.spec.max_docs {
                        if self.imported.fetch_add(1, Ordering::Relaxed) >= max {
                            self.stop.store(true, Ordering::Relaxed);
                            return Ok(());
                        }
                    }
                    self.index.upsert(&page)?;
                    self.since_commit_docs.fetch_add(1, Ordering::Relaxed);
                    self.job.update(|s| s.indexed += 1);
                }
                None => self.job.update(|s| s.skipped += 1),
            }
            // Only after the upsert, so a commit never claims a line it lacks.
            self.processed[i].store(line_no, Ordering::Release);
            if self.since_commit.fetch_add(1, Ordering::Relaxed) + 1 >= COMMIT_EVERY {
                self.since_commit.store(0, Ordering::Relaxed);
                self.commit()?;
            }
        }
        self.finished[i].store(true, Ordering::Release);
        self.job.update(|s| s.queued = s.queued.saturating_sub(1));
        Ok(())
    }
}

/// Run (or resume) an import job on blocking threads.
pub fn run(job: Arc<Job>, index: Arc<SearchIndex>, storage: StorageConfig, user_agent: String, resume: bool) {
    let spec: ImportSpec = serde_json::from_value(job.spec.clone()).unwrap_or_default();
    crate::init_tls();
    let client = match reqwest::blocking::Client::builder().user_agent(user_agent).timeout(None).connect_timeout(std::time::Duration::from_secs(30)).build() {
        Ok(c) => c,
        Err(e) => return crate::crawler::finish(&job, Err(e.into()), Ok(()), None),
    };
    let restored = if resume { job.checkpoint().and_then(|v| serde_json::from_value::<Checkpoint>(v).ok()) } else { None };
    let (parts, lines_done) = match restored {
        Some(cp) => (cp.parts, cp.lines_done),
        None => match resolve(&spec.source, &client) {
            Ok(p) => {
                let n = p.len();
                (p, vec![Some(0); n])
            }
            Err(e) => return crate::crawler::finish(&job, Err(e), Ok(()), None),
        },
    };
    job.update(|s| {
        s.queued = lines_done.iter().filter(|d| d.is_some()).count();
        s.seeds = vec![spec.source.clone()];
    });
    let n = parts.len();
    let run = Arc::new(Run {
        job: job.clone(),
        index,
        storage,
        spec: spec.clone(),
        parts,
        processed: lines_done.iter().map(|d| AtomicU64::new(d.unwrap_or(0))).collect(),
        finished: lines_done.iter().map(|d| std::sync::atomic::AtomicBool::new(d.is_none())).collect(),
        lines_done: Mutex::new(lines_done),
        next: AtomicUsize::new(0),
        read_bytes: (0..n).map(|_| Arc::new(AtomicU64::new(0))).collect(),
        imported: AtomicUsize::new(0),
        since_commit: AtomicUsize::new(0),
        since_commit_docs: AtomicUsize::new(0),
        stop: Default::default(),
        rate: Default::default(),
    });
    job.save(Some(run.checkpoint()), true);
    let threads = spec.parallel.unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(2)).clamp(1, 8).min(n.max(1));
    let results: Vec<Result<()>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                let run = run.clone();
                let client = client.clone();
                sc.spawn(move || run.worker(&client))
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(anyhow::anyhow!("import worker panicked")))).collect()
    });
    let result = results.into_iter().collect::<Result<Vec<_>>>().map(|_| ());
    let was_full = job.snapshot().state == JobState::StorageFull;
    let all_done = run.finished.iter().all(|f| f.load(Ordering::Relaxed));
    let commit = run.commit();
    if all_done && !was_full {
        // Everything was read; a limit crossed by the final commit only stops the next job.
        job.update(|s| s.state = JobState::Running);
    }
    job.update(|s| s.progress = run.progress());
    let max_docs_reached = spec.max_docs.is_some() && run.stop.load(Ordering::Relaxed) && job.snapshot().state != JobState::StorageFull;
    let cp = if all_done || max_docs_reached { None } else { Some(run.checkpoint()) };
    crate::crawler::finish(&job, result, commit, cp);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wiki_names() {
        assert_eq!(wiki_host("enwiki").as_deref(), Some("en.wikipedia.org"));
        assert_eq!(wiki_host("simplewiki").as_deref(), Some("simple.wikipedia.org"));
        assert_eq!(wiki_host("enwiktionary").as_deref(), Some("en.wiktionary.org"));
        assert_eq!(wiki_host("zh_min_nanwiki").as_deref(), Some("zh-min-nan.wikipedia.org"));
        assert!(is_wiki_name("dewikivoyage") && !is_wiki_name("https://x") && !is_wiki_name("wiki"));
        assert_eq!(article_url("en.wikipedia.org", "C++ (language)").unwrap(), "https://en.wikipedia.org/wiki/C++_(language)");
    }

    #[test]
    fn listing() {
        let html = r#"<a href="../">../</a>
<a href="enwiki_content-20261206-00000.json.bz2">enwiki_content-20261206-00000.json.bz2</a>   06-Dec-2026 10:28   628883666
<a href="enwiki_content-20261206-00001.json.bz2">x</a>   06-Dec-2026 10:27   628080464"#;
        let s = listing_sizes(html);
        assert_eq!(s["enwiki_content-20261206-00001.json.bz2"], 628080464);
        assert_eq!(listing_links(html).into_iter().filter(|l| is_dump_file(l)).count(), 2);
    }

    /// Import a small local dump (bz2, two parts), stop early, resume.
    #[test]
    fn import_local_parts_and_resume() {
        let dir = tempfile::tempdir().unwrap();
        let mut docs = Vec::new();
        for p in 0..2 {
            let mut s = String::new();
            for i in 0..3000 {
                let n = p * 3000 + i;
                s += &format!("{{\"index\":{{\"_id\":{n}}}}}\n");
                let ns = if n % 100 == 99 { 4 } else { 0 };
                s += &serde_json::json!({"title": format!("Article {n}"), "namespace": ns, "wiki": "simplewiki",
                    "text": format!("Body of article number {n} about topic{n}."), "opening_text": format!("Intro {n}."),
                    "timestamp": "2026-05-18T12:42:53Z"}).to_string();
                s.push('\n');
            }
            let path = dir.path().join(format!("simplewiki_content-0000{p}.json.bz2"));
            let mut enc = bzip2::write::BzEncoder::new(std::fs::File::create(&path).unwrap(), bzip2::Compression::fast());
            std::io::Write::write_all(&mut enc, s.as_bytes()).unwrap();
            enc.finish().unwrap();
            docs.push(path);
        }
        let idx = Arc::new(SearchIndex::open(&dir.path().join("index"), 32, 10_000).unwrap());
        let jobs = dir.path().join("jobs");
        let spec = ImportSpec { source: dir.path().display().to_string(), mode: ImportMode::Full, max_docs: None, parallel: Some(2) };
        let job = Job::new(new_status(1, &spec).unwrap(), serde_json::to_value(&spec).unwrap(), Some(&jobs));

        // A tiny size limit stops it at the first commit, resumable.
        let tiny = StorageConfig { min_free_gb: 0.0, max_index_gb: 1e-9, ..Default::default() };
        run(job.clone(), idx.clone(), tiny, "test".into(), false);
        let s = job.snapshot();
        assert_eq!(s.state, JobState::StorageFull, "{s:?}");
        assert!(s.resumable);
        let first = idx.stats().unwrap().documents;
        assert!(first > 0 && first < 5940, "{first}");

        // The job file survives a "restart" and the import resumes to the end.
        let job = Job::load_all(&jobs).pop().unwrap();
        assert!(job.snapshot().resumable);
        job.update(|s| s.state = JobState::Running);
        run(job.clone(), idx.clone(), StorageConfig { min_free_gb: 0.0, ..Default::default() }, "test".into(), true);
        let s = job.snapshot();
        assert_eq!(s.state, JobState::Done, "{s:?}");
        assert_eq!(idx.stats().unwrap().documents, 5940);
        assert_eq!(s.progress, Some(1.0));
        assert!(!s.resumable);
        // Resumed, not restarted: far fewer than 2 x 6000 documents were read in total.
        assert!(s.fetched < 6000 + 5000, "{s:?}");
        let r = idx.search("topic4321", 10, 0).unwrap();
        assert_eq!(r.results[0].url, "https://simple.wikipedia.org/wiki/Article_4321");
        assert_eq!(r.results[0].crawled_at, 1779108173);

        // Intro mode + max_docs.
        let idx2 = Arc::new(SearchIndex::open(&dir.path().join("index2"), 32, 10_000).unwrap());
        let spec = ImportSpec { source: docs[0].display().to_string(), mode: ImportMode::Intro, max_docs: Some(100), parallel: None };
        let job = Job::new(new_status(2, &spec).unwrap(), serde_json::to_value(&spec).unwrap(), None);
        run(job.clone(), idx2.clone(), StorageConfig { min_free_gb: 0.0, ..Default::default() }, "test".into(), false);
        assert_eq!(job.snapshot().state, JobState::Done);
        assert_eq!(idx2.stats().unwrap().documents, 100);
        assert_eq!(idx2.get("https://simple.wikipedia.org/wiki/Article_7").unwrap().unwrap().text, "Intro 7.");
    }
}
