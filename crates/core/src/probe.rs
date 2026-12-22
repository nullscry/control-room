use crate::exec::{capture, quote};
use crate::registry::{Check, Expect, Host, Registry, Scope, Service};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

const PROPS: &str = "Id,Description,LoadState,ActiveState,SubState,Result,UnitFileState,NextElapseUSecRealtime,LastTriggerUSec";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Idle,
    Warn,
    Bad,
}

#[derive(Debug, Clone, Default)]
pub struct UnitState {
    pub description: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub result: String,
    pub file_state: String,
    pub next: String,
    pub last: String,
}

#[derive(Debug, Clone)]
pub struct Disk {
    pub mount: String,
    pub used: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Metrics {
    pub load: f32,
    pub cores: u32,
    pub uptime_s: u64,
    pub mem_total_kb: u64,
    pub mem_avail_kb: u64,
    pub temp_c: Option<f32>,
    pub gpus: Vec<Gpu>,
}

/// A graphics card with memory of its own, or one that is powered down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gpu {
    pub name: String,
    /// Used and total bytes; `None` while the card sleeps, since asking would wake it.
    pub vram: Option<(u64, u64)>,
}

impl Gpu {
    /// The marketing name without the brand: "Navi 48 [Radeon RX 9070/9070 XT]" is "RX 9070 series".
    pub fn short_name(&self) -> String {
        let name = self.name.split_once('[').map_or(self.name.as_str(), |(_, rest)| rest.trim_end_matches(']'));
        let name = ["GeForce ", "Radeon "].iter().fold(name, |n, brand| n.strip_prefix(brand).unwrap_or(n));
        let name = [" Max-Q", " Mobile"].iter().fold(name, |n, suffix| n.split(suffix).next().unwrap_or(n)).trim();
        match name.split_once('/') {
            Some((first, _)) if name.chars().count() > 14 => format!("{} series", first.trim()),
            _ if name.is_empty() => "GPU".into(),
            _ => name.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpdate {
    pub current: String,
    pub next: String,
    pub age_days: u64,
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub level: Level,
    pub title: String,
    pub detail: String,
    /// The systemd unit behind this problem, when its logs may be shown.
    pub unit: Option<(Scope, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub metrics: Metrics,
    pub disks: Vec<Disk>,
    pub units: HashMap<(Scope, String), UnitState>,
    pub failed: Vec<(Scope, String)>,
    pub discovered: Vec<(Scope, String)>,
    pub checks: Vec<(String, Level, String)>,
    pub pending: Option<PendingUpdate>,
    /// Disk health from the root helper, when it is installed.
    pub health: Option<crate::maintenance::Health>,
}

/// Prints `slot|state|used|total|name` per graphics card, in bytes. amdgpu reports
/// its memory in sysfs, NVIDIA only through `nvidia-smi`; other drivers are skipped.
/// Nothing here may wake a sleeping card: names come from udev (`lspci` reads the
/// card itself), and `nvidia-smi` touches every NVIDIA card, so it only runs when
/// none sleeps. A reading keeps a laptop card awake for about 20 seconds, so it is
/// reused for 45, or frequent refreshes would never let the card sleep.
const GPUS: &str = r#"nv=; nv_asleep=; nv_auto=
for d in /sys/bus/pci/devices/*; do
case "$(cat "$d/class" 2>/dev/null)" in 0x03*) ;; *) continue ;; esac
[ "$(basename "$(readlink "$d/driver")" 2>/dev/null)" = nvidia ] || continue
[ "$(cat "$d/power/runtime_status" 2>/dev/null)" = suspended ] && nv_asleep=1
[ "$(cat "$d/power/control" 2>/dev/null)" = auto ] && nv_auto=1
nv=1
done
smi=
if [ -n "$nv" ] && [ -z "$nv_asleep" ] && command -v nvidia-smi >/dev/null; then
cache=; [ -n "$nv_auto" ] && [ -d "$XDG_RUNTIME_DIR" ] && cache=$XDG_RUNTIME_DIR/control-room-nvidia
if [ -n "$cache" ] && [ -s "$cache" ] && [ $(($(date +%s) - $(stat -c %Y "$cache"))) -lt 45 ]; then smi=$(cat "$cache")
else
smi=$(timeout 8 nvidia-smi --query-gpu=pci.bus_id,memory.used,memory.total --format=csv,noheader,nounits 2>/dev/null) || smi=
[ -n "$cache" ] && [ -n "$smi" ] && printf '%s\n' "$smi" > "$cache"
fi
fi
for d in /sys/bus/pci/devices/*; do
case "$(cat "$d/class" 2>/dev/null)" in 0x03*) ;; *) continue ;; esac
slot=${d##*/}; used=; total=; state=awake
case "$(basename "$(readlink "$d/driver")" 2>/dev/null)" in
amdgpu) total=$(cat "$d/mem_info_vram_total" 2>/dev/null); used=$(cat "$d/mem_info_vram_used" 2>/dev/null) ;;
nvidia) read -r used total <<< "$(awk -F', *' -v s="$slot" 'tolower(substr($1, length($1) - 11)) == s && $3 + 0 > 0 {printf "%.0f %.0f", $2 * 1048576, $3 * 1048576}' <<< "$smi")" ;;
*) continue ;;
esac
[ "$(cat "$d/power/runtime_status" 2>/dev/null)" = suspended ] && state=asleep
echo "$slot|$state|$used|$total|$(udevadm info -q property -p "$d" 2>/dev/null | sed -n 's/^ID_MODEL_FROM_DATABASE=//p')"
done
"#;

