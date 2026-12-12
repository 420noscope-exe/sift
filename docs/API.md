# Sift HTTP API

Base URL: `http://127.0.0.1` (port 80 by default; `server.port` in the config).
All JSON. No authentication: the server is loopback-only by default.

Errors are `{"error": "message"}` with a 4xx/5xx status.

* **Public** endpoints answer any client that can reach the port.
* **Admin** endpoints answer loopback clients only (HTTP 403 otherwise),
  unless `server.remote_admin = true`.

## Using it from an AI harness

The simplest integration is the SearXNG-compatible endpoint, which vkllm,
Open WebUI and most agent frameworks already support:

```
GET http://127.0.0.1/search?q=vulkan+compute&format=json
```

For a tool definition, `GET /api/v1/search` returns cleaner JSON, and
`GET /api/v1/page?url=` returns the full stored text of a result so the model
can read the page without fetching it again.

---

## Public

### `GET /search` (SearXNG-compatible)

| Param | | |
|---|---|---|
| `q` | required | Query |
| `format` | optional | `json` for JSON; anything else returns an HTML results page |
| `pageno` | optional | 1-based page (page size = `server.default_limit`) |

```json
{
  "query": "vulkan compute",
  "number_of_results": 42,
  "results": [
    {"url": "https://…", "title": "…", "content": "snippet…", "engine": "local",
     "engines": ["local"], "category": "general", "score": 7.31, "publishedDate": null}
  ],
  "answers": [], "corrections": [], "infoboxes": [], "suggestions": [], "unresponsive_engines": []
}
```

### `GET /api/v1/search`

| Param | | |
|---|---|---|
| `q` | required | Query. Words are ANDed. Supports `"exact phrase"`, `-exclude`, `title:word`, `site:example.com` (repeatable, ORed) |
| `limit` | optional | Default `server.default_limit` (10), clamped to 1..`server.max_limit` (100) |
| `offset` | optional | Skip this many results (default 0) |

```json
{
  "query": "tantivy site:docs.rs",
  "total": 3,
  "offset": 0,
  "took_ms": 0.42,
  "results": [
    {"url": "https://docs.rs/tantivy", "title": "tantivy - Rust",
     "snippet": "Tantivy is a full-text search engine library…",
     "domain": "docs.rs", "score": 5.12, "crawled_at": 1765203600}
  ]
}
```

`400` when `q` is missing or blank.

### `GET /api/v1/page?url=URL`

Full stored text of one indexed page (exact URL as returned by search).

```json
{"url": "https://…", "title": "…", "text": "line\nline…", "crawled_at": 1765203600}
```

`404` when the URL is not in the index.

### `GET /health`

`{"status": "ok", "version": "0.1.0", "license": "AGPL-3.0-or-later", "source_url": "https://github.com/420noscope-exe/sift"}`

`source_url` is `server.source_url` from the config (the official repository by default; null when set empty).

### `GET /`

HTML search box for humans.

---

## Admin

### `GET /api/v1/stats`

```json
{
  "version": "0.1.0",
  "index": {"documents": 1234, "segments": 4, "size_bytes": 5242880, "path": "/home/u/.local/share/sift/index"},
  "domains": 12,
  "crawls_running": 1,
  "config_path": "/home/u/.config/sift/config.toml",
  "data_dir": "/home/u/.local/share/sift",
  "data_dir_from_env": false,
  "free_bytes": 123456789,
  "max_index_gb": 0,
  "min_free_gb": 5,
  "storage_limit": null
}
```

`storage_limit` is null, or the reason the index may not grow (size limit or
low free space; see ARCHITECTURE.md, "Storage limits").


### `GET /api/v1/domains`

`{"domains": [{"domain": "docs.rs", "documents": 310}, …]}` (counts can include
deleted documents until the index is optimized).

### `POST /api/v1/documents`

Index a document directly (for importers or notes): `{"url": "https://… | file://…", "title": "optional", "text": "…"}`.
Replaces any document with the same URL. Response `{"indexed": url}`.
`507` when a storage limit is reached.

### `DELETE /api/v1/documents?url=URL | ?domain=DOMAIN | ?all=true`

Exactly one selector. Response `{"deleted": 10, "documents": 1224}`.

### `POST /api/v1/index/optimize`

Merge segments and drop deleted documents. Can take a while. Response `{"index": {…stats…}}`.

### Jobs: crawls and imports

Crawls and dump imports are both *jobs*. They share the `/api/v1/crawl`
endpoints for listing, cancelling and resuming.

#### `POST /api/v1/crawl` → `202`

```json
{"seeds": ["https://docs.rs", "example.com"], "max_depth": 2, "max_pages_per_site": 500,
 "max_pages": 0, "delay_ms": null, "same_domain": true, "use_sitemaps": true}
```

Only `seeds` is required (scheme defaults to https); the rest default to the
`crawl.*` settings. With `use_sitemaps`, the URLs in each seed site's sitemaps
(from robots.txt `Sitemap:` lines, else `/sitemap.xml`; indexes and `.gz`
followed) are queued at depth 1. `delay_ms` overrides `crawl.per_host_delay_ms`
for this crawl. `max_pages_per_site` is each site's page budget (default
`crawl.default_max_pages`, 500; 0 = no per-site cap). `max_pages` is an
optional cap for the whole crawl across all sites (default
`crawl.default_max_total`, 0 = none). A crawl needs at least one of them.
Returns the new job.

Speed: each site gets one request per `delay_ms` (or its robots.txt
`Crawl-delay`, if longer), and at most `crawl.concurrency` requests run at
once overall. So a one-site crawl at 1000 ms does ~60 pages/min whatever the
hardware, while 150 sites at 1000 ms reach several thousand pages/min.

