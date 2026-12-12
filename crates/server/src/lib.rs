//! HTTP API: public search endpoints plus loopback-only admin endpoints.
//! See docs/API.md for the full reference.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use sift_core::{Config, Engine, ImportSpec, JobSpec, Page, Schedule, SearchResults};
use serde::Deserialize;
use serde_json::{Value, json};

pub type AppState = Arc<Engine>;

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

type ApiResult<T> = Result<T, ApiError>;

pub fn router(engine: AppState) -> Router {
    let admin = Router::new()
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/domains", get(domains))
        .route("/api/v1/documents", post(add_document).delete(delete_documents))
        .route("/api/v1/index/optimize", post(optimize))
        .route("/api/v1/crawl", get(list_jobs).post(start_job).delete(clear_jobs))
        .route("/api/v1/crawl/{id}", get(get_job))
        .route("/api/v1/crawl/{id}/cancel", post(cancel_job))
        .route("/api/v1/crawl/{id}/resume", post(resume_job))
        .route("/api/v1/import", post(start_import))
        .route("/api/v1/schedules", get(list_schedules).post(put_schedule))
        .route("/api/v1/schedules/{name}", axum::routing::delete(delete_schedule))
        .route("/api/v1/schedules/{name}/run", post(run_schedule))
        .route("/api/v1/settings", get(get_settings).put(put_settings))
        .route("/api/v1/storage/move", post(move_storage))
        .route("/api/v1/shutdown", post(shutdown))
        .route_layer(middleware::from_fn_with_state(engine.clone(), admin_guard));
    Router::new()
        .route("/", get(|State(e): State<AppState>| async move { home(&e.config().server.source_url) }))
        .route(
            "/health",
            get(|State(e): State<AppState>| async move {
                let src = e.config().server.source_url;
                Json(json!({
                    "status": "ok",
                    "version": env!("CARGO_PKG_VERSION"),
                    "license": "AGPL-3.0-or-later",
                    "source_url": (!src.is_empty()).then_some(src),
                }))
            }),
        )
        .route("/search", get(searxng_search))
        .route("/api/v1/search", get(search))
        .route("/api/v1/page", get(page))
        .merge(admin)
        .with_state(engine)
}

/// Admin endpoints answer loopback clients only, unless `server.remote_admin`.
async fn admin_guard(State(engine): State<AppState>, req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let local = peer.is_none_or(|p| p.ip().is_loopback());
    if local || engine.config().server.remote_admin {
        next.run(req).await
    } else {
        ApiError(StatusCode::FORBIDDEN, "admin API is only available from this machine".into()).into_response()
    }
}

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

fn run_search(engine: &Engine, q: &str, limit: Option<usize>, offset: usize) -> ApiResult<SearchResults> {
    let q = q.trim();
    if q.is_empty() {
        return Err(bad("missing query parameter q"));
    }
    let s = engine.config().server;
    let limit = limit.unwrap_or(s.default_limit).clamp(1, s.max_limit);
    Ok(engine.index()?.search(q, limit, offset)?)
}

async fn search(State(engine): State<AppState>, Query(p): Query<SearchParams>) -> ApiResult<Json<SearchResults>> {
    let r = tokio::task::spawn_blocking(move || run_search(&engine, p.q.as_deref().unwrap_or(""), p.limit, p.offset.unwrap_or(0)))
        .await
        .map_err(|e| anyhow::anyhow!(e))??;
    Ok(Json(r))
}

#[derive(Deserialize)]
struct SearxParams {
    q: Option<String>,
    format: Option<String>,
    pageno: Option<usize>,
}

