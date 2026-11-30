//! The Network page: live connection quality and devices on the home network.

use crate::{AMBER, CYAN, GREEN, GREY, RED, SKY, WHITE, age, heat, metric, page_title, section};
use control_room_core::exec;
use control_room_core::network::{self, Device, Report};
use control_room_core::registry::{Action, Registry, Risk};
use control_room_core::settings::Settings;
use eframe::egui::{self, RichText};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct NetState {
    report: Option<Report>,
    scanning: bool,
    error: Option<String>,
}

pub struct NetworkPage {
    state: Arc<Mutex<NetState>>,
    wake: Option<Sender<()>>,
    path: Option<PathBuf>,
    show_offline: bool,
    renaming: Option<(String, String)>,
    error: Option<String>,
}

/// Names for hosts this app already knows, by IP address.
pub fn host_labels(registry: &Registry) -> HashMap<String, String> {
    registry
        .hosts
        .iter()
        .filter_map(|host| {
            let ip = host.web.as_deref()?.strip_prefix("http://")?.split(':').next()?;
            (ip != "127.0.0.1").then(|| (ip.to_string(), host.name.clone()))
        })
        .collect()
}

impl NetworkPage {
    pub fn new(ctx: &egui::Context, registry: &Registry, settings: Arc<Mutex<Settings>>) -> Self {
        let state: Arc<Mutex<NetState>> = Arc::default();
        let path = network::store_path();
        let (tx, rx) = mpsc::channel();
        let labels = host_labels(registry);
        let (shared, store, repaint) = (state.clone(), path.clone(), ctx.clone());
        std::thread::spawn(move || {
            let Some(store) = store else { return };
            loop {
                if let Ok(mut s) = shared.lock() {
                    s.scanning = true;
                }
                repaint.request_repaint();
                let result = network::scan(&store, &labels, true);
                if let Ok(mut s) = shared.lock() {
                    s.scanning = false;
                    match result {
                        Ok((report, new)) => {
                            s.report = Some(report);
                            s.error = None;
                            for device in new {
                                let body = format!("{} at {}", device.name, device.ip);
                                let _ = exec::desktop_notification("New device on your network", &body);
                            }
                        }
                        Err(error) => s.error = Some(error),
                    }
                }
                repaint.request_repaint();
                let secs = settings.lock().map_or(120, |s| s.network_poll_secs);
                match rx.recv_timeout(Duration::from_secs(secs)) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) => while rx.try_recv().is_ok() {},
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self { state, wake: Some(tx), path, show_offline: true, renaming: None, error: None }
    }

    #[cfg(test)]
    pub fn with_report(report: Report) -> Self {
        let state = NetState { report: Some(report), ..Default::default() };
        Self {
            state: Arc::new(Mutex::new(state)),
            wake: None,
            path: None,
            show_offline: true,
            renaming: None,
            error: None,
        }
    }

    pub fn new_devices(&self) -> usize {
        self.state
            .lock()
            .ok()
            .and_then(|s| s.report.as_ref().map(|r| r.devices.iter().filter(|d| d.is_new).count()))
            .unwrap_or(0)
    }

    fn update_device(&self, mac: &str, change: impl FnOnce(&mut Device)) {
        if let Ok(mut s) = self.state.lock()
            && let Some(device) = s.report.as_mut().and_then(|r| r.devices.iter_mut().find(|d| d.mac == mac))
        {
            change(device);
        }
    }

    /// True when the last scan could not reach the internet at all.
    pub fn internet_down(&self) -> bool {
        self.state
            .lock()
            .ok()
            .and_then(|s| s.report.as_ref().map(|r| r.internet_ping.avg_ms.is_none()))
            .unwrap_or(false)
    }

    /// Draws the page. Returns a network action the user clicked.
    pub fn ui(&mut self, ui: &mut egui::Ui, actions: &[Action]) -> Option<Action> {
        let mut clicked = None;
        let (report, scanning, scan_error) = match self.state.lock() {
            Ok(s) => (s.report.clone(), s.scanning, s.error.clone()),
            Err(_) => return None,
        };
        ui.horizontal(|ui| {
            page_title(ui, "Network");
            if scanning {
                ui.spinner();
                ui.colored_label(AMBER, "Scanning…");
            } else if ui.add_enabled(self.wake.is_some(), egui::Button::new("Scan now")).clicked()
                && let Some(wake) = &self.wake
            {
                let _ = wake.send(());
            }
            if let Some(report) = &report {
                let ago = exec::unix_now().saturating_sub(report.scanned_at);
                ui.label(RichText::new(format!("updated {} ago", age(ago))).color(GREY));
            }
        });
        for error in [&scan_error, &self.error].into_iter().flatten() {
            ui.colored_label(RED, error);
        }
        if !actions.is_empty() {
            ui.horizontal_wrapped(|ui| {
                for action in actions {
                    let text = RichText::new(&action.name);
                    let text = if action.risk == Risk::Danger { text.color(RED) } else { text.color(CYAN) };
                    if ui.button(text).on_hover_text(&action.desc).clicked() {
                        clicked = Some(action.clone());
                    }
                }
            });
        }
        let Some(report) = report else {
            ui.label("Running the first scan, this takes about 15 seconds.");
            return clicked;
        };
        connection(ui, &report);
        ui.add_space(6.0);
        let online = report.devices.iter().filter(|d| d.online).count();
        let offline = report.devices.len() - online;
        section(ui, &format!("Devices ({online} online, {offline} offline)"));
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.show_offline, "Show offline devices");
            ui.label(RichText::new("Phones can look offline while asleep. Private addresses hide the maker.").color(GREY));
        });
        ui.add_space(3.0);
        let now = exec::unix_now();
        egui::ScrollArea::both().id_salt("devices").auto_shrink(false).show(ui, |ui| {
            egui::Grid::new("device_grid").striped(true).num_columns(6).spacing([14.0, 5.0]).show(ui, |ui| {
                for head in ["", "Device", "IP", "Maker", "Last seen", ""] {
                    ui.label(RichText::new(head).strong().color(CYAN));
                }
                ui.end_row();
                let show_offline = self.show_offline;
                for device in report.devices.iter().filter(|d| d.online || show_offline) {
                    self.device_row(ui, device, now);
                    ui.end_row();
                }
            });
        });
        clicked
    }

    fn device_row(&mut self, ui: &mut egui::Ui, device: &Device, now: u64) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.5, if device.online { GREEN } else { GREY });
        let editing = self.renaming.as_ref().is_some_and(|(mac, _)| mac == &device.mac);
        if editing {
            let mut commit = false;
            let mut cancel = false;
            ui.horizontal(|ui| {
                if let Some((_, text)) = &mut self.renaming {
                    let field = ui.add(egui::TextEdit::singleline(text).desired_width(170.0));
                    commit = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                }
                commit |= ui.small_button(RichText::new("Save").color(GREEN)).clicked();
                cancel = ui.small_button("Cancel").clicked();
            });
            if cancel {
                self.renaming = None;
            } else if commit && let Some((mac, text)) = self.renaming.take() {
                self.save_name(&mac, &text);
            }
        } else {
            ui.horizontal(|ui| {
                let tint = if device.online { WHITE } else { GREY };
                ui.label(RichText::new(&device.name).strong().color(tint)).on_hover_text(&device.mac);
                if device.is_new {
                    ui.label(RichText::new("NEW").strong().color(AMBER));
                }
            });
        }
        ui.label(RichText::new(&device.ip).monospace().color(if device.online { SKY } else { GREY }));
        let maker = match (&device.vendor, device.private_mac) {
            (Some(vendor), _) => vendor.as_str(),
            (None, true) => "Private address",
            (None, false) => "Unknown",
        };
        ui.allocate_ui_with_layout(egui::vec2(230.0, 18.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_width(230.0);
            ui.add(egui::Label::new(RichText::new(maker).color(GREY)).truncate()).on_hover_text(maker);
        });
        let seen = if device.online { "now".to_string() } else { format!("{} ago", age(now.saturating_sub(device.last_seen))) };
        ui.label(RichText::new(seen).color(if device.online { GREEN } else { GREY }));
        ui.horizontal(|ui| {
            if ui.small_button("Rename").clicked() {
                self.renaming = Some((device.mac.clone(), device.custom_name.clone().unwrap_or_else(|| device.name.clone())));
            }
            if device.is_new && ui.small_button(RichText::new("Mark as known").color(GREEN)).clicked() {
                self.mark_known(&device.mac);
            }
            if !device.online && ui.small_button(RichText::new("Forget").color(RED)).clicked() {
                self.forget(&device.mac);
            }
        });
    }

    fn save_name(&mut self, mac: &str, text: &str) {
        let Some(path) = &self.path else { return };
        self.error = network::rename(path, mac, text).err();
        if self.error.is_none() {
            let name = text.trim().to_string();
            self.update_device(mac, |d| {
                d.is_new = false;
                if !name.is_empty() {
                    d.name = name.clone();
                    d.custom_name = Some(name);
                }
            });
        }
    }

    fn mark_known(&mut self, mac: &str) {
        let Some(path) = &self.path else { return };
        self.error = network::acknowledge(path, mac).err();
        if self.error.is_none() {
            self.update_device(mac, |d| d.is_new = false);
        }
    }

    fn forget(&mut self, mac: &str) {
        let Some(path) = &self.path else { return };
        self.error = network::forget(path, mac).err();
        if self.error.is_none()
            && let Ok(mut s) = self.state.lock()
            && let Some(report) = &mut s.report
        {
            report.devices.retain(|d| d.mac != mac);
        }
    }
}

