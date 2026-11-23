//! Syncthing on this machine: plain status and safe conflict resolution.
//! The API key goes to curl over stdin, so it never appears in a process list.
//! Dropped versions go to the Trash, and nothing is touched if a file changed
//! after it was last scanned.

use crate::is_private;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::UNIX_EPOCH;

const MARKER: &str = ".sync-conflict-";
/// Larger files are not read to check whether two versions are identical.
const COMPARE_LIMIT: u64 = 64 * 1024 * 1024;
/// Larger files are not offered for line-by-line merging.
const MERGE_LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileInfo {
    pub size: u64,
    pub modified: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Keep the current file and move the conflict copy to the Trash.
    KeepCurrent,
    /// Move the current file to the Trash and put the conflict copy in its place.
    KeepCopy,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub folder_id: String,
    pub folder: String,
    /// Path inside the folder, for display.
    pub name: String,
    pub original: PathBuf,
    pub copy: PathBuf,
    pub current_file: Option<FileInfo>,
    pub copy_file: Option<FileInfo>,
    /// Device that made the set-aside version. Can be this PC.
    pub from: String,
    /// Device that made the version now in use, if Syncthing knows it.
    pub current_from: Option<String>,
    /// False in receive-only folders, where a replacement would not sync out.
    pub can_replace: bool,
    /// None when the files are too large to compare.
    pub identical: Option<bool>,
    /// Lines only in the current file and only in the copy, for text files.
    pub extra_lines: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Default)]
pub struct Folder {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub state: String,
    pub paused: bool,
    /// Old versions are kept in the folder's `.stversions`.
    pub versioning: bool,
    pub need_files: u64,
    pub need_bytes: u64,
    pub local_changes: u64,
    pub errors: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderChange {
    /// One of `sendreceive`, `sendonly` or `receiveonly`.
    Mode(String),
    Versioning(bool),
}

#[derive(Debug, Clone, Default)]
pub struct Peer {
    pub name: String,
    pub connected: bool,
    pub paused: bool,
    pub completion: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Overview {
    pub folders: Vec<Folder>,
    pub peers: Vec<Peer>,
    pub conflicts: Vec<Conflict>,
}

pub struct Api {
    base: String,
    key: String,
}

fn tag<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&format!("</{name}>"))?;
    Some(text[start..start + end].trim())
}

fn parse_gui(config: &str) -> Result<Api, String> {
    let start = config.find("<gui ").ok_or("Syncthing config has no GUI section")?;
    let end = config[start..].find("</gui>").ok_or("Syncthing config is incomplete")?;
    let gui = &config[start..start + end];
    let head = &gui[..gui.find('>').unwrap_or(gui.len())];
    let scheme = if head.contains("tls=\"true\"") { "https" } else { "http" };
    let address = tag(gui, "address").ok_or("Syncthing config has no GUI address")?;
    let key = tag(gui, "apikey").ok_or("Syncthing config has no API key")?;
    let (host, port) = address.rsplit_once(':').ok_or("Syncthing GUI address has no port")?;
    // TLS checks are off for its self-signed certificate, so stay on this machine.
    let host = match host {
        "0.0.0.0" | "[::]" | "" => "127.0.0.1",
        "localhost" | "[::1]" => host,
        h if h.starts_with("127.") => h,
        _ => return Err("Syncthing's GUI is not on this machine".into()),
    };
    if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("Syncthing API key has an unexpected format".into());
    }
    Ok(Api { base: format!("{scheme}://{host}:{port}/rest/"), key: key.to_string() })
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("syncthing/config.xml"))
}

impl Api {
    pub fn open(config: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(config).map_err(|_| "Syncthing is not set up on this PC".to_string())?;
        parse_gui(&text)
    }

    fn call(&self, method: &str, path: &str) -> Result<String, String> {
        self.send(method, path, None)
    }

