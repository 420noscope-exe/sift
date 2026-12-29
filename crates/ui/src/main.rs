//! Sift management UI: index, crawling, storage and settings.
//!
//! The UI never touches the index while the daemon runs: it talks to the
//! daemon's loopback admin API. With the daemon stopped, settings and the
//! storage location are edited directly (config file / index move), and the
//! daemon can be started from here as a child process.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iced::{Subscription, Task};
use sift_core::{Config, Engine, JobKind, JobState, JobStatus, config};
use serde_json::{Value, json};

mod theme;
mod view;

fn main() -> iced::Result {
    iced::application(App::new, App::update, App::view)
        .title("Sift")
        .theme(|_: &App| theme::theme())
        .font(theme::SANS_BYTES)
        .font(theme::MONO_BYTES)
        .default_font(theme::SANS)
        .subscription(App::subscription)
        .window_size((1120.0, 800.0))
        .run()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Index,
    Crawl,
    Schedules,
    Storage,
    Settings,
}

/// Editable copy of the settings (text fields hold strings until saved).
#[derive(Debug, Clone, Default)]
struct Form {
    bind: String,
    port: String,
    default_limit: String,
    remote_admin: bool,
    user_agent: String,
    delay_ms: String,
    concurrency: String,
    timeout: String,
    respect_robots: bool,
    depth: String,
    pages: String,
    same_domain: bool,
    sitemaps: bool,
    resume_on_start: bool,
    writer_mb: String,
    max_chars: String,
    max_index_gb: String,
    min_free_gb: String,
    source_url: String,
}

#[derive(Debug, Clone)]
enum Field {
    Bind,
    Port,
    DefaultLimit,
    UserAgent,
    DelayMs,
    Concurrency,
    Timeout,
    Depth,
    Pages,
    WriterMb,
    MaxChars,
    MaxIndexGb,
    MinFreeGb,
    SourceUrl,
}

#[derive(Debug, Clone)]
enum Message {
    Tick,
    Tab(Tab),
    Polled(Option<Value>, Vec<JobStatus>),
    Domains(Vec<(String, u64)>),
    Done(Result<String, String>),
    DismissError,
    StartServer,
    StopServer,
    Stopped(bool),
    // Index
    DomainFilter(String),
    DeleteDomain(String),
    DeleteUrl(String),
    DeleteUrlNow,
    Optimize,
    ClearAll,
    ConfirmClearAll,
    KeepIndex,
    // Crawl
    Seeds(String),
    CrawlDepth(String),
    CrawlPages(String),
    CrawlDelay(String),
    CrawlTotal(String),
    CrawlSameDomain(bool),
    CrawlSitemaps(bool),
    ImportSource(String),
    ImportIntro(bool),
    ImportMax(String),
    StartImport,
    Resume(u64),
    // Schedules
    Schedules(Vec<Value>),
    SchedName(String),
    SchedSeeds(String),
    SchedDepth(String),
    SchedPages(String),
    SchedHours(String),
    SaveSchedule,
    RunSchedule(String),
    DeleteSchedule(String),
    StartCrawl,
    Cancel(u64),
    ClearJobs,
    // Storage
    NewDir(String),
    MoveStorage,
    // Settings
    Edit(Field, String),
    RemoteAdmin(bool),
    Robots(bool),
    SameDomain(bool),
    Sitemaps(bool),
    ResumeOnStart(bool),
    Save,
    Shot(Tab, iced::window::Screenshot),
}

