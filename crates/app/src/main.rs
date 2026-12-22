mod hardware_page;
mod maintenance_page;
mod network_page;
mod syncthing_page;

use control_room_core::exec::{self, JobStatus, Jobs};
use control_room_core::network;
use control_room_core::probe::{self, Level, Snapshot};
use control_room_core::registry::{Action, Host, Registry, Risk, Scope, Service};
use control_room_core::scripts::{self, Script};
use control_room_core::settings::{self, Settings};
use eframe::egui::{self, Color32, RichText};
use hardware_page::HardwarePage;
use maintenance_page::{MaintenancePage, Request};
use network_page::NetworkPage;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use syncthing_page::SyncthingPage;

const GREEN: Color32 = Color32::from_rgb(76, 201, 128);
const AMBER: Color32 = Color32::from_rgb(240, 180, 60);
const RED: Color32 = Color32::from_rgb(240, 90, 90);
const GREY: Color32 = Color32::from_rgb(125, 130, 140);
const WHITE: Color32 = Color32::from_rgb(238, 240, 245);
const SKY: Color32 = Color32::from_rgb(90, 180, 255);
const VIOLET: Color32 = Color32::from_rgb(180, 140, 255);
const PINK: Color32 = Color32::from_rgb(255, 130, 200);
const CYAN: Color32 = Color32::from_rgb(80, 220, 230);
const PERIWINKLE: Color32 = Color32::from_rgb(140, 160, 255);

fn color(level: Level) -> Color32 {
    match level {
        Level::Ok => GREEN,
        Level::Idle => GREY,
        Level::Warn => AMBER,
        Level::Bad => RED,
    }
}

/// Green at or below `good`, through amber, to red at or above `bad`.
fn heat(value: f64, good: f64, bad: f64) -> Color32 {
    let t = ((value - good) / (bad - good)).clamp(0.0, 1.0) as f32;
    let mix = |a: u8, b: u8, f: f32| (a as f32 + (b as f32 - a as f32) * f).round() as u8;
    let (from, to, f) = if t < 0.5 { (GREEN, AMBER, t * 2.0) } else { (AMBER, RED, (t - 0.5) * 2.0) };
    Color32::from_rgb(mix(from.r(), to.r(), f), mix(from.g(), to.g(), f), mix(from.b(), to.b(), f))
}

fn section_color(name: &str) -> Color32 {
    match name {
        "Checks" | "Network" | "Disk health" => CYAN,
        "Actions" | "Gaming" | "Cleanup" => PINK,
        "Downloads" | "AI" => SKY,
        "Home" | "Media" | "Caches" => VIOLET,
        "Scheduled" | "System" => PERIWINKLE,
        _ => SKY,
    }
}

fn section(ui: &mut egui::Ui, name: &str) {
    let tint = section_color(name);
    ui.add_space(4.0);
    ui.label(RichText::new(name).size(17.0).strong().color(tint));
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 2.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 1.0, tint.gamma_multiply(0.45));
    ui.add_space(3.0);
}

fn page_title(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).size(25.0).strong().color(SKY));
}

fn metric(ui: &mut egui::Ui, name: &str, value: String, rest: String, tint: Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new(name).color(CYAN));
        ui.label(RichText::new(value).strong().color(tint));
        if !rest.is_empty() {
            ui.label(RichText::new(rest).color(GREY));
        }
    });
}

/// Path of the font fontconfig picks for `name`, only if it really is that family.
fn system_font(name: &str) -> Option<Vec<u8>> {
    let out = std::process::Command::new("fc-match").args(["-f", "%{family}\n%{file}", name]).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let (family, file) = text.split_once('\n')?;
    family.split(',').any(|f| f.trim() == name).then(|| std::fs::read(file.trim()).ok()).flatten()
}

/// kitty's font for monospace text, and DejaVu Sans as a fallback for the
/// symbols scripts print (✓ ⚠ ⟳ →) that egui's bundled fonts lack.
/// Missing fonts just keep egui's defaults.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(data) = system_font("Cousine Nerd Font") {
        fonts.font_data.insert("kitty".into(), Arc::new(egui::FontData::from_owned(data)));
        fonts.families.entry(egui::FontFamily::Monospace).or_default().insert(0, "kitty".into());
    }
    if let Some(data) = system_font("DejaVu Sans") {
        fonts.font_data.insert("symbols".into(), Arc::new(egui::FontData::from_owned(data)));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push("symbols".into());
        }
    }
    ctx.set_fonts(fonts);
}

fn dot(ui: &mut egui::Ui, level: Level) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color(level));
}

#[derive(Default, Clone)]
struct HostState {
    snapshot: Option<Snapshot>,
    error: Option<String>,
    updated: Option<Instant>,
}

type States = Arc<Mutex<HashMap<String, HostState>>>;

/// Host id, scope and unit of a problem whose logs can be opened.
type LogKey = (String, Scope, String);

#[derive(Default, Clone)]
struct FailureLog {
    loading: bool,
    lines: Vec<String>,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Overview,
    Host(usize),
    Network,
    Syncthing,
    Maintenance,
    Hardware,
    Scripts,
    Activity,
    Options,
}

enum Run {
    Job { host: usize, title: String, script: String, long: bool },
    Terminal { script: String },
    ClearHistory,
}

struct Pending {
    title: String,
    detail: String,
    danger: bool,
    run: Run,
}

struct ControlRoom {
    registry: Arc<Registry>,
    states: States,
    wake: Vec<Sender<()>>,
    jobs: Jobs,
    settings: Settings,
    shared_settings: Arc<Mutex<Settings>>,
    settings_dirty: bool,
    running_jobs: usize,
    page: Page,
    pending: Option<Pending>,
    scripts: Vec<Script>,
    script_args: HashMap<String, String>,
    filter: String,
    selected_job: Option<u64>,
    dock_job: Option<u64>,
    /// Set when the window was asked to close while jobs still run.
    close_asked: bool,
    allow_close: bool,
    notice: Option<String>,
    network: NetworkPage,
    syncthing: SyncthingPage,
    maintenance: MaintenancePage,
    hardware: HardwarePage,
    failure_logs: Arc<Mutex<HashMap<LogKey, FailureLog>>>,
    open_logs: HashSet<LogKey>,
    logo: Option<egui::TextureHandle>,
}

fn logo_data() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../../../art/logo.png")).expect("logo.png is part of the build")
}

/// Shows the logo at this width, loading it the first time.
fn logo(ui: &mut egui::Ui, slot: &mut Option<egui::TextureHandle>, width: f32) {
    let texture = slot.get_or_insert_with(|| {
        let data = logo_data();
        let full = egui::ColorImage::from_rgba_unmultiplied([data.width as usize, data.height as usize], &data.rgba);
        // Averaged down first: drawn this small, the full picture looks jagged.
        const STEP: usize = 5;
        let [w, h] = [full.width() / STEP, full.height() / STEP];
        let average = |x: usize, y: usize| {
            let mut sum = [0u32; 4];
            for (dx, dy) in (0..STEP * STEP).map(|i| (i % STEP, i / STEP)) {
                let pixel = full[(x * STEP + dx, y * STEP + dy)].to_array();
                sum.iter_mut().zip(pixel).for_each(|(s, c)| *s += u32::from(c));
            }
            let [r, g, b, a] = sum.map(|s| (s / (STEP * STEP) as u32) as u8);
            Color32::from_rgba_premultiplied(r, g, b, a)
        };
        let pixels = (0..w * h).map(|i| average(i % w, i / w)).collect();
        ui.ctx().load_texture("logo", egui::ColorImage::new([w, h], pixels), egui::TextureOptions::LINEAR)
    });
    ui.add(egui::Image::new(&*texture).max_width(width).alt_text("Control Room logo"));
}