/// SearXNG-compatible `/search`: JSON with `format=json`, an HTML page otherwise.
async fn searxng_search(State(engine): State<AppState>, Query(p): Query<SearxParams>) -> ApiResult<Response> {
    let q = p.q.unwrap_or_default();
    let json_out = p.format.as_deref() == Some("json");
    if q.trim().is_empty() && !json_out {
        return Ok(home(&engine.config().server.source_url).into_response());
    }
    let per_page = engine.config().server.default_limit;
    let source_url = engine.config().server.source_url;
    let offset = p.pageno.unwrap_or(1).max(1).saturating_sub(1) * per_page;
    let q2 = q.clone();
    let r = tokio::task::spawn_blocking(move || run_search(&engine, &q2, None, offset)).await.map_err(|e| anyhow::anyhow!(e))??;
    if json_out {
        let results: Vec<Value> = r
            .results
            .iter()
            .map(|h| {
                json!({
                    "url": h.url,
                    "title": h.title,
                    "content": h.snippet,
                    "engine": "local",
                    "engines": ["local"],
                    "category": "general",
                    "score": h.score,
                    "publishedDate": null,
                })
            })
            .collect();
        return Ok(Json(json!({
            "query": r.query,
            "number_of_results": r.total,
            "results": results,
            "answers": [],
            "corrections": [],
            "infoboxes": [],
            "suggestions": [],
            "unresponsive_engines": [],
        }))
        .into_response());
    }
    Ok(Html(results_page(&q, &r) + &footer(&source_url)).into_response())
}

#[derive(Deserialize)]
struct PageParams {
    url: String,
}

async fn page(State(engine): State<AppState>, Query(p): Query<PageParams>) -> ApiResult<Json<Page>> {
    match engine.index()?.get(&p.url)? {
        Some(page) => Ok(Json(page)),
        None => Err(ApiError(StatusCode::NOT_FOUND, format!("{} is not in the index", p.url))),
    }
}

async fn stats(State(engine): State<AppState>) -> ApiResult<Json<Value>> {
    let idx = engine.index()?;
    let cfg = engine.config();
    let jobs = engine.jobs();
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "index": idx.stats()?,
        "domains": idx.domains()?.len(),
        "crawls_running": jobs.iter().filter(|j| j.state == sift_core::JobState::Running).count(),
        "config_path": engine.config_path(),
        "data_dir": cfg.data_dir(),
        "data_dir_from_env": std::env::var_os("SIFT_DATA").is_some(),
        "free_bytes": sift_core::free_bytes(&cfg.data_dir()),
        "max_index_gb": cfg.storage.max_index_gb,
        "min_free_gb": cfg.storage.min_free_gb,
        "storage_limit": sift_core::storage_limit(&idx, &cfg.storage),
    })))
}

async fn domains(State(engine): State<AppState>) -> ApiResult<Json<Value>> {
    let d = engine.index()?.domains()?;
    let list: Vec<Value> = d.into_iter().map(|(domain, documents)| json!({ "domain": domain, "documents": documents })).collect();
    Ok(Json(json!({ "domains": list })))
}

#[derive(Deserialize)]
struct NewDocument {
    url: String,
    title: Option<String>,
    text: String,
}

async fn add_document(State(engine): State<AppState>, Json(d): Json<NewDocument>) -> ApiResult<Json<Value>> {
    if !(d.url.starts_with("http://") || d.url.starts_with("https://") || d.url.starts_with("file://")) {
        return Err(bad("url must be http(s):// or file://"));
    }
    let idx = engine.index()?;
    if let Some(why) = sift_core::storage_limit(&idx, &engine.config().storage) {
        return Err(ApiError(StatusCode::INSUFFICIENT_STORAGE, why));
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(0);
    idx.upsert(&Page { url: d.url.clone(), title: d.title.unwrap_or_default(), text: d.text, crawled_at: now })?;
    idx.commit()?;
    Ok(Json(json!({ "indexed": d.url })))
}

#[derive(Deserialize)]
struct DeleteParams {
    url: Option<String>,
    domain: Option<String>,
    #[serde(default)]
    all: bool,
}

async fn delete_documents(State(engine): State<AppState>, Query(p): Query<DeleteParams>) -> ApiResult<Json<Value>> {
    let idx = engine.index()?;
    let before = idx.stats()?.documents;
    match (p.url, p.domain, p.all) {
        (Some(u), None, false) => idx.delete_url(&u),
        (None, Some(d), false) => idx.delete_domain(&d),
        (None, None, true) => idx.delete_all()?,
        _ => return Err(bad("give exactly one of url=, domain= or all=true")),
    }
    idx.commit()?;
    let after = idx.stats()?.documents;
    Ok(Json(json!({ "deleted": before.saturating_sub(after), "documents": after })))
}

async fn optimize(State(engine): State<AppState>) -> ApiResult<Json<Value>> {
    let idx = engine.index()?;
    let stats = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        idx.optimize()?;
        idx.stats()
    })
    .await
    .map_err(|e| anyhow::anyhow!(e))??;
    Ok(Json(json!({ "index": stats })))
}

