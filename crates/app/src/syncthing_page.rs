//! The Syncthing page: what is wrong in plain words, and one-click conflict choices.

use crate::{AMBER, CYAN, GREEN, GREY, RED, SKY, VIOLET, WHITE, age, metric, page_title, section};
use control_room_core::exec;
use control_room_core::merge::{self, Part, Pick};
use control_room_core::syncthing::{self, Api, Choice, Conflict, FileInfo, Folder, FolderChange, Overview};
use eframe::egui::{self, Color32, RichText};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const POLL_SECS: u64 = 60;

#[derive(Default)]
struct SyncState {
    overview: Option<Overview>,
    loading: bool,
    working: bool,
    error: Option<String>,
    message: Option<(bool, String)>,
}

enum Intent {
    Ask(PathBuf, Choice),
    Apply(Conflict, Choice),
    Cancel,
    Open(PathBuf),
    Merge(Conflict),
}

struct MergeView {
    conflict: Conflict,
    parts: Vec<Part>,
    picks: Vec<Option<Pick>>,
}

/// A sync mode change waiting for the user's yes.
struct ModeChange {
    id: String,
    label: String,
    mode: String,
    warning: String,
}

pub struct SyncthingPage {
    state: Arc<Mutex<SyncState>>,
    /// `true` also asks Syncthing to rescan its folders.
    wake: Option<Sender<bool>>,
    config: Option<PathBuf>,
    confirm: Option<(PathBuf, Choice)>,
    confirm_identical: bool,
    merge: Option<MergeView>,
    mode_change: Option<ModeChange>,
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

fn banner(ui: &mut egui::Ui, tint: Color32, title: &str, detail: &str) {
    egui::Frame::new().fill(tint.gamma_multiply(0.14)).stroke(egui::Stroke::new(1.0, tint)).corner_radius(6).inner_margin(10).show(
        ui,
        |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(18.0).strong().color(tint));
            if !detail.is_empty() {
                ui.label(RichText::new(detail).color(WHITE));
            }
        },
    );
}

fn folder_status(folder: &Folder) -> (Color32, String) {
    if folder.paused {
        return (GREY, "Paused".into());
    }
    if !folder.errors.is_empty() {
        return (RED, format!("{} files can't sync", folder.errors.len()));
    }
    match folder.state.as_str() {
        "error" => (RED, "Has an error".into()),
        "syncing" | "sync-preparing" => (SKY, format!("Syncing, {} left", size(folder.need_bytes))),
        "scanning" | "scan-waiting" | "sync-waiting" => (SKY, "Checking for changes".into()),
        _ if folder.need_files > 0 => (AMBER, format!("{} files waiting", folder.need_files)),
        _ if folder.local_changes > 0 => (AMBER, format!("{} local changes not sent", folder.local_changes)),
        _ => (GREEN, "Up to date".into()),
    }
}

fn kind_label(kind: &str) -> &'static str {
    match kind {
        "sendreceive" => "Two-way",
        "receiveonly" => "Receive only",
        "sendonly" => "Send only",
        _ => "Encrypted",
    }
}

fn mode_warning(folder: &Folder, mode: &str) -> String {
    let effect = match mode {
        "receiveonly" => "This PC will stop sending changes. Anything edited here stays here.".to_string(),
        "sendonly" => "This PC will stop accepting changes from other devices.".to_string(),
        _ if folder.kind == "receiveonly" && folder.local_changes > 0 => format!(
            "This PC has {} local changes that were never sent. They will start syncing and can replace or conflict with other devices' files.",
            folder.local_changes
        ),
        _ => "Changes will sync in both directions.".to_string(),
    };
    format!("{effect} Other devices keep their own setting.")
}

fn code_block(ui: &mut egui::Ui, text: &str, tint: Color32) {
    if text.is_empty() {
        ui.label(RichText::new("(nothing here)").italics().color(GREY));
    } else {
        ui.label(RichText::new(text.trim_end_matches('\n')).monospace().size(12.5).color(tint));
    }
}