impl ControlRoom {
    fn new(ctx: &egui::Context, registry: Registry, settings: Settings) -> Self {
        ctx.set_theme(egui::Theme::Dark);
        let registry = Arc::new(registry);
        let states: States = Arc::default();
        let shared_settings = Arc::new(Mutex::new(settings.clone()));
        let mut wake = Vec::new();
        for host in registry.hosts.clone() {
            let (tx, rx) = mpsc::channel();
            wake.push(tx);
            let (registry, states, ctx) = (registry.clone(), states.clone(), ctx.clone());
            let shared = shared_settings.clone();
            std::thread::spawn(move || {
                loop {
                    let result = probe::probe(&host, &registry);
                    if let Ok(mut map) = states.lock() {
                        let state = map.entry(host.id.clone()).or_default();
                        match result {
                            Ok(snapshot) => {
                                state.snapshot = Some(snapshot);
                                state.error = None;
                                state.updated = Some(Instant::now());
                            }
                            Err(error) => state.error = Some(error),
                        }
                    }
                    ctx.request_repaint();
                    let secs = shared.lock().map_or(60, |s| if host.ssh.is_some() { s.remote_poll_secs } else { s.local_poll_secs });
                    match rx.recv_timeout(Duration::from_secs(secs)) {
                        Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
        }
        let scripts = scripts::bin_dir().map(|d| scripts::discover(&d)).unwrap_or_default();
        let network = NetworkPage::new(ctx, &registry, shared_settings.clone());
        let syncthing = SyncthingPage::new(ctx);
        let maintenance = MaintenancePage::new(ctx, registry.clone());
        Self {
            registry,
            states,
            wake,
            jobs: Jobs::load(settings::history_path(), settings.history_runs, settings.history_lines),
            settings,
            shared_settings,
            settings_dirty: false,
            running_jobs: 0,
            page: Page::Overview,
            pending: None,
            scripts,
            script_args: HashMap::new(),
            filter: String::new(),
            selected_job: None,
            dock_job: None,
            close_asked: false,
            allow_close: false,
            notice: None,
            network,
            syncthing,
            maintenance,
            hardware: HardwarePage::new(),
            failure_logs: Arc::default(),
            open_logs: HashSet::new(),
            logo: None,
        }
    }

    fn load_failure_log(&self, ctx: &egui::Context, host: &Host, key: &LogKey) {
        let Some(script) = exec::failure_script(host, key.1, &key.2) else { return };
        if let Ok(mut logs) = self.failure_logs.lock() {
            logs.insert(key.clone(), FailureLog { loading: true, ..Default::default() });
        }
        let (logs, key, host, ctx) = (self.failure_logs.clone(), key.clone(), host.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = exec::capture(&host, &script, Duration::from_secs(20));
            let entry = match result {
                Ok(text) => FailureLog { lines: text.lines().map(exec::strip_ansi).collect(), ..Default::default() },
                Err(error) => FailureLog { error: Some(error), ..Default::default() },
            };
            if let Ok(mut logs) = logs.lock() {
                logs.insert(key, entry);
            }
            ctx.request_repaint();
        });
    }

    fn failure_panel(&mut self, ui: &mut egui::Ui, host: &Host, key: &LogKey) {
        let log = self.failure_logs.lock().ok().and_then(|l| l.get(key).cloned()).unwrap_or_default();
        egui::Frame::group(ui.style()).fill(Color32::from_rgb(18, 20, 26)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if log.loading {
                    ui.spinner();
                    ui.colored_label(AMBER, "Loading logs…");
                } else if ui.small_button("Reload").clicked() {
                    let ctx = ui.ctx().clone();
                    self.load_failure_log(&ctx, host, key);
                }
                if ui.small_button("Copy").clicked() {
                    ui.ctx().copy_text(log.lines.join("\n"));
                }
            });
            if let Some(error) = &log.error {
                ui.colored_label(RED, error);
            }
            egui::ScrollArea::both().id_salt(("failure_log", key)).max_height(260.0).auto_shrink([false, true]).stick_to_bottom(true).show(
                ui,
                |ui| {
                    for line in &log.lines {
                        let text = RichText::new(line).monospace().size(12.0).color(log_color(line));
                        ui.add(egui::Label::new(text).extend());
                    }
                },
            );
        });
    }

    fn refresh(&self) {
        for tx in &self.wake {
            let _ = tx.send(());
        }
        self.maintenance.refresh();
    }

    /// Disk problems from the probes, so the nav shows them before the page is opened.
    fn maintenance_problems(&self) -> usize {
        let now = exec::unix_now();
        let Ok(states) = self.states.lock() else { return 0 };
        states
            .values()
            .filter_map(|s| s.snapshot.as_ref()?.health.as_ref())
            .map(|h| control_room_core::maintenance::verdicts(h, now).len())
            .sum()
    }

    fn handle_maintenance(&mut self, ctx: &egui::Context, request: Request) {
        match request {
            Request::Action(index, action) => self.trigger_action(ctx, index, &action),
            Request::Run { risk, title, detail, run } => self.submit(ctx, risk, title, detail, run),
        }
    }

    fn execute(&mut self, ctx: &egui::Context, run: Run) {
        match run {
            Run::Job { host, title, script, long } => {
                let repaint = ctx.clone();
                let id = self.jobs.spawn(&self.registry.hosts[host], title, script, move || {
                    repaint.request_repaint();
                });
                if long {
                    self.selected_job = Some(id);
                    self.page = Page::Activity;
                } else {
                    self.dock_job = Some(id);
                }
            }
            Run::Terminal { script } => {
                self.notice = exec::open_terminal(&script).err();
            }
            Run::ClearHistory => {
                self.jobs.clear();
                self.selected_job = None;
                self.dock_job = None;
            }
        }
    }

    fn submit(&mut self, ctx: &egui::Context, risk: Risk, title: String, detail: String, run: Run) {
        if risk == Risk::Safe {
            self.execute(ctx, run);
        } else {
            self.pending = Some(Pending { title, detail, danger: risk == Risk::Danger, run });
        }
    }

    fn trigger_action(&mut self, ctx: &egui::Context, index: usize, action: &Action) {
        let host =
            if action.local || action.network { self.registry.hosts.iter().position(|h| h.ssh.is_none()).unwrap_or(index) } else { index };
        let run = if action.terminal {
            Run::Terminal { script: action.run.clone() }
        } else {
            Run::Job { host, title: action.name.clone(), script: action.run.clone(), long: action.long_output }
        };
        self.submit(ctx, action.risk, action.name.clone(), action.desc.clone(), run);
    }

    fn network_actions(&self) -> Vec<Action> {
        self.registry.actions.iter().filter(|a| a.network).cloned().collect()
    }