/// Builds one script that gathers everything in a single round trip.
pub fn build_script(host: &Host, services: &[&Service], checks: &[&Check]) -> String {
    let mut s = r#"echo @@metrics
read l _ < /proc/loadavg; echo "load=$l"; echo "cores=$(nproc)"
read u _ < /proc/uptime; echo "uptime_s=${u%.*}"
awk '/^MemTotal/{print "mem_total_kb="$2}/^MemAvailable/{print "mem_avail_kb="$2}' /proc/meminfo
for h in /sys/class/hwmon/hwmon*; do n=$(cat "$h/name" 2>/dev/null); case "$n" in k10temp|coretemp) echo "temp_mc=$(cat "$h/temp1_input" 2>/dev/null)"; break;; esac; done
echo @@gpus
__GPUS__echo @@failed
systemctl --failed --plain --no-legend --no-pager 2>/dev/null | awk '{print "system "$1}'
systemctl --user --failed --plain --no-legend --no-pager 2>/dev/null | awk '{print "user "$1}'
echo @@discover
find /etc/systemd/system -maxdepth 1 -type f \( -name '*.service' -o -name '*.timer' -o -name '*.path' \) -printf 'system %f\n' 2>/dev/null
find "$HOME/.config/systemd/user" -maxdepth 1 \( -type f -o -type l \) \( -name '*.service' -o -name '*.timer' -o -name '*.path' \) ! -lname /dev/null -printf 'user %f %l\n' 2>/dev/null
for q in /etc/containers/systemd/*.container; do [ -e "$q" ] || continue; b=${q##*/}; echo "system ${b%.container}.service"; done
u=$({ find /etc/systemd/system -maxdepth 1 -type f \( -name '*.service' -o -name '*.timer' -o -name '*.path' \) -printf '%f\n' 2>/dev/null; for q in /etc/containers/systemd/*.container; do [ -e "$q" ] || continue; b=${q##*/}; echo "${b%.container}.service"; done; } | grep -v '@\.')
[ -n "$u" ] && { echo @@units_system; systemctl show --no-pager -p __PROPS__ $u 2>/dev/null; }
u=$(find "$HOME/.config/systemd/user" -maxdepth 1 \( -type f -o -type l \) \( -name '*.service' -o -name '*.timer' -o -name '*.path' \) ! -lname /dev/null -printf '%f\n' 2>/dev/null | grep -v '@\.')
[ -n "$u" ] && { echo @@units_user; systemctl --user show --no-pager -p __PROPS__ $u 2>/dev/null; }
if command -v rpm-ostree >/dev/null && command -v jq >/dev/null; then
echo @@ostree
echo "now=$(date +%s)"
rpm-ostree status --json 2>/dev/null | jq -r '.deployments[] | if .booted then "booted=\(.version)" elif .staged then "staged=\(.version)\nstaged_ts=\(.timestamp)" else empty end'
fi
echo @@health
cat __HEALTH__ 2>/dev/null
"#
    .replace("__GPUS__", GPUS)
    .replace("__PROPS__", PROPS)
    .replace("__HEALTH__", crate::maintenance::HEALTH_FILE);
    if !host.disks.is_empty() {
        // Only real mount points count: df on an unmounted path would
        // silently report its parent filesystem instead.
        let paths: Vec<String> = host.disks.iter().map(|d| quote(d)).collect();
        s.push_str(&format!(
            "echo @@disks\nfor d in {}; do mountpoint -q \"$d\" && df -P -B1 \"$d\" 2>/dev/null | tail -n +2; done\n",
            paths.join(" ")
        ));
    }
    for (scope, section, flag) in [(Scope::System, "units_system", ""), (Scope::User, "units_user", " --user")] {
        let mut units: Vec<String> = Vec::new();
        for service in services.iter().filter(|x| x.scope == scope) {
            for unit in [service.unit.clone(), service.worker_unit()] {
                if !units.contains(&unit) {
                    units.push(unit);
                }
            }
        }
        if !units.is_empty() {
            let quoted: Vec<String> = units.iter().map(|u| quote(u)).collect();
            s.push_str(&format!("echo @@{section}\nsystemctl{flag} show --no-pager -p {PROPS} {} 2>/dev/null\n", quoted.join(" ")));
        }
    }
    for (index, check) in checks.iter().enumerate() {
        s.push_str(&format!(
            "echo '@@check {index}'\ntimeout 12 bash -c {} 2>&1 | tail -n 1; echo \"@@rc ${{PIPESTATUS[0]}}\"\n",
            quote(&check.run)
        ));
    }
    s.push_str("exit 0\n");
    s
}