async fn list_jobs(State(engine): State<AppState>) -> Json<Value> {
    Json(json!({ "jobs": engine.jobs() }))
}

async fn start_job(State(engine): State<AppState>, Json(spec): Json<JobSpec>) -> ApiResult<(StatusCode, Json<Value>)> {
    let status = engine.start_crawl(&spec).map_err(|e| bad(format!("{e:#}")))?;
    Ok((StatusCode::ACCEPTED, Json(json!(status))))
}

async fn get_job(State(engine): State<AppState>, Path(id): Path<u64>) -> ApiResult<Json<Value>> {
    engine.job(id).map(|j| Json(json!(j))).ok_or(ApiError(StatusCode::NOT_FOUND, format!("no crawl job {id}")))
}

async fn cancel_job(State(engine): State<AppState>, Path(id): Path<u64>) -> ApiResult<Json<Value>> {
    if engine.cancel_job(id) { Ok(Json(json!({ "cancelled": id }))) } else { Err(ApiError(StatusCode::NOT_FOUND, format!("no crawl job {id}"))) }
}

async fn resume_job(State(engine): State<AppState>, Path(id): Path<u64>) -> ApiResult<Json<Value>> {
    let s = engine.resume_job(id).map_err(|e| ApiError(StatusCode::CONFLICT, format!("{e:#}")))?;
    Ok(Json(json!(s)))
}

async fn start_import(State(engine): State<AppState>, Json(spec): Json<ImportSpec>) -> ApiResult<(StatusCode, Json<Value>)> {
    let status = engine.start_import(&spec).map_err(|e| bad(format!("{e:#}")))?;
    Ok((StatusCode::ACCEPTED, Json(json!(status))))
}

fn schedule_list(engine: &Engine) -> Value {
    let runs = engine.schedule_runs();
    let list: Vec<Value> = engine
        .config()
        .schedules
        .iter()
        .map(|s| {
            let last = runs.get(&s.name).copied();
            let next = if s.enabled { Some(last.map_or(0, |l| l + (s.every_hours * 3600.0) as i64)) } else { None };
            json!({ "schedule": s, "last_run": last, "next_run": next })
        })
        .collect();
    json!({ "schedules": list })
}

async fn list_schedules(State(engine): State<AppState>) -> Json<Value> {
    Json(schedule_list(&engine))
}

/// Add a schedule, or replace the one with the same name.
async fn put_schedule(State(engine): State<AppState>, Json(s): Json<Schedule>) -> ApiResult<Json<Value>> {
    if s.name.trim().is_empty() || s.seeds.iter().all(|x| x.trim().is_empty()) || !(s.every_hours > 0.0) {
        return Err(bad("a schedule needs a name, seeds and every_hours > 0"));
    }
    let mut cfg = engine.config();
    cfg.schedules.retain(|x| x.name != s.name);
    cfg.schedules.push(s);
    engine.update_config(cfg)?;
    Ok(Json(schedule_list(&engine)))
}

async fn delete_schedule(State(engine): State<AppState>, Path(name): Path<String>) -> ApiResult<Json<Value>> {
    let mut cfg = engine.config();
    let before = cfg.schedules.len();
    cfg.schedules.retain(|x| x.name != name);
    if cfg.schedules.len() == before {
        return Err(ApiError(StatusCode::NOT_FOUND, format!("no schedule {name:?}")));
    }
    engine.update_config(cfg)?;
    Ok(Json(schedule_list(&engine)))
}

async fn run_schedule(State(engine): State<AppState>, Path(name): Path<String>) -> ApiResult<(StatusCode, Json<Value>)> {
    let s = engine.config().schedules.into_iter().find(|x| x.name == name).ok_or(ApiError(StatusCode::NOT_FOUND, format!("no schedule {name:?}")))?;
    let status = engine.start_crawl(&s.spec()).map_err(|e| bad(format!("{e:#}")))?;
    Ok((StatusCode::ACCEPTED, Json(json!(status))))
}