    /// Shown at the top of the Overview only while this machine has no internet.
    fn internet_down_banner(&mut self, ui: &mut egui::Ui) {
        if !self.network.internet_down() {
            return;
        }
        let actions = self.network_actions();
        egui::Frame::group(ui.style()).stroke(egui::Stroke::new(1.5, RED)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                dot(ui, Level::Bad);
                ui.label(RichText::new("Internet is down").size(19.0).strong().color(RED));
                ui.label(RichText::new("from this PC, at the last network scan").color(AMBER));
            });
            ui.horizontal_wrapped(|ui| {
                for action in &actions {
                    if ui.button(RichText::new(&action.name).strong().color(RED)).on_hover_text(&action.desc).clicked() {
                        self.trigger_action(ui.ctx(), 0, action);
                    }
                }
                if ui.link(RichText::new("Open Network page").color(CYAN)).clicked() {
                    self.page = Page::Network;
                }
            });
        });
        ui.add_space(8.0);
    }

    fn host_state(&self, id: &str) -> HostState {
        self.states.lock().ok().and_then(|m| m.get(id).cloned()).unwrap_or_default()
    }

    fn host_services(&self, id: &str) -> Vec<&Service> {
        self.registry.services.iter().filter(|s| s.host == id).collect()
    }

    fn host_summary(&self, host: &Host) -> (Level, Vec<probe::Finding>) {
        let state = self.host_state(&host.id);
        if let Some(error) = state.error {
            let finding = probe::Finding { level: Level::Bad, title: "Unreachable".into(), detail: error, unit: None };
            return (Level::Bad, vec![finding]);
        }
        let Some(snapshot) = state.snapshot else { return (Level::Idle, Vec::new()) };
        let findings = probe::findings(&snapshot, &self.host_services(&host.id), self.settings.restart_after_days);
        (findings.first().map_or(Level::Ok, |f| f.level), findings)
    }

    fn nav(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("nav_footer").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Refresh").clicked() {
                    self.refresh();
                }
                ui.selectable_value(&mut self.page, Page::Options, "Options");
            });
            ui.add_space(4.0);
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            logo(ui, &mut self.logo, 58.0);
            ui.label(RichText::new("CONTROL ROOM").strong().size(16.0).color(SKY));
        });
        ui.add_space(12.0);
        ui.selectable_value(&mut self.page, Page::Overview, "Overview");
        let hosts = self.registry.hosts.clone();
        for (index, host) in hosts.iter().enumerate() {
            let (level, _) = self.host_summary(host);
            ui.horizontal(|ui| {
                dot(ui, level);
                ui.selectable_value(&mut self.page, Page::Host(index), &host.name);
            });
        }
        let new_devices = self.network.new_devices();
        let network_label =
            if new_devices > 0 { RichText::new(format!("Network ({new_devices} new)")).color(AMBER) } else { RichText::new("Network") };
        ui.selectable_value(&mut self.page, Page::Network, network_label);
        let conflicts = self.syncthing.conflict_count();
        let syncthing_label =
            if conflicts > 0 { RichText::new(format!("Syncthing ({conflicts} to fix)")).color(AMBER) } else { RichText::new("Syncthing") };
        ui.selectable_value(&mut self.page, Page::Syncthing, syncthing_label);
        let problems = self.maintenance_problems();
        let maintenance_label =
            if problems > 0 { RichText::new(format!("Maintenance ({problems})")).color(AMBER) } else { RichText::new("Maintenance") };
        ui.selectable_value(&mut self.page, Page::Maintenance, maintenance_label);
        ui.selectable_value(&mut self.page, Page::Hardware, "Hardware");
        ui.selectable_value(&mut self.page, Page::Scripts, "Scripts");
        let label = if self.running_jobs > 0 { format!("Activity ({})", self.running_jobs) } else { "Activity".into() };
        ui.selectable_value(&mut self.page, Page::Activity, label);
        let jobs = self.jobs.snapshot();
        let current = self.current_job(&jobs);
        egui::ScrollArea::vertical().id_salt("history").auto_shrink(false).show(ui, |ui| {
            for job in &jobs {
                ui.horizontal(|ui| {
                    const AGE_WIDTH: f32 = 30.0;
                    ui.add_space(12.0);
                    dot(ui, job_level(job.status));
                    let selected = self.page == Page::Activity && current == Some(job.id);
                    let tint = if selected { SKY } else { WHITE };
                    let width = (ui.available_width() - AGE_WIDTH).max(30.0);
                    let row = egui::Layout::left_to_right(egui::Align::Center);
                    let clicked = ui
                        .allocate_ui_with_layout(egui::vec2(width, 18.0), row, |ui| {
                            ui.set_width(width);
                            let text = RichText::new(&job.title).size(12.5).color(tint);
                            ui.add(egui::Label::new(text).truncate().selectable(false).sense(egui::Sense::click()))
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                        })
                        .inner;
                    ui.label(RichText::new(age(exec::unix_now().saturating_sub(job.started))).size(11.0).color(GREY));
                    if clicked {
                        self.selected_job = Some(job.id);
                        self.page = Page::Activity;
                    }
                });
            }
        });
    }

    fn current_job(&self, jobs: &[exec::Job]) -> Option<u64> {
        self.selected_job.filter(|id| jobs.iter().any(|j| j.id == *id)).or_else(|| jobs.first().map(|j| j.id))
    }

    fn dock(&mut self, ui: &mut egui::Ui) {
        if self.page == Page::Activity {
            return;
        }
        let Some(id) = self.dock_job else { return };
        let Some(job) = self.jobs.snapshot().into_iter().find(|j| j.id == id) else {
            self.dock_job = None;
            return;
        };
        egui::Panel::bottom("output_dock").resizable(true).default_size(210.0).show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                dot(ui, job_level(job.status));
                ui.label(RichText::new(&job.title).strong().color(WHITE));
                status_label(ui, job.status);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Close").clicked() {
                        self.dock_job = None;
                    }
                    if ui.small_button("Open in Activity").clicked() {
                        self.selected_job = Some(job.id);
                        self.page = Page::Activity;
                    }
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(job.lines.join("\n"));
                    }
                });
            });
            ui.separator();
            job_output(ui, &job);
        });
    }

    fn overview(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Overview");
        ui.add_space(8.0);
        self.internet_down_banner(ui);
        let hosts = self.registry.hosts.clone();
        for (index, host) in hosts.iter().enumerate() {
            let (level, findings) = self.host_summary(host);
            let state = self.host_state(&host.id);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    dot(ui, level);
                    if ui.link(RichText::new(&host.name).size(19.0).strong().color(SKY)).clicked() {
                        self.page = Page::Host(index);
                    }
                    let summary = match (state.snapshot.is_some(), findings.len()) {
                        (false, 0) => "checking…".to_string(),
                        (_, 0) => "all clear".to_string(),
                        (_, 1) => "1 problem".to_string(),
                        (_, n) => format!("{n} problems"),
                    };
                    ui.label(RichText::new(summary).strong().color(color(level)));
                });
                if let Some(snapshot) = &state.snapshot {
                    metrics_row(ui, snapshot);
                }
                for finding in &findings {
                    let key: Option<LogKey> = finding.unit.clone().map(|(scope, unit)| (host.id.clone(), scope, unit));
                    ui.horizontal_wrapped(|ui| {
                        dot(ui, finding.level);
                        ui.label(RichText::new(&finding.title).strong().color(WHITE));
                        ui.label(RichText::new(&finding.detail).color(color(finding.level)));
                        if let Some(key) = &key {
                            let open = self.open_logs.contains(key);
                            let text = if open { "Hide logs" } else { "Show logs" };
                            if ui.small_button(RichText::new(text).color(CYAN)).clicked() {
                                if open {
                                    self.open_logs.remove(key);
                                } else {
                                    self.open_logs.insert(key.clone());
                                    let ctx = ui.ctx().clone();
                                    self.load_failure_log(&ctx, host, key);
                                }
                            }
                            if ui
                                .small_button(RichText::new("Ask Claude").color(VIOLET))
                                .on_hover_text("Opens Claude Code in kitty to diagnose this. It asks before changing anything.")
                                .clicked()
                            {
                                self.notice = exec::open_terminal(&exec::ask_claude_script(host, key.1, &key.2)).err();
                            }
                        }
                    });
                    if let Some(key) = key.filter(|k| self.open_logs.contains(k)) {
                        self.failure_panel(ui, host, &key);
                    }
                }
            });
            ui.add_space(8.0);
        }
    }

    fn host_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, index: usize) {
        let host = self.registry.hosts[index].clone();
        let state = self.host_state(&host.id);
        page_title(ui, &host.name);
        if let Some(error) = &state.error {
            ui.colored_label(RED, format!("Unreachable: {error}"));
        }
        if let Some(updated) = state.updated {
            ui.small(format!("updated {}s ago", updated.elapsed().as_secs()));
        }
        let Some(snapshot) = state.snapshot else {
            ui.label("Checking…");
            return;
        };
        metrics_row(ui, &snapshot);
        ui.add_space(6.0);

        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            if !snapshot.checks.is_empty() {
                section(ui, "Checks");
                for (name, level, detail) in &snapshot.checks {
                    let fix = (*level >= Level::Warn)
                        .then(|| {
                            let check = self.registry.checks.iter().find(|c| c.host == host.id && &c.name == name)?;
                            let fix = check.fix.as_ref()?;
                            self.registry.actions.iter().find(|a| a.host == host.id && &a.name == fix).cloned()
                        })
                        .flatten();
                    ui.horizontal(|ui| {
                        dot(ui, *level);
                        ui.label(RichText::new(name).strong().color(WHITE));
                        ui.label(RichText::new(detail).color(color(*level)));
                        if let Some(action) = fix
                            && ui.small_button(&action.name).on_hover_text(&action.desc).clicked()
                        {
                            self.trigger_action(ctx, index, &action);
                        }
                    });
                }
                ui.add_space(8.0);
            }

            let actions: Vec<_> = self.registry.actions.iter().filter(|a| a.host == host.id && !a.network).cloned().collect();
            if !actions.is_empty() {
                section(ui, "Actions");
                ui.horizontal_wrapped(|ui| {
                    for action in actions {
                        let text =
                            if action.risk == Risk::Danger { RichText::new(&action.name).color(RED) } else { RichText::new(&action.name) };
                        if ui.button(text).on_hover_text(&action.desc).clicked() {
                            self.trigger_action(ctx, index, &action);
                        }
                    }
                });
                ui.add_space(8.0);
            }

            let refs = self.host_services(&host.id);
            let detected = probe::detected_services(&host.id, &snapshot, &refs);
            let services: Vec<Service> = refs.into_iter().cloned().chain(detected).collect();
            let mut groups: BTreeMap<String, Vec<Service>> = BTreeMap::new();
            for service in services {
                groups.entry(service.group.clone()).or_default().push(service);
            }
            for (group, members) in groups {
                section(ui, &group);
                egui::Grid::new(("services", &host.id, &group)).striped(true).num_columns(4).min_col_width(40.0).show(ui, |ui| {
                    for service in &members {
                        self.service_row(ui, ctx, index, &host, &snapshot, service);
                        ui.end_row();
                    }
                });
                ui.add_space(8.0);
            }
        });
    }

    fn service_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, index: usize, host: &Host, snapshot: &Snapshot, service: &Service) {
        let (level, label) = probe::service_level(snapshot, service);
        ui.horizontal(|ui| {
            dot(ui, level);
            ui.label(RichText::new(&service.name).strong().color(WHITE)).on_hover_text(&service.unit);
        });
        ui.label(RichText::new(&service.desc).color(GREY));
        ui.label(RichText::new(label).color(color(level)));
        ui.horizontal(|ui| {
            if let Some(script) = exec::logs_script(host, service)
                && ui.small_button("Logs").clicked()
            {
                let title = format!("{} logs", service.name);
                self.execute(ctx, Run::Job { host: index, title, script, long: true });
            }
            if let (Some(web), Some(port)) = (&host.web, service.port) {
                ui.hyperlink_to("Open", format!("{web}:{port}"));
            }
            if probe::can_toggle_autostart(snapshot, service) {
                let mut enabled = probe::autostart_enabled(snapshot, service);
                if ui.checkbox(&mut enabled, "Autostart").changed() {
                    let verb = if enabled { "enable" } else { "disable" };
                    let script = exec::unit_script(host, service, verb, &service.unit);
                    let title = format!("{verb} autostart: {}", service.name);
                    let run = Run::Job { host: index, title: title.clone(), script, long: false };
                    if enabled {
                        self.execute(ctx, run);
                    } else {
                        let detail = format!(
                            "{} will no longer start by itself on {}. If it is running now, it keeps running until stopped.",
                            service.name, host.name
                        );
                        self.submit(ctx, Risk::Confirm, title, detail, run);
                    }
                }
            }
            let verb_button = |this: &mut Self, ui: &mut egui::Ui, text: &str, verb: &str, unit: String| {
                let tint = match verb {
                    "stop" => RED,
                    "restart" => AMBER,
                    _ => GREEN,
                };
                if ui.small_button(RichText::new(text).color(tint)).clicked() {
                    let script = exec::unit_script(host, service, verb, &unit);
                    let title = format!("{text} {}", service.name);
                    let detail = format!("{verb} {unit} on {}", host.name);
                    let run = Run::Job { host: index, title: title.clone(), script, long: false };
                    this.submit(ctx, Risk::Confirm, title, detail, run);
                }
            };
            if service.is_trigger() {
                verb_button(self, ui, "Run now", "start", service.worker_unit());
            } else if level == Level::Ok {
                verb_button(self, ui, "Restart", "restart", service.unit.clone());
                verb_button(self, ui, "Stop", "stop", service.unit.clone());
            } else {
                verb_button(self, ui, "Start", "start", service.unit.clone());
            }
        });
    }

    fn scripts_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Scripts");
        ui.horizontal(|ui| {
            ui.label("Filter");
            ui.text_edit_singleline(&mut self.filter);
        });
        ui.small("Runs in kitty after you confirm. Arguments are passed literally.");
        ui.add_space(6.0);
        let needle = self.filter.to_lowercase();
        let visible: Vec<Script> = self
            .scripts
            .iter()
            .filter(|s| {
                needle.is_empty()
                    || s.name.to_lowercase().contains(&needle)
                    || s.desc.as_deref().unwrap_or("").to_lowercase().contains(&needle)
            })
            .cloned()
            .collect();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for script in visible {
                ui.horizontal(|ui| {
                    const NAME_WIDTH: f32 = 215.0;
                    const CONTROLS_WIDTH: f32 = 200.0;
                    let row = egui::Layout::left_to_right(egui::Align::Center);
                    let desc_width = (ui.available_width() - NAME_WIDTH - CONTROLS_WIDTH).max(80.0);
                    ui.allocate_ui_with_layout(egui::vec2(NAME_WIDTH, 22.0), row, |ui| {
                        ui.set_width(NAME_WIDTH);
                        ui.add(egui::Label::new(RichText::new(&script.name).monospace().strong().color(CYAN)).truncate());
                    });
                    let desc = script.desc.as_deref().unwrap_or("no description");
                    ui.allocate_ui_with_layout(egui::vec2(desc_width, 22.0), row, |ui| {
                        ui.set_width(desc_width);
                        ui.add(egui::Label::new(RichText::new(desc).color(GREY)).truncate());
                    });
                    let args = self.script_args.entry(script.name.clone()).or_default();
                    ui.add(egui::TextEdit::singleline(args).hint_text("args").desired_width(130.0));
                    let args = args.clone();
                    if ui.small_button("Run").clicked() {
                        match script_command(&script, &args) {
                            Ok(command) => {
                                self.pending = Some(Pending {
                                    title: format!("Run {}", script.name),
                                    detail: format!("{} {args}", script.name),
                                    danger: false,
                                    run: Run::Terminal { script: command },
                                });
                            }
                            Err(error) => self.notice = Some(error),
                        }
                    }
                });
            }
        });
    }

    fn activity(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Activity");
        let jobs = self.jobs.snapshot();
        let Some(job) = self.current_job(&jobs).and_then(|id| jobs.iter().find(|j| j.id == id)) else {
            ui.label("Nothing has run yet.");
            return;
        };
        ui.horizontal(|ui| {
            dot(ui, job_level(job.status));
            ui.label(RichText::new(&job.title).size(17.0).strong().color(WHITE));
            status_label(ui, job.status);
            if ui.small_button("Copy output").clicked() {
                ui.ctx().copy_text(job.lines.join("\n"));
            }
        });
        ui.separator();
        job_output(ui, job);
    }

    fn options_page(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Options");
        ui.add_space(4.0);
        let mut changed = false;
        let s = &mut self.settings;
        section(ui, "Activity history");
        egui::Grid::new("options_history").num_columns(3).spacing([18.0, 8.0]).show(ui, |ui| {
            changed |=
                setting(ui, "Runs to keep", "Oldest runs are removed past this", &mut s.history_runs, settings::HISTORY_RUNS, " runs");
            changed |= setting(
                ui,
                "Saved lines per run",
                "Only the latest lines of each run are kept",
                &mut s.history_lines,
                settings::HISTORY_LINES,
                " lines",
            );
        });
        ui.add_space(8.0);
        section(ui, "Refresh");
        egui::Grid::new("options_refresh").num_columns(3).spacing([18.0, 8.0]).show(ui, |ui| {
            changed |= setting(ui, "This machine", "How often this machine is checked", &mut s.local_poll_secs, settings::LOCAL_POLL, " s");
            changed |= setting(
                ui,
                "SSH hosts",
                "How often hosts reached over SSH are checked",
                &mut s.remote_poll_secs,
                settings::REMOTE_POLL,
                " s",
            );
        });
        ui.add_space(8.0);
        section(ui, "Reminders");
        egui::Grid::new("options_reminders").num_columns(3).spacing([18.0, 8.0]).show(ui, |ui| {
            changed |= setting(
                ui,
                "Restart reminder",
                "Remind me when a downloaded update is this old",
                &mut s.restart_after_days,
                settings::RESTART_DAYS,
                " days",
            );
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Image-based systems (rpm-ostree, such as Fedora Atomic or Bazzite) download updates in the \
                 background, but they only apply after a restart. Once a host's waiting update is this old, \
                 it shows \"Restart needed\" and you get a desktop notification at 12:00 each day until it is restarted.",
            )
            .color(GREY),
        );
        ui.add_space(8.0);
        section(ui, "Network");
        egui::Grid::new("options_network").num_columns(3).spacing([18.0, 8.0]).show(ui, |ui| {
            changed |= setting(
                ui,
                "Device scan",
                "How often the Network page rescans while this app is open. A background check also runs every 5 minutes",
                &mut s.network_poll_secs,
                settings::NETWORK_POLL,
                " s",
            );
        });
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            if ui.button("Reset to defaults").clicked() {
                self.settings = Settings::default();
                changed = true;
            }
            if ui.button(RichText::new("Clear activity history").color(RED)).clicked() {
                self.pending = Some(Pending {
                    title: "Clear activity history".into(),
                    detail: "Removes all saved runs. Anything still running is kept.".into(),
                    danger: true,
                    run: Run::ClearHistory,
                });
            }
        });
        self.settings_dirty |= changed;
        if self.settings_dirty && !ui.input(|i| i.pointer.any_down()) {
            self.commit_settings();
        }
        if self.settings_dirty {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
    }

    /// Applied when a drag ends, so passing over a low value can't trim history.
    fn commit_settings(&mut self) {
        self.settings_dirty = false;
        self.settings = self.settings.clone().clamped();
        if let Ok(mut shared) = self.shared_settings.lock() {
            *shared = self.settings.clone();
        }
        self.jobs.set_limits(self.settings.history_runs, self.settings.history_lines);
        self.notice = self.settings.save().err().map(|e| format!("Could not save options: {e}"));
        self.refresh();
    }

    fn close_modal(&mut self, ctx: &egui::Context, running: usize) {
        if !self.close_asked {
            return;
        }
        if running == 0 {
            self.close_asked = false;
            return;
        }
        egui::Modal::new(egui::Id::unique("close_confirm")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(RichText::new("Jobs still running").color(AMBER));
            let what = if running == 1 { "1 job is".to_string() } else { format!("{running} jobs are") };
            ui.label(format!("{what} still running. Closing Control Room stops them, which can leave an update or backup half done."));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(RichText::new("Keep open").color(GREEN)).clicked() {
                    self.close_asked = false;
                }
                if ui.button(RichText::new("Close anyway").color(RED)).clicked() {
                    self.allow_close = true;
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
    }

    fn confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.pending else { return };
        let (title, detail, danger) = (pending.title.clone(), pending.detail.clone(), pending.danger);
        let mut decision = None;
        egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(&title);
            ui.label(&detail);
            if danger {
                ui.colored_label(RED, "This is disruptive and cannot be undone.");
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    decision = Some(false);
                }
                let label = if danger { RichText::new("Yes, do it").color(RED) } else { RichText::new("Run") };
                if ui.button(label).clicked() {
                    decision = Some(true);
                }
            });
        });
        match decision {
            Some(true) => {
                if let Some(pending) = self.pending.take() {
                    self.execute(ctx, pending.run);
                }
            }
            Some(false) => self.pending = None,
            None => {}
        }
    }
}

