# local-search

A self-hosted search engine in Rust: crawl the sites you care about, keep the
index on your own drives, and serve search over HTTP on port 80 so AI
harnesses (vkllm first) can search with no API keys and no per-query cost.
Linux and Windows.

* `lsearch`: the daemon (HTTP API) and a small CLI.
* `lsearch-ui`: an Iced desktop app to manage the index, crawls, Wikipedia
  imports, scheduled re-crawls, storage location and limits, and settings.
  It is not a search UI; search over HTTP.

Docs: [architecture](docs/ARCHITECTURE.md) · [HTTP API](docs/API.md)

## Build

```bash
cargo build --release
```

Binaries: `target/release/lsearch` and `target/release/lsearch-ui`
(`.exe` on Windows). Keep them in the same folder so the UI can start the
daemon.

## Run

```bash
# Linux, once per build: allow port 80 without root
sudo setcap 'cap_net_bind_service=+ep' target/release/lsearch
target/release/lsearch serve            # or: lsearch serve --port 8080
target/release/lsearch-ui               # manage it (or press "Start server" in the UI)
```

Crawl, import and search from the shell:

```bash
lsearch crawl https://docs.rs/tantivy --depth 1 --pages 50   # --pages is per site; --total caps the whole crawl
lsearch import simplewiki          # ~290k articles, ~0.5 GB index, ~2 min
lsearch import enwiki --intro      # all of English Wikipedia, first sections only
curl 'http://127.0.0.1/search?q=tantivy+query&format=json'
```

Ctrl-C stops a CLI job; the daemon resumes it later (or press Resume in the UI).

The CLI `crawl`, `import` and `search` commands open the index themselves, so run them
while the daemon is stopped; with the daemon running, use the API or the UI.

## Point vkllm (or any harness) at it

Use it as a SearXNG instance: `http://127.0.0.1/search?q=<query>&format=json`.
Or the native API: `GET /api/v1/search?q=…&limit=10`, then
`GET /api/v1/page?url=…` to read a whole result.

## Crawling Rust docs (docs.rs)

Crawl each crate on its own, starting from its `all.html` page:

| Setting | Value |
|---|---|
| Seed | `https://docs.rs/<crate>/latest/<crate>/all.html` |
| Depth | 1 |
| Use sitemaps | off |
| Pages per site | ~1500 (raise it for very large crates) |

Use the crate's library name in the path; it differs from the crate name when
the name has dashes (`docs.rs/wgpu-core/latest/wgpu_core/all.html`). Tested
with iced and ash.

```bash
lsearch crawl https://docs.rs/iced/latest/iced/all.html --depth 1 --pages 1500 --no-sitemaps
lsearch crawl https://docs.rs/ash/latest/ash/all.html --depth 1 --pages 1500 --no-sitemaps
```

Why each setting:

* **`all.html`** links every item in the crate (iced: 1,113 pages, all under
  `/iced/latest/`), so depth 1 reaches the whole current API.
* **Depth 1** stops there. At depth 2 the crawl also follows the crate
  page's version list, source views and dependency crates.
* **Sitemaps off**, because docs.rs has no sitemap in its robots.txt, so the
  crawler falls back to `docs.rs/sitemap.xml`. That file lists every crate on
  docs.rs and would queue thousands of unrelated crates.
* **Keep docs.rs out of batch crawls** that have sitemaps on, for the same reason.

Crawls are breadth-first per site, so a lower page cap keeps the pages
closest to the seed. It is no substitute for the settings above.

## Files

| What | Linux | Windows |
|---|---|---|
| Config | `~/.config/local-search/config.toml` | `%APPDATA%\local-search\config\config.toml` |
| Index (default) | `~/.local/share/local-search/index` | `%APPDATA%\local-search\data\index` |

Move the index to another drive from the UI's Storage tab (or
`POST /api/v1/storage/move`). `$LSEARCH_CONFIG` and `$LSEARCH_DATA` override
both paths. There are no API keys or other secrets anywhere.
