//! Home network scan: connection quality and the devices on the local subnet.
//! Needs no root and no router login.

use crate::exec::unix_now;
use crate::settings::{state_dir, write_private};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const OUI_FILE: &str = "/usr/share/hwdata/oui.txt";
const SCAN_TIMEOUT: Duration = Duration::from_secs(45);

const SCAN_SCRIPT: &str = r#"
read -r gw iface < <(ip -4 route show default | awk 'NR==1{for(i=1;i<NF;i++){if($i=="via")g=$(i+1);if($i=="dev")d=$(i+1)}print g,d}')
if [ -z "$iface" ]; then echo "error No network connection"; exit 0; fi
cidr=$(ip -4 -o addr show dev "$iface" scope global | awk 'NR==1{print $4}')
echo "iface $iface"; echo "cidr $cidr"; echo "gateway $gw"
echo "mac $(cat "/sys/class/net/$iface/address")"
echo "speed $(cat "/sys/class/net/$iface/speed" 2>/dev/null)"
pingline() {
  out=$(ping -n -q -c 5 -i 0.2 -W 1 "$2" 2>/dev/null)
  loss=$(grep -oE '[0-9.]+% packet loss' <<<"$out" | cut -d% -f1)
  avg=$(awk -F/ '/^rtt/{print $5}' <<<"$out")
  echo "ping $1 ${loss:-100} ${avg:--}"
}
pingline gateway "$gw" &
pingline internet 1.1.1.1 &
start=$(date +%s%N)
if timeout 3 getent ahostsv4 cloudflare.com >/dev/null; then echo "dns $((($(date +%s%N)-start)/1000000))"; else echo "dns -"; fi
if [ -n "$CONTROL_ROOM_PUBLIC_IP" ]; then public=$(curl -4 -fsS -m 4 https://api.ipify.org 2>/dev/null) && echo "public $public"; fi
wait
if [ "${cidr#*/}" = 24 ]; then
  base=${cidr%.*}
  seq 1 254 | xargs -P 64 -I{} sh -c "ping -n -q -c 1 -W 1 $base.{} >/dev/null 2>&1 && echo up $base.{}"
  sleep 6
fi
neigh=$(ip -4 neigh show dev "$iface" | awk 'NF>=4 && $2=="lladdr"{print $1,$3,$NF}')
awk 'NF{print "neigh",$0}' <<<"$neigh"
timeout 4 avahi-browse -aprtk 2>/dev/null | awk -F';' '$1=="=" && $3=="IPv4"{print "name",$8,$7}' | sort -u
awk 'NF{print $1}' <<<"$neigh" | xargs -r -P 16 -I{} sh -c 'n=$(timeout 1 getent hosts {} | awk "{print \$2}"); [ -n "$n" ] && echo "name {} $n"'
exit 0
"#;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ping {
    pub loss: f32,
    pub avg_ms: Option<f32>,
}