    fn send(&self, method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
        let mut command = Command::new("curl");
        command.args(["-fksS", "-m", "5", "-X", method, "-K", "-"]);
        if let Some(body) = body {
            command.args(["-H", "Content-Type: application/json", "--data-raw", body]);
        }
        let mut child = command
            .arg(format!("{}{path}", self.base))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not run curl: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            writeln!(stdin, "header = \"X-API-Key: {}\"", self.key).map_err(|e| e.to_string())?;
        }
        let output = child.wait_with_output().map_err(|e| e.to_string())?;
        if !output.status.success() {
            return Err("Syncthing is not responding".into());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn get(&self, path: &str) -> Result<Value, String> {
        serde_json::from_str(&self.call("GET", path)?).map_err(|_| "Syncthing sent an unexpected reply".to_string())
    }

    /// Changes one folder's sync mode or version history on this machine.
    pub fn change_folder(&self, id: &str, change: &FolderChange) -> Result<(), String> {
        let body = match change {
            FolderChange::Mode(mode) => {
                if !matches!(mode.as_str(), "sendreceive" | "sendonly" | "receiveonly") {
                    return Err("Unknown sync mode".into());
                }
                json!({ "type": mode })
            }
            FolderChange::Versioning(true) => json!({ "versioning": {
                "type": "simple",
                "params": { "keep": "5", "cleanoutDays": "30" },
                "cleanupIntervalS": 3600,
                "fsPath": "",
                "fsType": "basic",
            }}),
            FolderChange::Versioning(false) => json!({ "versioning": {
                "type": "",
                "params": {},
                "cleanupIntervalS": 3600,
                "fsPath": "",
                "fsType": "basic",
            }}),
        };
        self.send("PATCH", &format!("config/folders/{}", encode(id)), Some(&body.to_string())).map(|_| ())
    }

    /// Asks Syncthing to look for changes now, in one folder or all of them.
    pub fn rescan(&self, folder: Option<&str>) -> Result<(), String> {
        let path = folder.map_or("db/scan".to_string(), |id| format!("db/scan?folder={}", encode(id)));
        self.call("POST", &path).map(|_| ())
    }
}

fn number(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_string()
}

/// Splits a conflict file name into the original name, and the short device id.
fn parse_conflict(name: &str) -> Option<(String, String)> {
    let at = name.rfind(MARKER)?;
    let rest = &name[at + MARKER.len()..];
    let digits = |r: std::ops::Range<usize>| rest.get(r).is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()));
    let device = rest.get(16..23)?;
    if !digits(0..8)
        || rest.as_bytes()[8] != b'-'
        || !digits(9..15)
        || rest.as_bytes()[15] != b'-'
        || !device.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    let extension = &rest[23..];
    if !extension.is_empty() && !extension.starts_with('.') {
        return None;
    }
    Some((format!("{}{extension}", &name[..at]), device.to_string()))
}

fn info(path: &Path) -> Option<FileInfo> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(FileInfo { size: meta.len(), modified })
}

fn compare(a: &Path, b: &Path, first: FileInfo, second: FileInfo) -> Option<bool> {
    if first.size != second.size {
        return Some(false);
    }
    if first.size > COMPARE_LIMIT {
        return None;
    }
    Some(std::fs::read(a).ok()? == std::fs::read(b).ok()?)
}

fn find_copies(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if kind.is_dir() {
                if name != ".stversions" && name != ".stfolder" && !is_private(&name) {
                    stack.push(entry.path());
                }
            } else if kind.is_file() && !is_private(&name) && parse_conflict(&name).is_some() {
                found.push(entry.path());
            }
        }
    }
    found
}

fn conflicts_in(
    root: &Path,
    folder_id: &str,
    folder: &str,
    can_replace: bool,
    names: &HashMap<String, String>,
) -> Vec<Conflict> {
    let mut list = Vec::new();
    for copy in find_copies(root) {
        let Some(file) = copy.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
        let Some((original_name, device)) = parse_conflict(&file) else { continue };
        let original = copy.with_file_name(&original_name);
        let (current_file, copy_file) = (info(&original), info(&copy));
        let identical = match (current_file, copy_file) {
            (Some(a), Some(b)) => compare(&original, &copy, a, b),
            _ => Some(false),
        };
        let mut conflict = Conflict {
            folder_id: folder_id.to_string(),
            folder: folder.to_string(),
            name: original.strip_prefix(root).unwrap_or(&original).display().to_string(),
            from: names.get(&device).cloned().unwrap_or_else(|| format!("device {device}")),
            current_from: None,
            original,
            copy,
            current_file,
            copy_file,
            can_replace,
            identical,
            extra_lines: None,
        };
        conflict.extra_lines = read_versions(&conflict).ok().map(|(a, b)| crate::merge::unique_lines(&a, &b));
        list.push(conflict);
    }
    list
}