#### `POST /api/v1/import` → `202`

```json
{"source": "enwiki", "mode": "full", "max_docs": null, "parallel": null}
```

Imports a Wikimedia CirrusSearch dump (plain article text, no crawling).
`source` is one of:

* a wiki name: `enwiki`, `simplewiki`, `dewiki`, `enwiktionary`, `frwikivoyage`, …
  (the latest weekly dump at dumps.wikimedia.org/other/cirrus_search_index/);
* a dump file URL (`….json.bz2`, `.json.gz`, `.json`) or a folder listing URL;
* a local file or folder on the server's machine.

`mode`: `full` (whole articles, default) or `intro` (first section only,
roughly a tenth of the size). `max_docs` stops after that many articles.
`parallel` sets how many dump parts are read at once (default: half the
cores, 1 to 8). Articles are stored as `https://<lang>.wikipedia.org/wiki/<Title>`,
the same URL a crawl would give, so the two never duplicate. Redirects and
non-article pages are skipped.

Rough sizes: simplewiki 0.6 GB download, ~290,000 articles, ~0.5 GB index
(about 2 minutes on a laptop); enwiki ~42 GB download in 67 parts, ~7 million
articles.

#### A job

```json
{"id": 1, "kind": "crawl", "seeds": ["https://docs.rs/"], "max_depth": 2, "max_pages": 0, "max_pages_per_site": 500, "same_domain": true,
 "state": "running", "fetched": 120, "indexed": 113, "skipped": 4, "errors": 3, "queued": 860,
 "progress": null, "resumable": true,
 "last_url": "https://…", "last_error": "https://…: HTTP 404 Not Found",
 "started_at": 1765203600, "finished_at": null}
```

| Field | Crawl | Import |
|---|---|---|
| `kind` | `crawl` | `import` |
| `seeds` | seed URLs | the source |
| `fetched` | pages fetched | documents read |
| `skipped` | robots-blocked, non-HTML, too large, `noindex` | redirects, non-articles |
| `queued` | URLs waiting | dump parts not finished |
| `progress` | null | share of the download read, 0 to 1 |
| `per_minute` | pages indexed per minute (last minute) | articles per minute |
| `sites_queued` | sites with URLs waiting | 0 |
| `delay_ms` | delay between requests per site | 0 |
| `max_pages_per_site` | per-site budget or null | null |
| `max_pages` | total cap (0 = none) | max articles (0 = all) |
| `note` | which page cap ended a finished crawl, e.g. "3 site(s) reached the 500-page per-site cap" | null |

`state` is `running`, `done`, `cancelled`, `failed`, `storage_full` (stopped
by a storage limit; `last_error` says which) or `interrupted` (the daemon
stopped while it ran). Starting a job while a storage limit is reached
returns `400`.

Jobs are saved, with a checkpoint, in a `jobs` folder next to the config
file, so they survive restarts. `resumable` is true when a checkpoint exists:
every stopped job except one that finished (`done`). Interrupted jobs resume
by themselves when the daemon starts (`crawl.resume_on_start`).

#### `GET /api/v1/crawl`

`{"jobs": [job, …]}`, newest first.

#### `GET /api/v1/crawl/{id}` · `POST /api/v1/crawl/{id}/cancel` · `POST /api/v1/crawl/{id}/resume` · `DELETE /api/v1/crawl`

One job; cancel a job (`{"cancelled": id}`); resume a stopped job from its
checkpoint (returns the job; `409` if it cannot be resumed); forget finished
jobs and delete their checkpoints.

### Schedules

Crawls the daemon repeats on a timer. They are stored in the config file
(`[[schedules]]`). Every minute the daemon starts each enabled schedule that is
due, unless the same crawl is still running.

#### `GET /api/v1/schedules`

```json
{"schedules": [{"schedule": {"name": "rust blog", "seeds": ["https://blog.rust-lang.org/"],
  "max_depth": 1, "max_pages": 40, "same_domain": null, "every_hours": 24.0, "enabled": true},
  "last_run": 1796748722, "next_run": 1796835122}]}
```

#### `POST /api/v1/schedules`

Add a schedule, or replace the one with the same `name` (body: the
`schedule` object above; its `max_pages` is pages per site; `name`, `seeds`, `every_hours` > 0 required). Returns the list.

#### `DELETE /api/v1/schedules/{name}` · `POST /api/v1/schedules/{name}/run`

Delete a schedule (returns the list); start it now (`202`, returns the job).

### Settings

#### `GET /api/v1/settings`

The whole config (see ARCHITECTURE.md, "Configuration").

#### `PUT /api/v1/settings`

Send the whole config back with changes. Saved to the config file.

```json
{"settings": {…}, "restart_required": false, "moved_storage": false}
```

`restart_required` is true when `server.*` or `storage.writer_memory_mb`
changed. If `storage.data_dir` changed, the index is moved first (see below)
and `moved_storage` is true; a failed move returns `400` and saves nothing.

### `POST /api/v1/shutdown`

Stop the daemon gracefully (`{"stopping": true}`): running jobs are saved as
`interrupted` and resume at the next start. Same as Ctrl-C or SIGTERM, and
works on Windows too. The UI's Stop button uses it.

### `POST /api/v1/storage/move`

Move the index to another folder or drive and use it from there:
`{"data_dir": "D:\\sift"}` → `{"data_dir": "…", "index_dir": "…\\index"}`.

`409` when a crawl is running, the target already holds an index, or
`$SIFT_DATA` is set. Searches arriving during the move get a `500`
"index is being moved" error for its duration.
