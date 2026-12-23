# Sift architecture

Sift is a self-hosted web search engine. It crawls sites you choose,
keeps a full-text index on your own disk, and answers search queries over
HTTP, so AI harnesses (vkllm first) can search the web with no API keys and
no per-query cost. Linux and Windows are supported; macOS is not a target.

## Components

```
                 ┌──────────────────────────── sift (daemon) ───────────────────────────┐
  vkllm / any    │  axum HTTP server  ──►  Engine  ──►  SearchIndex (Tantivy, on disk)     │
  AI harness ───►│   public:  /search, /api/v1/search, /api/v1/page, /health                │
  browser        │   admin:   /api/v1/{stats,domains,documents,crawl,settings,storage/move} │
                 │                      │                         ▲                         │
                 │                      └──► Crawler jobs ────────┘ (upsert + commit)       │
                 │                           (tokio tasks, reqwest, robots.txt)            │
                 └────────────────────────────────▲────────────────────────────────────────┘
                                                  │ loopback admin API (JSON)
                                   sift_ui (Iced desktop app)
```

| Crate | Path | Role |
|---|---|---|
| `sift_core` | `crates/core` | Config, Tantivy index, HTML extraction, crawler, `Engine` (shared state) |
| `sift_server` | `crates/server` | `sift` binary: HTTP API (`serve`) plus `crawl`, `search`, `config` CLI commands |
| `sift_ui` | `crates/ui` | `sift_ui` binary: Iced app for index, crawling, storage, settings |

### Why the UI talks HTTP instead of opening the index

Tantivy allows one writer per index. The daemon owns it, and the UI is just
another client of the admin API. This keeps the UI optional (the daemon runs
headless on a server), and a UI crash never touches the index. When the
daemon is stopped, the UI edits the config file directly and can move the
index itself; it can also start the daemon as a child process.

### How the UI is styled

The UI follows the Popolo Technologies design system. `theme.rs` holds its six
base colors, type sizes and widths; Iced derives the other shades, and a test
checks them against the design tokens. `view.rs` lays out the sidebar and the
five pages. Fonts are embedded, so the app looks the same on Linux and Windows.

## Data flow

1. **Crawl job** (`POST /api/v1/crawl` or the Crawl tab): seed URLs, max
   depth, pages per site, optional total cap, stay-on-seed-domains.
2. The crawler keeps one queue per site; sites take turns, so a crawl of many
   sites fetches from all of them at once. Each site's `robots.txt` (when
   `respect_robots`) and sitemaps are fetched in the background, so fetching
   starts within a second or two however many seeds there are. Requests to one
   site are spaced by `per_host_delay_ms` (or the crawl's `delay_ms`, or a
   longer robots.txt `Crawl-delay`); up to `concurrency` (default 32) fetches
   run at once overall. Measured locally: ~10,000 pages/min with no delay;
   150 sites at 1000 ms ≈ 6,000-7,500 pages/min; one site at 1000 ms = 60/min.
3. Each response is checked (HTML only, under `max_page_bytes`, no
   `noindex`), then `extract` pulls the title, readable text (prefers
   `<main>`/`<article>`, drops scripts, nav, footers) and links.
4. The page is **upserted** by URL (old version deleted, new one added).
   The index is committed every 50 pages and at the end of the job, so
   results show up while a big crawl is still running.
5. Links are filtered (http/https, no binary extensions, same domain if
   asked, not seen before) and queued at depth + 1.

## Imports (Wikipedia and other Wikimedia wikis)

`import.rs` reads Wikimedia's CirrusSearch dumps
(`dumps.wikimedia.org/other/cirrus_search_index/<date>/index_name=<wiki>_content/`):
weekly, plain article text already extracted, bz2-compressed JSON lines in
parts (enwiki: 67 parts, ~42 GB). A wiki name resolves to the newest weekly
folder; a URL or a local file/folder works too.

Parts are streamed over HTTP and decompressed on the fly (pure-Rust bzip2,
nothing written to disk but the index), several parts at once on blocking
threads. Each article becomes one document at its canonical wiki URL. The
index is committed every 5,000 documents; after each commit the job saves
how many lines of each part are in the index, so a resume skips them, and
the storage limits are checked.

## Jobs and checkpoints

Crawls and imports run as jobs (`jobs.rs`). Each job has a JSON file in
`<config dir>/jobs/<id>.json` with its status, the request that started it,
and a checkpoint: the crawl frontier, seen URLs and pages started, or per
import part the lines already indexed. Checkpoints are written after commits
(at most every 20 s) and when the job stops.

* **Daemon stop** (Ctrl-C, SIGTERM): running jobs are stopped, saved as
  `interrupted`, and resumed at the next start (`crawl.resume_on_start`).
  If the daemon is killed, the last checkpoint is used: a crawl may refetch
  a few pages, an import re-reads up to one commit's worth of lines.
* **Storage limit, cancel, failure:** the job keeps its checkpoint and can be
  resumed from the UI or `POST /api/v1/crawl/{id}/resume`.
* **Done:** the checkpoint is dropped; the status stays for history until
  "Clear finished".

## Sitemaps

With `use_sitemaps` (default on), a crawl first reads each seed site's
sitemaps (robots.txt `Sitemap:` lines, else `/sitemap.xml`; sitemap indexes
and gzipped sitemaps followed, up to 20 files and 2 x the per-site budget in URLs) and
queues those URLs at depth 1. This finds pages that no link reaches.

## Schedules

