//! The Hardware page: every device of this machine with its driver, firmware
//! and package versions. Only the machine running the app is read.

use crate::{AMBER, CYAN, GREY, PERIWINKLE, PINK, RED, SKY, VIOLET, WHITE, age, page_title};
use control_room_core::exec;
use control_room_core::hardware::{self, FieldKind, Group, Report};
use eframe::egui::{self, Color32, RichText};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    report: Option<Report>,
    error: Option<String>,
    loading: bool,
}

pub struct HardwarePage {
    state: Arc<Mutex<State>>,
    filter: String,
    started: bool,
}

const GROUP_COLORS: [Color32; 6] = [SKY, PINK, CYAN, VIOLET, PERIWINKLE, Color32::from_rgb(255, 170, 110)];

fn kind_color(kind: FieldKind) -> Color32 {
    match kind {
        FieldKind::Version => VIOLET,
        FieldKind::Driver => CYAN,
        FieldKind::Firmware => PINK,
        FieldKind::Update => AMBER,
        FieldKind::Plain => WHITE,
    }
}

impl HardwarePage {
    pub fn new() -> Self {
        Self { state: Arc::default(), filter: String::new(), started: false }
    }

    #[cfg(test)]
    pub fn with_report(report: Report) -> Self {
        let state = State { report: Some(report), ..Default::default() };
        Self { state: Arc::new(Mutex::new(state)), filter: String::new(), started: true }
    }

    fn load(&self, ctx: &egui::Context) {
        if let Ok(mut s) = self.state.lock() {
            if s.loading {
                return;
            }
            s.loading = true;
        }
        let (state, repaint) = (self.state.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = hardware::collect();
            if let Ok(mut s) = state.lock() {
                s.loading = false;
                match result {
                    Ok(report) => {
                        s.report = Some(report);
                        s.error = None;
                    }
                    Err(e) => s.error = Some(e),
                }
            }
            repaint.request_repaint();
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        if !self.started {
            self.started = true;
            self.load(ui.ctx());
        }
        let (report, error, loading) = match self.state.lock() {
            Ok(s) => (s.report.clone(), s.error.clone(), s.loading),
            Err(_) => (None, None, false),
        };
        ui.horizontal(|ui| {
            page_title(ui, "Hardware");
            if loading {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!loading, egui::Button::new(RichText::new("Refresh").color(SKY))).clicked() {
                    self.load(ui.ctx());
                }
                if let Some(report) = &report
                    && ui.button(RichText::new("Copy as text").color(CYAN)).clicked()
                {
                    ui.ctx().copy_text(report.to_text());
                }
                if let Some(report) = &report {
                    ui.colored_label(GREY, format!("read {} ago", age(exec::unix_now().saturating_sub(report.collected))));
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(GREY, "This machine only, read without root.");
            ui.label(RichText::new("driver").color(CYAN));
            ui.label(RichText::new("firmware").color(PINK));
            ui.label(RichText::new("version").color(VIOLET));
            ui.label(RichText::new("update available").color(AMBER));
        });
        ui.horizontal(|ui| {
            ui.colored_label(CYAN, "Filter");
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("amdgpu, firmware, nvme…").desired_width(260.0));
            if !self.filter.is_empty() && ui.small_button("Clear").clicked() {
                self.filter.clear();
            }
        });
        if let Some(error) = &error {
            ui.colored_label(RED, format!("Could not read hardware: {error}"));
        }
        let Some(report) = report else {
            if error.is_none() {
                ui.colored_label(GREY, "Reading hardware…");
            }
            return;
        };
        ui.add_space(4.0);
        let needle = self.filter.trim().to_lowercase();
        let searching = !needle.is_empty();
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (index, group) in report.groups.iter().enumerate() {
                let group = filtered(group, &needle);
                if group.items.is_empty() {
                    continue;
                }
                let tint = GROUP_COLORS[index % GROUP_COLORS.len()];
                egui::CollapsingHeader::new(RichText::new(&group.title).size(17.0).strong().color(tint))
                    .id_salt(("hw_group", &group.title))
                    .default_open(group.title == "System")
                    .open(searching.then_some(true))
                    .show(ui, |ui| {
                        for (n, item) in group.items.iter().enumerate() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(&item.title).strong().color(WHITE));
                                if !item.kind.is_empty() {
                                    ui.label(RichText::new(&item.kind).color(tint.gamma_multiply(0.8)));
                                }
                            });
                            egui::Grid::new(("hw_item", &group.title, n)).num_columns(2).spacing([14.0, 2.0]).show(ui, |ui| {
                                for field in &item.fields {
                                    ui.horizontal(|ui| {
                                        ui.add_space(14.0);
                                        ui.label(RichText::new(&field.label).color(GREY));
                                    });
                                    ui.add(
                                        egui::Label::new(RichText::new(&field.value).monospace().color(kind_color(field.kind)))
                                            .wrap(),
                                    );
                                    ui.end_row();
                                }
                            });
                            ui.add_space(5.0);
                        }
                    });
                ui.add_space(4.0);
            }
        });
    }
}

/// Keeps items whose title, kind or any field matches. A matching group title keeps everything.
fn filtered(group: &Group, needle: &str) -> Group {
    if needle.is_empty() || group.title.to_lowercase().contains(needle) {
        return group.clone();
    }
    let items = group
        .items
        .iter()
        .filter(|item| {
            item.title.to_lowercase().contains(needle)
                || item.kind.to_lowercase().contains(needle)
                || item.fields.iter().any(|f| f.label.to_lowercase().contains(needle) || f.value.to_lowercase().contains(needle))
        })
        .cloned()
        .collect();
    Group { title: group.title.clone(), items }
}