fn job_level(status: JobStatus) -> Level {
    match status {
        JobStatus::Running => Level::Warn,
        JobStatus::Ok => Level::Ok,
        JobStatus::Failed(_) => Level::Bad,
        JobStatus::Interrupted => Level::Idle,
    }
}

fn status_label(ui: &mut egui::Ui, status: JobStatus) {
    match status {
        JobStatus::Running => ui.colored_label(AMBER, "Running…"),
        JobStatus::Ok => ui.colored_label(GREEN, "Finished"),
        JobStatus::Failed(Some(code)) => ui.colored_label(RED, format!("Failed (exit {code})")),
        JobStatus::Failed(None) => ui.colored_label(RED, "Failed"),
        JobStatus::Interrupted => ui.colored_label(GREY, "Result unknown (app was closed)"),
    };
}

fn job_output(ui: &mut egui::Ui, job: &exec::Job) {
    let row = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::both().id_salt(("job_output", job.id)).auto_shrink(false).stick_to_bottom(true).show_rows(
        ui,
        row,
        job.lines.len(),
        |ui, range| {
            for line in &job.lines[range] {
                ui.add(egui::Label::new(RichText::new(display_line(line)).monospace().color(output_color(line))).extend());
            }
        },
    );
}

/// No loaded font has color emoji, so those become plain symbols.
fn display_line(line: &str) -> std::borrow::Cow<'_, str> {
    if line.contains('✅') || line.contains('\u{fe0f}') { line.replace('✅', "✓").replace('\u{fe0f}', "").into() } else { line.into() }
}