`[[schedules]]` in the config: name, seeds, depth, pages, `every_hours`,
`enabled`. The daemon checks once a minute and starts a schedule's crawl when
it is due and not already running. Last start times live in
`<config dir>/jobs/schedules.json`. Re-crawling a page replaces its old copy.

## Index

Tantivy (Rust's Lucene equivalent) in `<data_dir>/index`, memory-mapped.

| Field | Type | Use |
|---|---|---|
| `url` | string, stored | Unique key: upserts and deletes |
| `domain` | string, stored | `site:` filter, per-domain counts and deletes (`www.` stripped) |
| `title` | text, stored | Searched with boost 2.0 |
| `body` | text, stored | Searched; snippets; `/api/v1/page` (cut at `max_stored_chars`) |
| `crawled_at` | i64, stored + fast | Unix seconds of the last fetch |

Ranking is BM25. Query words are ANDed by default; `"phrases"`, `-exclude`,
`title:word` and `site:example.com` work. Malformed queries never fail:
they are parsed leniently.

## Storage location

`<data_dir>` is resolved in this order:

1. `$SIFT_DATA` (locks the location; the UI and API refuse to move it).
2. `storage.data_dir` in the config file.
3. Platform default: `~/.local/share/sift` on Linux,
   `%APPDATA%\sift\data` on Windows.

Changing it (Storage tab, `POST /api/v1/storage/move`, or `storage.data_dir`
in `PUT /api/v1/settings`) **moves** the index: the daemon commits, closes
the index (waiting for in-flight searches), renames the folder when it is on
the same drive or copies it, syncs and deletes the old copy when it is on
another drive, then reopens it at the new place and saves the config. If
the copy fails, the index reopens at the old location and nothing is lost.
Moves are refused while a crawl runs or when the target already holds an
index.

## Indexing memory

`storage.writer_memory_mb` is the total memory for Tantivy's indexing
buffers. It is split over indexing threads: one per core (up to 8), or more
when a thread would get over Tantivy's per-thread limit of just under 4 GB
(16 GB → at least 4 threads). The split is logged at start and shown in
`/api/v1/stats` (`index.writer`) and the Settings tab. A bigger budget means
fewer, larger segments between commits; crawls commit every 50 pages and
imports every 5,000 articles, so very large values mostly sit unused, and
crawl speed is set by the network and per-site delays, not by this.

## Storage limits

Two settings keep the index from filling a drive (Settings tab, or
`storage.max_index_gb` / `storage.min_free_gb`):

* **Maximum index size** (GB, default 0 = no limit): on-disk size of the index folder.
* **Keep free on the drive** (GB, default 5): free space on the index's drive.

When either is hit, running crawls stop with state `storage_full` (checked
after each commit, every 50 pages, so a crawl can overshoot by up to ~50
pages), new crawls are refused, and `POST /api/v1/documents` returns `507`.
Searching and deleting keep working; delete domains and optimize, or raise
the limit, to continue.

## Configuration

TOML file, `$SIFT_CONFIG` or `~/.config/sift/config.toml`
(`%APPDATA%\sift\config\config.toml` on Windows). Every key is
optional. `sift config` prints the path and the current values.

```toml
[server]
bind = "127.0.0.1"      # loopback only by default
port = 80
default_limit = 10
max_limit = 100
remote_admin = false    # admin API from other machines
source_url = "https://github.com/420noscope-exe/sift"  # where users get the source (AGPL section 13); use your fork if modified

[crawl]
user_agent = "sift/0.1.0 (+personal crawler)"
per_host_delay_ms = 1000
concurrency = 32
request_timeout_secs = 20
max_page_bytes = 5242880
respect_robots = true
default_max_depth = 2
default_max_pages = 500   # pages per site
default_max_total = 0     # cap for a whole crawl; 0 = none
default_same_domain = true

[storage]
# data_dir = "D:\\sift"
writer_memory_mb = 128  # total indexing memory, split over threads (each < 4 GB)
max_stored_chars = 200000
max_index_gb = 0        # stop growing at this size; 0 = no limit
min_free_gb = 5         # stop when the drive has less free space; 0 = off

[[schedules]]
name = "rust blog"
seeds = ["https://blog.rust-lang.org/"]
max_depth = 1
max_pages = 40
every_hours = 24.0
enabled = true
```

Changing `server.*` or `writer_memory_mb` needs a daemon restart; everything
else applies to the next crawl or search.

## Security and secrets

* **No secrets exist.** There are no API keys, accounts or tokens anywhere,
  so nothing sensitive is stored in plain text. If a future feature needs a
  secret, it goes in the OS keyring (Secret Service / Windows Credential
  Manager), never in the config file.
* The server binds to `127.0.0.1` by default. Binding to a LAN address
  exposes **search only**: admin endpoints answer loopback clients unless
  `server.remote_admin = true`.
* Responses carry `X-Content-Type-Options: nosniff` and `X-Frame-Options: DENY`;
  the HTML page escapes all indexed text.

## Port 80

* **Linux:** ports below 1024 need a capability. Once per build:
  `sudo setcap 'cap_net_bind_service=+ep' target/release/sift`, or use
  `--port 8080`. `sift serve` prints this hint when the bind fails.
* **Windows:** port 80 needs no admin rights, but IIS or another
  `http.sys` user may already hold it (`netsh http show servicestate`).

## Planned (not built yet)

* Ranking boosts from Wikipedia's popularity and incoming-link counts.
* Language detection, stemming per language, duplicate-content detection.
* Other dump formats (Kiwix ZIM, documentation sets).
