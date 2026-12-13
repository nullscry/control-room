//! Maintenance: disk health from the root helper, cleanup sizes from
//! `clean-all --report`, and big caches in the home folder.
//!
//! The helper and its timers live in `system/` and are embedded here, so the
//! app can install the exact version it knows how to read.

use crate::exec::quote;
use crate::probe::{Level, UnitState};
use crate::registry::{CacheNote, CacheSafety, Host, Scope};
use std::collections::HashMap;

/// Bump with `VERSION` in `system/control-room-health` when its output changes.
pub const HELPER_VERSION: u32 = 2;
pub const HEALTH_FILE: &str = "/var/lib/control-room/health";
const HELPER_PATH: &str = "/usr/local/libexec/control-room-health";
const HELPER: &str = include_str!("../../../system/control-room-health");
const UNITS: [(&str, &str); 4] = [
    ("control-room-health.service", include_str!("../../../system/control-room-health.service")),
    ("control-room-health.timer", include_str!("../../../system/control-room-health.timer")),
    ("control-room-scrub.service", include_str!("../../../system/control-room-scrub.service")),
    ("control-room-scrub.timer", include_str!("../../../system/control-room-scrub.timer")),
];
pub const HEALTH_TIMER: &str = "control-room-health.timer";
pub const SCRUB_TIMER: &str = "control-room-scrub.timer";
pub const SCRUB_SERVICE: &str = "control-room-scrub.service";
const DAY: u64 = 86_400;
/// Caches smaller than this are not worth a row.
const CACHE_MIN_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiskHealth {
    pub name: String,
    pub model: String,
    pub rotational: bool,
    /// ok, failing, asleep or unknown.
    pub state: String,
    pub temp_c: Option<u32>,
    /// NVMe "percentage used": 100 means the rated write endurance is spent.
    pub wear: Option<u32>,
    pub hours: Option<u64>,
    /// Reallocated, pending and offline-uncorrectable sectors (SATA).
    pub bad_sectors: Option<u64>,
    pub media_errors: Option<u64>,
    pub power_cycles: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FsHealth {
    pub mount: String,
    pub device_errors: u64,
    /// Unix time the last scrub started, 0 for never.
    pub scrub_last: u64,
    pub scrub_state: String,
    pub scrub_errors: u64,
    pub scrub_corrected: u64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Health {
    pub version: u32,
    pub collected: u64,
    pub disks: Vec<DiskHealth>,
    pub filesystems: Vec<FsHealth>,
    pub notes: Vec<String>,
}

/// One problem or status line, already worded for the UI.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub level: Level,
    pub title: String,
    pub detail: String,
}

/// Empty or missing file means the helper is not installed.
pub fn parse_health(body: &[&str]) -> Option<Health> {
    let mut health = Health::default();
    let mut seen = false;
    for line in body {
        let f: Vec<&str> = line.split('\t').collect();
        let get = |i: usize| f.get(i).copied().unwrap_or("").trim();
        let num = |i: usize| get(i).parse::<u64>().ok();
        match get(0) {
            "version" => {
                health.version = get(1).parse().unwrap_or(0);
                seen = true;
            }
            "collected" => health.collected = num(1).unwrap_or(0),
            "note" => health.notes.push(get(1).to_string()),
            "disk" if f.len() >= 5 => health.disks.push(DiskHealth {
                name: get(1).into(),
                model: get(2).into(),
                rotational: get(3) == "1",
                state: get(4).into(),
                temp_c: num(5).map(|t| t as u32),
                wear: num(6).map(|w| w as u32),
                hours: num(7),
                bad_sectors: num(8),
                media_errors: num(9),
                power_cycles: num(10),
            }),
            "fs" if f.len() >= 7 => health.filesystems.push(FsHealth {
                mount: get(1).into(),
                device_errors: num(2).unwrap_or(0),
                scrub_last: num(3).unwrap_or(0),
                scrub_state: get(4).into(),
                scrub_errors: num(5).unwrap_or(0),
                scrub_corrected: num(6).unwrap_or(0),
            }),
            _ => {}
        }
    }
    seen.then_some(health)
}

impl DiskHealth {
    pub fn kind(&self) -> &'static str {
        match (self.rotational, self.name.starts_with("nvme")) {
            (true, _) => "HDD",
            (false, true) => "NVMe SSD",
            (false, false) => "SSD",
        }
    }

    /// Fewer powered hours than power-ons means under an hour per boot on
    /// average, which no real PC does. Some budget controllers (Realtek
    /// DRAM-less NVMe) barely advance the counter.
    pub fn hours_unreliable(&self) -> bool {
        matches!((self.hours, self.power_cycles), (Some(h), Some(c)) if c >= 10 && h < c)
    }

    pub fn verdict(&self) -> (Level, String) {
        if self.state == "failing" {
            return (Level::Bad, "SMART says this drive is failing. Back it up now".into());
        }
        let mut level = Level::Ok;
        let mut notes = Vec::new();
        let mut raise = |l: Level, text: String| {
            level = level.max(l);
            notes.push(text);
        };
        if let Some(n) = self.bad_sectors.filter(|n| *n > 0) {
            raise(Level::Warn, format!("{n} bad sectors (reallocated or pending). Watch whether this grows"));
        }
        if let Some(n) = self.media_errors.filter(|n| *n > 0) {
            raise(Level::Warn, format!("{n} media errors"));
        }
        if let Some(w) = self.wear {
            if w >= 100 {
                raise(Level::Bad, format!("{w}% of rated endurance used"));
            } else if w >= 90 {
                raise(Level::Warn, format!("{w}% of rated endurance used"));
            }
        }
        if let Some(t) = self.temp_c {
            let hot = if self.rotational { 55 } else { 70 };
            if t >= hot {
                raise(Level::Warn, format!("running hot at {t}°C"));
            }
        }
        if !notes.is_empty() {
            return (level, notes.join(", "));
        }
        match self.state.as_str() {
            "asleep" => (Level::Idle, "asleep, read on the next check".into()),
            "unknown" => (Level::Idle, "no SMART data".into()),
            _ => (Level::Ok, "healthy".into()),
        }
    }
}

