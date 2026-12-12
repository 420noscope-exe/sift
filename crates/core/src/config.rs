//! Settings file (TOML) and on-disk locations.
//!
//! Nothing secret lives here: Sift needs no API keys. If a future
//! feature needs one, it must go in the OS keyring, never in this file.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Everything the daemon and UI can be configured with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub server: ServerConfig,
    pub crawl: CrawlConfig,
    pub storage: StorageConfig,
    /// Crawls re-run on a timer by the daemon.
    pub schedules: Vec<Schedule>,
}

/// A crawl the daemon repeats every `every_hours`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Schedule {
    /// Unique name (shown in the UI, keys the last-run time).
    pub name: String,
    pub seeds: Vec<String>,
    #[serde(default)]
    pub max_depth: Option<u32>,
    /// Pages per site (default `crawl.default_max_pages`).
    #[serde(default)]
    pub max_pages: Option<usize>,
    #[serde(default)]
    pub same_domain: Option<bool>,
    pub every_hours: f64,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

impl Schedule {
    pub fn spec(&self) -> crate::JobSpec {
        crate::JobSpec {
            seeds: self.seeds.clone(),
            max_depth: self.max_depth,
            max_pages_per_site: self.max_pages,
            same_domain: self.same_domain,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ServerConfig {
    /// Address the HTTP API binds to. Loopback by default, so nothing outside
    /// this machine can reach it.
    pub bind: IpAddr,
    /// Port 80 by default. Ports below 1024 need `setcap` on Linux (see README).
    pub port: u16,
    /// Results per page when a request does not say.
    pub default_limit: usize,
    /// Upper bound on `limit`.
    pub max_limit: usize,
    /// Allow admin endpoints from non-loopback clients. Off by default: when
    /// the API is exposed on a LAN, only searching is open to other hosts.
    pub remote_admin: bool,
    /// Where users can get this server's source code (AGPL-3.0 section 13).
    /// Shown on the search page and in /health. Defaults to the official
    /// repository; point it at your fork if you run a modified Sift. Empty = not shown.
    pub source_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CrawlConfig {
    pub user_agent: String,
    /// Minimum delay between two requests to the same host.
    pub per_host_delay_ms: u64,
    /// Pages fetched in parallel (across different hosts).
    pub concurrency: usize,
    pub request_timeout_secs: u64,
    /// Pages larger than this are skipped.
    pub max_page_bytes: usize,
    pub respect_robots: bool,
    /// Defaults for new crawl jobs.
    pub default_max_depth: u32,
    /// Default pages per site for a new crawl (0 = no per-site cap).
    pub default_max_pages: usize,
    /// Default cap on pages for a whole crawl, across all its sites (0 = none).
    pub default_max_total: usize,
    pub default_same_domain: bool,
    /// Queue the URLs in seed sites' sitemaps (robots.txt `Sitemap:` or /sitemap.xml).
    pub use_sitemaps: bool,
    /// Resume crawls and imports that were running when the daemon stopped.
    pub resume_on_start: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StorageConfig {
    /// Data directory (index lives in `<data_dir>/index`). Empty = platform default.
    pub data_dir: Option<PathBuf>,
    /// Indexing memory budget for the Tantivy writer.
    pub writer_memory_mb: usize,
    /// Store at most this many characters of page text (used for snippets and /page).
    pub max_stored_chars: usize,
    /// Stop crawling and refuse new documents once the index reaches this
    /// size, in GB. 0 = no limit.
    pub max_index_gb: f64,
    /// Also stop when the index drive has less than this much free space, in
    /// GB, so the drive never fills up. 0 = no check.
    pub min_free_gb: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self { server: ServerConfig::default(), crawl: CrawlConfig::default(), storage: StorageConfig::default(), schedules: Vec::new() }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { bind: IpAddr::V4(Ipv4Addr::LOCALHOST), port: 80, default_limit: 10, max_limit: 100, remote_admin: false, source_url: SOURCE_URL.into() }
    }
}

impl Default for CrawlConfig {
    fn default() -> Self {
        Self {
            user_agent: format!("sift/{} (+personal crawler)", env!("CARGO_PKG_VERSION")),
            per_host_delay_ms: 1000,
            concurrency: 32,
            request_timeout_secs: 20,
            max_page_bytes: 5 * 1024 * 1024,
            respect_robots: true,
            default_max_depth: 2,
            default_max_pages: 500,
            default_max_total: 0,
            default_same_domain: true,
            use_sitemaps: true,
            resume_on_start: true,
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self { data_dir: None, writer_memory_mb: 128, max_stored_chars: 200_000, max_index_gb: 0.0, min_free_gb: 5.0 }
    }
}

impl ServerConfig {
    pub fn addr(&self) -> SocketAddr {
        SocketAddr::new(self.bind, self.port)
    }
}

/// Where Sift's source is published (default for `server.source_url`).
pub const SOURCE_URL: &str = "https://github.com/420noscope-exe/sift";

fn dirs() -> Option<directories::ProjectDirs> {
    directories::ProjectDirs::from("", "", "sift")
}

/// `$SIFT_CONFIG`, else `~/.config/sift/config.toml` (platform equivalent).
pub fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("SIFT_CONFIG") {
        return p.into();
    }
    migrate_legacy_dirs();
    dirs().map(|d| d.config_dir().join("config.toml")).unwrap_or_else(|| "sift.toml".into())
}

/// The project was called local-search before. Its config folder (settings,
/// job checkpoints, schedules) and default data folder (the index) move to
/// the new names once, when the new ones do not exist yet.
fn migrate_legacy_dirs() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let (Some(old), Some(new)) = (directories::ProjectDirs::from("", "", "local-search"), dirs()) else { return };
        for (from, to) in [(old.config_dir(), new.config_dir()), (old.data_dir(), new.data_dir())] {
            if from.exists() && !to.exists() {
                let moved = to.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::rename(from, to));
                match moved {
                    Ok(()) => tracing::info!("moved {} to {}", from.display(), to.display()),
                    Err(e) => tracing::warn!("could not move {} to {}: {e}", from.display(), to.display()),
                }
            }
        }
    });
}

impl Config {
    /// Load from `path`, or defaults if it does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => {
                let mut c: Self = toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?;
                // The default user agent from before the rename.
                if c.crawl.user_agent.starts_with("local-search/") {
                    c.crawl.user_agent = CrawlConfig::default().user_agent;
                }
                Ok(c)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// `$SIFT_DATA`, else `storage.data_dir`, else `~/.local/share/sift`.
    pub fn data_dir(&self) -> PathBuf {
        if let Some(p) = std::env::var_os("SIFT_DATA") {
            return p.into();
        }
        if let Some(p) = &self.storage.data_dir {
            return p.clone();
        }
        dirs().map(|d| d.data_dir().to_path_buf()).unwrap_or_else(|| "sift-data".into())
    }

    pub fn index_dir(&self) -> PathBuf {
        self.data_dir().join("index")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.toml");
        assert_eq!(Config::load(&path).unwrap(), Config::default());
        let mut c = Config::default();
        c.server.port = 8080;
        c.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), c);
        std::fs::write(&path, "[crawl]\nconcurrency = 2\n").unwrap();
        let c = Config::load(&path).unwrap();
        assert_eq!(c.crawl.concurrency, 2);
        assert_eq!(c.server.port, 80);
    }
}