fn expand(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// Reads everything the page shows. Only file names and sizes leave this module.
pub fn load(config: &Path) -> Result<Overview, String> {
    let api = Api::open(config)?;
    let my_id = text(&api.get("system/status")?, "myID");
    let connections = api.get("system/connections")?;
    let mut names = HashMap::new();
    let mut peers = Vec::new();
    for device in api.get("config/devices")?.as_array().into_iter().flatten() {
        let id = text(device, "deviceID");
        let name = text(device, "name");
        let label = if name.is_empty() { id.chars().take(7).collect() } else { name };
        let shown = if id == my_id { "this PC".to_string() } else { label.clone() };
        names.insert(id.chars().take(7).collect::<String>(), shown);
        if id == my_id {
            continue;
        }
        let completion = api
            .get(&format!("db/completion?device={}", encode(&id)))
            .ok()
            .and_then(|c| c["completion"].as_f64())
            .unwrap_or(0.0);
        peers.push(Peer {
            name: label,
            connected: connections["connections"][&id]["connected"].as_bool().unwrap_or(false),
            paused: device["paused"].as_bool().unwrap_or(false),
            completion,
        });
    }
    peers.sort_by(|a, b| a.name.cmp(&b.name));
    let mut folders = Vec::new();
    let mut conflicts = Vec::new();
    for entry in api.get("config/folders")?.as_array().into_iter().flatten() {
        let id = text(entry, "id");
        let label = Some(text(entry, "label")).filter(|l| !l.is_empty()).unwrap_or_else(|| id.clone());
        if is_private(&id) || is_private(&label) || is_private(&text(entry, "path")) {
            continue;
        }
        let kind = text(entry, "type");
        let paused = entry["paused"].as_bool().unwrap_or(false);
        let query = encode(&id);
        let status = if paused { Value::Null } else { api.get(&format!("db/status?folder={query}"))? };
        let errors = if paused { Value::Null } else { api.get(&format!("folder/errors?folder={query}")).unwrap_or(Value::Null) };
        let errors = errors["errors"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|e| (text(e, "path"), text(e, "error")))
            .filter(|(path, error)| !is_private(path) && !is_private(error))
            .collect();
        let can_replace = kind == "sendreceive" || kind == "sendonly";
        let mut found = conflicts_in(&expand(&text(entry, "path")), &id, &label, can_replace, &names);
        for conflict in &mut found {
            let file = api.get(&format!("db/file?folder={query}&file={}", encode(&conflict.name)));
            conflict.current_from = file.ok().and_then(|f| {
                let by = f["global"]["modifiedBy"].as_str()?.chars().take(7).collect::<String>();
                names.get(&by).cloned()
            });
        }
        conflicts.extend(found);
        folders.push(Folder {
            state: if paused { "paused".into() } else { text(&status, "state") },
            need_files: number(&status, "needTotalItems"),
            need_bytes: number(&status, "needBytes"),
            local_changes: number(&status, "receiveOnlyTotalItems"),
            id,
            label,
            kind,
            paused,
            versioning: !entry["versioning"]["type"].as_str().unwrap_or_default().is_empty(),
            errors,
        });
    }
    folders.sort_by(|a, b| a.label.cmp(&b.label));
    conflicts.sort_by(|a, b| (&a.folder, &a.name).cmp(&(&b.folder, &b.name)));
    Ok(Overview { folders, peers, conflicts })
}

/// Moves a file to the desktop Trash, where it can be restored.
pub fn trash(path: &Path) -> Result<(), String> {
    let output = Command::new("gio")
        .args(["trash", "--"])
        .arg(path)
        .output()
        .map_err(|e| format!("could not run gio: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("could not move {} to the Trash", path.display()))
    }
}

/// Applies a choice. Stops without changes if either file differs from the last scan.
pub fn resolve(
    conflict: &Conflict,
    choice: Choice,
    trash: impl Fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    if info(&conflict.copy) != conflict.copy_file || conflict.copy_file.is_none() {
        return Err(format!("{} changed since the last check, nothing was touched", conflict.name));
    }
    if info(&conflict.original) != conflict.current_file {
        return Err(format!("{} changed since the last check, nothing was touched", conflict.name));
    }
    match choice {
        Choice::KeepCurrent => trash(&conflict.copy),
        Choice::KeepCopy => {
            if !conflict.can_replace {
                return Err("This folder only receives, so a replacement would not reach your other devices".into());
            }
            if conflict.current_file.is_none() && std::fs::symlink_metadata(&conflict.original).is_ok() {
                return Err(format!("{} is not a regular file, nothing was touched", conflict.name));
            }
            if conflict.current_file.is_some() {
                trash(&conflict.original)?;
            }
            // A hard link refuses to overwrite anything that appeared in the meantime.
            std::fs::hard_link(&conflict.copy, &conflict.original).map_err(|e| {
                format!("could not restore {} ({e}). The old version is in the Trash", conflict.name)
            })?;
            std::fs::remove_file(&conflict.copy)
                .map_err(|e| format!("{} was replaced, but its copy remains ({e})", conflict.name))
        }
    }
}

/// Reads both versions for merging. Refuses large or non-text files.
pub fn read_versions(conflict: &Conflict) -> Result<(String, String), String> {
    let (Some(current), Some(copy)) = (conflict.current_file, conflict.copy_file) else {
        return Err("Both versions are needed to merge".into());
    };
    if current.size > MERGE_LIMIT || copy.size > MERGE_LIMIT {
        return Err("This file is too large to merge here".into());
    }
    let read = |path: &Path| -> Result<String, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("could not read {}: {e}", path.display()))?;
        if bytes.contains(&0) {
            return Err("This isn't a text file, so it can't be merged".into());
        }
        String::from_utf8(bytes).map_err(|_| "This isn't a UTF-8 text file, so it can't be merged".to_string())
    };
    Ok((read(&conflict.original)?, read(&conflict.copy)?))
}