/// Shows the edges of an unchanged stretch and folds the middle.
fn unchanged(ui: &mut egui::Ui, text: &str) {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= 4 {
        code_block(ui, text, GREY);
        return;
    }
    code_block(ui, &lines[..2].join("\n"), GREY);
    ui.label(RichText::new(format!("… {} unchanged lines …", lines.len() - 4)).italics().color(CYAN));
    code_block(ui, &lines[lines.len() - 2..].join("\n"), GREY);
}

fn open(path: &Path) -> Option<String> {
    match std::process::Command::new("xdg-open").arg(path).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
            None
        }
        Err(error) => Some(format!("could not open the file: {error}")),
    }
}

impl SyncthingPage {
    pub fn new(ctx: &egui::Context) -> Self {
        let state: Arc<Mutex<SyncState>> = Arc::default();
        let config = syncthing::config_path();
        let (tx, rx) = mpsc::channel::<bool>();
        let (shared, path, repaint) = (state.clone(), config.clone(), ctx.clone());
        std::thread::spawn(move || {
            let Some(path) = path else { return };
            loop {
                if let Ok(mut s) = shared.lock() {
                    s.loading = true;
                }
                repaint.request_repaint();
                let result = syncthing::load(&path);
                if let Ok(mut s) = shared.lock() {
                    s.loading = false;
                    match result {
                        Ok(overview) => {
                            s.overview = Some(overview);
                            s.error = None;
                        }
                        Err(error) => s.error = Some(error),
                    }
                }
                repaint.request_repaint();
                match rx.recv_timeout(Duration::from_secs(POLL_SECS)) {
                    Ok(rescan) => {
                        let rescan = rescan | rx.try_iter().fold(false, |any, r| any | r);
                        if rescan && let Ok(api) = Api::open(&path) {
                            let _ = api.rescan(None);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self { state, wake: Some(tx), config, confirm: None, confirm_identical: false, merge: None, mode_change: None }
    }

    #[cfg(test)]
    pub fn with_overview(overview: Overview) -> Self {
        let state = SyncState { overview: Some(overview), ..Default::default() };
        Self {
            state: Arc::new(Mutex::new(state)),
            wake: None,
            config: None,
            confirm: None,
            confirm_identical: false,
            merge: None,
            mode_change: None,
        }
    }

    pub fn conflict_count(&self) -> usize {
        self.state.lock().ok().and_then(|s| s.overview.as_ref().map(|o| o.conflicts.len())).unwrap_or(0)
    }

    fn apply(&mut self, ctx: &egui::Context, items: Vec<(Conflict, Choice)>) {
        self.confirm = None;
        self.confirm_identical = false;
        if let Ok(mut s) = self.state.lock() {
            s.working = true;
            s.message = None;
        }
        let (shared, wake, config, repaint) = (self.state.clone(), self.wake.clone(), self.config.clone(), ctx.clone());
        std::thread::spawn(move || {
            let total = items.len();
            let mut failure = None;
            let mut done = Vec::new();
            for (conflict, choice) in &items {
                match syncthing::resolve(conflict, *choice, syncthing::trash) {
                    Ok(()) => done.push(conflict.copy.clone()),
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            if let Some(api) = config.and_then(|c| Api::open(&c).ok()) {
                let folders: BTreeSet<&str> = items.iter().map(|(c, _)| c.folder_id.as_str()).collect();
                for folder in folders {
                    let _ = api.rescan(Some(folder));
                }
            }
            if let Ok(mut s) = shared.lock() {
                s.working = false;
                if let Some(overview) = &mut s.overview {
                    overview.conflicts.retain(|c| !done.contains(&c.copy));
                }
                s.message = Some(match failure {
                    Some(error) => (false, error),
                    None if total == 1 => (true, "Done. The version you dropped is in the Trash.".into()),
                    None => (true, format!("Done. {total} extra copies are in the Trash.")),
                });
            }
            if let Some(wake) = wake {
                let _ = wake.send(false);
            }
            repaint.request_repaint();
        });
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let (overview, loading, working, error, message) = match self.state.lock() {
            Ok(s) => (s.overview.clone(), s.loading, s.working, s.error.clone(), s.message.clone()),
            Err(_) => return,
        };
        ui.horizontal(|ui| {
            page_title(ui, "Syncthing");
            if loading || working {
                ui.spinner();
                ui.colored_label(AMBER, if working { "Applying…" } else { "Checking…" });
            } else if ui.add_enabled(self.wake.is_some(), egui::Button::new("Check now")).clicked()
                && let Some(wake) = &self.wake
            {
                let _ = wake.send(true);
            }
        });
        if let Some((good, text)) = &message {
            ui.colored_label(if *good { GREEN } else { RED }, text);
        }
        ui.add_space(4.0);
        if let Some(error) = &error {
            banner(ui, RED, error, "Check that the Syncthing service is running on this PC.");
        }
        let Some(overview) = overview else {
            if error.is_none() {
                ui.label("Reading Syncthing…");
            }
            return;
        };
        if error.is_none() {
            summary(ui, &overview);
        }
        ui.add_space(4.0);
        if self.merge.is_some() {
            self.merge_ui(ui, working);
            return;
        }
        egui::ScrollArea::vertical().id_salt("syncthing").auto_shrink(false).show(ui, |ui| {
            if !overview.conflicts.is_empty() {
                self.conflicts(ui, &overview.conflicts, working);
                ui.add_space(6.0);
            }
            problems(ui, &overview);
            devices(ui, &overview);
            ui.add_space(6.0);
            self.folders(ui, &overview, working);
        });
    }

    fn conflicts(&mut self, ui: &mut egui::Ui, conflicts: &[Conflict], working: bool) {
        section(ui, &format!("Files to decide ({})", conflicts.len()));
        ui.label(
            RichText::new(
                "These files were changed in two places before they could sync, so there are two versions. \
                 Keep one or merge them. Anything you drop goes to the Trash, and the result syncs to your devices.",
            )
            .color(GREY),
        );
        ui.add_space(4.0);
        let identical: Vec<&Conflict> = conflicts.iter().filter(|c| c.identical == Some(true)).collect();
        if !identical.is_empty() {
            ui.horizontal(|ui| {
                if self.confirm_identical {
                    ui.colored_label(AMBER, format!("Move {} exact duplicates to the Trash?", identical.len()));
                    if ui.add_enabled(!working, egui::Button::new(RichText::new("Yes").color(GREEN))).clicked() {
                        let items = identical.iter().map(|c| ((*c).clone(), Choice::KeepCurrent)).collect();
                        let ctx = ui.ctx().clone();
                        self.apply(&ctx, items);
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_identical = false;
                    }
                } else if ui
                    .add_enabled(
                        !working,
                        egui::Button::new(RichText::new(format!("Clear {} exact duplicates", identical.len())).color(GREEN)),
                    )
                    .clicked()
                {
                    self.confirm_identical = true;
                }
            });
            ui.add_space(4.0);
        }
        let mut intent = None;
        for conflict in conflicts {
            let asking = self.confirm.as_ref().filter(|(path, _)| path == &conflict.copy).map(|(_, c)| *c);
            intent = conflict_card(ui, conflict, asking, working).or(intent);
            ui.add_space(4.0);
        }
        match intent {
            Some(Intent::Ask(path, choice)) => self.confirm = Some((path, choice)),
            Some(Intent::Apply(conflict, choice)) => {
                let ctx = ui.ctx().clone();
                self.apply(&ctx, vec![(conflict, choice)]);
            }
            Some(Intent::Cancel) => self.confirm = None,
            Some(Intent::Open(path)) => {
                if let Some(error) = open(&path)
                    && let Ok(mut s) = self.state.lock()
                {
                    s.message = Some((false, error));
                }
            }
            Some(Intent::Merge(conflict)) => self.start_merge(conflict),
            None => {}
        }
    }

    fn start_merge(&mut self, conflict: Conflict) {
        match syncthing::read_versions(&conflict) {
            Ok((current, copy)) => {
                let parts = merge::parts(&current, &copy);
                let picks = vec![None; merge::differences(&parts)];
                self.merge = Some(MergeView { conflict, parts, picks });
            }
            Err(error) => {
                if let Ok(mut s) = self.state.lock() {
                    s.message = Some((false, error));
                }
            }
        }
    }

    fn merge_ui(&mut self, ui: &mut egui::Ui, working: bool) {
        let Some(view) = &mut self.merge else { return };
        let total = view.picks.len();
        let decided = view.picks.iter().flatten().count();
        let merged = merge::build(&view.parts, &view.picks);
        let (mut save, mut cancel) = (false, false);
        let (current_name, copy_name) = version_names(&view.conflict);
        let short = |name: &str| name.trim_end_matches(" version").to_lowercase();
        section(ui, &format!("Merge {}", view.conflict.name));
        ui.horizontal_wrapped(|ui| {
            let tint = if decided == total { GREEN } else { AMBER };
            ui.label(RichText::new(format!("{decided} of {total} differences decided")).strong().color(tint));
            let button = egui::Button::new(RichText::new("Save merged file").strong().color(GREEN));
            save = ui.add_enabled(merged.is_some() && !working, button).clicked();
            cancel = ui.button("Cancel").clicked();
            ui.label(RichText::new("Both old versions go to the Trash when you save.").color(GREY));
        });
        ui.add_space(4.0);
        egui::ScrollArea::vertical().id_salt("merge").auto_shrink(false).show(ui, |ui| {
            let mut index = 0;
            for part in &view.parts {
                match part {
                    Part::Same(text) => unchanged(ui, text),
                    Part::Differ { current, copy } => {
                        let pick = &mut view.picks[index];
                        index += 1;
                        let border = if pick.is_some() { GREEN } else { AMBER };
                        egui::Frame::new().stroke(egui::Stroke::new(1.0, border)).corner_radius(5).inner_margin(7).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.columns(2, |columns| {
                                columns[0].label(RichText::new(current_name).strong().color(SKY));
                                code_block(&mut columns[0], current, SKY);
                                columns[1].label(RichText::new(copy_name).strong().color(AMBER));
                                code_block(&mut columns[1], copy, AMBER);
                            });
                            ui.horizontal(|ui| {
                                ui.selectable_value(
                                    pick,
                                    Some(Pick::Current),
                                    RichText::new(format!("Use {}", short(current_name))).color(SKY),
                                );
                                ui.selectable_value(
                                    pick,
                                    Some(Pick::Copy),
                                    RichText::new(format!("Use {}", short(copy_name))).color(AMBER),
                                );
                                ui.selectable_value(pick, Some(Pick::Both), RichText::new("Use both").color(VIOLET));
                            });
                        });
                        ui.add_space(3.0);
                    }
                }
            }
        });
        if cancel {
            self.merge = None;
        } else if save
            && let Some(text) = merged
            && let Some(view) = self.merge.take()
        {
            let ctx = ui.ctx().clone();
            self.save_merge(&ctx, view.conflict, text);
        }
    }

    fn save_merge(&mut self, ctx: &egui::Context, conflict: Conflict, text: String) {
        if let Ok(mut s) = self.state.lock() {
            s.working = true;
            s.message = None;
        }
        let (shared, wake, config, repaint) = (self.state.clone(), self.wake.clone(), self.config.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = syncthing::save_merged(&conflict, &text, syncthing::trash);
            if let Some(api) = config.and_then(|c| Api::open(&c).ok()) {
                let _ = api.rescan(Some(&conflict.folder_id));
            }
            if let Ok(mut s) = shared.lock() {
                s.working = false;
                if result.is_ok()
                    && let Some(overview) = &mut s.overview
                {
                    overview.conflicts.retain(|c| c.copy != conflict.copy);
                }
                s.message = Some(match result {
                    Ok(()) => (true, "Merged. Both old versions are in the Trash.".into()),
                    Err(error) => (false, error),
                });
            }
            if let Some(wake) = wake {
                let _ = wake.send(false);
            }
            repaint.request_repaint();
        });
    }

    fn change_folder(&self, ctx: &egui::Context, id: String, change: FolderChange) {
        if let Ok(mut s) = self.state.lock() {
            s.working = true;
            s.message = None;
        }
        let (shared, wake, config, repaint) = (self.state.clone(), self.wake.clone(), self.config.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result =
                config.ok_or("no Syncthing config".to_string()).and_then(|c| Api::open(&c)).and_then(|api| api.change_folder(&id, &change));
            if let Ok(mut s) = shared.lock() {
                s.working = false;
                s.message = Some(match result {
                    Ok(()) => (true, "Folder setting saved.".into()),
                    Err(error) => (false, error),
                });
            }
            if let Some(wake) = wake {
                let _ = wake.send(false);
            }
            repaint.request_repaint();
        });
    }

    fn folders(&mut self, ui: &mut egui::Ui, overview: &Overview, working: bool) {
        section(ui, "Folders");
        ui.label(RichText::new("Sync mode and history apply to this PC only.").color(GREY));
        if let Some(change) = &self.mode_change {
            let (mut yes, mut no) = (false, false);
            banner(ui, AMBER, &format!("Change {} to {}?", change.label, kind_label(&change.mode)), &change.warning);
            ui.horizontal(|ui| {
                yes = ui.add_enabled(!working, egui::Button::new(RichText::new("Yes, change it").color(GREEN))).clicked();
                no = ui.button("Cancel").clicked();
            });
            if no {
                self.mode_change = None;
            } else if yes && let Some(change) = self.mode_change.take() {
                self.change_folder(ui.ctx(), change.id, FolderChange::Mode(change.mode));
            }
            ui.add_space(4.0);
        }
        let mut version_change = None;
        egui::Grid::new("sync_folders").striped(true).num_columns(4).spacing([18.0, 5.0]).show(ui, |ui| {
            for head in ["Folder", "Status", "Sync mode", "Keep old versions"] {
                ui.label(RichText::new(head).strong().color(CYAN));
            }
            ui.end_row();
            for folder in &overview.folders {
                let (tint, status) = folder_status(folder);
                ui.label(RichText::new(&folder.label).strong().color(WHITE));
                ui.label(RichText::new(status).color(tint));
                let mut mode = folder.kind.clone();
                let editable = !working && matches!(mode.as_str(), "sendreceive" | "sendonly" | "receiveonly");
                ui.add_enabled_ui(editable, |ui| {
                    egui::ComboBox::from_id_salt(("sync_mode", &folder.id))
                        .selected_text(RichText::new(kind_label(&mode)).color(VIOLET))
                        .show_ui(ui, |ui| {
                            for option in ["sendreceive", "receiveonly", "sendonly"] {
                                ui.selectable_value(&mut mode, option.to_string(), kind_label(option));
                            }
                        })
                        .response
                        .widget_info(|| {
                            let name = format!("Sync mode for {}", folder.label);
                            egui::WidgetInfo::labeled(egui::Role::ComboBox, editable, name)
                        });
                });
                if mode != folder.kind {
                    self.mode_change =
                        Some(ModeChange { id: folder.id.clone(), label: folder.label.clone(), warning: mode_warning(folder, &mode), mode });
                }
                let mut keep = folder.versioning;
                let text = RichText::new(if keep { "On" } else { "Off" }).color(if keep { GREEN } else { GREY });
                if ui.add_enabled(!working, egui::Checkbox::new(&mut keep, text)).changed() {
                    version_change = Some((folder.id.clone(), keep));
                }
                ui.end_row();
            }
        });
        ui.label(
            RichText::new("Turning this on keeps up to 5 old versions per file for 30 days, in the folder's .stversions.").color(GREY),
        );
        if let Some((id, keep)) = version_change {
            self.change_folder(ui.ctx(), id, FolderChange::Versioning(keep));
        }
    }
}

fn summary(ui: &mut egui::Ui, overview: &Overview) {
    let conflicts = overview.conflicts.len();
    let errors: usize = overview.folders.iter().map(|f| f.errors.len()).sum();
    let busy = overview.folders.iter().any(|f| matches!(f.state.as_str(), "syncing" | "sync-preparing"));
    if errors > 0 {
        banner(ui, RED, &format!("{errors} files can't sync"), "See the reasons below.");
    } else if conflicts > 0 {
        let noun = if conflicts == 1 { "file needs" } else { "files need" };
        banner(ui, AMBER, &format!("{conflicts} {noun} a decision"), "Pick which version to keep below.");
    } else if busy {
        banner(ui, SKY, "Syncing", "Files are moving between your devices.");
    } else {
        banner(ui, GREEN, "Everything is in sync", "There is nothing you need to do.");
    }
}

/// Plain names for the two versions: (current file, conflict copy).
fn version_names(conflict: &Conflict) -> (&'static str, &'static str) {
    match (conflict.current_file, conflict.copy_file) {
        (Some(a), Some(b)) if a.modified > b.modified => ("Newer version", "Older version"),
        (Some(a), Some(b)) if b.modified > a.modified => ("Older version", "Newer version"),
        (Some(_), Some(_)) => ("Version A", "Version B"),
        _ => ("Missing version", "Saved version"),
    }
}

fn plural(count: usize) -> String {
    format!("{count} {}", if count == 1 { "line" } else { "lines" })
}

/// What the two versions contain, and which choice loses nothing.
fn advice(conflict: &Conflict) -> (Color32, String) {
    if conflict.identical == Some(true) {
        return (GREEN, "Both versions are identical, so keeping either one loses nothing.".into());
    }
    if conflict.current_file.is_none() {
        return (AMBER, "Only one version is left. Restore it unless you meant to delete this file.".into());
    }
    let Some((current, copy)) = conflict.extra_lines else {
        return (GREY, "This file can't be compared line by line. Open both versions to decide.".into());
    };
    let copy_is_newer = matches!((conflict.current_file, conflict.copy_file), (Some(a), Some(b)) if b.modified > a.modified);
    let (newer, older) = if copy_is_newer { (copy, current) } else { (current, copy) };
    match (newer, older) {
        (0, 0) => (GREEN, "Both versions have the same lines, only their order or spacing differs.".into()),
        (_, 0) => (GREEN, format!("Safe to keep newer: it has everything in the older version, plus {}.", plural(newer))),
        (0, _) => (
            AMBER,
            format!("The newer version is missing {} from the older one. Keep newer only if you removed them on purpose.", plural(older)),
        ),
        _ => (
            AMBER,
            format!(
                "Each version has something the other lacks: {} only in newer, {} only in older. Merge to keep both.",
                plural(newer),
                plural(older)
            ),
        ),
    }
}

struct Side<'a> {
    title: &'static str,
    tint: Color32,
    file: Option<FileInfo>,
    device: Option<&'a str>,
    path: &'a Path,
    keep: Option<(String, Choice)>,
}

fn version(ui: &mut egui::Ui, side: Side, conflict: &Conflict, enabled: bool) -> Option<Intent> {
    let now = exec::unix_now();
    ui.label(RichText::new(side.title).strong().color(side.tint));
    let Some(file) = side.file else {
        ui.label(RichText::new("No longer exists").color(GREY));
        return None;
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(format!("edited {} ago", age(now.saturating_sub(file.modified)))).color(WHITE));
        ui.label(RichText::new(size(file.size)).color(CYAN));
        if let Some(device) = side.device {
            ui.label(RichText::new(format!("on {device}")).color(VIOLET));
        }
    });
    let mut intent = None;
    ui.horizontal(|ui| {
        if ui.small_button("Open").clicked() {
            intent = Some(Intent::Open(side.path.to_path_buf()));
        }
        if let Some((label, choice)) = side.keep
            && ui.add_enabled(enabled, egui::Button::new(RichText::new(label).strong().color(side.tint))).clicked()
        {
            intent = Some(Intent::Ask(conflict.copy.clone(), choice));
        }
    });
    intent
}

fn conflict_card(ui: &mut egui::Ui, conflict: &Conflict, asking: Option<Choice>, working: bool) -> Option<Intent> {
    let mut intent = None;
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(&conflict.name).strong().size(15.0).color(WHITE));
            ui.label(RichText::new(&conflict.folder).color(VIOLET));
        });
        let (tint, text) = advice(conflict);
        ui.label(RichText::new(text).color(tint));
        ui.add_space(2.0);
        let (current, copy) = (conflict.current_file, conflict.copy_file);
        let (current_name, copy_name) = version_names(conflict);
        let keep_label = |name: &str| format!("Keep {}", name.trim_end_matches(" version").to_lowercase());
        // Device names only help when the two versions really came from different places.
        let devices_differ = conflict.current_from.as_deref().is_some_and(|d| d != conflict.from);
        let enabled = !working && asking.is_none();
        let current_side = Side {
            title: current_name,
            tint: if current_name == "Newer version" { GREEN } else { SKY },
            file: current,
            device: conflict.current_from.as_deref().filter(|_| devices_differ),
            path: &conflict.original,
            keep: current.map(|_| (keep_label(current_name), Choice::KeepCurrent)),
        };
        let copy_keep = match (conflict.can_replace, current.is_some()) {
            (true, true) => Some((keep_label(copy_name), Choice::KeepCopy)),
            (true, false) => Some(("Restore this version".to_string(), Choice::KeepCopy)),
            (false, _) => None,
        };
        let copy_side = Side {
            title: copy_name,
            tint: if copy_name == "Newer version" { GREEN } else { AMBER },
            file: copy,
            device: devices_differ.then_some(conflict.from.as_str()),
            path: &conflict.copy,
            keep: copy_keep,
        };
        let (left, right) = if copy_name == "Newer version" { (copy_side, current_side) } else { (current_side, copy_side) };
        ui.columns(2, |columns| {
            intent = version(&mut columns[0], left, conflict, enabled).or(intent.take());
            intent = version(&mut columns[1], right, conflict, enabled).or(intent.take());
        });
        ui.add_space(3.0);
        if let Some(choice) = asking {
            let (kept, dropped) = match choice {
                Choice::KeepCurrent => (current_name, copy_name),
                Choice::KeepCopy => (copy_name, current_name),
            };
            let question = if current.is_none() {
                match choice {
                    Choice::KeepCurrent => "Move the only remaining version to the Trash?".to_string(),
                    Choice::KeepCopy => "Restore this version?".to_string(),
                }
            } else {
                format!("Keep the {} and move the {} to the Trash?", kept.to_lowercase(), dropped.to_lowercase())
            };
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(AMBER, question);
                if ui.add_enabled(!working, egui::Button::new(RichText::new("Yes").color(GREEN))).clicked() {
                    intent = Some(Intent::Apply(conflict.clone(), choice));
                }
                if ui.button("Cancel").clicked() {
                    intent = Some(Intent::Cancel);
                }
            });
            return;
        }
        if conflict.can_replace
            && current.is_some()
            && copy.is_some()
            && conflict.identical == Some(false)
            && ui.add_enabled(!working, egui::Button::new(RichText::new("Merge both…").strong().color(VIOLET))).clicked()
        {
            intent = Some(Intent::Merge(conflict.clone()));
        }
        if current.is_none() && ui.add_enabled(!working, egui::Button::new(RichText::new("Discard this file").color(RED))).clicked() {
            intent = Some(Intent::Ask(conflict.copy.clone(), Choice::KeepCurrent));
        }
        if !conflict.can_replace {
            ui.label(RichText::new("This folder only receives, so it can't switch to the other version.").color(GREY));
        }
    });
    intent
}

fn problems(ui: &mut egui::Ui, overview: &Overview) {
    let failing: Vec<&Folder> = overview.folders.iter().filter(|f| !f.errors.is_empty()).collect();
    if failing.is_empty() {
        return;
    }
    section(ui, "Files that can't sync");
    for folder in failing {
        ui.label(RichText::new(&folder.label).strong().color(VIOLET));
        for (path, error) in &folder.errors {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(path).color(WHITE));
                ui.label(RichText::new(error).color(RED));
            });
        }
    }
    ui.add_space(6.0);
}

fn devices(ui: &mut egui::Ui, overview: &Overview) {
    section(ui, "Devices");
    ui.horizontal_wrapped(|ui| {
        for (index, peer) in overview.peers.iter().enumerate() {
            if index > 0 {
                ui.separator();
            }
            let (value, tint) = if peer.paused {
                ("paused".to_string(), GREY)
            } else if !peer.connected {
                ("away".to_string(), GREY)
            } else if peer.completion >= 100.0 {
                ("in sync".to_string(), GREEN)
            } else {
                (format!("{:.0}% synced", peer.completion), SKY)
            };
            metric(ui, &peer.name, value, String::new(), tint);
        }
    });
}