#[derive(Debug, Clone, Default)]
struct RawScan {
    error: Option<String>,
    iface: String,
    cidr: String,
    gateway: String,
    mac: String,
    speed: Option<u32>,
    gateway_ping: Ping,
    internet_ping: Ping,
    dns_ms: Option<u32>,
    public_ip: Option<String>,
    up: HashSet<String>,
    neighbors: Vec<(String, String, String)>,
    names: HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Known {
    pub ip: String,
    pub hostname: Option<String>,
    pub vendor: Option<String>,
    pub name: Option<String>,
    pub first_seen: u64,
    pub last_seen: u64,
    pub acknowledged: bool,
    pub notified: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceStore {
    pub baselined: bool,
    pub devices: BTreeMap<String, Known>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub mac: String,
    pub ip: String,
    pub name: String,
    pub vendor: Option<String>,
    pub online: bool,
    pub is_new: bool,
    pub private_mac: bool,
    pub first_seen: u64,
    pub last_seen: u64,
    pub custom_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub iface: String,
    pub ip: String,
    pub gateway: String,
    pub link_mbps: Option<u32>,
    pub gateway_ping: Ping,
    pub internet_ping: Ping,
    pub dns_ms: Option<u32>,
    pub public_ip: Option<String>,
    pub devices: Vec<Device>,
    pub scanned_at: u64,
}

fn valid_ip(text: &str) -> bool {
    text.parse::<Ipv4Addr>().is_ok()
}

fn valid_mac(text: &str) -> bool {
    let parts: Vec<&str> = text.split(':').collect();
    parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

fn clean_hostname(name: &str) -> Option<String> {
    let name = name.trim_end_matches('.');
    let name = name.strip_suffix(".local").unwrap_or(name);
    let usable = !name.is_empty() && !name.starts_with('_') && !valid_ip(name) && name != "localhost";
    usable.then(|| name.to_string())
}

fn parse_ping(rest: &[&str]) -> Ping {
    Ping {
        loss: rest.first().and_then(|v| v.parse().ok()).unwrap_or(100.0),
        avg_ms: rest.get(1).and_then(|v| v.parse().ok()),
    }
}

fn parse_scan(output: &str) -> RawScan {
    let mut raw = RawScan { gateway_ping: parse_ping(&[]), internet_ping: parse_ping(&[]), ..Default::default() };
    for line in output.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["error", rest @ ..] => raw.error = Some(rest.join(" ")),
            ["iface", value] => raw.iface = value.to_string(),
            ["cidr", value] => raw.cidr = value.to_string(),
            ["gateway", value] => raw.gateway = value.to_string(),
            ["mac", value] => raw.mac = value.to_lowercase(),
            ["speed", value] => raw.speed = value.parse().ok().filter(|s: &u32| *s > 0 && *s < 1_000_000),
            ["ping", "gateway", rest @ ..] => raw.gateway_ping = parse_ping(rest),
            ["ping", "internet", rest @ ..] => raw.internet_ping = parse_ping(rest),
            ["dns", value] => raw.dns_ms = value.parse().ok(),
            ["public", value] if valid_ip(value) => raw.public_ip = Some(value.to_string()),
            ["up", ip] if valid_ip(ip) => {
                raw.up.insert(ip.to_string());
            }
            ["neigh", ip, mac, state] if valid_ip(ip) && valid_mac(mac) => {
                raw.neighbors.push((ip.to_string(), mac.to_lowercase(), state.to_string()));
            }
            ["name", ip, name] if valid_ip(ip) => {
                if let Some(name) = clean_hostname(name) {
                    raw.names.entry(ip.to_string()).or_insert(name);
                }
            }
            _ => {}
        }
    }
    raw
}

/// Phones and some laptops invent a MAC address per network.
pub fn is_private_mac(mac: &str) -> bool {
    u8::from_str_radix(mac.get(..2).unwrap_or("00"), 16).is_ok_and(|b| b & 0x02 != 0)
}

fn oui_key(mac: &str) -> String {
    mac.get(..8).unwrap_or("").replace(':', "-").to_uppercase()
}

fn lookup_vendors(path: &Path, macs: &[String]) -> HashMap<String, String> {
    let mut wanted: HashSet<String> = macs.iter().filter(|m| !is_private_mac(m)).map(|m| oui_key(m)).collect();
    let mut found = HashMap::new();
    let Ok(file) = File::open(path) else { return found };
    for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
        if wanted.is_empty() {
            break;
        }
        let line = String::from_utf8_lossy(&line);
        if let Some((key, vendor)) = line.split_once("(hex)") {
            let key = key.trim();
            if wanted.remove(key) {
                found.insert(key.to_string(), vendor.trim().to_string());
            }
        }
    }
    found
}

/// Records a scan and returns the devices that need a "new device" alert.
fn merge(store: &mut DeviceStore, raw: &RawScan, vendors: &HashMap<String, String>, now: u64) -> Vec<String> {
    let first_scan = !store.baselined;
    let mut alerts = Vec::new();
    let mut seen: Vec<(String, String)> = raw
        .neighbors
        .iter()
        .filter(|(ip, _, state)| raw.up.contains(ip) || state == "REACHABLE")
        .map(|(ip, mac, _)| (ip.clone(), mac.clone()))
        .collect();
    if !raw.mac.is_empty()
        && let Some((ip, _)) = raw.cidr.split_once('/')
    {
        seen.push((ip.to_string(), raw.mac.clone()));
    }
    for (ip, mac) in seen {
        let entry = store.devices.entry(mac.clone()).or_insert_with(|| Known {
            first_seen: now,
            acknowledged: first_scan,
            notified: first_scan,
            ..Default::default()
        });
        entry.ip = ip.clone();
        entry.last_seen = now;
        if let Some(name) = raw.names.get(&ip) {
            entry.hostname = Some(name.clone());
        }
        if let Some(vendor) = vendors.get(&oui_key(&mac)) {
            entry.vendor = Some(vendor.clone());
        }
        if !entry.acknowledged && !entry.notified {
            entry.notified = true;
            alerts.push(mac);
        }
    }
    store.baselined = true;
    alerts
}