/// Job output: the ✓ / ⚠ markers update-all and clean-all print, then log words.
fn output_color(line: &str) -> Color32 {
    let lower = line.to_lowercase();
    let trimmed = line.trim_start();
    if trimmed.starts_with('✓') || trimmed.starts_with('✅') || lower.starts_with("done") || lower.starts_with("finished") {
        GREEN
    } else if lower.contains("restart recommended") {
        RED
    } else if trimmed.starts_with('⚠') || lower.contains("log out and back in") {
        AMBER
    } else if trimmed.starts_with('•') || lower.starts_with("updating ") {
        CYAN
    } else {
        log_color(line)
    }
}

fn log_color(line: &str) -> Color32 {
    let lower = line.to_lowercase();
    if ["fail", "error", "fatal", "not connected"].iter().any(|word| lower.contains(word)) {
        RED
    } else if lower.contains("warn") {
        AMBER
    } else {
        Color32::from_rgb(190, 195, 205)
    }
}

fn age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

fn setting<N: egui::emath::Numeric>(ui: &mut egui::Ui, name: &str, hint: &str, value: &mut N, (min, max): (N, N), unit: &str) -> bool {
    ui.label(RichText::new(name).strong().color(WHITE));
    let changed = ui
        .add(egui::DragValue::new(value).range(min..=max).suffix(unit).speed(0.25))
        .on_hover_text(format!("Drag or click to type. Range: {}-{}", min.to_f64(), max.to_f64()))
        .changed();
    ui.label(RichText::new(hint).color(GREY));
    ui.end_row();
    changed
}

fn script_command(script: &Script, args: &str) -> Result<String, String> {
    let parts = shlex::split(args).ok_or("Could not parse arguments (unbalanced quotes)")?;
    let mut command = exec::quote(&script.path.to_string_lossy());
    for part in parts {
        command.push(' ');
        command.push_str(&exec::quote(&part));
    }
    Ok(command)
}

fn metrics_row(ui: &mut egui::Ui, snapshot: &Snapshot) {
    let m = &snapshot.metrics;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    ui.horizontal_wrapped(|ui| {
        metric(ui, "Up", format!("{}d", m.uptime_s / 86_400), String::new(), WHITE);
        ui.separator();
        let load = m.load as f64 / m.cores.max(1) as f64;
        metric(ui, "Load", format!("{:.2}", m.load), format!("/ {}", m.cores), heat(load, 0.5, 1.0));
        ui.separator();
        let used_kb = m.mem_total_kb.saturating_sub(m.mem_avail_kb) as f64;
        let total_kb = m.mem_total_kb.max(1) as f64;
        metric(
            ui,
            "RAM",
            format!("{:.1}", used_kb / 1024.0 / 1024.0),
            format!("/ {:.0} GiB", total_kb / 1024.0 / 1024.0),
            heat(used_kb / total_kb, 0.5, 0.9),
        );
        if let Some(t) = m.temp_c {
            ui.separator();
            metric(ui, "CPU", format!("{t:.0}°C"), String::new(), heat(t as f64, 55.0, 90.0));
        }
        for gpu in &m.gpus {
            ui.separator();
            let name = if m.gpus.len() == 1 { "VRAM".to_string() } else { format!("{} VRAM", gpu.short_name()) };
            let row = ui.scope(|ui| match gpu.vram {
                Some((used, total)) => {
                    let (used, total) = (used as f64 / GIB, total as f64 / GIB);
                    // A built-in GPU's small reserved part is usually full; it borrows RAM for the rest.
                    let tint = if total <= 1.0 { WHITE } else { heat(used / total, 0.6, 0.95) };
                    let digits = if total < 10.0 && total.fract() > 0.05 { 1 } else { 0 };
                    metric(ui, &name, format!("{used:.1}"), format!("/ {total:.digits$} GiB"), tint);
                }
                None => metric(ui, &name, "asleep".into(), String::new(), GREY),
            });
            let hint = if gpu.vram.is_some() { "" } else { "\nPowered down to save energy. Reading its memory would wake it." };
            row.response.on_hover_text(format!("{}{hint}", gpu.name));
        }
        if let Some(update) = &snapshot.pending {
            ui.separator();
            metric(ui, "Update ready", update.next.clone(), String::new(), AMBER);
        }
        for disk in &snapshot.disks {
            ui.separator();
            let name = match disk.mount.rsplit('/').next() {
                Some("") | None => "Disk".to_string(),
                Some(last) => last.to_string(),
            };
            metric(
                ui,
                &name,
                format!("{:.0}", disk.used as f64 / GIB),
                format!("/ {:.0} GiB", disk.total as f64 / GIB),
                heat(disk.used as f64 / disk.total.max(1) as f64, 0.6, 0.95),
            );
        }
    });
}

