//! The Secrets page. Everything decrypted lives in `Session`, which a
//! watchdog wipes on inactivity even while the window is minimized.

use crate::{AMBER, CYAN, GREEN, GREY, RED, SKY, WHITE, page_title, section};
use arboard::SetExtLinux;
use control_room_core::settings::Settings;
use control_room_core::vault::{self, Entry, Vault};
use eframe::egui::{self, RichText};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const IMPORT_NAME: &str = "Home network (network.md)";

struct Clip {
    board: arboard::Clipboard,
    value: Zeroizing<String>,
    deadline: Instant,
}

impl Clip {
    /// Leaves the clipboard alone if the user has copied something else since.
    fn wipe(mut self) {
        if self.board.get_text().is_ok_and(|text| Zeroizing::new(text).as_str() == self.value.as_str()) {
            let _ = self.board.clear();
        }
    }
}

struct Session {
    vault: Option<Vault>,
    draft: Option<Entry>,
    last_active: Instant,
    generation: u64,
    clip: Option<Clip>,
    auto_locked: bool,
}

impl Session {
    fn lock(&mut self) {
        self.vault = None;
        self.draft = None;
        self.generation += 1;
    }
}

enum Done {
    Opened(Vault),
    Saved { vault: Vault, generation: u64, message: &'static str },
    Failed(String),
}

enum Command {
    Save(Entry),
    Delete(u64),
    Import,
    ChangePassword,
}

pub struct SecretsPage {
    path: Option<PathBuf>,
    session: Arc<Mutex<Session>>,
    settings: Arc<Mutex<Settings>>,
    password: Zeroizing<String>,
    repeat: Zeroizing<String>,
    new_password: Zeroizing<String>,
    new_repeat: Zeroizing<String>,
    error: Option<String>,
    info: Option<String>,
    task: Option<Receiver<Done>>,
    revealed: HashSet<u64>,
    filter: String,
    confirm_delete: Option<u64>,
    show_change: bool,
    was_unlocked: bool,
}

impl SecretsPage {
    pub fn new(ctx: &egui::Context, path: Option<PathBuf>, settings: Arc<Mutex<Settings>>) -> Self {
        let session = Arc::new(Mutex::new(Session {
            vault: None,
            draft: None,
            last_active: Instant::now(),
            generation: 0,
            clip: None,
            auto_locked: false,
        }));
        let (watched, limits, repaint) = (Arc::downgrade(&session), settings.clone(), ctx.clone());
        std::thread::spawn(move || {
            while let Some(session) = watched.upgrade() {
                let minutes = limits.lock().map_or(5, |s| s.vault_lock_minutes);
                if let Ok(mut s) = session.lock() {
                    if s.vault.is_some() && s.last_active.elapsed() >= Duration::from_secs(minutes * 60) {
                        s.lock();
                        s.auto_locked = true;
                        repaint.request_repaint();
                    }
                    if s.clip.as_ref().is_some_and(|c| Instant::now() >= c.deadline)
                        && let Some(clip) = s.clip.take()
                    {
                        clip.wipe();
                    }
                }
                drop(session);
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        Self {
            path,
            session,
            settings,
            password: Zeroizing::default(),
            repeat: Zeroizing::default(),
            new_password: Zeroizing::default(),
            new_repeat: Zeroizing::default(),
            error: None,
            info: None,
            task: None,
            revealed: HashSet::new(),
            filter: String::new(),
            confirm_delete: None,
            show_change: false,
            was_unlocked: false,
        }
    }

    pub fn is_unlocked(&self) -> bool {
        self.session.lock().is_ok_and(|s| s.vault.is_some())
    }

    /// Called on exit so a copied secret doesn't outlive the app.
    pub fn shutdown(&self) {
        if let Ok(mut s) = self.session.lock() {
            s.lock();
            if let Some(clip) = s.clip.take() {
                clip.wipe();
            }
        }
    }

    /// Runs every frame on any page, so a lock also clears the typed fields.
    pub fn tick(&mut self, ctx: &egui::Context) {
        if let Some(task) = &self.task {
            match task.try_recv() {
                Ok(done) => {
                    self.task = None;
                    self.finish(done);
                }
                Err(TryRecvError::Empty) => ctx.request_repaint_after(Duration::from_millis(100)),
                Err(TryRecvError::Disconnected) => {
                    self.task = None;
                    self.error = Some("The vault operation stopped unexpectedly".into());
                }
            }
        }
        let unlocked = self.is_unlocked();
        if unlocked != self.was_unlocked {
            self.was_unlocked = unlocked;
            self.clear_inputs();
            self.revealed.clear();
            self.confirm_delete = None;
            self.show_change = false;
            ctx.memory_mut(|m| m.data.remove_by_type::<egui::text_edit::TextEditState>());
            if !unlocked && self.session.lock().is_ok_and(|mut s| std::mem::take(&mut s.auto_locked)) {
                self.info = Some("Locked after inactivity. Unsaved edits were discarded.".into());
            }
        }
    }

    fn clear_inputs(&mut self) {
        for field in [&mut self.password, &mut self.repeat, &mut self.new_password, &mut self.new_repeat] {
            *field = Zeroizing::default();
        }
    }

    fn finish(&mut self, done: Done) {
        match done {
            Done::Opened(vault) => {
                if let Ok(mut s) = self.session.lock() {
                    s.vault = Some(vault);
                    s.last_active = Instant::now();
                }
                self.error = None;
                self.info = None;
            }
            Done::Saved { vault, generation, message } => {
                if let Ok(mut s) = self.session.lock()
                    && s.generation == generation
                {
                    s.vault = Some(vault);
                    s.draft = None;
                }
                self.error = None;
                self.info = Some(message.into());
                self.show_change = false;
                self.new_password = Zeroizing::default();
                self.new_repeat = Zeroizing::default();
            }
            Done::Failed(error) => {
                self.password = Zeroizing::default();
                self.repeat = Zeroizing::default();
                self.error = Some(error);
            }
        }
    }

    fn spawn(&mut self, ctx: &egui::Context, job: impl FnOnce() -> Done + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let repaint = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(job());
            repaint.request_repaint();
        });
        self.task = Some(rx);
        self.error = None;
        self.info = None;
    }

    fn run(&mut self, ctx: &egui::Context, command: Command) {
        let Some((mut next, generation)) =
            self.session.lock().ok().and_then(|s| Some((s.vault.clone()?, s.generation)))
        else {
            return;
        };
        let password = Zeroizing::new(self.new_password.as_str().to_owned());
        let import = match command {
            Command::Import => match read_import() {
                Ok(text) => Some(text),
                Err(error) => {
                    self.error = Some(error);
                    return;
                }
            },
            _ => None,
        };
        self.spawn(ctx, move || {
            let (result, message) = match command {
                Command::Save(entry) => {
                    next.data.upsert(entry);
                    (next.save(), "Saved")
                }
                Command::Delete(id) => {
                    next.data.remove(id);
                    (next.save(), "Deleted")
                }
                Command::Import => {
                    let mut entry = Entry::default();
                    entry.name = IMPORT_NAME.into();
                    entry.notes = import.as_deref().map(|t| t.to_string()).unwrap_or_default();
                    next.data.upsert(entry);
                    (next.save(), "Imported. The original file was not changed.")
                }
                Command::ChangePassword => (next.change_password(&password), "Vault password changed"),
            };
            match result {
                Ok(()) => Done::Saved { vault: next, generation, message },
                Err(error) => Done::Failed(error.to_string()),
            }
        });
    }

    fn copy(&mut self, value: &str, what: &str) {
        let seconds = self.settings.lock().map_or(30, |s| s.clipboard_clear_secs);
        let result = arboard::Clipboard::new().and_then(|mut board| {
            board.set().exclude_from_history().text(value.to_owned())?;
            Ok(board)
        });
        match result {
            Ok(board) => {
                if let Ok(mut s) = self.session.lock() {
                    s.clip = Some(Clip {
                        board,
                        value: Zeroizing::new(value.to_owned()),
                        deadline: Instant::now() + Duration::from_secs(seconds),
                    });
                }
                self.info = Some(format!("{what} copied. Clipboard clears in {seconds}s."));
            }
            Err(error) => self.error = Some(format!("Could not copy: {error}")),
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        page_title(ui, "Secrets");
        let Some(path) = self.path.clone() else {
            ui.colored_label(RED, "No home directory, so the vault can't be stored.");
            return;
        };
        if self.is_unlocked() {
            let active = ui.input(|i| {
                i.events.iter().any(|e| {
                    matches!(
                        e,
                        egui::Event::Key { .. }
                            | egui::Event::Text(_)
                            | egui::Event::PointerButton { .. }
                            | egui::Event::MouseWheel { .. }
                    )
                })
            });
            if active && let Ok(mut s) = self.session.lock() {
                s.last_active = Instant::now();
            }
            self.unlocked_ui(ui);
        } else {
            self.locked_ui(ui, path);
        }
    }

    fn messages(&self, ui: &mut egui::Ui) {
        if let Some(error) = &self.error {
            ui.colored_label(RED, error);
        }
        if let Some(info) = &self.info {
            ui.colored_label(GREEN, info);
        }
        if self.task.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.colored_label(AMBER, "Working…");
            });
        }
    }

