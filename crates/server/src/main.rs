//! `lsearch`: the local-search daemon.
//!
//! ```text
//! lsearch serve [--bind ADDR] [--port N]   run the HTTP API (default 127.0.0.1:80)
//! lsearch crawl URL... [--depth N] [--pages N] [--any-domain]
//!                                          one-off crawl into the index, then exit
//! lsearch search QUERY...                  query the index from the shell
//! lsearch config                           print the config path and current settings
//! ```

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result, bail};
use lsearch_core::{Engine, JobSpec, JobState, config};

fn usage() -> ! {
    eprintln!(
        "usage:\n  lsearch serve [--bind ADDR] [--port N]\n  lsearch crawl URL... [--depth N] [--pages N] [--any-domain]\n  lsearch search QUERY...\n  lsearch config"
    );
    std::process::exit(2);
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else { usage() };
    let rest = &args[1..];
    let engine = Engine::open(config::config_path())?;
    match cmd.as_str() {
        "serve" => serve(engine, rest).await,
        "crawl" => crawl(engine, rest).await,
        "search" => {
            let r = engine.index()?.search(&rest.join(" "), 10, 0)?;
            println!("{}", serde_json::to_string_pretty(&r)?);
            Ok(())
        }
        "config" => {
            println!("# {}\n{}", engine.config_path().display(), serde_json::to_string_pretty(&engine.config())?);
            Ok(())
        }
        _ => usage(),
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(|s| s.as_str())
}

async fn serve(engine: std::sync::Arc<Engine>, args: &[String]) -> Result<()> {
    let s = engine.config().server;
    let bind: IpAddr = flag(args, "--bind").map(str::parse).transpose().context("--bind")?.unwrap_or(s.bind);
    let port: u16 = flag(args, "--port").map(str::parse).transpose().context("--port")?.unwrap_or(s.port);
    let addr = SocketAddr::new(bind, port);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && port < 1024 => bail!(
            "cannot bind {addr}: ports below 1024 need privileges.\n  Linux: sudo setcap 'cap_net_bind_service=+ep' {}\n  or use --port 8080",
            std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "lsearch".into())
        ),
        Err(e) => return Err(e).with_context(|| format!("binding {addr}")),
    };
    if !bind.is_loopback() {
        tracing::warn!("listening on {bind}: search is reachable from the network; admin stays loopback-only unless server.remote_admin");
    }
    tracing::info!("local-search on http://{addr}  (index: {})", engine.config().index_dir().display());
    let app = lsearch_server::router(engine.clone()).layer(axum::middleware::from_fn(lsearch_server::security_headers));
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    // Flush anything crawled but not yet committed.
    engine.index()?.commit()?;
    Ok(())
}

async fn crawl(engine: std::sync::Arc<Engine>, args: &[String]) -> Result<()> {
    let mut seeds = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--depth" | "--pages" => i += 2,
            "--any-domain" => i += 1,
            s => {
                seeds.push(s.to_string());
                i += 1;
            }
        }
    }
    let spec = JobSpec {
        seeds,
        max_depth: flag(args, "--depth").map(str::parse).transpose()?,
        max_pages: flag(args, "--pages").map(str::parse).transpose()?,
        same_domain: args.iter().any(|a| a == "--any-domain").then_some(false),
    };
    let job = engine.start_crawl(&spec)?;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let s = engine.job(job.id).unwrap();
        eprintln!("fetched {} indexed {} skipped {} errors {} queued {}", s.fetched, s.indexed, s.skipped, s.errors, s.queued);
        if s.state != JobState::Running {
            if let Some(e) = s.last_error {
                eprintln!("last error: {e}");
            }
            eprintln!("{:?}; index now has {} documents", s.state, engine.index()?.stats()?.documents);
            return Ok(());
        }
    }
}
