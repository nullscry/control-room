//! The Maintenance page: disk health, cleanup and big caches for each host.

use crate::{AMBER, CYAN, GREEN, GREY, PINK, RED, Run, SKY, WHITE, age, color, dot, heat, page_title, section};
use control_room_core::exec;
use control_room_core::maintenance::{self, Cache, CacheKind, CleanReport, Status};
use control_room_core::probe::Level;
use control_room_core::registry::{Action, CacheSafety, Host, Registry, Risk};
use eframe::egui::{self, RichText};
use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What the page wants the app to run. The app asks first where the risk says so.
pub enum Request {
    Action(usize, Action),
    Run { risk: Risk, title: String, detail: String, run: Run },
}

#[derive(Default, Clone)]
struct HostStatus {
    status: Option<Status>,
    error: Option<String>,
    loading: bool,
    updated: Option<u64>,
}

type Shared = Arc<Mutex<HashMap<String, HostStatus>>>;

pub struct MaintenancePage {
    registry: Arc<Registry>,
    state: Shared,
    wake: Option<Sender<()>>,
    started: bool,
    home: String,
}

const IDLE_POLL: Duration = Duration::from_secs(600);
const SCRUB_POLL: Duration = Duration::from_secs(30);

fn clean_all_text(home: &str) -> Option<String> {
    std::fs::read_to_string(format!("{home}/.local/bin/clean-all")).ok()
}