fn display_name(mac: &str, known: &Known, raw: &RawScan, labels: &HashMap<String, String>) -> String {
    if let Some(name) = &known.name {
        return name.clone();
    }
    if mac == raw.mac {
        return "This PC".into();
    }
    if known.ip == raw.gateway {
        return "Router".into();
    }
    if let Some(label) = labels.get(&known.ip) {
        return label.clone();
    }
    if let Some(hostname) = &known.hostname {
        return hostname.clone();
    }
    if is_private_mac(mac) {
        return "Phone or tablet (private address)".into();
    }
    known.vendor.clone().unwrap_or_else(|| "Unknown device".into())
}

fn build_report(store: &DeviceStore, raw: &RawScan, labels: &HashMap<String, String>, now: u64) -> Report {
    let mut devices: Vec<Device> = store
        .devices
        .iter()
        .map(|(mac, known)| Device {
            mac: mac.clone(),
            ip: known.ip.clone(),
            name: display_name(mac, known, raw, labels),
            vendor: known.vendor.clone(),
            online: known.last_seen == now,
            is_new: !known.acknowledged,
            private_mac: is_private_mac(mac),
            first_seen: known.first_seen,
            last_seen: known.last_seen,
            custom_name: known.name.clone(),
        })
        .collect();
    let ip_key = |ip: &str| ip.parse::<Ipv4Addr>().map_or(u32::MAX, u32::from);
    devices.sort_by_key(|d| (!d.is_new, !d.online, ip_key(&d.ip)));
    Report {
        iface: raw.iface.clone(),
        ip: raw.cidr.split('/').next().unwrap_or("").to_string(),
        gateway: raw.gateway.clone(),
        link_mbps: raw.speed,
        gateway_ping: raw.gateway_ping.clone(),
        internet_ping: raw.internet_ping.clone(),
        dns_ms: raw.dns_ms,
        public_ip: raw.public_ip.clone(),
        devices,
        scanned_at: now,
    }
}

pub fn store_path() -> Option<PathBuf> {
    state_dir().map(|dir| dir.join("devices.json"))
}

/// Custom names shared between PCs through a private Syncthing folder.
/// Scan data stays per machine because each PC sees the network differently.
pub fn names_path(store: &Path) -> PathBuf {
    let shared = if store_path().as_deref() == Some(store) {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|data| data.join("control-room-shared"))
    } else {
        None
    };
    shared
        .unwrap_or_else(|| store.parent().unwrap_or(Path::new(".")).join("shared"))
        .join("device-names.json")
}

fn read_names(path: &Path) -> Result<Option<BTreeMap<String, String>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| "The shared device names file is damaged".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn write_names(path: &Path, names: &BTreeMap<String, String>) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let data = serde_json::to_vec_pretty(names).map_err(|e| e.to_string())?;
    // Syncthing ignores this temporary name.
    let temp = path.with_file_name(".syncthing.device-names.json.tmp");
    let mut file = File::options()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| e.to_string())?;
    file.write_all(&data).and_then(|()| file.sync_all()).map_err(|e| e.to_string())?;
    std::fs::rename(&temp, path).map_err(|e| e.to_string())
}

/// The shared list decides every custom name once it exists.
fn apply_names(store: &mut DeviceStore, names: &BTreeMap<String, String>) {
    for (mac, device) in &mut store.devices {
        device.name = names.get(mac).cloned();
        if device.name.is_some() {
            device.acknowledged = true;
            device.notified = true;
        }
    }
}

/// Read-modify-write under a file lock, shared with the daily notifier.
pub fn with_store<T>(path: &Path, change: impl FnOnce(&mut DeviceStore) -> T) -> Result<T, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;
    let mut store = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            let _ = std::fs::rename(path, path.with_extension("json.bad"));
            DeviceStore::default()
        }),
        Err(_) => DeviceStore::default(),
    };
    let result = change(&mut store);
    let data = serde_json::to_vec_pretty(&store).map_err(|e| e.to_string())?;
    write_private(path, &data)?;
    Ok(result)
}

