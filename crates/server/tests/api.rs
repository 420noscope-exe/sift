//! API tests against the router with a temporary index (no network, no port).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn search_admin_and_storage() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let mut cfg = lsearch_core::Config::default();
    cfg.storage.data_dir = Some(tmp.path().join("drive1"));
    cfg.save(&cfg_path).unwrap();
    let engine = lsearch_core::Engine::open(cfg_path).unwrap();
    let app = lsearch_server::router(engine);

    let (s, _) = call(&app, "GET", "/health", None).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(&app, "POST", "/api/v1/documents", Some(json!({"url": "https://a.org/x", "title": "Vulkan compute", "text": "Running LLMs with Vulkan compute shaders."}))).await;
    assert_eq!(s, StatusCode::OK);
    call(&app, "POST", "/api/v1/documents", Some(json!({"url": "https://b.org/y", "title": "Gardening", "text": "Tomatoes like sun."}))).await;

    let (s, r) = call(&app, "GET", "/api/v1/search?q=vulkan", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(r["total"], 1);
    assert_eq!(r["results"][0]["url"], "https://a.org/x");

    let (_, r) = call(&app, "GET", "/search?q=tomatoes&format=json", None).await;
    assert_eq!(r["number_of_results"], 1);
    assert!(r["results"][0]["content"].as_str().unwrap().starts_with("Tomatoes like sun"));

    let (s, _) = call(&app, "GET", "/api/v1/search", None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (_, p) = call(&app, "GET", "/api/v1/page?url=https://b.org/y", None).await;
    assert_eq!(p["title"], "Gardening");

    // Change the storage location through settings: the index moves with it.
    let (_, mut settings) = call(&app, "GET", "/api/v1/settings", None).await;
    settings["storage"]["data_dir"] = json!(tmp.path().join("drive2"));
    let (s, r) = call(&app, "PUT", "/api/v1/settings", Some(settings)).await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["moved_storage"], true);
    let (_, st) = call(&app, "GET", "/api/v1/stats", None).await;
    assert_eq!(st["index"]["documents"], 2);
    assert!(st["index"]["path"].as_str().unwrap().contains("drive2"));

    let (_, d) = call(&app, "DELETE", "/api/v1/documents?domain=a.org", None).await;
    assert_eq!(d["documents"], 1);
    let (s, _) = call(&app, "POST", "/api/v1/crawl", Some(json!({"seeds": []}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // A tiny size limit: no new documents, no new crawls, and stats say why.
    let (_, mut settings) = call(&app, "GET", "/api/v1/settings", None).await;
    settings["storage"]["max_index_gb"] = json!(1e-9);
    call(&app, "PUT", "/api/v1/settings", Some(settings)).await;
    let (s, r) = call(&app, "POST", "/api/v1/documents", Some(json!({"url": "https://c.org/", "text": "more"}))).await;
    assert_eq!(s, StatusCode::INSUFFICIENT_STORAGE, "{r}");
    let (s, r) = call(&app, "POST", "/api/v1/crawl", Some(json!({"seeds": ["https://c.org/"]}))).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(r["error"].as_str().unwrap().contains("limit"));
    let (_, st) = call(&app, "GET", "/api/v1/stats", None).await;
    assert!(st["storage_limit"].as_str().unwrap().contains("index size limit"));
}

/// A crawl stops with `storage_full` once the index passes the size limit,
/// then resumes from its checkpoint; sitemap URLs are queued; schedules run.
#[tokio::test]
async fn crawl_stops_at_size_limit() {
    use axum::extract::Path;
    use axum::response::Html;
    // Local site: 200 pages, each linking to the next three.
    let site = axum::Router::new()
        .route(
            "/sitemap.xml",
            axum::routing::get(|| async { "<urlset><url><loc>/orphan</loc></url><url><loc>ORPHAN</loc></url></urlset>" }),
        )
        .route("/orphan", axum::routing::get(|| async { Html("<title>Orphan</title><p>only in the sitemap zebra</p>") }))
        .route(
        "/p/{n}",
        axum::routing::get(|Path(n): Path<u32>| async move {
            let words = "lorem ipsum dolor sit amet ".repeat(400);
            Html(format!(
                "<html><head><title>Page {n}</title></head><body><p>{words} {n}</p><a href=\"/p/{}\">a</a><a href=\"/p/{}\">b</a><a href=\"/p/{}\">c</a></body></html>",
                n + 1, n + 2, n + 3
            ))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // The sitemap needs absolute URLs: patch them in now that the port is known.
    let site = site.layer(axum::middleware::map_response(move |res: axum::response::Response| async move {
        let (parts, body) = res.into_parts();
        let bytes = http_body_util::BodyExt::collect(body).await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes).replace("<loc>/orphan</loc>", &format!("<loc>http://127.0.0.1:{port}/orphan</loc>"));
        let mut res = axum::response::Response::from_parts(parts, axum::body::Body::from(text));
        res.headers_mut().remove(axum::http::header::CONTENT_LENGTH);
        res
    }));
    tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let mut cfg = lsearch_core::Config::default();
    cfg.storage.data_dir = Some(tmp.path().join("data"));
    cfg.storage.max_index_gb = 10_000.0 / (1024.0 * 1024.0 * 1024.0); // ~10 KB
    cfg.storage.min_free_gb = 0.0;
    cfg.crawl.per_host_delay_ms = 0;
    cfg.crawl.respect_robots = false;
    cfg.save(&cfg_path).unwrap();
    let engine = lsearch_core::Engine::open(cfg_path).unwrap();
    let job = engine
        .start_crawl(&lsearch_core::JobSpec { seeds: vec![format!("http://127.0.0.1:{port}/p/0")], max_depth: Some(100), max_pages: Some(120), ..Default::default() })
        .unwrap();
    let wait = |id: u64| {
        let engine = engine.clone();
        async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                let s = engine.job(id).unwrap();
                if s.state != lsearch_core::JobState::Running {
                    return s;
                }
            }
        }
    };
    let status = wait(job.id).await;
    assert_eq!(status.state, lsearch_core::JobState::StorageFull, "{status:?}");
    assert!(status.indexed >= 50 && status.indexed < 120, "{status:?}");
    assert!(status.resumable);
    assert!(status.last_error.unwrap().contains("index size limit"));

    // Raise the limit and resume: it finishes the same 120-page budget.
    let mut c = engine.config();
    c.storage.max_index_gb = 0.0;
    engine.update_config(c).unwrap();
    engine.resume_job(job.id).unwrap();
    let status = wait(job.id).await;
    assert_eq!(status.state, lsearch_core::JobState::Done, "{status:?}");
    let docs = engine.index().unwrap().stats().unwrap().documents;
    assert!((118..=121).contains(&docs), "{docs} documents, {status:?}");
    // The sitemap-only page was found.
    assert_eq!(engine.index().unwrap().search("zebra", 10, 0).unwrap().total, 1);

    // A due schedule starts a crawl once, not twice.
    let mut c = engine.config();
    c.schedules.push(lsearch_core::Schedule {
        name: "site".into(),
        seeds: vec![format!("http://127.0.0.1:{port}/p/0")],
        max_depth: Some(0),
        max_pages: Some(1),
        same_domain: None,
        every_hours: 24.0,
        enabled: true,
    });
    engine.update_config(c).unwrap();
    assert_eq!(engine.run_due_schedules(), ["site"]);
    assert!(engine.run_due_schedules().is_empty());
}

/// Many sites in one crawl: each gets its own page budget (the per-site cap),
/// not a share of one total, and the job says which cap ended it.
#[tokio::test]
async fn multi_site_crawl_gives_each_site_its_budget() {
    use axum::extract::Path;
    use axum::response::Html;
    let site = axum::Router::new().route(
        "/p/{n}",
        axum::routing::get(|Path(n): Path<u32>| async move {
            Html(format!("<title>P{n}</title><p>text {n}</p><a href=\"/p/{}\">a</a><a href=\"/p/{}\">b</a>", n * 2 + 1, n * 2 + 2))
        }),
    );
    // 0.0.0.0 so 127.0.0.2, .3, … reach it as different sites.
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });

    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let mut cfg = lsearch_core::Config::default();
    cfg.storage.data_dir = Some(tmp.path().join("data"));
    cfg.storage.min_free_gb = 0.0;
    cfg.crawl.per_host_delay_ms = 0;
    cfg.crawl.respect_robots = false;
    cfg.crawl.use_sitemaps = false;
    cfg.crawl.default_max_pages = 12; // per site
    cfg.save(&cfg_path).unwrap();
    let engine = lsearch_core::Engine::open(cfg_path).unwrap();
    let seeds: Vec<String> = (2..12).map(|i| format!("http://127.0.0.{i}:{port}/p/0")).collect();
    let job = engine.start_crawl(&lsearch_core::JobSpec { seeds, max_depth: Some(10), ..Default::default() }).unwrap();
    assert_eq!(job.max_pages, 0, "no total cap by default");
    assert_eq!(job.max_pages_per_site, Some(12));
    let s = loop {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let s = engine.job(job.id).unwrap();
        if s.state != lsearch_core::JobState::Running {
            break s;
        }
    };
    assert_eq!(s.state, lsearch_core::JobState::Done, "{s:?}");
    assert_eq!(s.indexed, 120, "10 sites x 12 pages: {s:?}");
    let domains = engine.index().unwrap().domains().unwrap();
    assert_eq!(domains.len(), 10);
    assert!(domains.values().all(|n| *n == 12), "{domains:?}");
    assert!(s.note.unwrap().contains("10 site(s) reached the 12-page per-site cap"));

    // A total cap still applies when given, and the note says so.
    let seeds: Vec<String> = (20..25).map(|i| format!("http://127.0.0.{i}:{port}/p/0")).collect();
    let job = engine.start_crawl(&lsearch_core::JobSpec { seeds, max_depth: Some(10), max_pages: Some(20), ..Default::default() }).unwrap();
    let s = loop {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let s = engine.job(job.id).unwrap();
        if s.state != lsearch_core::JobState::Running {
            break s;
        }
    };
    assert_eq!(s.indexed, 20, "{s:?}");
    assert!(s.note.unwrap().contains("total cap of 20"));
}