/// Desktop app launches get one-off units like `app-x@<32 hex>.service`.
/// A failed one is a closed or crashed window, not a broken service.
fn is_transient_app(unit: &str) -> bool {
    unit.strip_prefix("app-")
        .and_then(|rest| rest.rsplit_once('@'))
        .and_then(|(_, tail)| tail.strip_suffix(".service"))
        .is_some_and(|id| id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit()))
}

fn parse_scoped(line: &str) -> Option<(Scope, String)> {
    let (scope, unit) = line.trim().split_once(' ')?;
    let scope = match scope {
        "system" => Scope::System,
        "user" => Scope::User,
        _ => return None,
    };
    Some((scope, unit.to_string()))
}

/// A symlink counts as the unit it points to, so `sunshine.service` (an alias
/// created by enabling Sunshine) is not reported as a separate unit.
fn parse_discovered(line: &str) -> Option<(Scope, String)> {
    let mut fields = line.split_whitespace();
    let (scope, name) = (fields.next()?, fields.next()?);
    let target = fields.next().and_then(|t| t.rsplit('/').next()).unwrap_or(name);
    // `foo@.service` is a template, not something that can run by itself.
    if name.contains("@.") || target.contains("@.") {
        return None;
    }
    let is_unit = [".service", ".timer", ".path"].iter().any(|ext| target.ends_with(ext));
    parse_scoped(&format!("{scope} {}", if is_unit { target } else { name }))
}