impl eframe::App for ControlRoom {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl ControlRoom {
    /// The whole window, kept apart from `eframe::Frame` so tests can drive it.
    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_secs(1));
        let running = self.jobs.snapshot().iter().filter(|j| j.status == JobStatus::Running).count();
        if running < self.running_jobs {
            self.refresh();
        }
        self.running_jobs = running;
        // Jobs are children of the app: closing it would stop an update or backup midway.
        if ctx.input(|i| i.viewport().close_requested()) && running > 0 && !self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_asked = true;
        }
        self.close_modal(&ctx, running);
        egui::Panel::left("nav").exact_size(215.0).show(ui, |ui| self.nav(ui));
        if let Some(notice) = self.notice.clone() {
            egui::Panel::bottom("notice").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(RED, notice);
                    if ui.small_button("Dismiss").clicked() {
                        self.notice = None;
                    }
                });
            });
        }
        self.dock(ui);
        egui::CentralPanel::default().show(ui, |ui| match self.page {
            Page::Overview => self.overview(ui),
            Page::Host(index) => self.host_page(ui, &ctx, index),
            Page::Network => {
                let actions = self.network_actions();
                if let Some(action) = self.network.ui(ui, &actions) {
                    self.trigger_action(&ctx, 0, &action);
                }
            }
            Page::Syncthing => self.syncthing.ui(ui),
            Page::Hardware => self.hardware.ui(ui),
            Page::Maintenance => {
                for request in self.maintenance.ui(ui) {
                    self.handle_maintenance(&ctx, request);
                }
            }
            Page::Scripts => self.scripts_page(ui),
            Page::Activity => self.activity(ui),
            Page::Options => self.options_page(ui),
        });
        self.confirm_modal(&ctx);
    }
}

fn start_page(registry: &Registry) -> Page {
    let args: Vec<String> = std::env::args().collect();
    let wanted = args.windows(2).find(|w| w[0] == "--page").map(|w| w[1].as_str());
    match wanted {
        Some("network") => Page::Network,
        Some("syncthing") => Page::Syncthing,
        Some("maintenance") => Page::Maintenance,
        Some("hardware") => Page::Hardware,
        Some("scripts") => Page::Scripts,
        Some("activity") => Page::Activity,
        Some("options") => Page::Options,
        Some(id) => registry.hosts.iter().position(|h| h.id == id).map_or(Page::Overview, Page::Host),
        None => Page::Overview,
    }
}

/// `--run "<name>"` starts a safe registry action when the window opens.
fn startup_action(registry: &Registry) -> Option<(usize, Action)> {
    let args: Vec<String> = std::env::args().collect();
    let name = args.windows(2).find(|w| w[0] == "--run").map(|w| w[1].clone())?;
    let action = registry.actions.iter().find(|a| a.name == name && a.risk == Risk::Safe)?.clone();
    let index = registry.hosts.iter().position(|h| h.id == action.host)?;
    Some((index, action))
}

