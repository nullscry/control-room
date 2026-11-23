//! Password-encrypted secrets, stored as a standard age file. It can always be
//! opened without this app: `age -d ~/.local/share/control-room/vault.age`.

use crate::settings::write_private;
use age::secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub const MIN_PASSWORD: usize = 8;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Entry {
    #[zeroize(skip)]
    #[serde(default)]
    pub id: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub notes: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct VaultData {
    pub version: u32,
    pub next_id: u64,
    pub entries: Vec<Entry>,
}

impl Default for VaultData {
    fn default() -> Self {
        Self { version: 1, next_id: 1, entries: Vec::new() }
    }
}

impl VaultData {
    /// Adds a new entry or replaces the one with the same id.
    pub fn upsert(&mut self, mut entry: Entry) {
        if entry.id == 0 {
            entry.id = self.next_id;
            self.next_id += 1;
        }
        match self.entries.iter_mut().find(|e| e.id == entry.id) {
            Some(existing) => *existing = entry,
            None => self.entries.push(entry),
        }
        self.entries.sort_by_key(|e| e.name.to_lowercase());
    }

    pub fn remove(&mut self, id: u64) {
        self.entries.retain(|e| e.id != id);
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum VaultError {
    WrongPassword,
    Other(String),
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WrongPassword => f.write_str("Wrong password"),
            Self::Other(text) => f.write_str(text),
        }
    }
}

#[derive(Clone)]
pub struct Vault {
    path: PathBuf,
    password: SecretString,
    pub data: VaultData,
}

pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(base.join("control-room/vault.age"))
}

pub fn check_new_password(password: &str, repeat: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD {
        return Err(format!("Use at least {MIN_PASSWORD} characters"));
    }
    if password != repeat {
        return Err("The two passwords don't match".into());
    }
    Ok(())
}

fn encrypt(data: &VaultData, password: &SecretString) -> Result<Vec<u8>, VaultError> {
    let json = Zeroizing::new(serde_json::to_vec(data).map_err(|e| VaultError::Other(e.to_string()))?);
    #[allow(unused_mut)]
    let mut recipient = age::scrypt::Recipient::new(password.clone());
    #[cfg(test)]
    recipient.set_work_factor(4);
    age::encrypt(&recipient, &json).map_err(|e| VaultError::Other(e.to_string()))
}

fn decrypt(bytes: &[u8], password: &SecretString) -> Result<VaultData, VaultError> {
    let identity = age::scrypt::Identity::new(password.clone());
    let plain = Zeroizing::new(age::decrypt(&identity, bytes).map_err(|e| match e {
        age::DecryptError::DecryptionFailed | age::DecryptError::NoMatchingKeys => VaultError::WrongPassword,
        other => VaultError::Other(other.to_string()),
    })?);
    serde_json::from_slice(&plain).map_err(|_| VaultError::Other("The vault's contents are unreadable".into()))
}

impl Vault {
    pub fn create(path: &Path, password: &str) -> Result<Self, VaultError> {
        if path.exists() {
            return Err(VaultError::Other("A vault already exists".into()));
        }
        let vault = Self {
            path: path.to_path_buf(),
            password: SecretString::from(password.to_owned()),
            data: VaultData::default(),
        };
        vault.save()?;
        Ok(vault)
    }

    pub fn open(path: &Path, password: &str) -> Result<Self, VaultError> {
        let bytes = std::fs::read(path).map_err(|e| VaultError::Other(e.to_string()))?;
        let password = SecretString::from(password.to_owned());
        let data = decrypt(&bytes, &password)?;
        Ok(Self { path: path.to_path_buf(), password, data })
    }

    /// Proves the new file decrypts before replacing the old one, and keeps
    /// the previous encrypted version beside it.
    pub fn save(&self) -> Result<(), VaultError> {
        let bytes = encrypt(&self.data, &self.password)?;
        if decrypt(&bytes, &self.password)? != self.data {
            return Err(VaultError::Other("Encrypted copy failed verification, nothing was changed".into()));
        }
        if let Ok(previous) = std::fs::read(&self.path) {
            write_private(&self.path.with_extension("age.bak"), &previous).map_err(VaultError::Other)?;
        }
        write_private(&self.path, &bytes).map_err(VaultError::Other)
    }

    pub fn is_password(&self, password: &str) -> bool {
        self.password.expose_secret() == password
    }

    /// Replaces the current and backup files, so the old password opens neither.
    pub fn change_password(&mut self, password: &str) -> Result<(), VaultError> {
        let mut next = self.clone();
        next.password = SecretString::from(password.to_owned());
        next.save()?;
        next.save()?;
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("control-room-vault-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("vault.age")
    }

    fn entry(name: &str, secret: &str) -> Entry {
        let mut e = Entry::default();
        e.name = name.into();
        e.secret = secret.into();
        e
    }

    #[test]
    fn round_trip_is_encrypted_and_private() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp("round");
        let mut vault = Vault::create(&path, "correct horse").unwrap();
        vault.data.upsert(entry("Router", "needle-value-123"));
        vault.save().unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(raw.starts_with(b"age-encryption.org/v1"));
        assert!(!raw.windows(12).any(|w| w == b"needle-value"));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let opened = Vault::open(&path, "correct horse").unwrap();
        assert_eq!(opened.data.entries[0].secret, "needle-value-123");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn wrong_password_is_rejected() {
        let path = temp("wrong");
        Vault::create(&path, "correct horse").unwrap();
        assert_eq!(Vault::open(&path, "nope nope").err(), Some(VaultError::WrongPassword));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn changing_password_also_rekeys_the_backup() {
        let path = temp("change");
        let mut vault = Vault::create(&path, "old password").unwrap();
        vault.data.upsert(entry("Wi-Fi", "abc"));
        vault.save().unwrap();
        vault.change_password("new password").unwrap();
        let backup = path.with_extension("age.bak");
        assert_eq!(Vault::open(&path, "old password").err(), Some(VaultError::WrongPassword));
        assert_eq!(Vault::open(&backup, "old password").err(), Some(VaultError::WrongPassword));
        assert_eq!(Vault::open(&backup, "new password").unwrap().data.entries.len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn new_password_rules() {
        assert!(check_new_password("short", "short").is_err());
        assert!(check_new_password("long enough", "different").is_err());
        assert!(check_new_password("long enough", "long enough").is_ok());
    }
}
