use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const HISTORY_RUNS: (usize, usize) = (5, 200);
pub const HISTORY_LINES: (usize, usize) = (100, 5000);
pub const LOCAL_POLL: (u64, u64) = (3, 300);
pub const REMOTE_POLL: (u64, u64) = (10, 600);
pub const RESTART_DAYS: (u64, u64) = (1, 30);
pub const NETWORK_POLL: (u64, u64) = (30, 3600);
pub const VAULT_LOCK_MINUTES: (u64, u64) = (1, 60);
pub const CLIPBOARD_CLEAR: (u64, u64) = (10, 300);

/// User options, stored outside the dotfiles repo because the app rewrites them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub history_runs: usize,
    pub history_lines: usize,
    pub local_poll_secs: u64,
    pub remote_poll_secs: u64,
    pub restart_after_days: u64,
    pub network_poll_secs: u64,
    pub vault_lock_minutes: u64,
    pub clipboard_clear_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            history_runs: 30,
            history_lines: 1000,
            local_poll_secs: 10,
            remote_poll_secs: 30,
            restart_after_days: 3,
            network_poll_secs: 120,
            vault_lock_minutes: 5,
            clipboard_clear_secs: 30,
        }
    }
}

impl Settings {
    pub fn clamped(mut self) -> Self {
        self.history_runs = self.history_runs.clamp(HISTORY_RUNS.0, HISTORY_RUNS.1);
        self.history_lines = self.history_lines.clamp(HISTORY_LINES.0, HISTORY_LINES.1);
        self.local_poll_secs = self.local_poll_secs.clamp(LOCAL_POLL.0, LOCAL_POLL.1);
        self.remote_poll_secs = self.remote_poll_secs.clamp(REMOTE_POLL.0, REMOTE_POLL.1);
        self.restart_after_days = self.restart_after_days.clamp(RESTART_DAYS.0, RESTART_DAYS.1);
        self.network_poll_secs = self.network_poll_secs.clamp(NETWORK_POLL.0, NETWORK_POLL.1);
        self.vault_lock_minutes = self.vault_lock_minutes.clamp(VAULT_LOCK_MINUTES.0, VAULT_LOCK_MINUTES.1);
        self.clipboard_clear_secs = self.clipboard_clear_secs.clamp(CLIPBOARD_CLEAR.0, CLIPBOARD_CLEAR.1);
        self
    }

    pub fn load() -> Self {
        state_dir()
            .and_then(|dir| fs::read_to_string(dir.join("settings.toml")).ok())
            .and_then(|text| toml::from_str::<Settings>(&text).ok())
            .unwrap_or_default()
            .clamped()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = state_dir().ok_or("no home directory")?.join("settings.toml");
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_private(&path, text.as_bytes())
    }
}

pub fn state_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("control-room"))
}

pub fn history_path() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("history.json"))
}

/// Atomic write readable only by the user, since command output can be personal.
pub fn write_private(path: &Path, data: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("path has no parent")?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| e.to_string())?;
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    let result = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| file.write_all(data).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_range_values_are_clamped() {
        let s = Settings { history_runs: 100_000, local_poll_secs: 0, ..Default::default() }.clamped();
        assert_eq!((s.history_runs, s.local_poll_secs), (HISTORY_RUNS.1, LOCAL_POLL.0));
    }

    #[test]
    fn missing_keys_use_defaults() {
        let s: Settings = toml::from_str("history_runs = 12").unwrap();
        assert_eq!(s, Settings { history_runs: 12, ..Default::default() });
    }
}
