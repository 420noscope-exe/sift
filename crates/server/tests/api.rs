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
}
