# local-search architecture

local-search is a self-hosted web search engine. It crawls sites you choose,
keeps a full-text index on your own disk, and answers search queries over
HTTP, so AI harnesses (vkllm first) can search the web with no API keys and
no per-query cost. Linux and Windows are supported; macOS is not a target.

## Components

```
                 ┌──────────────────────────── lsearch (daemon) ───────────────────────────┐
  vkllm / any    │  axum HTTP server  ──►  Engine  ──►  SearchIndex (Tantivy, on disk)     │
  AI harness ───►│   public:  /search, /api/v1/search, /api/v1/page, /health                │
  browser        │   admin:   /api/v1/{stats,domains,documents,crawl,settings,storage/move} │
                 │                      │                         ▲                         │
                 │                      └──► Crawler jobs ────────┘ (upsert + commit)       │
                 │                           (tokio tasks, reqwest, robots.txt)            │
                 └────────────────────────────────▲────────────────────────────────────────┘
                                                  │ loopback admin API (JSON)
                                   lsearch-ui (Iced desktop app)
```

| Crate | Path | Role |
|---|---|---|
| `lsearch-core` | `crates/core` | Config, Tantivy index, HTML extraction, crawler, `Engine` (shared state) |
| `lsearch-server` | `crates/server` | `lsearch` binary: HTTP API (`serve`) plus `crawl`, `search`, `config` CLI commands |
| `lsearch-ui` | `crates/ui` | `lsearch-ui` binary: Iced app for index, crawling, storage, settings |

### Why the UI talks HTTP instead of opening the index

Tantivy allows one writer per index. The daemon owns it, and the UI is just
another client of the admin API. This keeps the UI optional (the daemon runs
headless on a server), and a UI crash never touches the index. When the
daemon is stopped, the UI edits the config file directly and can move the
index itself; it can also start the daemon as a child process.

## Data flow

1. **Crawl job** (`POST /api/v1/crawl` or the Crawl tab): seed URLs, max
   depth, max pages, stay-on-seed-domains.
2. The crawler runs breadth-first. For each host it fetches `robots.txt`
   once (when `respect_robots`), and spaces requests by `per_host_delay_ms`.
   Up to `concurrency` fetches run in parallel across hosts.
3. Each response is checked (HTML only, under `max_page_bytes`, no
   `noindex`), then `extract` pulls the title, readable text (prefers
   `<main>`/`<article>`, drops scripts, nav, footers) and links.
4. The page is **upserted** by URL (old version deleted, new one added).
   The index is committed every 50 pages and at the end of the job, so
   results show up while a big crawl is still running.
5. Links are filtered (http/https, no binary extensions, same domain if
   asked, not seen before) and queued at depth + 1.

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

1. `$LSEARCH_DATA` (locks the location; the UI and API refuse to move it).
2. `storage.data_dir` in the config file.
3. Platform default: `~/.local/share/local-search` on Linux,
   `%APPDATA%\local-search\data` on Windows.

Changing it (Storage tab, `POST /api/v1/storage/move`, or `storage.data_dir`
in `PUT /api/v1/settings`) **moves** the index: the daemon commits, closes
the index (waiting for in-flight searches), renames the folder when it is on
the same drive or copies it, syncs and deletes the old copy when it is on
another drive, then reopens it at the new place and saves the config. If
the copy fails, the index reopens at the old location and nothing is lost.
Moves are refused while a crawl runs or when the target already holds an
index.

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

TOML file, `$LSEARCH_CONFIG` or `~/.config/local-search/config.toml`
(`%APPDATA%\local-search\config\config.toml` on Windows). Every key is
optional. `lsearch config` prints the path and the current values.

```toml
[server]
bind = "127.0.0.1"      # loopback only by default
port = 80
default_limit = 10
max_limit = 100
remote_admin = false    # admin API from other machines

[crawl]
user_agent = "local-search/0.1.0 (+personal crawler)"
per_host_delay_ms = 1000
concurrency = 8
request_timeout_secs = 20
max_page_bytes = 5242880
respect_robots = true
default_max_depth = 2
default_max_pages = 500
default_same_domain = true

[storage]
# data_dir = "D:\\local-search"
writer_memory_mb = 128
max_stored_chars = 200000
max_index_gb = 0        # stop growing at this size; 0 = no limit
min_free_gb = 5         # stop when the drive has less free space; 0 = off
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
  `sudo setcap 'cap_net_bind_service=+ep' target/release/lsearch`, or use
  `--port 8080`. `lsearch serve` prints this hint when the bind fails.
* **Windows:** port 80 needs no admin rights, but IIS or another
  `http.sys` user may already hold it (`netsh http show servicestate`).

## Planned (not built yet)

* Persistent crawl frontier, so a big crawl survives a restart.
* Scheduled re-crawls of seed lists.
* Dump importers (Wikipedia, documentation sets) for breadth without crawling.
* Language detection, stemming per language, duplicate-content detection.
* Sitemap.xml discovery.