fn run_script(lookup_public_ip: bool) -> Result<String, String> {
    let mut command = Command::new("bash");
    command.env_remove("CONTROL_ROOM_PUBLIC_IP");
    if lookup_public_ip {
        command.env("CONTROL_ROOM_PUBLIC_IP", "1");
    }
    let mut child = command
        .args(["-c", SCAN_SCRIPT])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut text);
        text
    });
    let started = Instant::now();
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(_) => break,
            None if started.elapsed() > SCAN_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Network scan timed out".into());
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    reader.join().map_err(|_| "scan reader failed".to_string())
}

/// Returns the report and the devices seen for the first time. Background
/// scans skip the public IP so they make no request to an outside service.
pub fn scan(
    path: &Path,
    labels: &HashMap<String, String>,
    lookup_public_ip: bool,
) -> Result<(Report, Vec<Device>), String> {
    let raw = parse_scan(&run_script(lookup_public_ip)?);
    if let Some(error) = raw.error.clone() {
        return Err(error);
    }
    if raw.iface.is_empty() {
        return Err("Network scan returned nothing".into());
    }
    let macs: Vec<String> = raw.neighbors.iter().map(|(_, mac, _)| mac.clone()).chain([raw.mac.clone()]).collect();
    let vendors = lookup_vendors(Path::new(OUI_FILE), &macs);
    let now = unix_now();
    // A damaged or missing shared list leaves this PC's own names in place.
    let shared = read_names(&names_path(path)).ok().flatten();
    let (report, alerts) = with_store(path, |store| {
        let mut alerts = merge(store, &raw, &vendors, now);
        if let Some(names) = &shared {
            apply_names(store, names);
            alerts.retain(|mac| !names.contains_key(mac));
        }
        (build_report(store, &raw, labels, now), alerts)
    })?;
    let new = report.devices.iter().filter(|d| alerts.contains(&d.mac)).cloned().collect();
    Ok((report, new))
}

pub fn rename(path: &Path, mac: &str, name: &str) -> Result<(), String> {
    let name = name.trim();
    let new_name = (!name.is_empty()).then(|| name.to_string());
    let shared_file = names_path(path);
    with_store(path, |store| {
        let Some(device) = store.devices.get_mut(mac) else { return Ok(()) };
        device.name = new_name.clone();
        device.acknowledged = true;
        if !shared_file.parent().is_some_and(Path::is_dir) {
            return Ok(());
        }
        let mut names = read_names(&shared_file)?.unwrap_or_else(|| {
            store.devices.iter().filter_map(|(m, d)| Some((m.clone(), d.name.clone()?))).collect()
        });
        match &new_name {
            Some(value) => names.insert(mac.to_string(), value.clone()),
            None => names.remove(mac),
        };
        write_names(&shared_file, &names)
    })?
}

pub fn acknowledge(path: &Path, mac: &str) -> Result<(), String> {
    with_store(path, |store| {
        if let Some(device) = store.devices.get_mut(mac) {
            device.acknowledged = true;
        }
    })
}

