# local-search HTTP API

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

`{"status": "ok", "version": "0.1.0"}`

### `GET /`

HTML search box for humans.

---

## Admin

### `GET /api/v1/stats`

```json
{
  "version": "0.1.0",
  "index": {"documents": 1234, "segments": 4, "size_bytes": 5242880, "path": "/home/u/.local/share/local-search/index"},
  "domains": 12,
  "crawls_running": 1,
  "config_path": "/home/u/.config/local-search/config.toml",
  "data_dir": "/home/u/.local/share/local-search",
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

### Crawling

#### `POST /api/v1/crawl` → `202`

```json
{"seeds": ["https://docs.rs", "example.com"], "max_depth": 2, "max_pages": 500, "same_domain": true}
```

Only `seeds` is required (scheme defaults to https); the rest default to the
`crawl.default_*` settings. Returns the new job.

A job:

```json
{"id": 1, "seeds": ["https://docs.rs/"], "max_depth": 2, "max_pages": 500, "same_domain": true,
 "state": "running", "fetched": 120, "indexed": 113, "skipped": 4, "errors": 3, "queued": 860,
 "last_url": "https://…", "last_error": "https://…: HTTP 404 Not Found",
 "started_at": 1765203600, "finished_at": null}
```

`state` is `running`, `done`, `cancelled`, `failed` or `storage_full` (stopped
by a storage limit; `last_error` says which). Starting a crawl while a limit is
reached returns `400`. `skipped` counts pages
blocked by robots.txt, non-HTML, too large, or `noindex`.

#### `GET /api/v1/crawl`

`{"jobs": [job, …]}`, newest first. Jobs are kept in memory until cleared or restart.

#### `GET /api/v1/crawl/{id}` · `POST /api/v1/crawl/{id}/cancel` · `DELETE /api/v1/crawl`

One job; cancel a job (`{"cancelled": id}`); forget finished jobs.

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

### `POST /api/v1/storage/move`

Move the index to another folder or drive and use it from there:
`{"data_dir": "D:\\local-search"}` → `{"data_dir": "…", "index_dir": "…\\index"}`.

`409` when a crawl is running, the target already holds an index, or
`$LSEARCH_DATA` is set. Searches arriving during the move get a `500`
"index is being moved" error for its duration.