fn ping_text(ping: &network::Ping) -> (String, String) {
    match ping.avg_ms {
        Some(ms) => (format!("{ms:.1} ms"), format!("{:.0}% loss", ping.loss)),
        None => ("down".into(), String::new()),
    }
}

fn connection(ui: &mut egui::Ui, report: &Report) {
    section(ui, "Connection");
    ui.horizontal_wrapped(|ui| {
        let router = ping_text(&report.gateway_ping);
        let tint = ping_color(&report.gateway_ping, 2.0, 20.0);
        metric(ui, "Router", router.0, router.1, tint);
        ui.separator();
        let internet = ping_text(&report.internet_ping);
        let tint = ping_color(&report.internet_ping, 25.0, 150.0);
        metric(ui, "Internet", internet.0, internet.1, tint);
        ui.separator();
        match report.dns_ms {
            Some(ms) => metric(ui, "DNS", format!("{ms} ms"), String::new(), heat(ms as f64, 40.0, 500.0)),
            None => metric(ui, "DNS", "failing".into(), String::new(), RED),
        }
        ui.separator();
        if let Some(speed) = report.link_mbps {
            let tint = if speed >= 1000 { GREEN } else if speed >= 100 { AMBER } else { RED };
            let text = if speed >= 1000 { format!("{:.1} Gb/s", speed as f32 / 1000.0) } else { format!("{speed} Mb/s") };
            metric(ui, "Link", text, report.iface.clone(), tint);
            ui.separator();
        }
        metric(ui, "This PC", report.ip.clone(), String::new(), SKY);
        ui.separator();
        metric(ui, "Router IP", report.gateway.clone(), String::new(), SKY);
        ui.separator();
        metric(ui, "Public IP", report.public_ip.clone().unwrap_or_else(|| "unknown".into()), String::new(), SKY);
    });
}

fn ping_color(ping: &network::Ping, good: f64, bad: f64) -> egui::Color32 {
    match ping.avg_ms {
        None => RED,
        Some(_) if ping.loss >= 5.0 => heat(ping.loss as f64, 0.0, 20.0),
        Some(ms) => heat(ms as f64, good, bad),
    }
}