pub(crate) fn parse_units(scope: Scope, body: &[&str], out: &mut HashMap<(Scope, String), UnitState>) {
    let mut id = String::new();
    let mut state = UnitState::default();
    for line in body.iter().copied().chain(std::iter::once("")) {
        if line.is_empty() {
            if !id.is_empty() {
                out.insert((scope, std::mem::take(&mut id)), std::mem::take(&mut state));
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.to_string();
        match key {
            "Id" => id = value,
            "Description" => state.description = value,
            "LoadState" => state.load = value,
            "ActiveState" => state.active = value,
            "SubState" => state.sub = value,
            "Result" => state.result = value,
            "UnitFileState" => state.file_state = value,
            "NextElapseUSecRealtime" => state.next = value,
            "LastTriggerUSec" => state.last = value,
            _ => {}
        }
    }
}

pub fn parse_output(output: &str, checks: &[&Check]) -> Snapshot {
    let mut snap = Snapshot::default();
    let lines: Vec<&str> = output.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let header = lines[i];
        if !header.starts_with("@@") {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < lines.len() && !(lines[end].starts_with("@@") && !lines[end].starts_with("@@rc ")) {
            end += 1;
        }
        let body = &lines[start..end];
        match header {
            "@@metrics" => parse_metrics(body, &mut snap.metrics),
            "@@gpus" => snap.metrics.gpus = body.iter().filter_map(|l| parse_gpu(l)).collect(),
            "@@failed" => {
                snap.failed = body.iter().filter_map(|l| parse_scoped(l)).filter(|(_, unit)| !is_transient_app(unit)).collect();
            }
            "@@discover" => {
                snap.discovered = body.iter().filter_map(|l| parse_discovered(l)).collect();
            }
            "@@disks" => {
                let mut seen = HashSet::new();
                for line in body {
                    let f: Vec<&str> = line.split_whitespace().collect();
                    if f.len() >= 6 && seen.insert(f[0].to_string()) {
                        snap.disks.push(Disk {
                            mount: f[5].to_string(),
                            total: f[1].parse().unwrap_or(0),
                            used: f[2].parse().unwrap_or(0),
                        });
                    }
                }
            }
            "@@ostree" => snap.pending = parse_ostree(body),
            "@@health" => snap.health = crate::maintenance::parse_health(body),
            "@@units_system" => parse_units(Scope::System, body, &mut snap.units),
            "@@units_user" => parse_units(Scope::User, body, &mut snap.units),
            other => {
                if let Some(index) = other.strip_prefix("@@check ").and_then(|n| n.parse::<usize>().ok())
                    && let Some(check) = checks.get(index)
                {
                    let rc = body.iter().find_map(|l| l.strip_prefix("@@rc ")).and_then(|n| n.trim().parse::<i32>().ok()).unwrap_or(2);
                    let detail = body.iter().find(|l| !l.starts_with("@@rc ")).map(|l| l.to_string()).unwrap_or_default();
                    let level = match rc {
                        0 => Level::Ok,
                        1 => Level::Warn,
                        _ => Level::Bad,
                    };
                    snap.checks.push((check.name.clone(), level, detail));
                }
            }
        }
        i = end;
    }
    snap
}

fn parse_ostree(body: &[&str]) -> Option<PendingUpdate> {
    let value = |key: &str| body.iter().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).map(str::to_string);
    let now: u64 = value("now")?.parse().ok()?;
    let built: u64 = value("staged_ts")?.parse().ok()?;
    Some(PendingUpdate { current: value("booted")?, next: value("staged")?, age_days: now.saturating_sub(built) / 86_400 })
}

fn parse_metrics(body: &[&str], m: &mut Metrics) {
    for line in body {
        let Some((key, value)) = line.split_once('=') else { continue };
        match key {
            "load" => m.load = value.parse().unwrap_or(0.0),
            "cores" => m.cores = value.parse().unwrap_or(0),
            "uptime_s" => m.uptime_s = value.parse().unwrap_or(0),
            "mem_total_kb" => m.mem_total_kb = value.parse().unwrap_or(0),
            "mem_avail_kb" => m.mem_avail_kb = value.parse().unwrap_or(0),
            "temp_mc" => m.temp_c = value.parse::<f32>().ok().map(|t| t / 1000.0),
            _ => {}
        }
    }
}

/// Cards whose memory can't be read are left out, unless they are asleep.
fn parse_gpu(line: &str) -> Option<Gpu> {
    let mut parts = line.splitn(5, '|').skip(1);
    let (state, used, total, name) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let vram = match state {
        "asleep" => None,
        _ => Some((used.parse().ok()?, total.parse().ok().filter(|t| *t > 0)?)),
    };
    Some(Gpu { name: name.trim().to_string(), vram })
}

pub fn probe(host: &Host, registry: &Registry) -> Result<Snapshot, String> {
    let services: Vec<&Service> = registry.services.iter().filter(|s| s.host == host.id).collect();
    let checks: Vec<&Check> = registry.checks.iter().filter(|c| c.host == host.id).collect();
    let script = build_script(host, &services, &checks);
    let output = capture(host, &script, Duration::from_secs(45))?;
    if !output.contains("@@metrics") {
        return Err("host returned no data".into());
    }
    Ok(parse_output(&output, &checks))
}

/// The status a service row shows, with a short label.
pub fn service_level(snap: &Snapshot, service: &Service) -> (Level, String) {
    let key = (service.scope, service.unit.clone());
    let Some(unit) = snap.units.get(&key) else {
        return (Level::Idle, "unknown".into());
    };
    if unit.load == "not-found" {
        return match service.expect {
            Expect::Active => (Level::Bad, "not installed".into()),
            Expect::Any => (Level::Idle, "not installed".into()),
        };
    }
    if service.is_trigger() {
        let worker = snap.units.get(&(service.scope, service.worker_unit()));
        if let Some(w) = worker
            && (w.active == "failed" || (w.result != "success" && !w.result.is_empty()))
        {
            return (Level::Bad, format!("last run: {}", w.result));
        }
    }
    let label = format!("{} ({})", unit.active, unit.sub);
    match unit.active.as_str() {
        "active" | "reloading" => (Level::Ok, label),
        "activating" | "deactivating" => (Level::Warn, label),
        "failed" => (Level::Bad, label),
        _ => match service.expect {
            Expect::Active => (Level::Bad, label),
            Expect::Any if !starts_automatically(unit) => (Level::Idle, "off (not enabled)".into()),
            Expect::Any => (Level::Idle, label),
        },
    }
}

fn starts_automatically(unit: &UnitState) -> bool {
    matches!(unit.file_state.as_str(), "enabled" | "enabled-runtime" | "static" | "alias" | "generated" | "transient" | "indirect")
}

pub fn autostart_enabled(snap: &Snapshot, service: &Service) -> bool {
    snap.units.get(&(service.scope, service.unit.clone())).is_some_and(|u| u.file_state.starts_with("enabled"))
}

/// Only these states can be switched. Generated units (Podman quadlets) and
/// static units have no install rule for `systemctl enable` to act on.
pub fn can_toggle_autostart(snap: &Snapshot, service: &Service) -> bool {
    snap.units.get(&(service.scope, service.unit.clone())).is_some_and(|u| matches!(u.file_state.as_str(), "enabled" | "disabled"))
}

/// Reminder text once a staged update has been waiting long enough.
pub fn restart_reminder(snap: &Snapshot, after_days: u64) -> Option<String> {
    let update = snap.pending.as_ref().filter(|u| u.age_days >= after_days)?;
    Some(format!(
        "{} is ready ({} days old). Running {}, up {} days.",
        update.next,
        update.age_days,
        update.current,
        snap.metrics.uptime_s / 86_400
    ))
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0 / 1024.0
}

/// Turns a snapshot into problems, worst first. Empty means all clear.
pub fn findings(snap: &Snapshot, services: &[&Service], restart_days: u64) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut reported = HashSet::new();

    for service in services {
        let (level, label) = service_level(snap, service);
        if level >= Level::Warn {
            reported.insert((service.scope, service.unit.clone()));
            reported.insert((service.scope, service.worker_unit()));
            let unit = service.logs.then(|| (service.scope, service.worker_unit()));
            out.push(Finding { level, title: service.name.clone(), detail: label, unit });
        }
    }
    for (scope, unit) in &snap.failed {
        if reported.insert((*scope, unit.clone())) {
            let target = (!unit.to_lowercase().contains("ollama")).then(|| (*scope, unit.clone()));
            out.push(Finding { level: Level::Bad, title: unit.clone(), detail: "failed unit".into(), unit: target });
        }
    }
    let mut add = |level, title: String, detail: String| out.push(Finding { level, title, detail, unit: None });
    for (name, level, detail) in &snap.checks {
        if *level >= Level::Warn {
            add(*level, name.clone(), detail.clone());
        }
    }
    if let Some(health) = &snap.health {
        for v in crate::maintenance::verdicts(health, crate::exec::unix_now()) {
            add(v.level, v.title, v.detail);
        }
    }
    if let Some(reminder) = restart_reminder(snap, restart_days) {
        add(Level::Warn, "Restart needed".into(), reminder);
    }
    let m = &snap.metrics;
    if m.mem_total_kb > 0 {
        let free = m.mem_avail_kb as f64 / m.mem_total_kb as f64;
        if free < 0.10 {
            let level = if free < 0.05 { Level::Bad } else { Level::Warn };
            add(level, "Memory".into(), format!("{:.0}% available", free * 100.0));
        }
    }
    if m.cores > 0 && m.load > m.cores as f32 {
        add(Level::Warn, "CPU load".into(), format!("{:.1} on {} cores", m.load, m.cores));
    }
    if let Some(t) = m.temp_c
        && t >= 85.0
    {
        let level = if t >= 95.0 { Level::Bad } else { Level::Warn };
        add(level, "CPU temperature".into(), format!("{t:.0}°C"));
    }
    for disk in &snap.disks {
        if disk.total > 0 {
            let used = disk.used as f64 / disk.total as f64;
            if used >= 0.90 {
                let level = if used >= 0.97 { Level::Bad } else { Level::Warn };
                add(
                    level,
                    format!("Disk {}", disk.mount),
                    format!("{:.0}% used, {:.0} GiB free", used * 100.0, gib(disk.total - disk.used)),
                );
            }
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.level));
    out
}