impl MaintenancePage {
    pub fn new(ctx: &egui::Context, registry: Arc<Registry>) -> Self {
        let home = std::env::var("HOME").unwrap_or_default();
        let state: Shared = Arc::default();
        let (tx, rx) = mpsc::channel::<()>();
        let (hosts, shared, repaint, home_dir) = (registry.hosts.clone(), state.clone(), ctx.clone(), home.clone());
        std::thread::spawn(move || {
            // Nothing runs until the page is first opened.
            if rx.recv().is_err() {
                return;
            }
            loop {
                let mut scrubbing = false;
                for host in &hosts {
                    if let Ok(mut map) = shared.lock() {
                        map.entry(host.id.clone()).or_default().loading = true;
                    }
                    repaint.request_repaint();
                    let script = maintenance::status_script(host, clean_all_text(&home_dir).as_deref());
                    let result = exec::capture(host, &script, Duration::from_secs(60));
                    if let Ok(mut map) = shared.lock() {
                        let entry = map.entry(host.id.clone()).or_default();
                        entry.loading = false;
                        match result {
                            Ok(output) => {
                                let status = maintenance::parse_status(&home_dir, &output);
                                scrubbing |= status.scrub_running();
                                entry.status = Some(status);
                                entry.error = None;
                                entry.updated = Some(exec::unix_now());
                            }
                            Err(error) => entry.error = Some(error),
                        }
                    }
                    repaint.request_repaint();
                }
                match rx.recv_timeout(if scrubbing { SCRUB_POLL } else { IDLE_POLL }) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) => while rx.try_recv().is_ok() {},
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self { registry, state, wake: Some(tx), started: false, home }
    }

    #[cfg(test)]
    pub fn with_status(registry: Arc<Registry>, home: &str, statuses: Vec<(&str, Status)>) -> Self {
        let map = statuses
            .into_iter()
            .map(|(id, status)| {
                (id.to_string(), HostStatus { status: Some(status), updated: Some(exec::unix_now()), ..Default::default() })
            })
            .collect();
        Self { registry, state: Arc::new(Mutex::new(map)), wake: None, started: true, home: home.into() }
    }

    /// Re-reads every host, but only once the page has been opened.
    pub fn refresh(&self) {
        if self.started
            && let Some(tx) = &self.wake
        {
            let _ = tx.send(());
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) -> Vec<Request> {
        if !self.started {
            self.started = true;
            if let Some(tx) = &self.wake {
                let _ = tx.send(());
            }
        }
        let states = self.state.lock().map(|m| m.clone()).unwrap_or_default();
        let mut requests = Vec::new();
        ui.horizontal(|ui| {
            page_title(ui, "Maintenance");
            if states.values().any(|s| s.loading) {
                ui.spinner();
            }
            if ui.button("Refresh").clicked() {
                self.refresh();
            }
        });
        ui.label(
            RichText::new(
                "Disk health is read every 6 hours and btrfs is scrubbed on the 1st of each month. \
                 Cleanup runs only when you press it. Updates stay under Update everything.",
            )
            .color(GREY),
        );
        ui.add_space(6.0);
        let hosts = self.registry.hosts.clone();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (index, host) in hosts.iter().enumerate() {
                let state = states.get(&host.id).cloned().unwrap_or_default();
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    self.host_card(ui, index, host, &state, &mut requests);
                });
                ui.add_space(8.0);
            }
        });
        requests
    }

    fn host_card(&self, ui: &mut egui::Ui, index: usize, host: &Host, state: &HostStatus, out: &mut Vec<Request>) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&host.name).size(19.0).strong().color(SKY));
            if let Some(updated) = state.updated {
                ui.label(RichText::new(format!("checked {} ago", age(exec::unix_now().saturating_sub(updated)))).color(GREY));
            }
        });
        if let Some(error) = &state.error {
            ui.colored_label(RED, format!("Unreachable: {error}"));
        }
        let Some(status) = &state.status else {
            if state.error.is_none() {
                ui.colored_label(GREY, "Checking…");
            }
            return;
        };
        self.health_section(ui, index, host, status, out);
        ui.add_space(6.0);
        self.cleanup_section(ui, index, host, status, out);
        if host.ssh.is_none() {
            ui.add_space(6.0);
            self.cache_section(ui, index, status, out);
        }
    }

    fn root_run(host: &Host, index: usize, title: &str, script: &str) -> Run {
        // Locally, sudo asks for the password in the desktop's askpass dialog.
        Run::Job { host: index, title: title.into(), script: maintenance::as_root(host, script), long: false }
    }

    fn health_section(&self, ui: &mut egui::Ui, index: usize, host: &Host, status: &Status, out: &mut Vec<Request>) {
        section(ui, "Disk health");
        let install = |out: &mut Vec<Request>, verb: &str| {
            let title = format!("{verb} health helper on {}", host.name);
            out.push(Request::Run {
                risk: Risk::Confirm,
                title: title.clone(),
                detail: "Installs /usr/local/libexec/control-room-health and two system timers: disk health every \
                         6 hours, btrfs scrub monthly at idle priority. Needs root once."
                    .into(),
                run: Self::root_run(host, index, &title, &maintenance::install_script()),
            });
        };
        if !status.helper_installed() {
            ui.horizontal_wrapped(|ui| {
                dot(ui, Level::Warn);
                ui.label(RichText::new("Health helper not installed").strong().color(AMBER));
                ui.label(RichText::new("SMART and btrfs errors need root to read, so a small timer collects them.").color(GREY));
                if ui.button(RichText::new("Install helper").color(GREEN)).clicked() {
                    install(out, "Install");
                }
            });
            return;
        }
        if status.helper_outdated() {
            ui.horizontal(|ui| {
                dot(ui, Level::Warn);
                ui.label(RichText::new("This app has a newer health helper").color(AMBER));
                if ui.small_button(RichText::new("Update helper").color(GREEN)).clicked() {
                    install(out, "Update");
                }
            });
        }
        let Some(health) = &status.health else { return };
        let now = exec::unix_now();
        egui::Grid::new(("disks", &host.id)).striped(true).num_columns(5).spacing([14.0, 6.0]).show(ui, |ui| {
            for disk in &health.disks {
                let (level, detail) = disk.verdict();
                ui.horizontal(|ui| {
                    dot(ui, level);
                    ui.label(RichText::new(&disk.model).strong().color(WHITE)).on_hover_text(format!("/dev/{}", disk.name));
                });
                ui.label(RichText::new(disk.kind()).color(CYAN));
                match disk.temp_c {
                    Some(t) => {
                        let (good, bad) = if disk.rotational { (40.0, 55.0) } else { (50.0, 70.0) };
                        ui.label(RichText::new(format!("{t}°C")).color(heat(t as f64, good, bad)))
                    }
                    None => ui.label(RichText::new("–").color(GREY)),
                };
                let mut usage = Vec::new();
                if let Some(w) = disk.wear {
                    usage.push(RichText::new(format!("{w}% worn")).color(heat(w as f64, 50.0, 95.0)));
                }
                if disk.hours_unreliable() {
                    let (h, c) = (disk.hours.unwrap_or(0), disk.power_cycles.unwrap_or(0));
                    let text = format!("hour counter unreliable ({h} h over {c} boots)");
                    usage.push(RichText::new(text).color(GREY).italics());
                } else if let Some(h) = disk.hours {
                    let powered = if h < 48 { format!("{h} hours powered") } else { format!("{} days powered", h / 24) };
                    usage.push(RichText::new(powered).color(GREY));
                }
                ui.horizontal(|ui| {
                    for text in usage {
                        ui.label(text);
                    }
                });
                ui.label(RichText::new(detail).color(color(level)));
                ui.end_row();
            }
        });
        let scrubbing = status.scrub_running();
        for fs in &health.filesystems {
            let (level, detail) = fs.verdict(now);
            ui.horizontal_wrapped(|ui| {
                dot(ui, level);
                ui.label(RichText::new(format!("btrfs {}", fs.mount)).strong().color(WHITE));
                ui.label(RichText::new(detail).color(color(level)));
                if let Some(next) = status.timers.get(maintenance::SCRUB_TIMER).map(|t| short_date(&t.next)).filter(|n| !n.is_empty()) {
                    ui.label(RichText::new(format!("next scrub {next}")).color(GREY));
                }
                if scrubbing {
                    ui.spinner();
                    ui.colored_label(AMBER, "scrubbing…");
                } else if ui.small_button(RichText::new("Scrub now").color(CYAN)).clicked() {
                    out.push(Request::Run {
                        risk: Risk::Confirm,
                        title: format!("Scrub {}", host.name),
                        detail: "Reads every block and checks it against its checksum. A few minutes on an SSD, at idle \
                                 priority. Runs in the background; this page updates when it ends."
                            .into(),
                        run: Run::Job {
                            host: index,
                            title: format!("Scrub {}", host.name),
                            script: maintenance::start_unit_script(host, maintenance::SCRUB_SERVICE, "Scrub started in the background."),
                            long: false,
                        },
                    });
                }
            });
        }
        for note in &health.notes {
            ui.colored_label(AMBER, note);
        }
        ui.horizontal(|ui| {
            let read = age(now.saturating_sub(health.collected));
            ui.label(RichText::new(format!("Health read {read} ago")).color(GREY));
            if ui.small_button("Read again").clicked() {
                out.push(Request::Run {
                    risk: Risk::Safe,
                    title: format!("Read disk health on {}", host.name),
                    detail: String::new(),
                    run: Run::Job {
                        host: index,
                        title: format!("Read disk health on {}", host.name),
                        script: maintenance::start_unit_script(
                            host,
                            "control-room-health.service",
                            "Reading disk health. Press Refresh in a few seconds.",
                        ),
                        long: false,
                    },
                });
            }
            if ui.small_button(RichText::new("Remove helper").color(GREY)).clicked() {
                let title = format!("Remove health helper from {}", host.name);
                out.push(Request::Run {
                    risk: Risk::Confirm,
                    title: title.clone(),
                    detail: "Stops both timers and deletes the helper and its health file. Nothing else changes.".into(),
                    run: Self::root_run(host, index, &title, &maintenance::uninstall_script()),
                });
            }
        });
    }

    fn cleanup_section(&self, ui: &mut egui::Ui, index: usize, host: &Host, status: &Status, out: &mut Vec<Request>) {
        section(ui, "Cleanup");
        if status.clean_missing {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(CYAN, "Optional: put the clean-all script in ~/.local/bin to see what can be freed.");
                ui.hyperlink_to("Get clean-all", "https://github.com/nullscry/control-room/tree/main/contrib");
            });
            return;
        }
        let Some(report) = &status.clean else {
            ui.colored_label(GREY, "clean-all gave no report");
            return;
        };
        let rows = cleanup_rows(report);
        egui::Grid::new(("cleanup", &host.id)).striped(true).num_columns(3).spacing([14.0, 6.0]).show(ui, |ui| {
            for row in &rows {
                ui.horizontal(|ui| {
                    dot(ui, row.level);
                    ui.label(RichText::new(row.name).strong().color(WHITE));
                });
                ui.label(RichText::new(&row.value).strong().color(color(row.level)));
                ui.label(RichText::new(&row.note).color(GREY));
                ui.end_row();
            }
        });
        let free = reclaimable(report);
        let action = self.registry.actions.iter().find(|a| a.host == host.id && a.name == "Clean up").cloned();
        ui.horizontal(|ui| {
            if free > 0 {
                ui.label(RichText::new(format!("About {} can be freed", human(free))).strong().color(PINK));
            } else {
                ui.label(RichText::new("Nothing much to free").color(GREEN));
            }
            match action {
                Some(action) => {
                    if ui.button(RichText::new("Clean up").color(PINK)).on_hover_text(&action.desc).clicked() {
                        out.push(Request::Action(index, action));
                    }
                }
                None => {
                    ui.colored_label(GREY, "no Clean up action for this host in the registry");
                }
            }
        });
    }

    fn cache_section(&self, ui: &mut egui::Ui, index: usize, status: &Status, out: &mut Vec<Request>) {
        section(ui, "Caches");
        if status.caches.is_empty() {
            ui.colored_label(GREEN, "No cache over 50 MB");
            return;
        }
        let notes = &self.registry.caches;
        egui::Grid::new("caches").striped(true).num_columns(4).spacing([14.0, 6.0]).show(ui, |ui| {
            for cache in &status.caches {
                let advice = cache.advice(notes);
                ui.label(RichText::new(cache.label()).strong().color(WHITE)).on_hover_text(&cache.path);
                ui.label(RichText::new(human(cache.bytes)).strong().color(heat(cache.bytes as f64, 200e6, 5e9)));
                let (tag, tint) = match advice.safety {
                    Some(CacheSafety::Safe) => ("safe", GREEN),
                    Some(CacheSafety::Slow) => ("slow to rebuild", AMBER),
                    Some(CacheSafety::Keep) => ("keep", RED),
                    None if cache.kind == CacheKind::Trash => ("your files", PINK),
                    None => ("unknown", GREY),
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tag).strong().color(tint));
                    ui.label(RichText::new(&advice.note).color(if advice.safety.is_some() { WHITE } else { GREY }));
                });
                if advice.safety == Some(CacheSafety::Keep) {
                    ui.label(RichText::new("kept").color(GREY));
                } else {
                    let trash = cache.kind == CacheKind::Trash;
                    let text = if trash { RichText::new("Empty Trash").color(RED) } else { RichText::new("Clear").color(AMBER) };
                    if ui.small_button(text).clicked()
                        && let Some(request) = self.clear_request(index, cache)
                    {
                        out.push(request);
                    }
                }
                ui.end_row();
            }
        });
        ui.colored_label(GREY, "Notes for this machine's own caches go in the registry as [[cache]] entries.");
    }

    fn clear_request(&self, index: usize, cache: &Cache) -> Option<Request> {
        let notes = &self.registry.caches;
        let script = maintenance::clear_cache_script(&self.home, cache, notes)?;
        let trash = cache.kind == CacheKind::Trash;
        let title = if trash { "Empty Trash".to_string() } else { format!("Clear {} cache", cache.label()) };
        let detail = format!("Deletes {} in {}. {}", human(cache.bytes), cache.path, cache.advice(notes).note);
        Some(Request::Run {
            risk: if trash { Risk::Danger } else { Risk::Confirm },
            title: title.clone(),
            detail,
            run: Run::Job { host: index, title, script, long: false },
        })
    }
}