pub fn forget(path: &Path, mac: &str) -> Result<(), String> {
    with_store(path, |store| {
        store.devices.remove(mac);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "iface enp9s0\ncidr 192.168.0.25/24\ngateway 192.168.0.1\nmac aa:00:00:00:00:25\nspeed 1000\nping gateway 0 0.5\nping internet 20 12.25\ndns 8\npublic 203.0.113.9\nup 192.168.0.1\nneigh 192.168.0.1 00:11:22:33:44:55 REACHABLE\nneigh 192.168.0.38 00:11:22:33:44:66 REACHABLE\nneigh 192.168.0.70 02:11:22:33:44:77 STALE\nname 192.168.0.38 homeserver.local\nname 192.168.0.1 _gateway\n";

    #[test]
    fn parses_connection_and_neighbors() {
        let raw = parse_scan(SAMPLE);
        assert_eq!(raw.speed, Some(1000));
        assert_eq!(raw.internet_ping, Ping { loss: 20.0, avg_ms: Some(12.25) });
        assert_eq!(raw.neighbors.len(), 3);
        assert_eq!(raw.names.get("192.168.0.38").unwrap(), "homeserver");
        assert!(!raw.names.contains_key("192.168.0.1"));
    }

    #[test]
    fn failed_ping_counts_as_full_loss() {
        let raw = parse_scan("ping internet 100 -\n");
        assert_eq!(raw.internet_ping, Ping { loss: 100.0, avg_ms: None });
    }

    #[test]
    fn stale_neighbor_is_not_online() {
        let raw = parse_scan(SAMPLE);
        let mut store = DeviceStore::default();
        merge(&mut store, &raw, &HashMap::new(), 100);
        assert!(!store.devices.contains_key("02:11:22:33:44:77"));
        assert!(store.devices.contains_key("00:11:22:33:44:55"));
    }

    #[test]
    fn first_scan_is_baseline_then_new_devices_alert_once() {
        let mut raw = parse_scan(SAMPLE);
        let mut store = DeviceStore::default();
        assert!(merge(&mut store, &raw, &HashMap::new(), 100).is_empty());
        raw.neighbors.push(("192.168.0.90".into(), "00:aa:bb:cc:dd:ee".into(), "REACHABLE".into()));
        assert_eq!(merge(&mut store, &raw, &HashMap::new(), 200), ["00:aa:bb:cc:dd:ee"]);
        assert!(merge(&mut store, &raw, &HashMap::new(), 300).is_empty());
        assert!(!store.devices["00:aa:bb:cc:dd:ee"].acknowledged);
    }

    #[test]
    fn report_names_and_offline_state() {
        let raw = parse_scan(SAMPLE);
        let mut store = DeviceStore::default();
        merge(&mut store, &raw, &HashMap::new(), 100);
        store.devices.insert("00:00:00:00:00:01".into(), Known { ip: "192.168.0.50".into(), last_seen: 50, acknowledged: true, ..Default::default() });
        let report = build_report(&store, &raw, &HashMap::new(), 100);
        let by_ip = |ip: &str| report.devices.iter().find(|d| d.ip == ip).unwrap();
        assert_eq!(by_ip("192.168.0.25").name, "This PC");
        assert_eq!(by_ip("192.168.0.1").name, "Router");
        assert_eq!(by_ip("192.168.0.38").name, "homeserver");
        assert!(!by_ip("192.168.0.50").online);
    }

    #[test]
    fn private_mac_detection() {
        assert!(is_private_mac("da:a1:19:00:00:00"));
        assert!(!is_private_mac("00:11:22:33:44:55"));
    }

    #[test]
    fn shared_names_follow_renames_and_stay_names_only() {
        let dir = std::env::temp_dir().join(format!("control-room-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        let store = dir.join("devices.json");
        with_store(&store, |s| {
            s.devices.insert("aa".into(), Known { name: Some("Old TV".into()), ..Default::default() });
            s.devices.insert("bb".into(), Known::default());
        })
        .unwrap();
        rename(&store, "bb", " Printer ").unwrap();
        let shared = names_path(&store);
        let names = read_names(&shared).unwrap().unwrap();
        assert_eq!(names.get("aa").unwrap(), "Old TV");
        assert_eq!(names.get("bb").unwrap(), "Printer");
        assert!(!std::fs::read_to_string(&shared).unwrap().contains("last_seen"));
        rename(&store, "aa", "").unwrap();
        let names = read_names(&shared).unwrap().unwrap();
        assert!(!names.contains_key("aa"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn shared_names_apply_and_silence_new_device_alerts() {
        let mut store = DeviceStore::default();
        store.devices.insert("aa".into(), Known { name: Some("Stale".into()), ..Default::default() });
        store.devices.insert("bb".into(), Known::default());
        let names = BTreeMap::from([("bb".to_string(), "Printer".to_string())]);
        apply_names(&mut store, &names);
        assert_eq!(store.devices["aa"].name, None);
        assert_eq!(store.devices["bb"].name.as_deref(), Some("Printer"));
        assert!(store.devices["bb"].acknowledged && store.devices["bb"].notified);
    }

    #[test]
    fn store_rename_and_forget() {
        let dir = std::env::temp_dir().join(format!("control-room-net-{}", std::process::id()));
        let path = dir.join("devices.json");
        with_store(&path, |s| {
            s.devices.insert("aa".into(), Known::default());
        })
        .unwrap();
        rename(&path, "aa", " TV ").unwrap();
        let name = with_store(&path, |s| s.devices["aa"].name.clone()).unwrap();
        assert_eq!(name.as_deref(), Some("TV"));
        forget(&path, "aa").unwrap();
        assert!(with_store(&path, |s| s.devices.is_empty()).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }
}