fn main() -> eframe::Result {
    let registry = match Registry::load() {
        Ok(registry) => registry,
        Err(error) => {
            eprintln!("control-room: bad registry: {error}");
            std::process::exit(1);
        }
    };
    let user_settings = Settings::load();
    if std::env::args().any(|a| a == "--check") {
        let mut problems = 0;
        for host in &registry.hosts {
            let services: Vec<&Service> = registry.services.iter().filter(|s| s.host == host.id).collect();
            match probe::probe(host, &registry) {
                Ok(snapshot) => {
                    let findings = probe::findings(&snapshot, &services, user_settings.restart_after_days);
                    println!("{}: {} services, {} problems", host.name, services.len(), findings.len());
                    for f in &findings {
                        println!("  [{:?}] {}: {}", f.level, f.title, f.detail);
                    }
                    for (name, level, detail) in &snapshot.checks {
                        println!("  check {name}: {level:?} ({detail})");
                    }
                    for service in probe::detected_services(&host.id, &snapshot, &services) {
                        println!("  detected: {} ({})", service.unit, service.desc);
                    }
                    problems += findings.len();
                }
                Err(error) => {
                    println!("{}: unreachable ({error})", host.name);
                    problems += 1;
                }
            }
        }
        println!("total problems: {problems}");
        return Ok(());
    }
    if std::env::args().any(|a| a == "--hardware") {
        match control_room_core::hardware::collect() {
            Ok(report) => print!("{}", report.to_text()),
            Err(error) => {
                eprintln!("control-room: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--network") {
        let path = network::store_path().ok_or("no home directory");
        match path.map_err(String::from).and_then(|p| network::scan(&p, &network_page::host_labels(&registry), true)) {
            Ok((report, new)) => {
                println!(
                    "{} {} via {}, link {:?} Mb/s, router {:?}, internet {:?}, dns {:?} ms, public ip {}",
                    report.iface,
                    report.ip,
                    report.gateway,
                    report.link_mbps,
                    report.gateway_ping,
                    report.internet_ping,
                    report.dns_ms,
                    if report.public_ip.is_some() { "found" } else { "unknown" },
                );
                for d in &report.devices {
                    let state = if d.online { "online" } else { "offline" };
                    println!("  {state:7} {:15} {} ({})", d.ip, d.name, d.vendor.as_deref().unwrap_or("-"));
                }
                println!("new devices: {}", new.len());
            }
            Err(error) => {
                eprintln!("control-room: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--syncthing") {
        let path = control_room_core::syncthing::config_path().ok_or("no home directory".to_string());
        match path.and_then(|p| control_room_core::syncthing::load(&p)) {
            Ok(o) => {
                let identical = o.conflicts.iter().filter(|c| c.identical == Some(true)).count();
                println!(
                    "{} folders, {} devices, {} conflicts ({identical} exact duplicates)",
                    o.folders.len(),
                    o.peers.len(),
                    o.conflicts.len()
                );
                for c in &o.conflicts {
                    let newer_is_current = matches!((c.current_file, c.copy_file), (Some(a), Some(b)) if a.modified >= b.modified);
                    println!("  conflict: current is newer={newer_is_current}, lines only in current/copy={:?}", c.extra_lines);
                }
                for f in &o.folders {
                    println!("  {:?} {} need={} errors={}", f.kind, f.state, f.need_files, f.errors.len());
                }
            }
            Err(error) => {
                eprintln!("control-room: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--maintenance") {
        use control_room_core::maintenance;
        let home = std::env::var("HOME").unwrap_or_default();
        let clean_all = std::fs::read_to_string(format!("{home}/.local/bin/clean-all")).ok();
        for host in &registry.hosts {
            let script = maintenance::status_script(host, clean_all.as_deref());
            match exec::capture(host, &script, Duration::from_secs(60)) {
                Ok(output) => {
                    let s = maintenance::parse_status(&home, &output);
                    println!(
                        "{}: helper installed={} outdated={} scrubbing={}",
                        host.name,
                        s.helper_installed(),
                        s.helper_outdated(),
                        s.scrub_running()
                    );
                    if let Some(h) = &s.health {
                        for d in &h.disks {
                            println!("  disk {} {} {}: {:?}", d.name, d.kind(), d.model, d.verdict());
                        }
                        for f in &h.filesystems {
                            println!("  btrfs {}: {:?}", f.mount, f.verdict(exec::unix_now()));
                        }
                    }
                    if let Some(c) = &s.clean {
                        println!("  clean: {c:?}");
                    }
                    for c in &s.caches {
                        let advice = c.advice(&registry.caches);
                        let safety = advice.safety.map_or("unknown".to_string(), |s| format!("{s:?}").to_lowercase());
                        println!("  cache {} {} [{safety}] {}", c.label(), maintenance_page::human(c.bytes), advice.note);
                    }
                }
                Err(error) => println!("{}: unreachable ({error})", host.name),
            }
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--watch-network") {
        let path = network::store_path().ok_or("no home directory").map_err(String::from);
        match path.and_then(|p| network::scan(&p, &network_page::host_labels(&registry), false)) {
            Ok((_, new)) => {
                for device in new {
                    let body = format!("{} at {}", device.name, device.ip);
                    if let Err(error) = exec::desktop_notification("New device on your network", &body) {
                        eprintln!("control-room: {error}");
                    }
                }
            }
            Err(error) => {
                eprintln!("control-room: {error}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--notify") {
        for host in &registry.hosts {
            if let Ok(snapshot) = probe::probe(host, &registry)
                && let Some(reminder) = probe::restart_reminder(&snapshot, user_settings.restart_after_days)
                && let Err(error) = exec::desktop_notification(&format!("{} needs a restart", host.name), &reminder)
            {
                eprintln!("control-room: {error}");
            }
        }
        return Ok(());
    }
    let page = start_page(&registry);
    let startup = startup_action(&registry);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Control Room")
            .with_app_id("control-room")
            .with_icon(logo_data())
            .with_inner_size([1120.0, 760.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "control-room",
        options,
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            let mut app = ControlRoom::new(&cc.egui_ctx, registry, user_settings);
            app.page = page;
            if let Some((index, action)) = startup {
                app.trigger_action(&cc.egui_ctx, index, &action);
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_page_shows_devices_with_versions() {
        use egui_kittest::kittest::Queryable;
        let report = control_room_core::hardware::parse(
            "@@group System\n@@item Board|\nf:BIOS=F12\n@@group Graphics\n@@item Navi 48|GPU card1\nd:Driver=amdgpu\nf:VBIOS=113-EXT\nu:Update available=1 → 2\n@@group Storage\n@@item KINGSTON OM8|SSD\nf:Firmware=ECFK52.8\n",
        );
        let page = std::cell::RefCell::new(HardwarePage::with_report(report));
        let mut harness = egui_kittest::Harness::new_ui(|ui| page.borrow_mut().ui(ui));
        harness.run();
        // Only System starts open; the rest are collapsed headers.
        for text in ["System", "F12", "Graphics", "Storage", "Copy as text"] {
            harness.get_by_label(text);
        }
        assert!(harness.query_by_label("Navi 48").is_none());
        harness.get_by_label("Graphics").click();
        harness.run();
        for text in ["Navi 48", "amdgpu", "113-EXT", "1 → 2"] {
            harness.get_by_label(text);
        }
        assert!(harness.query_by_label("KINGSTON OM8").is_none());
    }

    #[test]
    fn job_output_colors_update_markers() {
        assert_eq!(output_color("✓ system packages"), GREEN);
        assert_eq!(output_color("⚠️  Flatpak apps failed"), AMBER);
        assert_eq!(output_color("⟳ Restart recommended"), RED);
        assert_eq!(output_color("Error: no space"), RED);
        assert_eq!(display_line("⚠️  Flatpak apps failed"), "⚠  Flatpak apps failed");
        assert_eq!(display_line("✅ All updates completed"), "✓ All updates completed");
        assert_eq!(display_line("plain"), "plain");
    }

    #[test]
    fn syncthing_page_asks_before_changing_a_conflict() {
        use control_room_core::syncthing::{Conflict, FileInfo, Folder, Overview, Peer};
        use egui_kittest::kittest::Queryable;
        let conflict = Conflict {
            folder_id: "notes".into(),
            folder: "Notes".into(),
            name: "plan.md".into(),
            original: "/nonexistent/plan.md".into(),
            copy: "/nonexistent/plan.sync-conflict-20261101-101500-ABCDEFG.md".into(),
            current_file: Some(FileInfo { size: 10, modified: 1 }),
            copy_file: Some(FileInfo { size: 12, modified: 2 }),
            from: "this PC".into(),
            current_from: Some("Phone".into()),
            can_replace: true,
            identical: Some(false),
            extra_lines: Some((1, 2)),
        };
        let overview = Overview {
            folders: vec![Folder {
                id: "notes".into(),
                label: "Notes".into(),
                kind: "sendreceive".into(),
                state: "idle".into(),
                ..Default::default()
            }],
            peers: vec![Peer { name: "Phone".into(), connected: true, paused: false, completion: 100.0 }],
            conflicts: vec![conflict],
        };
        let mut page = SyncthingPage::with_overview(overview);
        let mut harness = egui_kittest::Harness::new_ui(|ui| page.ui(ui));
        harness.run();
        harness.get_by_label("1 file needs a decision");
        harness.get_by_label("Newer version");
        harness.get_by_label("Older version");
        harness
            .get_by_label("Each version has something the other lacks: 2 lines only in newer, 1 line only in older. Merge to keep both.");
        harness.get_by_label("Keep older").click();
        harness.run();
        harness.get_by_label("Keep the older version and move the newer version to the Trash?");
        harness.get_by_label("Cancel").click();
        harness.run();
        harness.get_by_label("Keep newer");
        harness.get_by_label("Sync mode");
        harness.get_by_label("Keep old versions");
        harness.get_by_label("Merge both…");
    }

    fn sample_report() -> network::Report {
        let device = |name: &str, ip: &str, mac: &str, online, is_new| network::Device {
            mac: mac.into(),
            ip: ip.into(),
            name: name.into(),
            vendor: Some("Example Maker".into()),
            online,
            is_new,
            private_mac: false,
            first_seen: 1,
            last_seen: 1,
            custom_name: None,
        };
        network::Report {
            iface: "eth0".into(),
            ip: "10.0.0.2".into(),
            gateway: "10.0.0.1".into(),
            link_mbps: Some(1000),
            gateway_ping: network::Ping { loss: 0.0, avg_ms: Some(0.8) },
            internet_ping: network::Ping { loss: 0.0, avg_ms: Some(14.0) },
            dns_ms: Some(9),
            public_ip: Some("203.0.113.9".into()),
            devices: vec![
                device("Visitor", "10.0.0.9", "00:00:00:00:00:09", true, true),
                device("Router", "10.0.0.1", "00:00:00:00:00:01", true, false),
                device("Old tablet", "10.0.0.7", "00:00:00:00:00:07", false, false),
            ],
            scanned_at: exec::unix_now(),
        }
    }

    #[test]
    fn network_page_shows_new_and_offline_devices() {
        use egui_kittest::kittest::Queryable;
        let mut page = NetworkPage::with_report(sample_report());
        assert!(!page.internet_down());
        let actions: Vec<Action> =
            Registry::parse(include_str!("../../../registry.example.toml")).unwrap().actions.into_iter().filter(|a| a.network).collect();
        let harness = egui_kittest::Harness::new_ui(|ui| {
            page.ui(ui, &actions);
        });
        for text in ["Visitor", "NEW", "Old tablet", "Mark as known", "Forget", "Restart modem"] {
            harness.get_by_label(text);
        }
    }

    #[test]
    fn maintenance_page_offers_install_cleanup_and_caches() {
        use control_room_core::maintenance::{self, Cache, CacheKind, Status};
        use egui_kittest::kittest::Queryable;
        let registry = Registry::parse(
            "[[host]]\nid='pc'\nname='PC'\n[[action]]\nhost='pc'\nname='Clean up'\nrisk='confirm'\nterminal=true\nrun='clean-all'\n",
        )
        .unwrap();
        let status = Status {
            clean: maintenance::parse_clean(&[
                "journal_bytes=3000000000",
                "journal_cap_bytes=1073741824",
                "coredump_bytes=700000000",
                "coredump_count=12",
            ]),
            caches: vec![Cache {
                path: "/home/u/.var/app/org.mozilla.firefox/cache".into(),
                bytes: 13_000_000_000,
                kind: CacheKind::Flatpak("org.mozilla.firefox".into()),
            }],
            ..Default::default()
        };
        let mut page = MaintenancePage::with_status(Arc::new(registry), "/home/u", vec![("pc", status)]);
        let requests = std::cell::RefCell::new(Vec::new());
        let mut harness = egui_kittest::Harness::new_ui(|ui| requests.borrow_mut().extend(page.ui(ui)));
        harness.run();
        for text in ["Health helper not installed", "Install helper", "Journal", "Coredumps", "Firefox", "12.1 GB"] {
            harness.get_by_label(text);
        }
        harness.get_by_label("Clean up").click();
        harness.run();
        assert!(matches!(requests.borrow().last(), Some(Request::Action(0, a)) if a.name == "Clean up"));
        harness.get_by_label("Clear").click();
        harness.run();
        assert!(matches!(requests.borrow().last(), Some(Request::Run { risk: Risk::Confirm, .. })));
    }

    #[test]
    fn maintenance_page_says_where_to_get_clean_all() {
        use control_room_core::maintenance::Status;
        use egui_kittest::kittest::Queryable;
        let registry = Registry::parse("[[host]]\nid='pc'\nname='PC'\n").unwrap();
        let status = Status { clean_missing: true, ..Default::default() };
        let mut page = MaintenancePage::with_status(Arc::new(registry), "/home/u", vec![("pc", status)]);
        let harness = egui_kittest::Harness::new_ui(|ui| {
            page.ui(ui);
        });
        harness.get_by_label("Get clean-all");
    }

    /// The README screenshots: the whole window with sample data, no probes and
    /// nothing read from this machine. Needs a GPU, so it only runs on request:
    /// `cargo test -p control-room screenshots -- --ignored`
    #[test]
    #[ignore]
    fn screenshots() {
        use control_room_core::hardware;
        use control_room_core::maintenance::{self, Cache, CacheKind, Status};
        use control_room_core::syncthing::{Conflict, FileInfo, Folder, Overview, Peer};

        let registry = Arc::new(Registry::parse(include_str!("../../../registry.example.toml")).unwrap().for_machine("my-desktop"));
        let unit = |id: &str, active: &str, sub: &str, result: &str| {
            format!("Id={id}\nLoadState=loaded\nActiveState={active}\nSubState={sub}\nResult={result}\nUnitFileState=enabled\n\n")
        };
        let gib = 1u64 << 30;
        let desktop = format!(
            "@@metrics\nload=2.10\ncores=16\nuptime_s=187000\nmem_total_kb=32000000\nmem_avail_kb=19500000\ntemp_mc=58000\n\
             @@gpus\n0000:03:00.0|awake|{}|{}|Example [Radeon RX 9070]\n\
             @@failed\n@@discover\n@@disks\n/dev/nvme0n1p3 {} {} 0 52% /\n/dev/nvme0n1p3 {} {} 0 52% /home\n\
             @@units_system\n{}@@units_user\n{}{}@@check 0\n9 days ago\n@@rc 1\n@@check 1\nnothing pending\n@@rc 0\n",
            5 * gib,
            16 * gib,
            1800 * gib,
            940 * gib,
            1800 * gib,
            940 * gib,
            unit("ollama.service", "active", "running", "success"),
            unit("syncthing.service", "active", "running", "success"),
            unit("control-room-network.timer", "active", "waiting", "success"),
        );
        let server = format!(
            "@@metrics\nload=0.40\ncores=4\nuptime_s=1300000\nmem_total_kb=8000000\nmem_avail_kb=3100000\ntemp_mc=47000\n\
             @@failed\n@@discover\n@@disks\n/dev/sda2 {} {} 0 20% /\n/dev/sdb1 {} {} 0 81% /srv/data\n\
             @@units_system\n{}{}@@units_user\n{}@@check 0\n0 failed\n@@rc 0\n",
            230 * gib,
            46 * gib,
            3700 * gib,
            3000 * gib,
            unit("home-assistant.service", "active", "running", "success"),
            unit("podman-auto-update.timer", "active", "waiting", "success"),
            unit("nextcloud.service", "active", "running", "success"),
        );
        let states: States = Arc::default();
        for (id, output) in [("desktop", desktop), ("homeserver", server)] {
            let checks: Vec<&control_room_core::registry::Check> = registry.checks.iter().filter(|c| c.host == id).collect();
            let snapshot = probe::parse_output(&output, &checks);
            states.lock().unwrap().insert(id.into(), HostState { snapshot: Some(snapshot), error: None, updated: Some(Instant::now()) });
        }

        let now = exec::unix_now();
        let mut network = sample_report();
        for device in &mut network.devices {
            device.last_seen = if device.online { now } else { now - 3 * 86_400 };
        }
        network.devices.extend([
            network::Device {
                name: "Home server".into(),
                ip: "10.0.0.10".into(),
                mac: "00:00:00:00:00:10".into(),
                ..network.devices[1].clone()
            },
            network::Device { name: "Phone".into(), ip: "10.0.0.23".into(), mac: "00:00:00:00:00:23".into(), ..network.devices[1].clone() },
        ]);

        let conflict = Conflict {
            folder_id: "notes".into(),
            folder: "Notes".into(),
            name: "plan.md".into(),
            original: "/nonexistent/plan.md".into(),
            copy: "/nonexistent/plan.sync-conflict-20261101-101500-ABCDEFG.md".into(),
            current_file: Some(FileInfo { size: 1830, modified: now - 5 * 3600 }),
            copy_file: Some(FileInfo { size: 1912, modified: now - 2 * 3600 }),
            from: "Laptop".into(),
            current_from: Some("Phone".into()),
            can_replace: true,
            identical: Some(false),
            extra_lines: Some((1, 4)),
        };
        let folder = |id: &str, label: &str, kind: &str| Folder {
            id: id.into(),
            label: label.into(),
            kind: kind.into(),
            state: "idle".into(),
            ..Default::default()
        };
        let syncthing = SyncthingPage::with_overview(Overview {
            folders: vec![folder("notes", "Notes", "sendreceive"), folder("photos", "Phone photos", "receiveonly")],
            peers: vec![
                Peer { name: "Laptop".into(), connected: true, paused: false, completion: 100.0 },
                Peer { name: "Phone".into(), connected: false, paused: false, completion: 96.0 },
            ],
            conflicts: vec![conflict],
        });

        let health = maintenance::parse_health(&[
            "version\t2",
            &format!("collected\t{}", now - 3600),
            "disk\tnvme0n1\tExample NVMe 2TB\t0\tok\t41\t3\t5210\t\t0\t611",
            "disk\tsda\tExample HDD 4TB\t1\tok\t36\t\t20311\t0\t\t1402",
            &format!("fs\t/\t0\t{}\tfinished\t0\t0", now - 9 * 86_400),
        ]);
        let timer = maintenance_timer();
        let status = Status {
            health,
            clean: maintenance::parse_clean(&[
                "journal_bytes=1900000000",
                "journal_cap_bytes=1073741824",
                "coredump_bytes=0",
                "coredump_count=0",
            ]),
            caches: vec![
                Cache { path: "/home/u/.cache/pip".into(), bytes: 2_400_000_000, kind: CacheKind::Xdg },
                Cache {
                    path: "/home/u/.var/app/org.mozilla.firefox/cache".into(),
                    bytes: 1_100_000_000,
                    kind: CacheKind::Flatpak("org.mozilla.firefox".into()),
                },
            ],
            timers: [(maintenance::HEALTH_TIMER.to_string(), timer.clone()), (maintenance::SCRUB_TIMER.to_string(), timer)].into(),
            ..Default::default()
        };
        let server_status = Status {
            health: maintenance::parse_health(&[
                "version\t2",
                &format!("collected\t{}", now - 7200),
                "disk\tsdb\tExample HDD 4TB\t1\tok\t39\t\t31877\t0\t\t210",
            ]),
            clean: maintenance::parse_clean(&[
                "journal_bytes=420000000",
                "journal_cap_bytes=1073741824",
                "coredump_bytes=0",
                "coredump_count=0",
            ]),
            timers: [(maintenance::HEALTH_TIMER.to_string(), maintenance_timer())].into(),
            ..Default::default()
        };
        let maintenance =
            MaintenancePage::with_status(registry.clone(), "/home/u", vec![("desktop", status), ("homeserver", server_status)]);

        let hardware = HardwarePage::with_report(hardware::parse(
            "@@group System\n@@item Example B650 board|Motherboard\nf:BIOS=F12\nv:Kernel=6.18.4\n\
             @@group Graphics\n@@item Radeon RX 9070 XT|GPU card1\nd:Driver=amdgpu\nf:VBIOS=113-EXT\nv:Mesa=25.3.2\n\
             @@group Storage\n@@item Example NVMe 2TB|SSD\nf:Firmware=3B2QGXA7\nu:Update available=3B2QGXA7 → 4B2QGXA7\n",
        ));

        let ctx = egui::Context::default();
        let settings = Settings::default();
        let mut app = ControlRoom {
            registry: registry.clone(),
            states,
            wake: Vec::new(),
            jobs: Jobs::load(None, settings.history_runs, settings.history_lines),
            shared_settings: Arc::new(Mutex::new(settings.clone())),
            settings,
            settings_dirty: false,
            running_jobs: 0,
            page: Page::Overview,
            pending: None,
            scripts: Vec::new(),
            script_args: HashMap::new(),
            filter: String::new(),
            selected_job: None,
            dock_job: None,
            close_asked: false,
            allow_close: false,
            notice: None,
            network: NetworkPage::with_report(network),
            syncthing,
            maintenance,
            hardware,
            failure_logs: Arc::default(),
            open_logs: HashSet::new(),
            logo: None,
        };
        drop(ctx);

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/screenshots");
        std::fs::create_dir_all(&dir).unwrap();
        let pages = [
            ("overview", Page::Overview),
            ("host", Page::Host(0)),
            ("network", Page::Network),
            ("syncthing", Page::Syncthing),
            ("maintenance", Page::Maintenance),
            ("hardware", Page::Hardware),
        ];
        for (name, page) in pages {
            app.page = page;
            app.logo = None; // each harness has its own textures
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1200.0, 700.0))
                .with_theme(egui::Theme::Dark)
                .with_context_setup(install_fonts)
                .wgpu()
                .build_ui(|ui| app.draw(ui));
            harness.run_steps(4);
            harness.render().unwrap().save(dir.join(format!("{name}.png"))).unwrap();
        }
    }

    fn maintenance_timer() -> probe::UnitState {
        probe::UnitState { load: "loaded".into(), active: "active".into(), sub: "waiting".into(), ..Default::default() }
    }

    #[test]
    fn heat_runs_green_to_amber_to_red() {
        assert_eq!(heat(0.2, 0.5, 0.9), GREEN);
        assert_eq!(heat(0.7, 0.5, 0.9), AMBER);
        assert_eq!(heat(1.0, 0.5, 0.9), RED);
    }
}
