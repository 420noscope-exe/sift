//! `lsearch`: the local-search daemon.
//!
//! ```text
//! lsearch serve [--bind ADDR] [--port N]   run the HTTP API (default 127.0.0.1:80)
//! lsearch crawl URL... [--depth N] [--pages N per site] [--total N] [--any-domain] [--no-sitemaps] [--delay MS]
//!                                          one-off crawl into the index, then exit
//! lsearch import SOURCE [--intro] [--max N] [--parallel N]
//!                                          import a Wikimedia dump (enwiki, simplewiki,
//!                                          a dump URL, or a local file/folder)
//! lsearch search QUERY...                  query the index from the shell
//! lsearch config                           print the config path and current settings
//! ```

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result, bail};
use lsearch_core::{Engine, ImportMode, ImportSpec, JobSpec, JobState, JobStatus, config};

fn usage() -> ! {
    eprintln!(
        "usage:\n  lsearch serve [--bind ADDR] [--port N]\n  lsearch crawl URL... [--depth N] [--pages N per site] [--total N] [--any-domain] [--no-sitemaps] [--delay MS]\n  lsearch import SOURCE [--intro] [--max N] [--parallel N]\n  lsearch search QUERY...\n  lsearch config"
    );
    std::process::exit(2);
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_writer(std::io::stderr).with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr())).with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else { usage() };
    let rest = &args[1..];
    let engine = Engine::open(config::config_path())?;
    match cmd.as_str() {
        "serve" => serve(engine, rest).await,
        "crawl" => crawl(engine, rest).await,
        "import" => {
            let Some(source) = rest.iter().find(|a| !a.starts_with("--") && !is_flag_value(rest, a)) else { usage() };
            let spec = ImportSpec {
                source: source.clone(),
                mode: if rest.iter().any(|a| a == "--intro") { ImportMode::Intro } else { ImportMode::Full },
                max_docs: flag(rest, "--max").map(str::parse).transpose().context("--max")?,
                parallel: flag(rest, "--parallel").map(str::parse).transpose().context("--parallel")?,
            };
            let job = engine.start_import(&spec)?;
            wait(&engine, job).await
        }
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

/// True when `a` is the value of a flag like `--max N`.
fn is_flag_value(args: &[String], a: &String) -> bool {
    args.windows(2).any(|w| std::ptr::eq(&w[1], a) && matches!(w[0].as_str(), "--max" | "--parallel" | "--depth" | "--pages"))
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
    let resumed = engine.resume_interrupted();
    if !resumed.is_empty() {
        tracing::info!("resumed interrupted jobs {resumed:?}");
    }
    // Scheduled re-crawls: check once a minute.
    let sched = engine.clone();
    tokio::spawn(async move {
        loop {
            let started = sched.run_due_schedules();
            if !started.is_empty() {
                tracing::info!("scheduled crawls started: {started:?}");
            }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
    let app = lsearch_server::router(engine.clone()).layer(axum::middleware::from_fn(lsearch_server::security_headers));
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown({
            let e = engine.clone();
            async move {
                tokio::select! {
                    _ = shutdown_signal() => {}
                    _ = e.stop_requested.notified() => {}
                }
            }
        })
        .await?;
    // Stop jobs so they save resumable checkpoints, then flush the index.
    tracing::info!("shutting down: saving running jobs");
    let e = engine.clone();
    tokio::task::spawn_blocking(move || e.shutdown()).await?;
    engine.index()?.commit()?;
    Ok(())
}

/// Ctrl-C, or SIGTERM on Unix (systemd stop).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn crawl(engine: std::sync::Arc<Engine>, args: &[String]) -> Result<()> {
    let mut seeds = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--depth" | "--pages" | "--delay" | "--total" => i += 2,
            "--any-domain" | "--no-sitemaps" => i += 1,
            s => {
                seeds.push(s.to_string());
                i += 1;
            }
        }
    }
    let spec = JobSpec {
        seeds,
        max_depth: flag(args, "--depth").map(str::parse).transpose()?,
        max_pages: flag(args, "--total").map(str::parse).transpose().context("--total")?,
        same_domain: args.iter().any(|a| a == "--any-domain").then_some(false),
        use_sitemaps: args.iter().any(|a| a == "--no-sitemaps").then_some(false),
        delay_ms: flag(args, "--delay").map(str::parse).transpose().context("--delay")?,
        max_pages_per_site: flag(args, "--pages").map(str::parse).transpose().context("--pages")?,
    };
    let job = engine.start_crawl(&spec)?;
    wait(&engine, job).await
}

/// Print progress until a job ends. Ctrl-C stops it resumably.
async fn wait(engine: &std::sync::Arc<Engine>, job: JobStatus) -> Result<()> {
    let e = engine.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("stopping; `lsearch serve` resumes the job when it starts");
            // Saved as interrupted, like a daemon shutdown.
            let _ = tokio::task::spawn_blocking(move || e.shutdown()).await;
        }
    });
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let s = engine.job(job.id).unwrap();
        let pct = s.progress.map(|p| format!(" {:.1}%", p * 100.0)).unwrap_or_default();
        eprintln!("read {} indexed {} skipped {} errors {} queued {}{pct}", s.fetched, s.indexed, s.skipped, s.errors, s.queued);
        if s.state != JobState::Running {
            if let Some(e) = s.last_error {
                eprintln!("last error: {e}");
            }
            eprintln!("{:?}; index now has {} documents", s.state, engine.index()?.stats()?.documents);
            return Ok(());
        }
    }
}
