//! The five pages, the sidebar and the shared pieces they are built from.

use iced::widget::{button, checkbox, column, container, progress_bar, row, rule, scrollable, space, text, text_input};
use iced::{Center, Element, Fill};
use serde_json::Value;
use sift_core::{JobKind, JobState, JobStatus, config};

use crate::theme;
use crate::{App, Field, Message, Tab, human};

/// "1 page", "2 pages".
fn count(n: u64, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") }
}

fn section(title: &str) -> iced::widget::Text<'_> {
    text(title).size(theme::SECTION_TITLE)
}

/// The one plain line that explains a field or a section.
fn help<'a>(s: impl text::IntoFragment<'a>) -> iced::widget::Text<'a> {
    text(s).size(theme::LABEL)
}

/// Compact button text, for cards and headers.
fn compact(s: &str) -> iced::widget::Text<'_> {
    text(s).size(theme::LABEL)
}

/// A field under its label.
fn labelled<'a>(label: &'a str, input: iced::widget::TextInput<'a, Message>) -> iced::widget::Column<'a, Message> {
    column![text(label), input.padding(10)].spacing(6)
}

fn card<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content).padding([8, 12]).width(Fill).style(container::bordered_box).into()
}

/// A page that scrolls as a whole when the window is too small for it.
fn page<'a>(title: &'a str, content: impl Into<Element<'a, Message>>, max_width: f32) -> Element<'a, Message> {
    let col = column![text(title).size(theme::PAGE_TITLE), content.into()].spacing(18).max_width(max_width);
    scrollable(container(col).padding(24).center_x(Fill)).height(Fill).into()
}