struct Row {
    level: Level,
    name: &'static str,
    value: String,
    note: String,
}

fn cleanup_rows(r: &CleanReport) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(bytes) = r.journal_bytes {
        let cap = r.journal_cap_bytes.unwrap_or(u64::MAX);
        let over = bytes > cap;
        rows.push(Row {
            level: if over { Level::Warn } else { Level::Ok },
            name: "Journal",
            value: human(bytes),
            note: if over { format!("trimmed to {}", human(cap)) } else { format!("under the {} cap", human(cap)) },
        });
    }
    if let Some(bytes) = r.pkg_cache_bytes {
        let ostree = r.pkg_kind.as_deref() == Some("rpm-ostree");
        rows.push(Row {
            level: if bytes > 1 << 30 { Level::Warn } else { Level::Ok },
            name: if ostree { "rpm-ostree cache" } else { "Package cache" },
            value: human(bytes),
            note: if ostree { "temp files and repo metadata".into() } else { "downloaded packages, dnf fetches them again".into() },
        });
    }
    if let (Some(n), Some(limit)) = (r.kernels, r.kernel_limit) {
        rows.push(Row {
            level: if n > limit { Level::Warn } else { Level::Ok },
            name: "Kernels",
            value: format!("{n} installed"),
            note: format!("dnf keeps {limit}, never the running one"),
        });
    }
    if let Some(n) = r.deployments {
        rows.push(Row {
            level: Level::Idle,
            name: "Deployments",
            value: n.to_string(),
            note: "kept: the rollback is the way back from a bad update".into(),
        });
    }
    if let (Some(bytes), Some(n)) = (r.coredump_bytes, r.coredump_count) {
        rows.push(Row {
            level: if bytes > 200 << 20 { Level::Warn } else { Level::Ok },
            name: "Coredumps",
            value: human(bytes),
            note: format!("{n} crash dumps older than a day"),
        });
    }
    if let Some(n) = r.dangling_images {
        rows.push(Row {
            level: if n > 0 { Level::Warn } else { Level::Ok },
            name: "Old image layers",
            value: n.to_string(),
            note: "dangling Podman images left by updates".into(),
        });
    }
    rows.push(Row {
        level: Level::Idle,
        name: "Flatpak runtimes",
        value: "–".into(),
        note: "unused ones are found and removed while cleaning".into(),
    });
    rows
}

/// What clean-all would free, counting only what it actually deletes.
fn reclaimable(r: &CleanReport) -> u64 {
    let journal = match (r.journal_bytes, r.journal_cap_bytes) {
        (Some(bytes), Some(cap)) => bytes.saturating_sub(cap),
        _ => 0,
    };
    journal + r.pkg_cache_bytes.unwrap_or(0) + r.coredump_bytes.unwrap_or(0)
}

pub fn human(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= 1024.0 * MB { format!("{:.1} GB", b / 1024.0 / MB) } else { format!("{:.0} MB", b / MB) }
}

/// "Tue 2026-12-01 03:41:00 +03" becomes "Tue 2026-12-01".
fn short_date(systemd: &str) -> String {
    systemd.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}
