//! Full-text index (Tantivy): one document per URL, BM25 ranking, snippets.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{BooleanQuery, Occur, Query, QueryParser, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, STORED, STRING, Schema, TEXT, TantivyDocument, Value};
use tantivy::snippet::SnippetGenerator;
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, Term, doc};

/// A fetched, extracted page ready for indexing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub text: String,
    /// Unix seconds.
    pub crawled_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub domain: String,
    pub score: f32,
    pub crawled_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResults {
    pub query: String,
    pub total: usize,
    pub offset: usize,
    pub results: Vec<Hit>,
    pub took_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexStats {
    pub documents: u64,
    pub segments: usize,
    pub size_bytes: u64,
    pub path: PathBuf,
    /// Indexing threads and memory per thread in use.
    pub writer: WriterPlan,
}

/// How the indexing memory budget is split: Tantivy caps one thread's arena
/// just under 4 GB, so a bigger total gets more threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterPlan {
    pub threads: usize,
    pub per_thread_mb: usize,
}

// Tantivy 0.27's per-thread arena limits (indexer::index_writer, not re-exported).
const MEMORY_BUDGET_NUM_BYTES_MIN: usize = 15 * 1_000_000;
const MEMORY_BUDGET_NUM_BYTES_MAX: usize = u32::MAX as usize - 1_000_000;

/// Split `total_mb` of indexing memory into threads: Tantivy's default
/// (one per core, up to 8), more when a thread would exceed its ~4 GB arena
/// limit, fewer when a thread would get under its 15 MB minimum.
pub fn writer_plan(total_mb: usize) -> WriterPlan {
    let total = total_mb.max(1).saturating_mul(1024 * 1024);
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
    let mut threads = cores.max(total.div_ceil(MEMORY_BUDGET_NUM_BYTES_MAX));
    if total / threads < MEMORY_BUDGET_NUM_BYTES_MIN {
        threads = (total / MEMORY_BUDGET_NUM_BYTES_MIN).max(1);
    }
    WriterPlan { threads, per_thread_mb: total / threads / (1024 * 1024) }
}

#[derive(Clone, Copy)]
struct Fields {
    url: Field,
    domain: Field,
    title: Field,
    body: Field,
    crawled_at: Field,
}

pub struct SearchIndex {
    dir: PathBuf,
    index: Index,
    reader: IndexReader,
    writer: Mutex<IndexWriter>,
    plan: WriterPlan,
    f: Fields,
    max_stored_chars: usize,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let url = b.add_text_field("url", STRING | STORED);
    let domain = b.add_text_field("domain", STRING | STORED);
    let title = b.add_text_field("title", TEXT | STORED);
    let body = b.add_text_field("body", TEXT | STORED);
    let crawled_at = b.add_i64_field("crawled_at", STORED | tantivy::schema::FAST);
    (b.build(), Fields { url, domain, title, body, crawled_at })
}

/// Host without a leading `www.`, lowercased.
pub fn domain_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_start_matches("www.").to_ascii_lowercase()))
        .unwrap_or_default()
}

impl SearchIndex {
    /// Open the index in `dir`, creating it if missing.
    pub fn open(dir: &Path, writer_memory_mb: usize, max_stored_chars: usize) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let (schema, f) = schema();
        let mmap = tantivy::directory::MmapDirectory::open(dir)?;
        let index = Index::open_or_create(mmap, schema).with_context(|| format!("opening index in {}", dir.display()))?;
        let reader = index.reader_builder().reload_policy(ReloadPolicy::OnCommitWithDelay).try_into()?;
        // The whole budget is used, split over as many threads as it needs.
        let plan = writer_plan(writer_memory_mb.max(16));
        let total = (writer_memory_mb.max(16) * 1024 * 1024).max(plan.threads * MEMORY_BUDGET_NUM_BYTES_MIN);
        let writer = index.writer_with_num_threads(plan.threads, total)?;
        tracing::info!("indexing memory {writer_memory_mb} MB: {} threads x {} MB", plan.threads, plan.per_thread_mb);
        Ok(Self { dir: dir.to_path_buf(), index, reader, writer: Mutex::new(writer), plan, f, max_stored_chars })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Add or replace the document for `page.url`. Visible after `commit`.
    pub fn upsert(&self, page: &Page) -> Result<()> {
        let f = self.f;
        let mut text = page.text.as_str();
        if text.len() > self.max_stored_chars {
            let mut end = self.max_stored_chars;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text = &text[..end];
        }
        let w = self.writer.lock().unwrap();
        w.delete_term(Term::from_field_text(f.url, &page.url));
        w.add_document(doc!(
            f.url => page.url.as_str(),
            f.domain => domain_of(&page.url),
            f.title => page.title.as_str(),
            f.body => text,
            f.crawled_at => page.crawled_at,
        ))?;
        Ok(())
    }