impl FsHealth {
    pub fn verdict(&self, now: u64) -> (Level, String) {
        if self.device_errors > 0 {
            return (Level::Bad, format!("{} read/write errors logged by btrfs", self.device_errors));
        }
        if self.scrub_errors > 0 {
            return (Level::Bad, format!("last scrub found {} uncorrectable errors", self.scrub_errors));
        }
        if self.scrub_last == 0 {
            return (Level::Idle, "never scrubbed".into());
        }
        let days = now.saturating_sub(self.scrub_last) / DAY;
        let when = if days == 0 { "today".to_string() } else { format!("{days} days ago") };
        if self.scrub_state.starts_with("running") {
            return (Level::Ok, format!("scrub running, started {when}"));
        }
        if self.scrub_corrected > 0 {
            return (Level::Warn, format!("last scrub {when} repaired {} errors", self.scrub_corrected));
        }
        if days > 45 {
            return (Level::Warn, format!("last scrub {when}"));
        }
        (Level::Ok, format!("last scrub {when}, no errors"))
    }
}

/// Problems worth showing on the Overview, worst first.
pub fn verdicts(health: &Health, now: u64) -> Vec<Verdict> {
    let mut out = Vec::new();
    let age = now.saturating_sub(health.collected) / DAY;
    if health.collected > 0 && age >= 2 {
        out.push(Verdict {
            level: Level::Warn,
            title: "Disk health".into(),
            detail: format!("last read {age} days ago, the health timer may be stopped"),
        });
    }
    for disk in &health.disks {
        let (level, detail) = disk.verdict();
        if level >= Level::Warn {
            out.push(Verdict { level, title: format!("Disk {} ({})", disk.name, disk.model), detail });
        }
    }
    for fs in &health.filesystems {
        let (level, detail) = fs.verdict(now);
        if level >= Level::Warn {
            out.push(Verdict { level, title: format!("btrfs {}", fs.mount), detail });
        }
    }
    out.sort_by_key(|v| std::cmp::Reverse(v.level));
    out
}

/// What `clean-all --report` says each step would free.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CleanReport {
    pub journal_bytes: Option<u64>,
    pub journal_cap_bytes: Option<u64>,
    /// "dnf" or "rpm-ostree".
    pub pkg_kind: Option<String>,
    pub pkg_cache_bytes: Option<u64>,
    pub kernels: Option<u64>,
    pub kernel_limit: Option<u64>,
    pub deployments: Option<u64>,
    pub coredump_bytes: Option<u64>,
    pub coredump_count: Option<u64>,
    pub dangling_images: Option<u64>,
}