/// Custom units on the host that the registry does not describe yet.
pub fn unclassified(snap: &Snapshot, services: &[&Service]) -> Vec<(Scope, String)> {
    let mut known = HashSet::new();
    for service in services {
        known.insert((service.scope, service.unit.clone()));
        known.insert((service.scope, service.worker_unit()));
    }
    let mut out: Vec<_> = snap.discovered.iter().filter(|entry| !known.contains(*entry)).cloned().collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out.dedup();
    out
}

/// Turns units the registry doesn't describe into normal rows, using systemd's
/// own description. A timer and its service become one row.
pub fn detected_services(host: &str, snap: &Snapshot, services: &[&Service]) -> Vec<Service> {
    let unknown = unclassified(snap, services);
    let has_trigger = |scope: Scope, stem: &str| {
        unknown.iter().any(|(s, u)| *s == scope && (*u == format!("{stem}.timer") || *u == format!("{stem}.path")))
    };
    unknown
        .iter()
        .filter(|(scope, unit)| !unit.strip_suffix(".service").is_some_and(|stem| has_trigger(*scope, stem)))
        .map(|(scope, unit)| Service {
            host: host.to_string(),
            unit: unit.clone(),
            scope: *scope,
            name: unit.rsplit_once('.').map_or(unit.as_str(), |(stem, _)| stem).to_string(),
            group: "Other".into(),
            desc: snap.units.get(&(*scope, unit.clone())).map(|u| u.description.clone()).unwrap_or_default(),
            expect: Expect::Any,
            port: None,
            logs: !unit.to_lowercase().contains("ollama"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(unit: &str) -> Service {
        Service {
            host: "h".into(),
            unit: unit.into(),
            scope: Scope::System,
            name: unit.into(),
            group: "g".into(),
            desc: String::new(),
            expect: Expect::Active,
            port: None,
            logs: true,
        }
    }

    const OUTPUT: &str = "@@metrics\nload=0.50\ncores=4\nmem_total_kb=1000\nmem_avail_kb=40\ntemp_mc=55000\n@@failed\nsystem podman-auto-update.service\n@@discover\nsystem a.service\n@@disks\n/dev/a 100 98 2 98% /mnt\n/dev/a 100 98 2 98% /home\n@@units_system\nId=a.service\nLoadState=loaded\nActiveState=active\nSubState=running\nResult=success\n\nId=b.timer\nLoadState=loaded\nActiveState=active\nSubState=waiting\nResult=success\n\nId=b.service\nLoadState=loaded\nActiveState=inactive\nSubState=dead\nResult=exit-code\n";

    #[test]
    fn parses_and_reports_problems() {
        let snap = parse_output(OUTPUT, &[]);
        assert_eq!(snap.disks.len(), 1);
        assert_eq!(snap.discovered.len(), 1);
        let (a, b) = (service("a.service"), service("b.timer"));
        assert_eq!(service_level(&snap, &a).0, Level::Ok);
        assert_eq!(service_level(&snap, &b).0, Level::Bad);
        let titles: Vec<String> = findings(&snap, &[&a, &b], 3).into_iter().map(|f| f.title).collect();
        for expected in ["b.timer", "podman-auto-update.service", "Memory", "Disk /mnt"] {
            assert!(titles.iter().any(|t| t == expected), "missing {expected}");
        }
    }

    #[test]
    fn every_gpu_is_listed_and_a_sleeping_one_has_no_numbers() {
        let out = "@@gpus\n0000:64:00.0|asleep|||AD107M [GeForce RTX 4060 Max-Q / Mobile]\n\
                   0000:66:00.0|awake|479498240|536870912|Strix [Radeon 880M / 890M]\n\
                   0000:67:00.0|awake|||GA102 [GeForce RTX 3090]\n";
        let gpus = parse_output(out, &[]).metrics.gpus;
        assert_eq!(gpus.len(), 2, "a card with unreadable memory is skipped");
        assert_eq!((gpus[0].short_name().as_str(), gpus[0].vram), ("RTX 4060", None));
        assert_eq!((gpus[1].short_name().as_str(), gpus[1].vram), ("880M / 890M", Some((479498240, 536870912))));
    }

    #[test]
    fn gpu_names_are_shortened() {
        let short = |name: &str| Gpu { name: name.into(), vram: None }.short_name();
        assert_eq!(short("Navi 48 [Radeon RX 9070/9070 XT/9070 GRE]"), "RX 9070 series");
        assert_eq!(short("Raphael [Radeon 610M]"), "610M");
        assert_eq!(short("GA106M [GeForce RTX 3060 Mobile / Max-Q]"), "RTX 3060");
        assert_eq!(short("Some Card"), "Some Card");
        assert_eq!(short(""), "GPU");
    }

    #[test]
    fn transient_app_failures_are_ignored() {
        let hex = "61c6ab09e1804c83860b67d4ab350a81";
        let output = format!("@@failed\nsystem app-x@{hex}.service\nuser app-y@autostart.service\n");
        let snap = parse_output(&output, &[]);
        assert_eq!(snap.failed, vec![(Scope::User, "app-y@autostart.service".to_string())]);
    }

    #[test]
    fn alias_symlink_resolves_to_real_unit() {
        let output = "@@discover\nuser sunshine.service /usr/lib/systemd/user/app-sun.service\nuser own.timer ../../dev/own.timer\nsystem plain.service\n";
        let units: Vec<String> = parse_output(output, &[]).discovered.into_iter().map(|d| d.1).collect();
        assert_eq!(units, ["app-sun.service", "own.timer", "plain.service"]);
    }

    #[test]
    fn check_exit_codes_map_to_levels() {
        let check = Check { host: "h".into(), name: "c".into(), run: String::new(), fix: None };
        let snap = parse_output("@@check 0\nhello\n@@rc 1\n", &[&check]);
        assert_eq!(snap.checks[0].1, Level::Warn);
        assert_eq!(snap.checks[0].2, "hello");
    }

    #[test]
    fn staged_update_triggers_reminder_after_threshold() {
        let output =
            |built: u64| format!("@@metrics\nuptime_s=864000\n@@ostree\nnow=1000000\nstaged=45.1\nstaged_ts={built}\nbooted=44.1\n");
        assert!(restart_reminder(&parse_output(&output(1_000_000 - 2 * 86_400), &[]), 3).is_none());
        let text = restart_reminder(&parse_output(&output(1_000_000 - 4 * 86_400), &[]), 3).unwrap();
        assert_eq!(text, "45.1 is ready (4 days old). Running 44.1, up 10 days.");
        assert!(parse_output("@@ostree\nnow=5\nbooted=44.1\n", &[]).pending.is_none());
    }

    #[test]
    fn disabled_optional_unit_reads_as_off() {
        let mut unit = service("m.path");
        unit.expect = Expect::Any;
        let output =
            "@@units_system\nId=m.path\nLoadState=loaded\nActiveState=inactive\nSubState=dead\nResult=success\nUnitFileState=linked\n";
        let snap = parse_output(output, &[]);
        assert_eq!(service_level(&snap, &unit), (Level::Idle, "off (not enabled)".to_string()));
        assert!(!autostart_enabled(&snap, &unit));
    }

    #[test]
    fn unclassified_skips_timer_workers() {
        let timer = service("b.timer");
        let snap =
            Snapshot { discovered: vec![(Scope::System, "b.service".into()), (Scope::System, "new.service".into())], ..Default::default() };
        assert_eq!(unclassified(&snap, &[&timer]), vec![(Scope::System, "new.service".to_string())]);
    }

    #[test]
    fn detected_units_become_rows_and_timers_absorb_their_service() {
        let output = "@@discover\nuser scan.timer\nuser scan.service\nuser solo.service\nuser tmpl@.service\n@@units_user\nId=scan.timer\nDescription=Scan often\nUnitFileState=enabled\n\nId=solo.service\nDescription=Solo job\nUnitFileState=static\n";
        let snap = parse_output(output, &[]);
        let rows = detected_services("h", &snap, &[]);
        let names: Vec<&str> = rows.iter().map(|s| s.unit.as_str()).collect();
        assert_eq!(names, ["scan.timer", "solo.service"]);
        assert_eq!(rows[0].desc, "Scan often");
        assert_eq!(rows[0].expect, Expect::Any);
        assert!(can_toggle_autostart(&snap, &rows[0]));
        assert!(!can_toggle_autostart(&snap, &rows[1]), "static units have no switch");
    }

    #[test]
    fn ollama_failures_never_offer_logs() {
        let snap = parse_output("@@failed\nsystem ollama.service\nuser other.service\n", &[]);
        let found = findings(&snap, &[], 3);
        let unit = |name: &str| found.iter().find(|f| f.title == name).unwrap().unit.clone();
        assert_eq!(unit("ollama.service"), None);
        assert_eq!(unit("other.service"), Some((Scope::User, "other.service".to_string())));
    }
}