    pub fn delete_url(&self, url: &str) {
        self.writer.lock().unwrap().delete_term(Term::from_field_text(self.f.url, url));
    }

    pub fn delete_domain(&self, domain: &str) {
        let d = domain.trim_start_matches("www.").to_ascii_lowercase();
        self.writer.lock().unwrap().delete_term(Term::from_field_text(self.f.domain, &d));
    }

    pub fn delete_all(&self) -> Result<()> {
        self.writer.lock().unwrap().delete_all_documents()?;
        self.commit()
    }

    pub fn commit(&self) -> Result<()> {
        self.writer.lock().unwrap().commit()?;
        self.reader.reload()?;
        Ok(())
    }

    /// Merge all segments into one and drop deleted documents. Slow on big indexes.
    pub fn optimize(&self) -> Result<()> {
        let ids = self.index.searchable_segment_ids()?;
        let mut w = self.writer.lock().unwrap();
        if ids.len() > 1 {
            w.merge(&ids).wait()?;
        }
        w.garbage_collect_files().wait()?;
        drop(w);
        self.reader.reload()?;
        Ok(())
    }

    /// Search with BM25 over title (boosted) and body. Query syntax: words,
    /// `"phrases"`, `-excluded`, `title:word`, plus `site:example.com`.
    pub fn search(&self, query: &str, limit: usize, offset: usize) -> Result<SearchResults> {
        let start = std::time::Instant::now();
        let f = self.f;
        let mut sites = Vec::new();
        let rest: Vec<&str> = query
            .split_whitespace()
            .filter(|w| match w.strip_prefix("site:") {
                Some(s) if !s.is_empty() => {
                    sites.push(s.trim_start_matches("www.").to_ascii_lowercase());
                    false
                }
                _ => true,
            })
            .collect();
        let text = rest.join(" ");

        let mut parser = QueryParser::for_index(&self.index, vec![f.title, f.body]);
        parser.set_field_boost(f.title, 2.0);
        parser.set_conjunction_by_default();
        let (text_query, _errors) = parser.parse_query_lenient(&text);

        let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, text_query.box_clone())];
        if !sites.is_empty() {
            let any_site: Vec<(Occur, Box<dyn Query>)> = sites
                .iter()
                .map(|s| {
                    let q: Box<dyn Query> = Box::new(TermQuery::new(Term::from_field_text(f.domain, s), IndexRecordOption::Basic));
                    (Occur::Should, q)
                })
                .collect();
            clauses.push((Occur::Must, Box::new(BooleanQuery::new(any_site))));
        }
        let q = BooleanQuery::new(clauses);

        let searcher = self.reader.searcher();
        let (top, total) = searcher.search(&q, &(TopDocs::with_limit(limit.max(1)).and_offset(offset).order_by_score(), Count))?;
        let snippets = SnippetGenerator::create(&searcher, &*text_query, f.body).ok().map(|mut g| {
            g.set_max_num_chars(240);
            g
        });

        let mut results = Vec::with_capacity(top.len());
        for (score, addr) in top {
            let d: TantivyDocument = searcher.doc(addr)?;
            let s = |field| d.get_first(field).and_then(|v| v.as_str()).unwrap_or_default().to_string();
            let body = s(f.body);
            let mut snippet = snippets.as_ref().map(|g| g.snippet(&body).fragment().to_string()).unwrap_or_default();
            if snippet.is_empty() {
                snippet = body.chars().take(240).collect();
            }
            results.push(Hit {
                url: s(f.url),
                title: s(f.title),
                snippet: snippet.split_whitespace().collect::<Vec<_>>().join(" "),
                domain: s(f.domain),
                score,
                crawled_at: d.get_first(f.crawled_at).and_then(|v| v.as_i64()).unwrap_or(0),
            });
        }
        Ok(SearchResults { query: query.to_string(), total, offset, results, took_ms: start.elapsed().as_secs_f64() * 1000.0 })
    }

    /// The stored page for an exact URL.
    pub fn get(&self, url: &str) -> Result<Option<Page>> {
        let searcher = self.reader.searcher();
        let q = TermQuery::new(Term::from_field_text(self.f.url, url), IndexRecordOption::Basic);
        let top = searcher.search(&q, &TopDocs::with_limit(1).order_by_score())?;
        let Some((_, addr)) = top.first() else { return Ok(None) };
        let d: TantivyDocument = searcher.doc(*addr)?;
        let s = |field| d.get_first(field).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        Ok(Some(Page {
            url: s(self.f.url),
            title: s(self.f.title),
            text: s(self.f.body),
            crawled_at: d.get_first(self.f.crawled_at).and_then(|v| v.as_i64()).unwrap_or(0),
        }))
    }

    /// Unix time a URL was last indexed, if it is in the index.
    pub fn crawled_at(&self, url: &str) -> Option<i64> {
        self.get(url).ok().flatten().map(|p| p.crawled_at)
    }

    pub fn stats(&self) -> Result<IndexStats> {
        let searcher = self.reader.searcher();
        Ok(IndexStats {
            documents: searcher.num_docs(),
            segments: searcher.segment_readers().len(),
            size_bytes: dir_size(&self.dir),
            path: self.dir.clone(),
            writer: self.plan,
        })
    }

    /// Live document count per domain. Deleted documents stay in the term
    /// dictionary until segments merge, so they are subtracted here; domains
    /// with no live documents are left out.
    pub fn domains(&self) -> Result<BTreeMap<String, u64>> {
        let searcher = self.reader.searcher();
        let mut out = BTreeMap::new();
        for seg in searcher.segment_readers() {
            let inv = seg.inverted_index(self.f.domain)?;
            let alive = seg.alive_bitset();
            let mut stream = inv.terms().stream()?;
            while let Some((term, info)) = stream.next() {
                let n = match alive {
                    Some(alive) => inv.read_postings_from_terminfo(info, IndexRecordOption::Basic)?.doc_freq_given_deletes(alive),
                    None => info.doc_freq,
                };
                if n > 0 {
                    *out.entry(String::from_utf8_lossy(term).into_owned()).or_insert(0) += n as u64;
                }
            }
        }
        Ok(out)
    }
}