struct App {
    tab: Tab,
    cfg: Config,
    form: Form,
    base: String,
    client: reqwest::Client,
    server_up: bool,
    child: Option<Child>,
    /// Last stderr lines of the server started from here, shown if it exits.
    child_err: Arc<Mutex<Vec<String>>>,
    stats: Option<Value>,
    jobs: Vec<JobStatus>,
    domains: Vec<(String, u64)>,
    domain_filter: String,
    delete_url: String,
    confirm_clear: bool,
    seeds: String,
    crawl_depth: String,
    crawl_pages: String,
    crawl_delay: String,
    crawl_total: String,
    crawl_same_domain: bool,
    crawl_sitemaps: bool,
    import_source: String,
    import_intro: bool,
    import_max: String,
    sched_name: String,
    sched_seeds: String,
    sched_depth: String,
    sched_pages: String,
    sched_hours: String,
    /// From GET /api/v1/schedules.
    schedules: Vec<Value>,
    new_dir: String,
    busy: bool,
    /// The last outcome, at the bottom of the main pane.
    status: String,
    /// The last failure, in a banner until dismissed or the next success.
    error: Option<String>,
    /// $SIFT_UI_SCREENSHOTS: save a PNG of every tab to this folder, then quit.
    shots: Option<(std::path::PathBuf, usize)>,
}

fn form_of(c: &Config) -> Form {
    Form {
        bind: c.server.bind.to_string(),
        port: c.server.port.to_string(),
        default_limit: c.server.default_limit.to_string(),
        remote_admin: c.server.remote_admin,
        user_agent: c.crawl.user_agent.clone(),
        delay_ms: c.crawl.per_host_delay_ms.to_string(),
        concurrency: c.crawl.concurrency.to_string(),
        timeout: c.crawl.request_timeout_secs.to_string(),
        respect_robots: c.crawl.respect_robots,
        depth: c.crawl.default_max_depth.to_string(),
        pages: c.crawl.default_max_pages.to_string(),
        same_domain: c.crawl.default_same_domain,
        sitemaps: c.crawl.use_sitemaps,
        resume_on_start: c.crawl.resume_on_start,
        writer_mb: c.storage.writer_memory_mb.to_string(),
        max_chars: c.storage.max_stored_chars.to_string(),
        max_index_gb: c.storage.max_index_gb.to_string(),
        min_free_gb: c.storage.min_free_gb.to_string(),
        source_url: c.server.source_url.clone(),
    }
}

fn apply_form(c: &Config, f: &Form) -> Result<Config, String> {
    fn p<T: std::str::FromStr>(name: &str, s: &str) -> Result<T, String> {
        s.trim().parse().map_err(|_| format!("{name}: not a valid value: {s:?}"))
    }
    let mut c = c.clone();
    c.server.bind = p("bind address", &f.bind)?;
    c.server.port = p("port", &f.port)?;
    c.server.default_limit = p("results per page", &f.default_limit)?;
    c.server.remote_admin = f.remote_admin;
    c.server.source_url = f.source_url.trim().to_string();
    c.crawl.user_agent = f.user_agent.trim().to_string();
    c.crawl.per_host_delay_ms = p("per-host delay", &f.delay_ms)?;
    c.crawl.concurrency = p("concurrency", &f.concurrency)?;
    c.crawl.request_timeout_secs = p("timeout", &f.timeout)?;
    c.crawl.respect_robots = f.respect_robots;
    c.crawl.default_max_depth = p("default depth", &f.depth)?;
    c.crawl.default_max_pages = p("default pages", &f.pages)?;
    c.crawl.default_same_domain = f.same_domain;
    c.crawl.use_sitemaps = f.sitemaps;
    c.crawl.resume_on_start = f.resume_on_start;
    c.storage.writer_memory_mb = p("writer memory", &f.writer_mb)?;
    c.storage.max_stored_chars = p("stored characters", &f.max_chars)?;
    c.storage.max_index_gb = p("maximum index size", &f.max_index_gb)?;
    c.storage.min_free_gb = p("minimum free space", &f.min_free_gb)?;
    if !(c.storage.max_index_gb >= 0.0 && c.storage.min_free_gb >= 0.0) {
        return Err("storage limits must be 0 or more".into());
    }
    Ok(c)
}

fn base_url(c: &Config) -> String {
    let host = if c.server.bind.is_unspecified() || c.server.bind.is_loopback() { "127.0.0.1".to_string() } else { c.server.bind.to_string() };
    format!("http://{host}:{}", c.server.port)
}