/// Stop the daemon gracefully: running jobs are saved as interrupted and
/// resume at the next start. Works the same on Linux and Windows.
async fn shutdown(State(engine): State<AppState>) -> Json<Value> {
    engine.stop_requested.notify_one();
    Json(json!({ "stopping": true }))
}

async fn clear_jobs(State(engine): State<AppState>) -> Json<Value> {
    engine.clear_finished_jobs();
    Json(json!({ "jobs": engine.jobs() }))
}

async fn get_settings(State(engine): State<AppState>) -> Json<Config> {
    Json(engine.config())
}

async fn put_settings(State(engine): State<AppState>, Json(cfg): Json<Config>) -> ApiResult<Json<Value>> {
    let update = tokio::task::spawn_blocking(move || {
        let u = engine.update_config(cfg)?;
        anyhow::Ok((u, engine.config()))
    })
    .await
    .map_err(|e| anyhow::anyhow!(e))?
    .map_err(|e| bad(format!("{e:#}")))?;
    Ok(Json(json!({ "settings": update.1, "restart_required": update.0.restart_required, "moved_storage": update.0.moved_storage })))
}

#[derive(Deserialize)]
struct MoveRequest {
    data_dir: PathBuf,
}

async fn move_storage(State(engine): State<AppState>, Json(m): Json<MoveRequest>) -> ApiResult<Json<Value>> {
    let e = engine.clone();
    tokio::task::spawn_blocking(move || e.move_storage(&m.data_dir))
        .await
        .map_err(|e| anyhow::anyhow!(e))?
        .map_err(|e| ApiError(StatusCode::CONFLICT, format!("{e:#}")))?;
    let cfg = engine.config();
    Ok(Json(json!({ "data_dir": cfg.data_dir(), "index_dir": cfg.index_dir() })))
}

// ---- minimal HTML for humans ----

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const STYLE: &str = "body{font:16px system-ui,sans-serif;max-width:760px;margin:2rem auto;padding:0 1rem;color:#222}\
input{font-size:1.1rem;padding:.5rem;width:70%}button{font-size:1.1rem;padding:.5rem 1rem}\
.r{margin:1.4rem 0}.r a{font-size:1.15rem}.u{color:#16752e;font-size:.85rem;word-break:break-all}.s{color:#444}\
@media(prefers-color-scheme:dark){body{background:#111;color:#ddd}.s{color:#aaa}.u{color:#6c6}a{color:#8af}}";

fn form(q: &str) -> String {
    format!("<form action=\"/search\"><input name=\"q\" value=\"{}\" autofocus> <button>Search</button></form>", esc(q))
}

fn home(source_url: &str) -> Html<String> {
    Html(format!("<!doctype html><meta charset=utf-8><title>Sift</title><style>{STYLE}</style><h1>Sift</h1>{}{}", form(""), footer(source_url)))
}

/// License notice, with the source link AGPL-3.0 section 13 asks for when set.
fn footer(source_url: &str) -> String {
    let src = if source_url.is_empty() { String::new() } else { format!(" · <a href=\"{0}\">source code</a>", esc(source_url)) };
    format!("<p class=s style=\"margin-top:3rem;font-size:.8rem\">Sift {} · AGPL-3.0-or-later{src}</p>", env!("CARGO_PKG_VERSION"))
}

fn results_page(q: &str, r: &SearchResults) -> String {
    let mut out = format!(
        "<!doctype html><meta charset=utf-8><title>{} - Sift</title><style>{STYLE}</style>{}<p class=s>{} results ({:.1} ms)</p>",
        esc(q),
        form(q),
        r.total,
        r.took_ms
    );
    for h in &r.results {
        let title = if h.title.is_empty() { &h.url } else { &h.title };
        out += &format!(
            "<div class=r><a href=\"{0}\">{1}</a><div class=u>{0}</div><div class=s>{2}</div></div>",
            esc(&h.url),
            esc(title),
            esc(&h.snippet)
        );
    }
    out
}

/// Add security headers that cost nothing.
pub async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    res
}