/// Total size of the files under `dir`.
pub fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(url: &str, title: &str, text: &str) -> Page {
        Page { url: url.into(), title: title.into(), text: text.into(), crawled_at: 1_700_000_000 }
    }

    #[test]
    fn writer_memory_split() {
        // 16 GB needs at least 4 threads (each under 4 GB); nothing is capped.
        let p = writer_plan(16_000);
        assert!(p.threads >= 4 && p.per_thread_mb < 4096, "{p:?}");
        assert!(p.threads * p.per_thread_mb >= 15_990);
        assert!(writer_plan(64_000).threads >= 16);
        assert_eq!(writer_plan(16).threads, 1);
        let dir = tempfile::tempdir().unwrap();
        let idx = SearchIndex::open(dir.path(), 16_000, 100).unwrap();
        assert_eq!(idx.stats().unwrap().writer, p);
    }

    #[test]
    fn index_search_delete() {
        let dir = tempfile::tempdir().unwrap();
        let idx = SearchIndex::open(dir.path(), 32, 1000).unwrap();
        idx.upsert(&page("https://www.rust-lang.org/", "Rust Programming Language", "A language empowering everyone to build reliable and efficient software.")).unwrap();
        idx.upsert(&page("https://docs.rs/tantivy", "tantivy - Rust", "Tantivy is a full-text search engine library written in Rust.")).unwrap();
        idx.upsert(&page("https://example.com/cats", "Cats", "Cats are small carnivorous mammals.")).unwrap();
        idx.commit().unwrap();

        let r = idx.search("rust", 10, 0).unwrap();
        assert_eq!(r.total, 2);
        let r = idx.search("search engine", 10, 0).unwrap();
        assert_eq!(r.results[0].url, "https://docs.rs/tantivy");
        assert!(r.results[0].snippet.contains("search"));
        let r = idx.search("rust site:rust-lang.org", 10, 0).unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(r.results[0].domain, "rust-lang.org");
        // Bad syntax never errors.
        idx.search("title:( \"unclosed", 10, 0).unwrap();

        // Upsert replaces, not duplicates.
        idx.upsert(&page("https://example.com/cats", "Cats v2", "Cats again.")).unwrap();
        idx.commit().unwrap();
        assert_eq!(idx.stats().unwrap().documents, 3);
        assert_eq!(idx.get("https://example.com/cats").unwrap().unwrap().title, "Cats v2");

        assert_eq!(idx.domains().unwrap().len(), 3);
        idx.delete_domain("www.Example.com");
        idx.commit().unwrap();
        assert_eq!(idx.stats().unwrap().documents, 2);
        // Gone from the domain list right away, before any merge.
        assert!(!idx.domains().unwrap().contains_key("example.com"));
        assert!(idx.get("https://example.com/cats").unwrap().is_none());
        idx.optimize().unwrap();
        assert_eq!(idx.domains().unwrap().len(), 2);
    }
}