fn human(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", units[i])
}

/// One admin API call; errors carry the API's `error` message.
async fn call(client: reqwest::Client, method: reqwest::Method, url: String, body: Option<Value>) -> Result<Value, String> {
    let mut req = client.request(method, url);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let res = req.send().await.map_err(|e| e.to_string())?;
    let ok = res.status().is_success();
    let v: Value = res.json().await.unwrap_or(Value::Null);
    if ok { Ok(v) } else { Err(v["error"].as_str().unwrap_or("request failed").to_string()) }
}

impl App {
    fn new() -> (Self, Task<Message>) {
        sift_core::init_tls();
        let cfg = Config::load(&config::config_path()).unwrap_or_default();
        let app = Self {
            tab: Tab::Index,
            form: form_of(&cfg),
            base: base_url(&cfg),
            crawl_depth: cfg.crawl.default_max_depth.to_string(),
            crawl_pages: cfg.crawl.default_max_pages.to_string(),
            crawl_delay: cfg.crawl.per_host_delay_ms.to_string(),
            crawl_total: String::new(),
            crawl_same_domain: cfg.crawl.default_same_domain,
            crawl_sitemaps: cfg.crawl.use_sitemaps,
            import_source: String::new(),
            import_intro: false,
            import_max: String::new(),
            sched_name: String::new(),
            sched_seeds: String::new(),
            sched_depth: cfg.crawl.default_max_depth.to_string(),
            sched_pages: cfg.crawl.default_max_pages.to_string(),
            sched_hours: "24".into(),
            schedules: Vec::new(),
            new_dir: cfg.data_dir().display().to_string(),
            cfg,
            client: reqwest::Client::builder().timeout(Duration::from_secs(300)).build().unwrap(),
            server_up: false,
            child: None,
            child_err: Arc::default(),
            stats: None,
            jobs: Vec::new(),
            domains: Vec::new(),
            domain_filter: String::new(),
            delete_url: String::new(),
            confirm_clear: false,
            seeds: String::new(),
            busy: false,
            status: String::new(),
            error: None,
            shots: std::env::var_os("SIFT_UI_SCREENSHOTS").map(|d| (d.into(), 0)),
        };
        let poll = app.poll();
        (app, poll)
    }

    fn subscription(&self) -> Subscription<Message> {
        iced::time::every(Duration::from_secs(if self.shots.is_some() { 1 } else { 2 })).map(|_| Message::Tick)
    }

    /// Screenshot mode, one step per tick: show a tab, then capture it.
    fn screenshot_tick(&mut self) -> Option<Task<Message>> {
        const TABS: [Tab; 5] = [Tab::Index, Tab::Crawl, Tab::Schedules, Tab::Storage, Tab::Settings];
        let (_, n) = self.shots.as_mut()?;
        *n += 1;
        let step = *n;
        if step == 1 && std::env::var_os("SIFT_UI_START").is_some() {
            return Some(self.update(Message::StartServer));
        }
        if step < 6 {
            return None; // let the server start (or fail) and the first poll land
        }
        let i = (step - 6) / 2;
        if i >= TABS.len() {
            return Some(iced::exit());
        }
        let tab = TABS[i];
        if (step - 6) % 2 == 0 {
            return Some(self.update(Message::Tab(tab)));
        }
        Some(iced::window::latest().and_then(iced::window::screenshot).map(move |s| Message::Shot(tab, s)))
    }