    fn locked_ui(&mut self, ui: &mut egui::Ui, path: PathBuf) {
        let exists = path.exists();
        ui.add_space(8.0);
        let busy = self.task.is_some();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_max_width(460.0);
            let heading = if exists { "Vault is locked" } else { "Create your vault" };
            ui.label(RichText::new(heading).size(18.0).strong().color(CYAN));
            if !exists {
                ui.label(RichText::new("This password encrypts your secrets. It can match your sudo password, but they stay separate.").color(GREY));
                ui.colored_label(AMBER, "There is no recovery if you forget it.");
            }
            ui.add_space(6.0);
            let first = ui.add_enabled(
                !busy,
                egui::TextEdit::singleline(&mut *self.password)
                    .password(true)
                    .hint_text("Vault password")
                    .desired_width(300.0),
            );
            let mut submit = first.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if !exists {
                let second = ui.add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut *self.repeat)
                        .password(true)
                        .hint_text("Repeat password")
                        .desired_width(300.0),
                );
                submit = second.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            }
            ui.add_space(4.0);
            let label = if exists { "Unlock" } else { "Create vault" };
            submit |= ui.add_enabled(!busy, egui::Button::new(RichText::new(label).color(GREEN))).clicked();
            if submit && !busy {
                let password = Zeroizing::new(self.password.as_str().to_owned());
                if exists {
                    let ctx = ui.ctx().clone();
                    self.spawn(&ctx, move || match Vault::open(&path, &password) {
                        Ok(vault) => Done::Opened(vault),
                        Err(error) => Done::Failed(error.to_string()),
                    });
                } else {
                    match vault::check_new_password(&self.password, &self.repeat) {
                        Ok(()) => {
                            let ctx = ui.ctx().clone();
                            self.spawn(&ctx, move || match Vault::create(&path, &password) {
                                Ok(vault) => Done::Opened(vault),
                                Err(error) => Done::Failed(error.to_string()),
                            });
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
            }
            self.messages(ui);
        });
    }

    fn unlocked_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let busy = self.task.is_some();
        let (entries, editing) = match self.session.lock() {
            Ok(s) => (s.vault.as_ref().map(|v| v.data.entries.clone()).unwrap_or_default(), s.draft.is_some()),
            Err(_) => return,
        };
        let can_import = import_path().is_some_and(|p| p.exists()) && !entries.iter().any(|e| e.name == IMPORT_NAME);
        ui.horizontal(|ui| {
            if ui.button(RichText::new("Lock").color(AMBER)).clicked()
                && let Ok(mut s) = self.session.lock()
            {
                s.lock();
            }
            if ui.add_enabled(!busy && !editing, egui::Button::new(RichText::new("Add").color(GREEN))).clicked()
                && let Ok(mut s) = self.session.lock()
            {
                s.draft = Some(Entry::default());
            }
            if can_import
                && ui
                    .add_enabled(!busy, egui::Button::new(RichText::new("Import network.md").color(SKY)))
                    .on_hover_text("Copies ~/notes/network.md into the vault. The file itself is not changed.")
                    .clicked()
            {
                self.run(&ctx, Command::Import);
            }
            if ui.button("Change password").clicked() {
                self.show_change = !self.show_change;
            }
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("Search").desired_width(160.0));
        });
        self.messages(ui);
        if self.show_change {
            self.change_password_ui(ui, busy);
        }
        self.editor(ui, busy);
        ui.add_space(4.0);
        let needle = self.filter.to_lowercase();
        egui::ScrollArea::vertical().id_salt("secrets").auto_shrink(false).show(ui, |ui| {
            if entries.is_empty() {
                ui.label(RichText::new("Nothing stored yet.").color(GREY));
            }
            for entry in entries.iter().filter(|e| {
                needle.is_empty() || e.name.to_lowercase().contains(&needle) || e.username.to_lowercase().contains(&needle)
            }) {
                self.entry_card(ui, entry, busy);
                ui.add_space(4.0);
            }
        });
    }

    fn change_password_ui(&mut self, ui: &mut egui::Ui, busy: bool) {
        let ctx = ui.ctx().clone();
        section(ui, "Change vault password");
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut *self.new_password).password(true).hint_text("New password").desired_width(190.0));
            ui.add(egui::TextEdit::singleline(&mut *self.new_repeat).password(true).hint_text("Repeat").desired_width(190.0));
            if ui.add_enabled(!busy, egui::Button::new("Change")).clicked() {
                match vault::check_new_password(&self.new_password, &self.new_repeat) {
                    Ok(()) => self.run(&ctx, Command::ChangePassword),
                    Err(error) => self.error = Some(error),
                }
            }
        });
    }

    fn editor(&mut self, ui: &mut egui::Ui, busy: bool) {
        let ctx = ui.ctx().clone();
        let mut save = None;
        {
            let Ok(mut s) = self.session.lock() else { return };
            let mut cancel = false;
            if let Some(draft) = s.draft.as_mut() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.label(RichText::new(if draft.id == 0 { "New secret" } else { "Edit secret" }).strong().color(CYAN));
                    egui::Grid::new("secret_editor").num_columns(2).spacing([10.0, 5.0]).show(ui, |ui| {
                        ui.label(RichText::new("Name").color(CYAN));
                        ui.add(egui::TextEdit::singleline(&mut draft.name).desired_width(340.0));
                        ui.end_row();
                        ui.label(RichText::new("Username").color(CYAN));
                        ui.add(egui::TextEdit::singleline(&mut draft.username).desired_width(340.0));
                        ui.end_row();
                        ui.label(RichText::new("Secret").color(CYAN));
                        ui.add(egui::TextEdit::singleline(&mut draft.secret).password(true).desired_width(340.0));
                        ui.end_row();
                        ui.label(RichText::new("Notes").color(CYAN));
                        ui.add(egui::TextEdit::multiline(&mut draft.notes).desired_rows(4).desired_width(340.0));
                        ui.end_row();
                    });
                    ui.horizontal(|ui| {
                        let valid = !draft.name.trim().is_empty();
                        if ui.add_enabled(valid && !busy, egui::Button::new(RichText::new("Save").color(GREEN))).clicked() {
                            save = Some(draft.clone());
                        }
                        cancel = ui.add_enabled(!busy, egui::Button::new("Cancel")).clicked();
                    });
                });
            }
            if cancel {
                s.draft = None;
            }
        }
        if let Some(entry) = save {
            self.run(&ctx, Command::Save(entry));
        }
    }

    fn entry_card(&mut self, ui: &mut egui::Ui, entry: &Entry, busy: bool) {
        let ctx = ui.ctx().clone();
        let shown = self.revealed.contains(&entry.id);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(&entry.name).size(16.0).strong().color(SKY));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.confirm_delete == Some(entry.id) {
                        if ui.small_button("Keep").clicked() {
                            self.confirm_delete = None;
                        }
                        if ui.add_enabled(!busy, egui::Button::new(RichText::new("Yes, delete").color(RED)).small()).clicked() {
                            self.confirm_delete = None;
                            self.run(&ctx, Command::Delete(entry.id));
                        }
                    } else if ui.small_button(RichText::new("Delete").color(RED)).clicked() {
                        self.confirm_delete = Some(entry.id);
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Edit").small()).clicked()
                        && let Ok(mut s) = self.session.lock()
                    {
                        s.draft = Some(entry.clone());
                    }
                    if ui.small_button(if shown { "Hide" } else { "Show" }).clicked() {
                        if shown {
                            self.revealed.remove(&entry.id);
                        } else {
                            self.revealed.insert(entry.id);
                        }
                    }
                });
            });
            if !entry.username.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Username").color(CYAN));
                    ui.label(RichText::new(&entry.username).monospace().color(WHITE));
                    if ui.small_button("Copy").clicked() {
                        self.copy(&entry.username, "Username");
                    }
                });
            }
            if !entry.secret.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Secret").color(CYAN));
                    let text = if shown { entry.secret.clone() } else { "••••••••••".to_string() };
                    ui.label(RichText::new(text).monospace().color(if shown { AMBER } else { GREY }));
                    if ui.small_button("Copy").clicked() {
                        self.copy(&entry.secret, "Secret");
                    }
                });
            }
            if !entry.notes.is_empty() {
                if shown {
                    ui.label(RichText::new(&entry.notes).monospace().color(WHITE));
                    if ui.small_button("Copy notes").clicked() {
                        self.copy(&entry.notes, "Notes");
                    }
                } else {
                    ui.label(RichText::new(format!("Notes hidden ({} lines)", entry.notes.lines().count())).color(GREY));
                }
            }
        });
    }
}

fn import_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("notes/network.md"))
}

fn read_import() -> Result<Zeroizing<String>, String> {
    let path = import_path().ok_or("no home directory")?;
    std::fs::read_to_string(path).map(Zeroizing::new).map_err(|e| format!("Could not read network.md: {e}"))
}