pub fn parse_clean(body: &[&str]) -> Option<CleanReport> {
    let values: HashMap<&str, &str> = body.iter().filter_map(|l| l.trim().split_once('=')).collect();
    if values.is_empty() {
        return None;
    }
    let num = |key: &str| values.get(key).and_then(|v| v.parse::<u64>().ok());
    Some(CleanReport {
        journal_bytes: num("journal_bytes"),
        journal_cap_bytes: num("journal_cap_bytes"),
        pkg_kind: values.get("pkg_kind").map(|v| v.to_string()),
        pkg_cache_bytes: num("pkg_cache_bytes"),
        kernels: num("kernels"),
        kernel_limit: num("kernel_limit"),
        deployments: num("deployments"),
        coredump_bytes: num("coredump_bytes"),
        coredump_count: num("coredump_count"),
        dangling_images: num("dangling_images"),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheKind {
    /// A folder in ~/.cache.
    Xdg,
    /// ~/.var/app/<id>/cache, with the Flatpak app id.
    Flatpak(String),
    SteamShaders,
    Trash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cache {
    pub path: String,
    pub bytes: u64,
    pub kind: CacheKind,
}

impl Cache {
    pub fn label(&self) -> String {
        match &self.kind {
            CacheKind::Xdg => self.path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string(),
            CacheKind::Flatpak(id) => {
                // com.spotify.Client reads as Spotify, org.mozilla.firefox as Firefox.
                let parts: Vec<&str> = id.split('.').collect();
                let generic = ["Client", "client", "App", "app", "desktop", "Desktop"];
                let name = match parts.as_slice() {
                    [.., name, last] if generic.contains(last) => name,
                    [.., last] => last,
                    [] => "",
                };
                let mut chars = name.chars();
                chars.next().map_or(String::new(), |c| c.to_uppercase().chain(chars).collect())
            }
            CacheKind::SteamShaders => "Steam shader cache".into(),
            CacheKind::Trash => "Trash".into(),
        }
    }

    /// The folder name in ~/.cache or the Flatpak app id, which notes are keyed on.
    fn key(&self) -> Option<&str> {
        match &self.kind {
            CacheKind::Xdg => self.path.trim_end_matches('/').rsplit('/').next(),
            CacheKind::Flatpak(id) => Some(id),
            CacheKind::SteamShaders | CacheKind::Trash => None,
        }
    }

    /// What clearing this cache costs: the registry's note for this machine
    /// first, then the built-in ones. `safety` is None for an unknown cache.
    pub fn advice(&self, notes: &[CacheNote]) -> Advice {
        let advice = |safety, note: &str| Advice { safety: Some(safety), note: note.to_string() };
        if self.key().is_some_and(holds_user_data) {
            return advice(CacheSafety::Keep, "Holds Spotify's offline downloads, so it is never cleared");
        }
        let key = self.key().unwrap_or("");
        if let Some(n) = notes.iter().find(|n| n.name.eq_ignore_ascii_case(key)) {
            return advice(n.safety, &n.desc);
        }
        match &self.kind {
            CacheKind::SteamShaders => advice(CacheSafety::Slow, "Rebuilt per game, expect stutter on the first launch after"),
            CacheKind::Trash => Advice { safety: None, note: "Deleted files waiting in the Trash. Emptying cannot be undone".into() },
            CacheKind::Xdg | CacheKind::Flatpak(_) => match KNOWN_CACHES.iter().find(|(name, ..)| name.eq_ignore_ascii_case(key)) {
                Some((_, safety, note)) => advice(*safety, note),
                None => Advice {
                    safety: None,
                    note: match &self.kind {
                        CacheKind::Flatpak(id) => format!("Unknown Flatpak cache of {id}. Check what it holds first"),
                        _ => "Unknown ~/.cache folder. Check what it holds first, and close its app".into(),
                    },
                },
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advice {
    pub safety: Option<CacheSafety>,
    pub note: String,
}

/// Common caches, by ~/.cache folder or Flatpak app id. Notes for one
/// machine's own tools belong in its registry (`[[cache]]`).
const KNOWN_CACHES: &[(&str, CacheSafety, &str)] = {
    use CacheSafety::{Safe, Slow};
    &[
        // Browsers
        ("mozilla", Safe, "Firefox's web cache. Logins and history are kept. Close Firefox first"),
        ("org.mozilla.firefox", Safe, "Firefox's web cache. Logins and history are kept"),
        ("chromium", Safe, "Chromium's web cache. Logins and history are kept. Close it first"),
        ("google-chrome", Safe, "Chrome's web cache. Logins and history are kept. Close it first"),
        ("BraveSoftware", Safe, "Brave's web cache. Logins and history are kept. Close it first"),
        ("com.google.Chrome", Safe, "Chrome's web cache. Logins and history are kept"),
        ("org.chromium.Chromium", Safe, "Chromium's web cache. Logins and history are kept"),
        ("com.brave.Browser", Safe, "Brave's web cache. Logins and history are kept"),
        ("torbrowser", Safe, "Tor Browser Launcher's downloaded installers. The installed browser is elsewhere"),
        // Developer tools
        ("uv", Safe, "uv's downloaded packages. Existing venvs keep working, new installs download again"),
        ("pip", Safe, "pip's downloaded packages. Installs download again"),
        ("pypoetry", Safe, "Poetry's downloaded packages. Installs download again"),
        ("pre-commit", Safe, "pre-commit's hook environments. Rebuilt on the next commit"),
        ("go-build", Safe, "Go build cache. The next build is slower"),
        ("yarn", Safe, "Yarn's downloaded packages. Installs download again"),
        ("pnpm", Safe, "pnpm's package metadata. Installs fetch it again"),
        ("node-gyp", Safe, "Node headers for native modules. Fetched again when needed"),
        ("typescript", Safe, "TypeScript's type downloads. Fetched again when needed"),
        ("electron", Safe, "Electron downloads for builds. Fetched again when needed"),
        ("JetBrains", Slow, "JetBrains IDE indexes. Projects re-index (minutes) on next open"),
        ("sccache", Slow, "sccache compile cache. The next Rust/C builds start from scratch"),
        ("ccache", Slow, "ccache compile cache. The next C/C++ builds start from scratch"),
        ("ms-playwright", Slow, "Playwright's browsers. Tests fail until `playwright install` runs again"),
        // AI models
        ("huggingface", Slow, "Downloaded AI models. Re-downloaded (often GBs) when a tool next needs one; offline use breaks until then"),
        ("torch", Slow, "PyTorch's downloaded model weights. Re-downloaded when next used"),
        ("whisper", Slow, "Whisper speech models. Re-downloaded when next used"),
        // GPU and games
        ("mesa_shader_cache", Slow, "GPU shader cache. Games stutter briefly while it refills"),
        ("mesa_shader_cache_db", Slow, "GPU shader cache. Games stutter briefly while it refills"),
        ("radv_builtin_shaders", Safe, "Mesa's built-in shaders. Rebuilt in seconds"),
        ("nvidia", Slow, "NVIDIA shader cache. Games stutter briefly while it refills"),
        ("comgr", Safe, "AMD ROCm compiled GPU kernels. Recompiled on the next GPU compute run"),
        ("rpcs3", Slow, "RPCS3's compiled PPU/SPU code, shaders and logs. Games recompile (minutes) on next boot. Saves are elsewhere"),
        ("dolphin-emu", Slow, "Dolphin's shader cache. Games stutter while it refills. Saves are elsewhere"),
        ("wine", Safe, "Wine's downloaded Mono and Gecko installers. Fetched again when needed"),
        ("winetricks", Safe, "Winetricks downloads. Fetched again when needed"),
        ("lutris", Slow, "Lutris's downloaded installers and runtimes. Re-downloaded when needed"),
        ("com.valvesoftware.Steam", Slow, "Steam Flatpak cache, mostly shaders. Games stutter briefly after"),
        // System
        ("libdnf5", Safe, "dnf's package metadata. Refreshed on the next dnf run"),
        ("dnf", Safe, "dnf's package metadata. Refreshed on the next dnf run"),
        ("flatpak", Safe, "Flatpak's temporary downloads"),
        ("restic", Slow, "restic's repository index. The next backup is slower while it rereads it"),
        ("tracker3", Safe, "GNOME file search index. Rebuilt in the background"),
        ("thumbnails", Safe, "File thumbnails. Redrawn as you browse"),
        ("fontconfig", Safe, "Font list cache. Rebuilt in seconds"),
    ]
};

/// Apps whose "cache" holds data the user cannot get back by just reopening
/// the app. Spotify keeps offline downloads there, so clearing it deletes them.
/// This holds whatever the registry says.
fn holds_user_data(key: &str) -> bool {
    key.to_ascii_lowercase().contains("spotify")
}

/// Classifies a `du` path, refusing anything outside the known cache roots.
fn classify(home: &str, path: &str) -> Option<CacheKind> {
    let rest = path.strip_prefix(home)?.trim_end_matches('/');
    if rest.split('/').any(|part| part == ".." || part == ".") {
        return None;
    }
    let parts: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
    match parts.as_slice() {
        [".cache", name] if !name.is_empty() => Some(CacheKind::Xdg),
        [".var", "app", id, "cache"] if !id.is_empty() => Some(CacheKind::Flatpak(id.to_string())),
        [".local", "share", "Steam", "steamapps", "shadercache"] => Some(CacheKind::SteamShaders),
        [".local", "share", "Trash"] => Some(CacheKind::Trash),
        _ => None,
    }
}

pub fn parse_caches(home: &str, body: &[&str]) -> Vec<Cache> {
    let mut out: Vec<Cache> = body
        .iter()
        .filter_map(|line| {
            let (bytes, path) = line.split_once('\t')?;
            let bytes: u64 = bytes.trim().parse().ok()?;
            let kind = classify(home, path)?;
            (bytes >= CACHE_MIN_BYTES).then(|| Cache { path: path.trim_end_matches('/').to_string(), bytes, kind })
        })
        .collect();
    out.sort_by_key(|c| std::cmp::Reverse(c.bytes));
    out
}

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub health: Option<Health>,
    pub clean: Option<CleanReport>,
    pub clean_missing: bool,
    pub caches: Vec<Cache>,
    pub timers: HashMap<String, UnitState>,
}

impl Status {
    pub fn helper_installed(&self) -> bool {
        self.health.is_some() && self.timers.get(HEALTH_TIMER).is_some_and(|t| t.load == "loaded")
    }

    pub fn helper_outdated(&self) -> bool {
        self.health.as_ref().is_some_and(|h| h.version != HELPER_VERSION)
    }

    pub fn scrub_running(&self) -> bool {
        self.timers.get(SCRUB_SERVICE).is_some_and(|s| s.active == "activating" || s.active == "active")
    }
}

/// Gathers the Maintenance page for one host. `clean_all` is the local
/// script's text, which is run as-is on remote hosts.
pub fn status_script(host: &Host, clean_all: Option<&str>) -> String {
    let sudo = if host.ssh.is_some() { "sudo -n " } else { "" };
    let mut s = format!(
        "echo @@health\ncat {HEALTH_FILE} 2>/dev/null\necho @@timers\n{sudo}systemctl show --no-pager -p Id,LoadState,ActiveState,SubState,Result,UnitFileState,NextElapseUSecRealtime,LastTriggerUSec {HEALTH_TIMER} {SCRUB_TIMER} {SCRUB_SERVICE} 2>/dev/null\n"
    );
    match (clean_all, &host.ssh) {
        (None, _) => s.push_str("echo @@clean_missing\n"),
        (Some(_), None) => s.push_str("echo @@clean\n\"$HOME/.local/bin/clean-all\" --report 2>/dev/null\n"),
        (Some(text), Some(_)) => s.push_str(&format!("echo @@clean\nbash -c {} clean-all --report 2>/dev/null\n", quote(text))),
    }
    if host.ssh.is_none() {
        s.push_str(
            "echo @@caches\nfor d in \"$HOME\"/.cache/*/ \"$HOME\"/.var/app/*/cache/ \"$HOME/.local/share/Steam/steamapps/shadercache/\" \"$HOME/.local/share/Trash/\"; do [ -d \"$d\" ] && [ ! -L \"${d%/}\" ] && du -sxb \"$d\" 2>/dev/null; done\n",
        );
    }
    s.push_str("exit 0\n");
    s
}

pub fn parse_status(home: &str, output: &str) -> Status {
    let mut status = Status::default();
    let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in output.lines() {
        if let Some(name) = line.strip_prefix("@@") {
            sections.push((name.trim(), Vec::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push(line);
        }
    }
    for (name, body) in sections {
        match name {
            "health" => status.health = parse_health(&body),
            "timers" => {
                let mut units = HashMap::new();
                crate::probe::parse_units(Scope::System, &body, &mut units);
                status.timers = units.into_iter().map(|((_, id), state)| (id, state)).collect();
            }
            "clean" => status.clean = parse_clean(&body),
            "clean_missing" => status.clean_missing = true,
            "caches" => status.caches = parse_caches(home, &body),
            _ => {}
        }
    }
    status
}

/// Root script that installs the helper and enables both timers.
pub fn install_script() -> String {
    const EOF: &str = "CONTROL_ROOM_EOF";
    let mut s = String::from(
        "set -e\nfor t in smartctl jq btrfs; do command -v \"$t\" >/dev/null || echo \"Note: $t is not installed, some health data will be missing\"; done\ninstall -d -m755 /usr/local/libexec /var/lib/control-room\n",
    );
    let mut write = |path: &str, body: &str, mode: &str| {
        s.push_str(&format!("cat > {path} <<'{EOF}'\n{}\n{EOF}\nchmod {mode} {path}\n", body.trim_end()));
    };
    write(HELPER_PATH, HELPER, "755");
    for (name, body) in UNITS {
        write(&format!("/etc/systemd/system/{name}"), body, "644");
    }
    s.push_str(&format!(
        "command -v restorecon >/dev/null && restorecon {HELPER_PATH} /etc/systemd/system/control-room-*\nsystemctl daemon-reload\nsystemctl enable --now {HEALTH_TIMER} {SCRUB_TIMER}\necho 'Reading disk health...'\n{HELPER_PATH} collect\necho 'Done. Disk health is read every 6 hours and btrfs is scrubbed monthly.'\n"
    ));
    s
}

pub fn uninstall_script() -> String {
    format!(
        "systemctl disable --now {HEALTH_TIMER} {SCRUB_TIMER} 2>/dev/null\nrm -f /etc/systemd/system/control-room-health.* /etc/systemd/system/control-room-scrub.* {HELPER_PATH}\nrm -rf /var/lib/control-room\nsystemctl daemon-reload\necho 'Removed the Control Room health helper and its timers.'\n"
    )
}

/// Wraps a root script for the host: sudo -n over ssh, sudo in kitty locally.
pub fn as_root(host: &Host, script: &str) -> String {
    let sudo = if host.ssh.is_some() { "sudo -n" } else { "sudo" };
    format!("{sudo} bash -c {}", quote(script))
}

/// Starts a unit in the background. Local system units ask through polkit.
pub fn start_unit_script(host: &Host, unit: &str, started: &str) -> String {
    let sudo = if host.ssh.is_some() { "sudo -n " } else { "" };
    format!("{sudo}systemctl start --no-block {} && echo {}", quote(unit), quote(started))
}

/// Empties one cache found by `parse_caches`. Only known cache roots are
/// accepted, and never one marked keep.
pub fn clear_cache_script(home: &str, cache: &Cache, notes: &[CacheNote]) -> Option<String> {
    let kind = classify(home, &cache.path)?;
    if kind != cache.kind || cache.advice(notes).safety == Some(CacheSafety::Keep) {
        return None;
    }
    let path = quote(&cache.path);
    let guard = match &kind {
        CacheKind::Flatpak(id) => format!(
            "if flatpak ps --columns=application 2>/dev/null | grep -qx {0}; then echo \"{1} is running. Close it and try again.\"; exit 1; fi\n",
            quote(id),
            id.replace(['"', '$', '`', '\\'], "")
        ),
        _ => String::new(),
    };
    // The Trash is emptied by hand: `gio trash` needs GNOME's gvfs, which
    // Plasma does not run. KIO's size cache goes too so Dolphin doesn't show
    // the old total.
    let clear = match kind {
        CacheKind::Trash => format!(
            "find {path}/files {path}/info -xdev -mindepth 1 -delete 2>/dev/null; rm -f {path}/directorysizes\nleft=$(find {path}/files -mindepth 1 2>/dev/null | head -n 1)"
        ),
        _ => format!("find {path} -xdev -mindepth 1 -delete 2>/dev/null\nleft=$(find {path} -mindepth 1 2>/dev/null | head -n 1)"),
    };
    let shown = cache.path.replace(['"', '$', '`', '\\'], "");
    Some(format!(
        "{guard}before=$(du -sxb {path} 2>/dev/null | cut -f1)\n{clear}\nafter=$(du -sxb {path} 2>/dev/null | cut -f1)\nfreed=$(( (${{before:-0}} - ${{after:-0}}) / 1048576 ))\nif [ -n \"$left\" ]; then echo \"Some files could not be deleted (in use or protected). Freed $freed MB from {shown}\"; exit 1; fi\necho \"Freed $freed MB from {shown}\"\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn sample() -> Health {
        let text = format!(
            "version\t2\ncollected\t{NOW}\ndisk\tsda\tSanDisk SSD PLUS 240GB\t0\tok\t27\t\t233\t3\t\ndisk\tsdb\tTOSHIBA MQ04UBB400\t1\tok\t29\t\t4321\t0\t\ndisk\tnvme0n1\tCN600\t0\tok\t45\t4\t900\t\t0\nfs\t/\t0\t{}\tfinished\t0\t0\n",
            NOW - 3 * DAY
        );
        let lines: Vec<&str> = text.lines().collect();
        parse_health(&lines).unwrap()
    }

    #[test]
    fn parses_the_helper_output() {
        let h = sample();
        assert_eq!(h.version, 2);
        assert_eq!(h.disks.len(), 3);
        assert_eq!(h.disks[0].bad_sectors, Some(3));
        assert_eq!(h.disks[1].kind(), "HDD");
        assert_eq!(h.disks[2].kind(), "NVMe SSD");
        assert_eq!(h.disks[2].wear, Some(4));
        assert_eq!(h.disks[2].media_errors, Some(0));
        assert_eq!(h.filesystems[0].scrub_state, "finished");
    }

    #[test]
    fn missing_file_means_not_installed() {
        assert_eq!(parse_health(&[]), None);
    }

    #[test]
    fn bad_sectors_warn_and_healthy_disks_stay_quiet() {
        let v = verdicts(&sample(), NOW);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].level, Level::Warn);
        assert!(v[0].title.contains("sda"));
    }

    #[test]
    fn hour_counter_that_lags_power_cycles_is_unreliable() {
        let mut d = DiskHealth { hours: Some(17), power_cycles: Some(51), ..Default::default() };
        assert!(d.hours_unreliable());
        d.hours = Some(10_146);
        assert!(!d.hours_unreliable());
        let fresh = DiskHealth { hours: Some(2), power_cycles: Some(3), ..Default::default() };
        assert!(!fresh.hours_unreliable());
        let line = ["version\t2", "disk\tnvme0n1\tCN600\t0\tok\t47\t0\t17\t\t0\t51"];
        assert!(parse_health(&line).unwrap().disks[0].hours_unreliable());
    }

    #[test]
    fn failing_and_worn_disks_are_bad() {
        let mut d = DiskHealth { state: "failing".into(), ..Default::default() };
        assert_eq!(d.verdict().0, Level::Bad);
        d.state = "ok".into();
        d.wear = Some(100);
        assert_eq!(d.verdict().0, Level::Bad);
        d.wear = Some(91);
        assert_eq!(d.verdict().0, Level::Warn);
    }

    #[test]
    fn scrub_age_and_errors() {
        let mut fs = FsHealth { mount: "/".into(), scrub_state: "finished".into(), ..Default::default() };
        assert_eq!(fs.verdict(NOW).0, Level::Idle);
        fs.scrub_last = NOW - 50 * DAY;
        assert_eq!(fs.verdict(NOW).0, Level::Warn);
        fs.scrub_last = NOW - DAY;
        assert_eq!(fs.verdict(NOW).0, Level::Ok);
        fs.scrub_errors = 2;
        assert_eq!(fs.verdict(NOW).0, Level::Bad);
    }

    #[test]
    fn stale_health_data_warns() {
        let mut h = sample();
        h.collected = NOW - 3 * DAY;
        assert!(verdicts(&h, NOW).iter().any(|v| v.detail.contains("3 days ago")));
    }

    #[test]
    fn parses_clean_report() {
        let r = parse_clean(&["journal_bytes=3883925504", "pkg_kind=rpm-ostree", "deployments=3"]).unwrap();
        assert_eq!(r.journal_bytes, Some(3_883_925_504));
        assert_eq!(r.pkg_kind.as_deref(), Some("rpm-ostree"));
        assert_eq!(r.kernels, None);
    }

    #[test]
    fn caches_are_limited_to_known_roots() {
        let home = "/home/u";
        let body = [
            "13000000000\t/home/u/.var/app/com.spotify.Client/cache/",
            "600000000\t/home/u/.local/share/Trash/",
            "900000000\t/home/u/.cache/mesa_shader_cache/",
            "10\t/home/u/.cache/tiny/",
            "900000000\t/home/u/Documents/",
            "900000000\t/home/u/.cache/../Passwords/",
            "800000000\t/home/u/.var/app/org.mozilla.firefox/cache/",
            "900000000\t/home/u/.cache/spotify/",
        ];
        let caches = parse_caches(home, &body);
        let labels: Vec<String> = caches.iter().map(Cache::label).collect();
        assert_eq!(labels, ["Spotify", "mesa_shader_cache", "spotify", "Firefox", "Trash"]);
        assert_eq!(caches[3].kind, CacheKind::Flatpak("org.mozilla.firefox".into()));
        // Spotify keeps offline downloads in its cache: shown, but kept.
        assert_eq!(caches[0].advice(&[]).safety, Some(CacheSafety::Keep));
        assert_eq!(caches[2].advice(&[]).safety, Some(CacheSafety::Keep));
        assert_eq!(caches[1].advice(&[]).safety, Some(CacheSafety::Slow));
        assert_eq!(caches[3].advice(&[]).safety, Some(CacheSafety::Safe));
    }

    #[test]
    fn registry_notes_override_built_in_ones_but_not_spotify() {
        let cache = |name: &str| Cache { path: format!("/home/u/.cache/{name}"), bytes: 1, kind: CacheKind::Xdg };
        let note = |name: &str, safety| CacheNote { name: name.into(), desc: format!("{name} note"), safety };
        let notes = [note("Mystery", CacheSafety::Keep), note("pip", CacheSafety::Slow), note("spotify", CacheSafety::Safe)];
        assert_eq!(cache("mystery").advice(&notes), Advice { safety: Some(CacheSafety::Keep), note: "Mystery note".into() });
        assert_eq!(cache("pip").advice(&notes).safety, Some(CacheSafety::Slow));
        assert_eq!(cache("other").advice(&notes).safety, None);
        assert_eq!(cache("spotify").advice(&notes).safety, Some(CacheSafety::Keep));
        assert!(clear_cache_script("/home/u", &cache("mystery"), &notes).is_none());
        assert!(clear_cache_script("/home/u", &cache("spotify"), &notes).is_none());
        assert!(clear_cache_script("/home/u", &cache("pip"), &notes).is_some());
    }

    #[test]
    fn clear_script_refuses_paths_outside_caches() {
        let home = "/home/u";
        let forged = Cache { path: "/home/u/Documents".into(), bytes: 1, kind: CacheKind::Xdg };
        assert!(clear_cache_script(home, &forged, &[]).is_none());
        let spotify = Cache {
            path: "/home/u/.var/app/com.spotify.Client/cache".into(),
            bytes: 1,
            kind: CacheKind::Flatpak("com.spotify.Client".into()),
        };
        assert!(clear_cache_script(home, &spotify, &[]).is_none());
        let real = Cache {
            path: "/home/u/.var/app/org.mozilla.firefox/cache".into(),
            bytes: 1,
            kind: CacheKind::Flatpak("org.mozilla.firefox".into()),
        };
        let script = clear_cache_script(home, &real, &[]).unwrap();
        assert!(script.contains("flatpak ps"));
        assert!(script.contains("-mindepth 1 -delete"));
    }

    #[test]
    fn install_script_carries_helper_and_units() {
        let s = install_script();
        assert!(s.contains(HELPER_PATH));
        assert!(HELPER.contains(&format!("VERSION={HELPER_VERSION}\n")), "bump HELPER_VERSION with the helper");
        for (name, _) in UNITS {
            assert!(s.contains(name));
        }
        assert!(!HELPER.contains("CONTROL_ROOM_EOF"));
    }

    #[test]
    fn status_sections_parse() {
        let out = format!(
            "@@health\nversion\t2\ncollected\t{NOW}\n@@timers\nId=control-room-health.timer\nLoadState=loaded\nActiveState=active\n\nId=control-room-scrub.service\nLoadState=loaded\nActiveState=activating\n@@clean\njournal_bytes=5\n@@caches\n100000000\t/home/u/.cache/big/\n"
        );
        let s = parse_status("/home/u", &out);
        assert!(s.helper_installed());
        assert!(!s.helper_outdated());
        assert!(s.scrub_running());
        assert_eq!(s.clean.unwrap().journal_bytes, Some(5));
        assert_eq!(s.caches.len(), 1);
    }

    #[test]
    fn install_script_writes_the_files_it_embeds() {
        let dir = std::env::temp_dir().join(format!("control-room-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("etc/systemd/system")).unwrap();
        let root = dir.to_string_lossy().to_string();
        let moved = |text: &str| {
            text.replace("/usr/local/libexec", &format!("{root}/libexec"))
                .replace("/etc/systemd/system", &format!("{root}/etc/systemd/system"))
                .replace("/var/lib/control-room", &format!("{root}/state"))
        };
        let script = moved(&install_script());
        let script = format!("systemctl() {{ :; }}\nrestorecon() {{ :; }}\n{script}");
        let out = std::process::Command::new("bash").arg("-c").arg(&script).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let helper = std::fs::read_to_string(dir.join("libexec/control-room-health")).unwrap();
        assert_eq!(helper.trim_end(), moved(HELPER.trim_end()));
        for (name, body) in UNITS {
            let written = std::fs::read_to_string(dir.join("etc/systemd/system").join(name)).unwrap();
            assert_eq!(written.trim_end(), moved(body.trim_end()));
        }
        // The collector ran unprivileged: no SMART data, but a valid file.
        let health = std::fs::read_to_string(dir.join("state/health")).unwrap();
        let lines: Vec<&str> = health.lines().collect();
        assert_eq!(parse_health(&lines).unwrap().version, HELPER_VERSION);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn empty_trash_deletes_files_and_reports_failure() {
        let home = std::env::temp_dir().join(format!("control-room-trash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let trash = home.join(".local/share/Trash");
        std::fs::create_dir_all(trash.join("files/folder")).unwrap();
        std::fs::create_dir_all(trash.join("info")).unwrap();
        std::fs::write(trash.join("files/folder/a.txt"), vec![0u8; 4096]).unwrap();
        std::fs::write(trash.join("info/folder.trashinfo"), "[Trash Info]\n").unwrap();
        std::fs::write(trash.join("directorysizes"), "1 2 folder\n").unwrap();
        let home_str = home.to_string_lossy().to_string();
        let cache = Cache { path: trash.to_string_lossy().to_string(), bytes: 1, kind: CacheKind::Trash };
        let script = clear_cache_script(&home_str, &cache, &[]).unwrap();
        let run = || std::process::Command::new("bash").arg("-c").arg(&script).output().unwrap();
        let out = run();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("Freed "));
        assert_eq!(std::fs::read_dir(trash.join("files")).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(trash.join("info")).unwrap().count(), 0);
        assert!(!trash.join("directorysizes").exists());
        // A file that cannot be deleted makes the run fail instead of claiming success.
        std::fs::create_dir_all(trash.join("files/locked")).unwrap();
        std::fs::write(trash.join("files/locked/b.txt"), "x").unwrap();
        let locked = trash.join("files/locked");
        std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
        let out = run();
        std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("could not be deleted"));
        let _ = std::fs::remove_dir_all(home);
    }
}