    fn poll(&self) -> Task<Message> {
        let (c, base) = (self.client.clone(), self.base.clone());
        Task::perform(
            async move {
                let stats = call(c.clone(), reqwest::Method::GET, format!("{base}/api/v1/stats"), None).await.ok();
                let jobs = match &stats {
                    Some(_) => call(c, reqwest::Method::GET, format!("{base}/api/v1/crawl"), None)
                        .await
                        .ok()
                        .and_then(|v| serde_json::from_value(v["jobs"].clone()).ok())
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                (stats, jobs)
            },
            |(s, j)| Message::Polled(s, j),
        )
    }

    fn load_schedules(&self) -> Task<Message> {
        if !self.server_up {
            return Task::none();
        }
        let (c, base) = (self.client.clone(), self.base.clone());
        Task::perform(
            async move {
                let v = call(c, reqwest::Method::GET, format!("{base}/api/v1/schedules"), None).await.unwrap_or(Value::Null);
                v["schedules"].as_array().cloned().unwrap_or_default()
            },
            Message::Schedules,
        )
    }

    fn load_domains(&self) -> Task<Message> {
        let (c, base) = (self.client.clone(), self.base.clone());
        Task::perform(
            async move {
                let v = call(c, reqwest::Method::GET, format!("{base}/api/v1/domains"), None).await.unwrap_or(Value::Null);
                let mut d: Vec<(String, u64)> = v["domains"]
                    .as_array()
                    .map(|a| a.iter().map(|x| (x["domain"].as_str().unwrap_or_default().to_string(), x["documents"].as_u64().unwrap_or(0))).collect())
                    .unwrap_or_default();
                d.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                d
            },
            Message::Domains,
        )
    }

    fn say(&mut self, status: impl Into<String>) {
        self.status = status.into();
        self.error = None;
    }

    fn fail(&mut self, error: impl Into<String>) {
        self.status.clear();
        self.error = Some(error.into());
    }

    /// Run an admin call and report its outcome in the status line.
    fn admin(&mut self, method: reqwest::Method, path: &str, body: Option<Value>, ok: &'static str) -> Task<Message> {
        if !self.server_up {
            self.fail("The server is stopped. Start it first.");
            return Task::none();
        }
        self.busy = true;
        let (c, url) = (self.client.clone(), format!("{}{path}", self.base));
        Task::perform(async move { call(c, method, url, body).await.map(|_| ok.to_string()) }, Message::Done)
    }

    fn update(&mut self, msg: Message) -> Task<Message> {
        use reqwest::Method;
        match msg {
            Message::Shot(tab, shot) => {
                if let Some((dir, _)) = &self.shots {
                    let path = dir.join(format!("{tab:?}.png").to_lowercase());
                    if let Err(e) = save_png(&path, &shot) {
                        eprintln!("{}: {e}", path.display());
                    }
                }
            }
            Message::Tick => {
                if let Some(t) = self.screenshot_tick() {
                    return Task::batch([t, self.poll()]);
                }
                if let Some(ch) = &mut self.child {
                    if let Ok(Some(code)) = ch.try_wait() {
                        let err = self.child_err.lock().unwrap().join("\n");
                        self.fail(if err.trim().is_empty() { format!("The server exited ({code}).") } else { format!("The server exited ({code}):\n{err}") });
                        self.child = None;
                    }
                }
                return self.poll();
            }
            Message::Polled(stats, jobs) => {
                let was_up = self.server_up;
                self.server_up = stats.is_some();
                self.stats = stats;
                self.jobs = jobs;
                if self.server_up && !was_up {
                    if self.status.starts_with("Starting server") {
                        self.say(format!("Server running at {}.", self.base));
                    }
                    return self.load_domains();
                }
            }
            Message::Domains(d) => self.domains = d,
            Message::Tab(t) => {
                self.tab = t;
                self.confirm_clear = false;
                if t == Tab::Index && self.server_up {
                    return self.load_domains();
                }
                if t == Tab::Schedules && self.server_up {
                    return self.load_schedules();
                }
            }
            Message::Done(r) => {
                self.busy = false;
                match r {
                    Ok(s) => self.say(s),
                    Err(e) => self.fail(format!("That did not work: {e}")),
                }
                self.cfg = Config::load(&config::config_path()).unwrap_or_else(|_| self.cfg.clone());
                self.form = form_of(&self.cfg);
                return Task::batch([self.poll(), self.load_domains(), self.load_schedules()]);
            }
            Message::StartServer => {
                // Use what the Settings tab shows, saving edits that were not saved yet.
                let cfg = match apply_form(&self.cfg, &self.form) {
                    Ok(c) => c,
                    Err(e) => {
                        self.fail(format!("The server did not start. Fix this setting first: {e}"));
                        return Task::none();
                    }
                };
                if cfg != self.cfg {
                    if let Err(e) = cfg.save(&config::config_path()) {
                        self.fail(format!("Could not save the settings: {e:#}"));
                        return Task::none();
                    }
                    self.cfg = cfg;
                }
                self.base = base_url(&self.cfg);
                let exe = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join(if cfg!(windows) { "sift.exe" } else { "sift" })))
                    .filter(|p| p.exists())
                    .unwrap_or_else(|| "sift".into());
                let mut cmd = Command::new(&exe);
                cmd.arg("serve")
                    .arg("--bind")
                    .arg(self.cfg.server.bind.to_string())
                    .arg("--port")
                    .arg(self.cfg.server.port.to_string())
                    .env("SIFT_CONFIG", config::config_path())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console pops up
                }
                match cmd.spawn() {
                    Ok(mut ch) => {
                        let lines = self.child_err.clone();
                        lines.lock().unwrap().clear();
                        if let Some(err) = ch.stderr.take() {
                            std::thread::spawn(move || {
                                for line in BufReader::new(err).lines().map_while(Result::ok) {
                                    let mut l = lines.lock().unwrap();
                                    l.push(strip_ansi(&line));
                                    let n = l.len();
                                    if n > 8 {
                                        l.drain(..n - 8);
                                    }
                                }
                            });
                        }
                        self.child = Some(ch);
                        self.say(format!("Starting server on {}…", self.base));
                    }
                    Err(e) => self.fail(format!("Could not start {}: {e}", exe.display())),
                }
            }
            Message::StopServer => {
                // Graceful: running jobs are checkpointed and resume at the next start.
                self.busy = true;
                self.say("Stopping server (saving running jobs)…");
                let (c, base) = (self.client.clone(), self.base.clone());
                return Task::perform(
                    async move {
                        let asked = call(c.clone(), reqwest::Method::POST, format!("{base}/api/v1/shutdown"), None).await.is_ok();
                        for _ in 0..60 {
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            if c.get(format!("{base}/health")).timeout(Duration::from_secs(1)).send().await.is_err() {
                                return true;
                            }
                        }
                        !asked
                    },
                    Message::Stopped,
                );
            }
            Message::Stopped(down) => {
                self.busy = false;
                if let Some(mut ch) = self.child.take() {
                    if !down || ch.try_wait().ok().flatten().is_none() {
                        // Give it a moment to exit after closing the listener, then force it.
                        std::thread::sleep(Duration::from_millis(300));
                        if ch.try_wait().ok().flatten().is_none() && !down {
                            let _ = ch.kill();
                        }
                    }
                    let _ = ch.wait();
                }
                self.server_up = false;
                if down {
                    self.say("Server stopped. Running jobs will resume when it starts again.");
                } else {
                    self.fail("The server did not stop in time and was killed.");
                }
            }
            Message::DomainFilter(s) => self.domain_filter = s,
            Message::DeleteDomain(d) => {
                let path = format!("/api/v1/documents?domain={}", urlencode(&d));
                // A running crawl of the same site would add its pages straight back.
                let crawling = self.jobs.iter().any(|j| {
                    j.state == JobState::Running
                        && j.kind == JobKind::Crawl
                        && j.seeds.iter().any(|s| sift_core::index::domain_of(s) == d)
                });
                if !self.server_up {
                    self.fail("The server is stopped. Start it first.");
                    return Task::none();
                }
                self.busy = true;
                let (c, url) = (self.client.clone(), format!("{}{path}", self.base));
                return Task::perform(
                    async move {
                        let v = call(c, reqwest::Method::DELETE, url, None).await?;
                        let n = v["deleted"].as_u64().unwrap_or(0);
                        let mut msg = format!("Deleted {n} pages from {d}.");
                        if crawling {
                            msg += " A running crawl of this site will add pages back; cancel it on the Crawl and import page.";
                        }
                        Ok(msg)
                    },
                    Message::Done,
                );
            }
            Message::DeleteUrl(s) => self.delete_url = s,
            Message::DeleteUrlNow => {
                let path = format!("/api/v1/documents?url={}", urlencode(self.delete_url.trim()));
                self.delete_url.clear();
                return self.admin(Method::DELETE, &path, None, "Page deleted.");
            }
            Message::Optimize => return self.admin(Method::POST, "/api/v1/index/optimize", None, "Index optimized."),
            Message::ClearAll => self.confirm_clear = true,
            Message::KeepIndex => self.confirm_clear = false,
            Message::DismissError => self.error = None,
            Message::ConfirmClearAll => {
                self.confirm_clear = false;
                return self.admin(Method::DELETE, "/api/v1/documents?all=true", None, "Index cleared.");
            }
            Message::Seeds(s) => self.seeds = s,
            Message::CrawlDepth(s) => self.crawl_depth = s,
            Message::CrawlPages(s) => self.crawl_pages = s,
            Message::CrawlDelay(s) => self.crawl_delay = s,
            Message::CrawlTotal(s) => self.crawl_total = s,
            Message::CrawlSameDomain(b) => self.crawl_same_domain = b,
            Message::CrawlSitemaps(b) => self.crawl_sitemaps = b,
            Message::ImportSource(s) => self.import_source = s,
            Message::ImportIntro(b) => self.import_intro = b,
            Message::ImportMax(s) => self.import_max = s,
            Message::StartImport => {
                let body = json!({
                    "source": self.import_source.trim(),
                    "mode": if self.import_intro { "intro" } else { "full" },
                    "max_docs": self.import_max.trim().parse::<usize>().ok(),
                });
                return self.admin(Method::POST, "/api/v1/import", Some(body), "Import started.");
            }
            Message::Resume(id) => return self.admin(Method::POST, &format!("/api/v1/crawl/{id}/resume"), None, "Resumed."),
            Message::Schedules(v) => self.schedules = v,
            Message::SchedName(s) => self.sched_name = s,
            Message::SchedSeeds(s) => self.sched_seeds = s,
            Message::SchedDepth(s) => self.sched_depth = s,
            Message::SchedPages(s) => self.sched_pages = s,
            Message::SchedHours(s) => self.sched_hours = s,
            Message::SaveSchedule => {
                let Ok(hours) = self.sched_hours.trim().parse::<f64>() else {
                    self.fail("The schedule was not saved. Enter a number of hours.");
                    return Task::none();
                };
                let seeds: Vec<&str> = self.sched_seeds.split(|c: char| c.is_whitespace() || c == ',').filter(|s| !s.is_empty()).collect();
                let body = json!({
                    "name": self.sched_name.trim(),
                    "seeds": seeds,
                    "max_depth": self.sched_depth.trim().parse::<u32>().ok(),
                    "max_pages": self.sched_pages.trim().parse::<usize>().ok(),
                    "every_hours": hours,
                    "enabled": true,
                });
                return self.admin(Method::POST, "/api/v1/schedules", Some(body), "Schedule saved.");
            }
            Message::RunSchedule(n) => return self.admin(Method::POST, &format!("/api/v1/schedules/{}/run", urlencode(&n)), None, "Crawl started."),
            Message::DeleteSchedule(n) => return self.admin(Method::DELETE, &format!("/api/v1/schedules/{}", urlencode(&n)), None, "Schedule deleted."),
            Message::StartCrawl => {
                let seeds: Vec<&str> = self.seeds.split(|c: char| c.is_whitespace() || c == ',').filter(|s| !s.is_empty()).collect();
                let body = json!({
                    "seeds": seeds,
                    "max_depth": self.crawl_depth.trim().parse::<u32>().ok(),
                    "max_pages_per_site": self.crawl_pages.trim().parse::<usize>().ok(),
                    "same_domain": self.crawl_same_domain,
                    "use_sitemaps": self.crawl_sitemaps,
                    "delay_ms": self.crawl_delay.trim().parse::<u64>().ok(),
                    "max_pages": Some(self.crawl_total.trim().parse::<usize>().unwrap_or(0)),
                });
                return self.admin(Method::POST, "/api/v1/crawl", Some(body), "Crawl started.");
            }
            Message::Cancel(id) => return self.admin(Method::POST, &format!("/api/v1/crawl/{id}/cancel"), None, "Cancelling…"),
            Message::ClearJobs => return self.admin(Method::DELETE, "/api/v1/crawl", None, "Finished crawls cleared."),
            Message::NewDir(s) => self.new_dir = s,
            Message::MoveStorage => {
                let dir = self.new_dir.trim().to_string();
                if dir.is_empty() {
                    self.fail("Enter a folder to move the index to.");
                    return Task::none();
                }
                if self.server_up {
                    return self.admin(Method::POST, "/api/v1/storage/move", Some(json!({ "data_dir": dir })), "Index moved.");
                }
                // Server stopped: move the index directly.
                self.busy = true;
                return Task::perform(
                    async move {
                        let r = Engine::open(config::config_path()).and_then(|e| e.move_storage(std::path::Path::new(&dir)));
                        r.map(|_| "Index moved.".to_string()).map_err(|e| format!("{e:#}"))
                    },
                    Message::Done,
                );
            }
            Message::Edit(f, v) => {
                let s = &mut self.form;
                *match f {
                    Field::Bind => &mut s.bind,
                    Field::Port => &mut s.port,
                    Field::DefaultLimit => &mut s.default_limit,
                    Field::UserAgent => &mut s.user_agent,
                    Field::DelayMs => &mut s.delay_ms,
                    Field::Concurrency => &mut s.concurrency,
                    Field::Timeout => &mut s.timeout,
                    Field::Depth => &mut s.depth,
                    Field::Pages => &mut s.pages,
                    Field::WriterMb => &mut s.writer_mb,
                    Field::MaxChars => &mut s.max_chars,
                    Field::MaxIndexGb => &mut s.max_index_gb,
                    Field::MinFreeGb => &mut s.min_free_gb,
                    Field::SourceUrl => &mut s.source_url,
                } = v;
            }
            Message::RemoteAdmin(b) => self.form.remote_admin = b,
            Message::Robots(b) => self.form.respect_robots = b,
            Message::SameDomain(b) => self.form.same_domain = b,
            Message::Sitemaps(b) => self.form.sitemaps = b,
            Message::ResumeOnStart(b) => self.form.resume_on_start = b,
            Message::Save => {
                let new = match apply_form(&self.cfg, &self.form) {
                    Ok(c) => c,
                    Err(e) => {
                        self.fail(format!("The settings were not saved: {e}"));
                        return Task::none();
                    }
                };
                if self.server_up {
                    self.busy = true;
                    let (c, url) = (self.client.clone(), format!("{}/api/v1/settings", self.base));
                    return Task::perform(
                        async move {
                            let v = call(c, reqwest::Method::PUT, url, Some(serde_json::to_value(&new).unwrap())).await?;
                            Ok(if v["restart_required"].as_bool() == Some(true) { "Settings saved. Restart the server to apply the new address.".into() } else { "Settings saved.".into() })
                        },
                        Message::Done,
                    );
                }
                match new.save(&config::config_path()) {
                    Ok(()) => {
                        self.base = base_url(&new);
                        self.cfg = new;
                        self.say("Settings saved.");
                    }
                    Err(e) => self.fail(format!("Could not save the settings: {e:#}")),
                }
            }
        }
        Task::none()
    }
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn save_png(path: &std::path::Path, shot: &iced::window::Screenshot) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), shot.size.width, shot.size.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().map_err(|e| e.to_string())?;
    w.write_image_data(&shot.rgba).map_err(|e| e.to_string())
}

/// Drop terminal colour codes from a log line.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