/// Saves merged text as the file and moves both old versions to the Trash.
pub fn save_merged(
    conflict: &Conflict,
    text: &str,
    trash: impl Fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    if !conflict.can_replace {
        return Err("This folder only receives, so a merge would not reach your other devices".into());
    }
    if conflict.current_file.is_none()
        || info(&conflict.original) != conflict.current_file
        || info(&conflict.copy) != conflict.copy_file
    {
        return Err(format!("{} changed since the last check, nothing was touched", conflict.name));
    }
    let file = conflict.original.file_name().ok_or("bad file name")?.to_string_lossy().into_owned();
    // Syncthing ignores files with this name pattern while they are being written.
    let temp = conflict.original.with_file_name(format!(".syncthing.{file}.{}.tmp", std::process::id()));
    let permissions = std::fs::metadata(&conflict.original).map_err(|e| e.to_string())?.permissions();
    let prepared = std::fs::write(&temp, text).and_then(|()| std::fs::set_permissions(&temp, permissions));
    if let Err(error) = prepared {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("could not write the merged file, nothing was changed ({error})"));
    }
    if let Err(error) = trash(&conflict.original) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    std::fs::hard_link(&temp, &conflict.original).map_err(|e| {
        format!("could not save {} ({e}). Its old version is in the Trash, the merge is at {}", conflict.name, temp.display())
    })?;
    let _ = std::fs::remove_file(&temp);
    trash(&conflict.copy).map_err(|e| format!("Merged, but the set-aside copy remains: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn merge_saves_text_and_trashes_both_versions() {
        let dir = temp("merge");
        let conflict = sample(&dir, Some("mine\n"), "theirs\n", true);
        assert_eq!(read_versions(&conflict).unwrap().1, "theirs\n");
        let trashed = RefCell::new(Vec::new());
        save_merged(&conflict, "mine\ntheirs\n", |p| {
            trashed.borrow_mut().push(std::fs::read_to_string(p).unwrap());
            std::fs::remove_file(p).map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&conflict.original).unwrap(), "mine\ntheirs\n");
        assert_eq!(*trashed.borrow(), ["mine\n", "theirs\n"]);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merge_refuses_stale_and_binary_files() {
        let dir = temp("merge-stale");
        let conflict = sample(&dir, Some("mine"), "theirs", true);
        std::fs::write(&conflict.copy, "newer edit").unwrap();
        assert!(save_merged(&conflict, "x", |_| panic!("must not trash")).is_err());
        assert_eq!(std::fs::read_to_string(&conflict.original).unwrap(), "mine");
        std::fs::remove_dir_all(&dir).unwrap();
        let dir = temp("merge-binary");
        let conflict = sample(&dir, Some("a\0b"), "c", true);
        assert!(read_versions(&conflict).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("control-room-sync-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample(dir: &Path, current: Option<&str>, copy: &str, can_replace: bool) -> Conflict {
        let original = dir.join("note.md");
        let copy_path = dir.join("note.sync-conflict-20261101-101500-ABCDEFG.md");
        if let Some(text) = current {
            std::fs::write(&original, text).unwrap();
        }
        std::fs::write(&copy_path, copy).unwrap();
        let names = HashMap::from([("ABCDEFG".to_string(), "Phone".to_string())]);
        let mut list = conflicts_in(dir, "f", "Notes", can_replace, &names);
        assert_eq!(list.len(), 1);
        list.remove(0)
    }

    #[test]
    fn reads_conflict_names() {
        let parse = parse_conflict;
        assert_eq!(parse("a.sync-conflict-20261101-101500-ABCDEFG.txt").unwrap(), ("a.txt".into(), "ABCDEFG".into()));
        assert_eq!(parse("a.sync-conflict-20261101-101500-ABCDEFG").unwrap().0, "a");
        assert_eq!(
            parse("a.sync-conflict-20261101-101500-ABCDEFG.sync-conflict-20261102-101500-HIJKLMN.txt").unwrap().0,
            "a.sync-conflict-20261101-101500-ABCDEFG.txt"
        );
        assert!(parse("a.sync-conflict-today.txt").is_none());
        assert!(parse("plain.txt").is_none());
    }

    #[test]
    fn gui_settings_handle_both_schemes_and_stay_local() {
        let plain = parse_gui("<gui enabled=\"true\" tls=\"false\"><address>127.0.0.1:8384</address><apikey>abc</apikey></gui>").unwrap();
        assert_eq!(plain.base, "http://127.0.0.1:8384/rest/");
        let tls = parse_gui("<gui enabled=\"true\" tls=\"true\"><address>127.0.0.1:8384</address><apikey>abc</apikey></gui>").unwrap();
        assert_eq!(tls.base, "https://127.0.0.1:8384/rest/");
        assert!(parse_gui("<gui tls=\"true\"><address>192.168.0.9:8384</address><apikey>abc</apikey></gui>").is_err());
    }

    #[test]
    fn keep_current_trashes_only_the_copy() {
        let dir = temp("current");
        let conflict = sample(&dir, Some("mine"), "theirs", true);
        assert_eq!(conflict.from, "Phone");
        assert_eq!(conflict.identical, Some(false));
        let trashed = RefCell::new(Vec::new());
        resolve(&conflict, Choice::KeepCurrent, |p| {
            trashed.borrow_mut().push(p.to_path_buf());
            std::fs::remove_file(p).map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(*trashed.borrow(), [conflict.copy.clone()]);
        assert_eq!(std::fs::read_to_string(&conflict.original).unwrap(), "mine");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keep_copy_replaces_and_trashes_the_old_file() {
        let dir = temp("copy");
        let conflict = sample(&dir, Some("mine"), "theirs", true);
        let saved = dir.join("trash-saved");
        resolve(&conflict, Choice::KeepCopy, |p| std::fs::rename(p, &saved).map_err(|e| e.to_string())).unwrap();
        assert_eq!(std::fs::read_to_string(&conflict.original).unwrap(), "theirs");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "mine");
        assert!(!conflict.copy.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changed_files_are_left_alone() {
        let dir = temp("changed");
        let conflict = sample(&dir, Some("mine"), "theirs", true);
        std::fs::write(&conflict.original, "edited since the scan").unwrap();
        let result = resolve(&conflict, Choice::KeepCopy, |_| panic!("must not trash"));
        assert!(result.is_err());
        assert!(conflict.copy.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn receive_only_folders_cannot_replace() {
        let dir = temp("receive");
        let conflict = sample(&dir, Some("mine"), "theirs", false);
        assert!(resolve(&conflict, Choice::KeepCopy, |_| panic!("must not trash")).is_err());
        assert_eq!(std::fs::read_to_string(&conflict.original).unwrap(), "mine");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn identical_versions_are_detected_and_versions_folder_is_skipped() {
        let dir = temp("same");
        let conflict = sample(&dir, Some("same"), "same", true);
        assert_eq!(conflict.identical, Some(true));
        let old = dir.join(".stversions");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("x.sync-conflict-20261101-101500-ABCDEFG.md"), "old").unwrap();
        let private = dir.join("example-private");
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("x.sync-conflict-20261101-101500-ABCDEFG.md"), "private").unwrap();
        assert_eq!(find_copies(&dir).len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