impl App {
    pub fn view(&self) -> Element<'_, Message> {
        let body = match self.tab {
            Tab::Index => self.view_index(),
            Tab::Crawl => self.view_crawl(),
            Tab::Schedules => self.view_schedules(),
            Tab::Storage => self.view_storage(),
            Tab::Settings => self.view_settings(),
        };
        let mut pane = column![];
        if let Some(e) = &self.error {
            let banner = row![
                text(e).width(Fill),
                button(compact("Dismiss")).style(theme::banner_button).on_press(Message::DismissError),
            ]
            .spacing(10)
            .align_y(Center);
            pane = pane.push(container(container(banner).padding([8, 14]).style(theme::error_banner)).padding(16));
        }
        pane = pane.push(container(body).height(Fill));
        let status = if self.busy { "Working…" } else { &self.status };
        if !status.is_empty() {
            pane = pane.push(rule::horizontal(1)).push(container(text(status).size(theme::LABEL)).padding([8, 24]));
        }
        row![self.view_sidebar(), rule::vertical(1), pane].into()
    }

    fn view_sidebar(&self) -> Element<'_, Message> {
        let item = |label: &'static str, t: Tab| {
            button(text(label).size(theme::LIST_ITEM)).width(Fill).padding([6, 12]).style(theme::sidebar_item(self.tab == t)).on_press(Message::Tab(t))
        };
        let server = if self.server_up {
            column![
                text("Server running").size(theme::LIST_ITEM).style(text::success),
                text(&self.base).size(theme::CAPTION),
                button(compact("Stop server")).width(Fill).style(button::danger).on_press_maybe((!self.busy).then_some(Message::StopServer)),
            ]
        } else {
            column![
                text("Server stopped").size(theme::LIST_ITEM).style(text::danger),
                button(compact("Start server")).width(Fill).style(button::secondary).on_press_maybe((!self.busy).then_some(Message::StartServer)),
            ]
        }
        .spacing(8);
        let col = column![
            container(text("Sift").size(theme::PAGE_TITLE)).padding([6, 12]),
            item("Index", Tab::Index),
            item("Crawl and import", Tab::Crawl),
            item("Schedules", Tab::Schedules),
            item("Storage", Tab::Storage),
            item("Settings", Tab::Settings),
            space().height(Fill),
            rule::horizontal(1),
            container(server).padding([8, 12]),
        ]
        .spacing(4);
        container(col).width(theme::SIDEBAR).height(Fill).padding(10).style(theme::sidebar).into()
    }

    fn stat(&self, path: &[&str]) -> Option<&Value> {
        let mut v = self.stats.as_ref()?;
        for p in path {
            v = v.get(*p)?;
        }
        Some(v)
    }

    fn view_index(&self) -> Element<'_, Message> {
        if !self.server_up {
            return page("Index", text("Start the server to browse the index."), theme::CONTENT);
        }
        let docs = self.stat(&["index", "documents"]).and_then(Value::as_u64).unwrap_or(0);
        let f = self.domain_filter.to_lowercase();
        let mut list = column![].spacing(4);
        for (d, n) in self.domains.iter().filter(|(d, _)| f.is_empty() || d.contains(&f)).take(500) {
            list = list.push(
                row![
                    text(d).size(theme::LIST_ITEM).width(Fill),
                    text(count(*n, "page")).size(theme::LABEL).width(110),
                    button(compact("Delete")).style(theme::danger_text).on_press_maybe((!self.busy).then(|| Message::DeleteDomain(d.clone()))),
                ]
                .spacing(8)
                .align_y(Center),
            );
        }
        let delete = (!self.delete_url.trim().is_empty() && !self.busy).then_some(Message::DeleteUrlNow);
        let clear = if self.confirm_clear {
            row![
                help("This deletes every document and cannot be undone.").width(Fill),
                button("Keep the index").style(button::text).on_press(Message::KeepIndex),
                button("Delete every document").style(button::danger).on_press(Message::ConfirmClearAll),
            ]
        } else {
            row![space().width(Fill), button("Clear index…").style(button::secondary).on_press(Message::ClearAll)]
        }
        .spacing(8)
        .align_y(Center);
        // The list scrolls on its own here, so the filter and the delete row stay in reach.
        let col = column![
            text("Index").size(theme::PAGE_TITLE),
            text(format!("{} across {}", count(docs, "document"), count(self.domains.len() as u64, "domain"))),
            text_input("Filter domains", &self.domain_filter).padding(10).on_input(Message::DomainFilter),
            container(scrollable(list).spacing(8).width(Fill).height(Fill)).padding([8, 12]).height(Fill).style(container::bordered_box),
            row![
                labelled("Delete one page", text_input("https://example.com/page", &self.delete_url).on_input(Message::DeleteUrl).on_submit(Message::DeleteUrlNow)).width(Fill),
                button("Delete page").padding([10, 10]).style(button::danger).on_press_maybe(delete),
            ]
            .spacing(8)
            .align_y(iced::Bottom),
            clear,
        ]
        .spacing(18)
        .max_width(theme::CONTENT);
        container(col).padding(24).center_x(Fill).into()
    }

    fn view_crawl(&self) -> Element<'_, Message> {
        let can = self.server_up && !self.busy;
        let crawl = column![
            section("Crawl sites"),
            column![
                labelled(
                    "Start from",
                    text_input("https://docs.rs https://doc.rust-lang.org/book/", &self.seeds).on_input(Message::Seeds).on_submit(Message::StartCrawl)
                ),
                help("One or more addresses, separated by spaces or commas."),
            ]
            .spacing(6),
            row![
                labelled("Depth", text_input("2", &self.crawl_depth).on_input(Message::CrawlDepth)),
                labelled("Pages per site", text_input("500", &self.crawl_pages).on_input(Message::CrawlPages)),
                labelled("Pages in total", text_input("No limit", &self.crawl_total).on_input(Message::CrawlTotal)),
                labelled("Delay per site (ms)", text_input("1000", &self.crawl_delay).on_input(Message::CrawlDelay)),
            ]
            .spacing(8),
            row![
                checkbox(self.crawl_same_domain).label("Stay on these domains").on_toggle(Message::CrawlSameDomain),
                checkbox(self.crawl_sitemaps).label("Use sitemaps").on_toggle(Message::CrawlSitemaps),
                space().width(Fill),
                button("Start crawl").on_press_maybe(can.then_some(Message::StartCrawl)),
            ]
            .spacing(16)
            .align_y(Center),
        ]
        .spacing(10);
        let import = column![
            section("Import a Wikipedia dump"),
            row![
                labelled("Wiki", text_input("simplewiki", &self.import_source).on_input(Message::ImportSource).on_submit(Message::StartImport)).width(Fill),
                labelled("Articles", text_input("All", &self.import_max).on_input(Message::ImportMax)).width(110),
            ]
            .spacing(8),
            help("A wiki name downloads its latest dump: simplewiki is about 0.6 GB, enwiki about 42 GB. A dump URL or a local file or folder works too. Set a size limit in Settings before a big one."),
            row![
                checkbox(self.import_intro).label("Import introductions only (about 10x smaller)").on_toggle(Message::ImportIntro),
                space().width(Fill),
                button("Start import")
                    .style(button::secondary)
                    .on_press_maybe((can && !self.import_source.trim().is_empty()).then_some(Message::StartImport)),
            ]
            .spacing(16)
            .align_y(Center),
        ]
        .spacing(10);
        let finished = self.jobs.iter().any(|j| j.state != JobState::Running);
        let mut jobs = column![
            row![
                section("Jobs").width(Fill),
                button(compact("Clear finished")).style(button::secondary).on_press_maybe((self.server_up && finished).then_some(Message::ClearJobs)),
            ]
            .align_y(Center)
        ]
        .spacing(8);
        if self.jobs.is_empty() {
            jobs = jobs.push(text(if self.server_up { "No jobs yet." } else { "Start the server to crawl or import." }));
        }
        for j in &self.jobs {
            jobs = jobs.push(self.job_card(j, can));
        }
        page("Crawl and import", column![crawl, rule::horizontal(1), import, rule::horizontal(1), jobs].spacing(18), theme::CONTENT)
    }

    fn job_card<'a>(&'a self, j: &'a JobStatus, can: bool) -> Element<'a, Message> {
        let state = match j.state {
            JobState::Running => text("Running…"),
            JobState::Done => text("Done").style(text::success),
            JobState::Cancelled => text("Cancelled"),
            JobState::Failed => text("Failed").style(text::danger),
            JobState::StorageFull => text("Stopped at the storage limit").style(text::warning),
            JobState::Interrupted => text("Interrupted").style(text::warning),
        }
        .size(theme::LABEL);
        let (kind, counts) = match j.kind {
            JobKind::Crawl => (
                "Crawl",
                format!(
                    "{} indexed · {} fetched · {} skipped · {} · {} queued · depth {} · {} per site · {} in total",
                    j.indexed,
                    j.fetched,
                    j.skipped,
                    count(j.errors as u64, "error"),
                    j.queued,
                    j.max_depth,
                    j.max_pages_per_site.map(|n| format!("up to {n}")).unwrap_or_else(|| "no limit".into()),
                    if j.max_pages == 0 { "no limit".to_string() } else { format!("up to {}", j.max_pages) },
                ),
            ),
            JobKind::Import => ("Import", format!("{} indexed · {} read · {} skipped · {} · {} parts left", j.indexed, j.fetched, j.skipped, count(j.errors as u64, "error"), j.queued)),
        };
        let seeds = if j.seeds.len() > 3 { format!("{} and {} more", j.seeds[..3].join(" "), j.seeds.len() - 3) } else { j.seeds.join(" ") };
        let mut head = row![text(format!("{kind} {}: {seeds}", j.id)).size(theme::LIST_ITEM).width(Fill), state].spacing(8).align_y(Center);
        if j.state == JobState::Running {
            head = head.push(button(compact("Cancel")).style(button::danger).on_press(Message::Cancel(j.id)));
        } else if j.resumable && j.state.resumable() {
            head = head.push(button(compact("Resume")).style(button::secondary).on_press_maybe(can.then_some(Message::Resume(j.id))));
        }
        let mut info = column![head, text(counts).size(theme::LABEL)].spacing(6);
        if j.state == JobState::Running {
            let speed = match j.kind {
                JobKind::Crawl => {
                    let mut s = format!("{:.0} pages a minute · {} queued · {} ms between requests to a site.", j.per_minute, count(j.sites_queued as u64, "site"), j.delay_ms);
                    // Each site gets one request per delay, so few sites means the delay sets the pace.
                    let conc = self.cfg.crawl.concurrency;
                    if j.sites_queued > 0 && j.sites_queued < conc && j.delay_ms > 0 {
                        let cap = j.sites_queued as f64 * 60_000.0 / j.delay_ms as f64;
                        s += &format!(" That allows about {cap:.0} a minute; lower the delay or add sites to go faster.");
                    } else if j.sites_queued >= conc {
                        s += &format!(" {conc} parallel fetches is the limit; raise it in Settings to go faster.");
                    }
                    s
                }
                JobKind::Import => format!("{:.0} articles a minute", j.per_minute),
            };
            info = info.push(text(speed).size(theme::CAPTION));
        }
        if let Some(p) = j.progress {
            info = info.push(
                row![progress_bar(0.0..=1.0, p as f32).length(Fill).girth(6), text(format!("{:.1}%", p * 100.0)).size(theme::CAPTION)]
                    .spacing(8)
                    .align_y(Center),
            );
        }
        if j.state == JobState::Running {
            if let Some(u) = &j.last_url {
                info = info.push(text(u).size(theme::METER).font(theme::MONO).style(text::secondary));
            }
        }
        if let Some(n) = &j.note {
            info = info.push(text(format!("Ended by a limit: {n}.")).size(theme::CAPTION).style(text::warning));
        }
        if let Some(e) = &j.last_error {
            info = info.push(text(format!("Last error: {e}")).size(theme::CAPTION).style(text::danger));
        }
        card(info)
    }

    fn view_schedules(&self) -> Element<'_, Message> {
        if !self.server_up {
            return page("Schedules", text("Start the server to manage schedules."), theme::CONTENT);
        }
        let can = !self.busy;
        let ready = can && !self.sched_name.trim().is_empty() && !self.sched_seeds.trim().is_empty();
        let form = column![
            section("Crawl sites again on a timer"),
            row![
                labelled("Name", text_input("rust docs", &self.sched_name).on_input(Message::SchedName)).width(200),
                labelled("Start from", text_input("https://docs.rs https://blog.rust-lang.org", &self.sched_seeds).on_input(Message::SchedSeeds)).width(Fill),
            ]
            .spacing(8),
            row![
                labelled("Every (hours)", text_input("24", &self.sched_hours).on_input(Message::SchedHours)),
                labelled("Depth", text_input("2", &self.sched_depth).on_input(Message::SchedDepth)),
                labelled("Pages per site", text_input("500", &self.sched_pages).on_input(Message::SchedPages)),
            ]
            .spacing(8),
            help("The server checks every minute and starts each crawl when it is due, unless that crawl is still running. Saving under an existing name replaces that schedule."),
            row![space().width(Fill), button("Save schedule").on_press_maybe(ready.then_some(Message::SaveSchedule))],
        ]
        .spacing(10);
        let mut list = column![section("Schedules")].spacing(8);
        if self.schedules.is_empty() {
            list = list.push(text("No schedules yet."));
        }
        let when = |t: Option<i64>| -> String {
            let Some(t) = t else { return "never".into() };
            let d = t - sift_core::jobs::now();
            let ago = d < 0;
            let m = d.unsigned_abs() / 60;
            let s = if m < 60 { format!("{m} min") } else if m < 48 * 60 { format!("{:.1} h", m as f64 / 60.0) } else { format!("{:.1} days", m as f64 / 1440.0) };
            if ago { format!("{s} ago") } else { format!("in {s}") }
        };
        for v in &self.schedules {
            let s = &v["schedule"];
            let name = s["name"].as_str().unwrap_or_default().to_string();
            let seeds: Vec<&str> = s["seeds"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
            let next = v["next_run"].as_i64().map(|n| if n <= sift_core::jobs::now() { "due now".to_string() } else { when(Some(n)) }).map(|n| format!("next {n}")).unwrap_or_else(|| "turned off".into());
            let info = column![
                text(format!("{name}: {}", seeds.join(" "))).size(theme::LIST_ITEM),
                text(format!(
                    "Every {} h · depth {} · {} pages per site · last run {} · {next}",
                    s["every_hours"].as_f64().unwrap_or(0.0),
                    s["max_depth"].as_u64().map(|d| d.to_string()).unwrap_or_else(|| "default".into()),
                    s["max_pages"].as_u64().map(|d| d.to_string()).unwrap_or_else(|| "default".into()),
                    when(v["last_run"].as_i64()),
                ))
                .size(theme::LABEL),
            ]
            .spacing(6);
            list = list.push(card(
                row![
                    info.width(Fill),
                    button(compact("Run now")).style(button::secondary).on_press_maybe(can.then(|| Message::RunSchedule(name.clone()))),
                    button(compact("Delete")).style(button::danger).on_press_maybe(can.then(|| Message::DeleteSchedule(name.clone()))),
                ]
                .spacing(8)
                .align_y(Center),
            ));
        }
        page("Schedules", column![form, rule::horizontal(1), list].spacing(18), theme::CONTENT)
    }

    fn view_storage(&self) -> Element<'_, Message> {
        let s = |k: &[&str]| self.stat(k).cloned().unwrap_or(Value::Null);
        let line = |label: &'static str, value: iced::widget::Text<'static>| row![text(label).size(theme::LABEL).width(130), value.width(Fill)].spacing(8).align_y(Center);
        let path = s(&["index", "path"]).as_str().map(str::to_string).unwrap_or_else(|| self.cfg.index_dir().display().to_string());
        let free = s(&["free_bytes"]).as_u64().or_else(|| sift_core::free_bytes(&self.cfg.data_dir()));
        let mut info = column![
            line("Index folder", text(path).size(theme::CAPTION).font(theme::MONO)),
            line("Config file", text(config::config_path().display().to_string()).size(theme::CAPTION).font(theme::MONO)),
            line("Free on that drive", text(free.map(human).unwrap_or_else(|| "Unknown".into())).size(theme::LABEL)),
        ]
        .spacing(8);
        let size = s(&["index", "size_bytes"]).as_u64();
        if self.server_up {
            info = info.push(line(
                "Index size",
                text(format!(
                    "{} · {} · {}",
                    human(size.unwrap_or(0)),
                    count(s(&["index", "documents"]).as_u64().unwrap_or(0), "document"),
                    count(s(&["index", "segments"]).as_u64().unwrap_or(0), "segment")
                ))
                .size(theme::LABEL),
            ));
        }
        let max_gb = self.cfg.storage.max_index_gb;
        let used = size.map(|b| b as f64 / (1024.0 * 1024.0 * 1024.0) / max_gb).filter(|_| max_gb > 0.0);
        let min_free = self.cfg.storage.min_free_gb;
        info = info.push(line(
            "Limits",
            text(match (max_gb > 0.0, used) {
                (true, Some(u)) => format!("Up to {max_gb} GB, {:.0}% used · keep {min_free} GB free", u * 100.0),
                (true, None) => format!("Up to {max_gb} GB · keep {min_free} GB free"),
                (false, _) => format!("No size limit · keep {min_free} GB free"),
            })
            .size(theme::LABEL),
        ));
        if let Some(u) = used {
            info = info.push(progress_bar(0.0..=1.0, u as f32).length(Fill).girth(6));
        }
        if let Some(why) = s(&["storage_limit"]).as_str() {
            info = info.push(text(format!("Crawling is stopped: {why}.")).size(theme::LABEL).style(text::danger));
        }
        let env_locked = s(&["data_dir_from_env"]).as_bool() == Some(true) || std::env::var_os("SIFT_DATA").is_some();
        let running = self.jobs.iter().any(|j| j.state == JobState::Running);
        let mut mv = column![
            section("Move the index"),
            row![
                labelled("New folder", text_input("/mnt/data/sift or D:\\sift", &self.new_dir).on_input(Message::NewDir)).width(Fill),
                button("Move index").padding(10).on_press_maybe((!self.busy && !running && !env_locked).then_some(Message::MoveStorage)),
            ]
            .spacing(8)
            .align_y(iced::Bottom),
            help("Any drive works. The index is copied there, the old copy is removed, and Sift uses the new one from then on. Stop crawls first, and pick a folder that does not already hold an index."),
        ]
        .spacing(10);
        if env_locked {
            mv = mv.push(help("$SIFT_DATA is set and overrides this setting.").style(text::warning));
        }
        let optimize = column![
            section("Optimize"),
            row![
                help("Merges index segments and reclaims the space of deleted pages.").width(Fill),
                button("Optimize").style(button::secondary).on_press_maybe((self.server_up && !self.busy).then_some(Message::Optimize)),
            ]
            .spacing(8)
            .align_y(Center),
        ]
        .spacing(10);
        page("Storage", column![card(info), mv, rule::horizontal(1), optimize].spacing(18), theme::CONTENT)
    }

    fn view_settings(&self) -> Element<'_, Message> {
        let f = &self.form;
        let field = |label: &'static str, value: &str, which: Field| labelled(label, text_input("", value).on_input(move |v| Message::Edit(which.clone(), v)));
        let explained = |label: &'static str, value: &str, which: Field, why: String| field(label, value, which).push(help(why));
        let memory = match f.writer_mb.trim().parse::<usize>() {
            Ok(mb) => {
                let p = sift_core::index::writer_plan(mb.max(16));
                format!("Split over {} indexing threads with {} MB each; one thread holds under 4 GB. Applies after a server restart.", p.threads, p.per_thread_mb)
            }
            Err(_) => "Enter a number of MB.".into(),
        };
        let storage = column![
            section("Storage"),
            explained("Largest index (GB)", &f.max_index_gb, Field::MaxIndexGb, "0 means no limit. Crawls stop and new documents are refused at the limit.".into()),
            explained("Keep free on the drive (GB)", &f.min_free_gb, Field::MinFreeGb, "0 turns this off. Crawls stop when less than this is left.".into()),
            explained("Indexing memory (MB)", &f.writer_mb, Field::WriterMb, memory),
            explained("Stored text per page (characters)", &f.max_chars, Field::MaxChars, "Longer pages are cut to this length.".into()),
        ]
        .spacing(14);
        let server = column![
            section("Server"),
            explained("Address", &f.bind, Field::Bind, "The address the server listens on. 127.0.0.1 keeps it on this machine.".into()),
            explained("Port", &f.port, Field::Port, "Address and port apply after a server restart.".into()),
            field("Results per page", &f.default_limit, Field::DefaultLimit),
            checkbox(f.remote_admin).label("Let other machines use the admin API").on_toggle(Message::RemoteAdmin),
            explained(
                "Source code URL",
                &f.source_url,
                Field::SourceUrl,
                "The search page links here. If you run a modified Sift for other people, AGPL-3.0 asks you to offer them its source.".into()
            ),
        ]
        .spacing(14);
        let crawler = column![
            section("Crawler"),
            explained("User agent", &f.user_agent, Field::UserAgent, "How the crawler names itself to sites.".into()),
            explained("Delay per site (ms)", &f.delay_ms, Field::DelayMs, "The wait between two requests to one site. This sets the crawl speed.".into()),
            field("Parallel fetches", &f.concurrency, Field::Concurrency),
            field("Request timeout (seconds)", &f.timeout, Field::Timeout),
            field("Default depth", &f.depth, Field::Depth),
            field("Default pages per site", &f.pages, Field::Pages),
            checkbox(f.respect_robots).label("Respect robots.txt").on_toggle(Message::Robots),
            checkbox(f.same_domain).label("Keep new crawls on their starting domains").on_toggle(Message::SameDomain),
            checkbox(f.sitemaps).label("Use sitemaps in new crawls").on_toggle(Message::Sitemaps),
            checkbox(f.resume_on_start).label("Resume interrupted jobs when the server starts").on_toggle(Message::ResumeOnStart),
        ]
        .spacing(14);
        let form = page("Settings", column![storage, rule::horizontal(1), server, rule::horizontal(1), crawler].spacing(18), theme::FORM);
        let save = row![space().width(Fill), button("Save settings").on_press_maybe((!self.busy).then_some(Message::Save))].width(Fill);
        column![form, rule::horizontal(1), container(container(save).max_width(theme::FORM)).padding([12, 24]).center_x(Fill)].into()
    }
}
