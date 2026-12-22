//! Hardware of the machine running the app: every device with its driver,
//! firmware and package versions. Read without root, in one bash script.
//! Serial numbers and MAC addresses are never collected.
//!
//! Output format: `@@group <title>`, `@@item <title>|<kind>`, then fields as
//! `<k>:<label>=<value>` where k is `v` version, `d` driver, `f` firmware,
//! `u` update available, or empty for plain.

use crate::exec;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Plain,
    Version,
    Driver,
    Firmware,
    /// A newer version is waiting, shown in amber.
    Update,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub kind: FieldKind,
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Item {
    pub title: String,
    /// What it is, like "Ethernet enp9s0" or "Monitor on DP-3".
    pub kind: String,
    pub fields: Vec<Field>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Group {
    pub title: String,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub groups: Vec<Group>,
    pub collected: u64,
}

impl Report {
    /// Plain text for pasting into a bug report.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for group in &self.groups {
            out.push_str(&format!("== {} ==\n", group.title));
            for item in &group.items {
                if item.kind.is_empty() {
                    out.push_str(&format!("{}\n", item.title));
                } else {
                    out.push_str(&format!("{} ({})\n", item.title, item.kind));
                }
                for f in &item.fields {
                    out.push_str(&format!("    {}: {}\n", f.label, f.value));
                }
            }
            out.push('\n');
        }
        out
    }
}

pub fn parse(output: &str) -> Report {
    let mut report = Report { collected: exec::unix_now(), ..Default::default() };
    for line in output.lines() {
        let line = line.trim_end();
        if let Some(title) = line.strip_prefix("@@group ") {
            report.groups.push(Group { title: title.trim().into(), items: Vec::new() });
        } else if let Some(rest) = line.strip_prefix("@@item ") {
            let (title, kind) = rest.split_once('|').unwrap_or((rest, ""));
            let title = title.trim();
            if title.is_empty() {
                continue;
            }
            if let Some(group) = report.groups.last_mut() {
                group.items.push(Item { title: title.into(), kind: kind.trim().into(), fields: Vec::new() });
            }
        } else if let Some((head, value)) = line.split_once('=')
            && let Some((k, label)) = head.split_once(':')
        {
            let value = value.trim();
            if value.is_empty() || value == "()" || label.trim().is_empty() {
                continue;
            }
            let kind = match k {
                "v" => FieldKind::Version,
                "d" => FieldKind::Driver,
                "f" => FieldKind::Firmware,
                "u" => FieldKind::Update,
                _ => FieldKind::Plain,
            };
            if let Some(item) = report.groups.last_mut().and_then(|g| g.items.last_mut()) {
                item.fields.push(Field { kind, label: label.trim().into(), value: value.into() });
            }
        }
    }
    report.groups.retain(|g| !g.items.is_empty());
    report
}

/// Runs the collector on this machine. Takes a few seconds (vulkaninfo, glxinfo, fwupd).
pub fn collect() -> Result<Report, String> {
    let local = crate::registry::Host { id: "local".into(), name: "local".into(), ssh: None, machine: None, web: None, disks: Vec::new() };
    let output = exec::capture(&local, SCRIPT, Duration::from_secs(60))?;
    let report = parse(&output);
    if report.groups.is_empty() { Err("the hardware script printed nothing".into()) } else { Ok(report) }
}

pub const SCRIPT: &str = r##"
export LC_ALL=C
one() { tr -d '\n' < "$1" 2>/dev/null; }
dmi() { local v; v=$(one "/sys/class/dmi/id/$1"); case "$v" in "Default string"|"To Be Filled"*|"System Product Name"|"O.E.M.") v= ;; esac; printf '%s' "$v"; }
pkg() { rpm -q --qf '%{VERSION}-%{RELEASE}\n' "$1" 2>/dev/null | grep -v 'not installed' | sort -uV | paste -sd, | sed 's/,/, /g'; }
drv() { local l; l=$(readlink -f "$1/driver" 2>/dev/null) && basename "$l"; }
pci_name() { lspci -s "$1" 2>/dev/null | head -1 | sed 's/^[^ ]* [^:]*: //'; }
gib() { awk -v b="$1" 'BEGIN { if (b > 0) printf "%.1f GiB", b / 1073741824 }'; }
link() { [ -r "$1/current_link_speed" ] || return; local s w ms mw; s=$(one "$1/current_link_speed"); w=$(one "$1/current_link_width"); ms=$(one "$1/max_link_speed"); mw=$(one "$1/max_link_width"); [ "$s" = Unknown ] && return; printf '%s x%s (max %s x%s)' "${s% PCIe}" "$w" "${ms% PCIe}" "$mw"; }

echo "@@group System"
echo "@@item $(dmi board_vendor) $(dmi board_name)|Motherboard"
p="$(dmi sys_vendor) $(dmi product_name)"; [ "$p" != " " ] && [ "$(dmi product_name)" != "$(dmi board_name)" ] && echo ":Product=$p"
echo "f:BIOS=$(dmi bios_vendor) $(dmi bios_version) ($(dmi bios_date))"
if [ -d /sys/firmware/efi ]; then echo ":Boot mode=UEFI"; else echo ":Boot mode=Legacy BIOS"; fi
sb=$(mokutil --sb-state 2>/dev/null | head -1); echo ":Secure Boot=${sb#SecureBoot }"
. /etc/os-release 2>/dev/null
echo "@@item ${PRETTY_NAME:-Linux}|Operating system"
echo "v:Kernel=$(uname -r)"
echo "v:Installed kernels=$(pkg kernel-core)"
echo "v:systemd=$(systemctl --version 2>/dev/null | head -1 | awk '{print $2}')"
command -v plasmashell >/dev/null && echo "v:KDE Plasma=$(plasmashell --version 2>/dev/null | awk '{print $2}')"
echo ":Session=${XDG_SESSION_TYPE:-}${XDG_CURRENT_DESKTOP:+ ($XDG_CURRENT_DESKTOP)}"
echo ":Hostname=$(hostname)"

echo "@@group Processor"
echo "@@item $(awk -F': ' '/^model name/ {print $2; exit}' /proc/cpuinfo)|CPU"
cores=$(lscpu -p=core 2>/dev/null | grep -v '^#' | sort -u | wc -l)
echo ":Cores=$cores cores, $(nproc --all) threads"
mhz=$(one /sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq); [ -n "$mhz" ] && echo ":Max clock=$((mhz / 1000)) MHz"
echo "f:Microcode=$(awk '/^microcode/ {print $3; exit}' /proc/cpuinfo)"
for p in amd-ucode-firmware microcode_ctl; do v=$(pkg $p); [ -n "$v" ] && echo "v:$p=$v"; done
cf=/sys/devices/system/cpu/cpu0/cpufreq
gov=$(one $cf/scaling_governor); epp=$(one $cf/energy_performance_preference)
echo "d:Frequency driver=$(one $cf/scaling_driver)"
echo ":Governor=$gov${epp:+, energy preference $epp}"
virt=$(grep -m1 -oE '\b(svm|vmx)\b' /proc/cpuinfo); echo ":Virtualization=${virt:+${virt^^} available}"

echo "@@group Memory"
kb=$(awk '/^MemTotal/ {print $2}' /proc/meminfo)
echo "@@item $(gib $((kb * 1024))) RAM|Memory"
awk 'NR > 1 {printf ":Swap=%s, %.1f GiB (%s)\n", $1, $3 / 1048576, $2}' /proc/swaps
v=$(pkg zram-generator); [ -n "$v" ] && echo "v:zram-generator=$v"

echo "@@group Graphics"
for card in /sys/class/drm/card[0-9]*; do
    case "${card##*/}" in *-*) continue ;; esac
    dev=$(readlink -f "$card/device"); slot=${dev##*/}
    echo "@@item $(pci_name "$slot")|GPU ${card##*/}"
    sub=$(lspci -s "$slot" -v 2>/dev/null | awk -F': ' '/Subsystem/ {print $2; exit}'); echo ":Board=$sub"
    echo "d:Driver=$(drv "$dev")"
    echo "f:VBIOS=$(one "$dev/vbios_version")"
    vram=$(one "$dev/mem_info_vram_total")
    [ -z "$vram" ] && [ "$(drv "$dev")" = nvidia ] && vram=$(timeout 8 nvidia-smi -i "$slot" --query-gpu=memory.total --format=csv,noheader,nounits 2>/dev/null | awk '$1 + 0 > 0 {printf "%.0f", $1 * 1048576}')
    [ -n "$vram" ] && echo ":VRAM=$(gib "$vram")"
    echo ":PCIe link=$(link "$dev")"
done
vulkaninfo --summary 2>/dev/null | awk -F' = ' '
    /^GPU[0-9]+:/ { if (name != "" && type !~ /CPU/) print_dev(); name = ""; type = ""; next }
    /deviceName/ { name = $2 } /deviceType/ { type = $2 } /driverName/ { dn = $2 } /driverInfo/ { di = $2 } /apiVersion/ { api = $2 }
    function print_dev() { printf "@@item %s|Vulkan device\nd:Driver=%s\nv:Driver version=%s\nv:Vulkan API=%s\n", name, dn, di, api }
    END { if (name != "" && type !~ /CPU/) print_dev() }'
if command -v glxinfo >/dev/null; then
    gl=$(timeout 10 glxinfo -B 2>/dev/null)
    r=$(sed -n 's/^OpenGL renderer string: //p' <<<"$gl")
    if [ -n "$r" ]; then
        echo "@@item $r|OpenGL (default GPU)"
        echo "v:OpenGL core=$(sed -n 's/^OpenGL core profile version string: //p' <<<"$gl")"
    fi
fi
echo "@@item Graphics packages|Userspace drivers"
for p in mesa-dri-drivers mesa-vulkan-drivers vulkan-loader libdrm amd-gpu-firmware intel-gpu-firmware nvidia-gpu-firmware akmod-nvidia xorg-x11-drv-nvidia; do
    v=$(pkg $p); [ -n "$v" ] && echo "v:$p=$v"
done

echo "@@group Displays"
for c in /sys/class/drm/card*-*; do
    [ "$(one "$c/status")" = connected ] || continue
    conn=${c##*/}; conn=${conn#card*-}
    name=$(python3 -I -c '
import sys
e = open(sys.argv[1], "rb").read()
if len(e) < 128: sys.exit()
mfg = e[8] << 8 | e[9]
code = "".join(chr(((mfg >> s) & 31) + 64) for s in (10, 5, 0))
name = ""
for o in (54, 72, 90, 108):
    d = e[o:o + 18]
    if d[0:3] == b"\0\0\0" and d[3] == 0xFC:
        name = d[5:].split(b"\n")[0].decode("ascii", "replace").strip()
print(f"{name or "Monitor"}|{code}|{e[18]}.{e[19]}")' "$c/edid" 2>/dev/null)
    IFS='|' read -r mon mfg ver <<<"$name"
    echo "@@item ${mon:-Monitor}|Monitor on $conn"
    echo ":Manufacturer code=$mfg"
    echo "f:EDID=$ver"
    echo "d:GPU=$(pci_name "$(basename "$(readlink -f "$c/../device")")")"
done
if command -v kscreen-doctor >/dev/null; then
    kscreen-doctor -j 2>/dev/null | python3 -I -c '
import json, sys
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit()
for o in data.get("outputs", []):
    if not o.get("connected"):
        continue
    mode = next((m for m in o.get("modes", []) if m.get("id") == o.get("currentModeId")), None)
    print(f"@@item {o.get("name")}|Current mode")
    if mode:
        print(f":Mode={mode["size"]["width"]}x{mode["size"]["height"]} at {round(mode["refreshRate"])} Hz")
    print(f":Scale={o.get("scale")}")
    print(f":HDR={"on" if o.get("hdr") else "off"}")
    print(f":Adaptive sync={["never", "always", "automatic"][o.get("vrrPolicy", 0)] if o.get("vrrPolicy", 0) in (0, 1, 2) else o.get("vrrPolicy")}")'
fi

echo "@@group Storage"
lsblk -d -J -o NAME,MODEL,SIZE,TRAN,REV,ROTA,TYPE 2>/dev/null | python3 -I -c '
import json, os, sys
def one(path):
    try:
        return open(path).read().strip()
    except OSError:
        return ""
def drv(path):
    link = os.path.join(path, "driver")
    return os.path.basename(os.path.realpath(link)) if os.path.exists(link) else ""
try:
    disks = json.load(sys.stdin)["blockdevices"]
except Exception:
    sys.exit()
for d in disks:
    name = d["name"]
    if d.get("type") != "disk" or name.startswith(("zram", "loop")):
        continue
    kind = "HDD" if d.get("rota") in (True, "1") else "SSD"
    tran = (d.get("tran") or "").upper()
    print(f"@@item {(d.get("model") or name).strip()}|{d.get("size")} {tran} {kind}, /dev/{name}")
    print(f"f:Firmware={(d.get("rev") or "").strip()}")
    dev = f"/sys/block/{name}/device"
    if name.startswith("nvme"):
        ctrl = os.path.realpath(os.path.join(dev, "device"))
        print(f"d:Driver={drv(ctrl)}")
        speed, width = one(f"{ctrl}/current_link_speed"), one(f"{ctrl}/current_link_width")
        if speed and speed != "Unknown":
            print(f":PCIe link={speed.removesuffix(" PCIe")} x{width} (max {one(ctrl + "/max_link_speed").removesuffix(" PCIe")} x{one(ctrl + "/max_link_width")})")
    else:
        print(f"d:Driver={drv(dev)}")'

echo "@@group Network"
for i in /sys/class/net/*; do
    [ -e "$i/device" ] || continue
    n=${i##*/}
    info=$(ethtool -i "$n" 2>/dev/null)
    bus=$(sed -n 's/^bus-info: //p' <<<"$info")
    dev=$(readlink -f "$i/device")
    name=$(pci_name "$bus")
    [ -z "$name" ] && name="$(one "$dev/../manufacturer") $(one "$dev/../product")"
    if [ -d "$i/wireless" ] || [ -e "$i/phy80211" ]; then kind=Wi-Fi; else kind=Ethernet; fi
    echo "@@item ${name:-$n}|$kind $n"
    echo "d:Driver=$(sed -n 's/^driver: //p' <<<"$info")"
    echo "f:Firmware=$(sed -n 's/^firmware-version: //p' <<<"$info")"
    if [ "$(one "$i/operstate")" = up ]; then
        sp=$(one "$i/speed" 2>/dev/null); [ "${sp:--1}" -gt 0 ] 2>/dev/null && echo ":Link=$sp Mb/s" || echo ":Link=up"
    else
        echo ":Link=down"
    fi
done

echo "@@group Bluetooth"
for h in /sys/class/bluetooth/hci[0-9]*; do
    [ -e "$h" ] || continue
    n=${h##*/}; dev=$(readlink -f "$h/device")
    name="$(one "$dev/../manufacturer") $(one "$dev/../product")"; name=${name# }
    [ -z "$name" ] && name=$(pci_name "${dev##*/}")
    echo "@@item ${name:-$n}|Controller $n"
    echo "d:Driver=$(drv "$dev")"
    echo ":USB ID=$(one "$dev/../idVendor"):$(one "$dev/../idProduct")"
    journalctl -k -b -o cat --no-pager 2>/dev/null | grep -E "^Bluetooth: $n: " | grep -iE 'firmware|fw ' | grep -viE 'fail|error' | tail -3 |
        sed "s/^Bluetooth: $n: /f:Firmware=/"
done
v=$(pkg bluez); [ -n "$v" ] && { echo "@@item BlueZ|Bluetooth stack"; echo "v:bluez=$v"; }

echo "@@group Audio"
for c in /sys/class/sound/card[0-9]*; do
    n=${c##*/card}
    long=$(awk -v n="$n" '$1 == n { sub(/^.*\]: /, ""); sub(/^[^ ]+ - /, ""); print; exit }' /proc/asound/cards)
    echo "@@item ${long:-card $n}|Sound card $n"
    echo "d:Driver=$(drv "$(readlink -f "$c/device")")"
    echo ":ALSA id=$(one "/proc/asound/card$n/id")"
done
echo "@@item PipeWire|Sound server"
echo "v:PipeWire=$(pipewire --version 2>/dev/null | sed -n 's/^Linked with libpipewire //p')"
echo "v:WirePlumber=$(wireplumber --version 2>/dev/null | sed -n 's/.*libwireplumber //p' | head -1)"
echo "v:pipewire package=$(pkg pipewire)"

echo "@@group USB devices"
for d in /sys/bus/usb/devices/*; do
    [ -r "$d/idVendor" ] || continue
    [ "$(one "$d/bDeviceClass")" = 09 ] && continue
    vid=$(one "$d/idVendor"); pid=$(one "$d/idProduct")
    name="$(one "$d/manufacturer") $(one "$d/product")"; name=${name# }
    [ -z "${name// }" ] && name=$(lsusb -d "$vid:$pid" 2>/dev/null | head -1 | sed 's/^.*ID [0-9a-f:]* //')
    echo "@@item ${name:-$vid:$pid}|USB $vid:$pid"
    drivers=$(for f in "$d"/*:*; do drv "$f"; done 2>/dev/null | sort -u | paste -sd, | sed 's/,/, /g')
    echo "d:Driver=$drivers"
    bcd=$(one "$d/bcdDevice"); [ -n "$bcd" ] && echo "f:Device revision=$((10#${bcd:0:2})).${bcd:2:2}"
    sp=$(one "$d/speed"); [ -n "$sp" ] && echo ":Speed=$sp Mb/s"
done

echo "@@group Firmware (fwupd)"
# Updates come from the catalogue already on disk (update-all refreshes it); nothing is downloaded.
fwupdmgr get-devices --json 2>/dev/null | python3 -I -c '
import json, subprocess, sys
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit()
newer = {}
try:
    out = subprocess.run(["fwupdmgr", "get-updates", "--json"], capture_output=True, text=True, timeout=20).stdout
    for d in json.loads(out).get("Devices", []):
        releases = d.get("Releases") or []
        if releases and releases[0].get("Version"):
            newer[d.get("DeviceId")] = releases[0]["Version"]
except Exception:
    pass
for d in data.get("Devices", []):
    if not d.get("Version") or not d.get("Name"):
        continue
    vendor = d.get("Vendor", "")
    print(f"@@item {d["Name"]}|{vendor}" if vendor else f"@@item {d["Name"]}|")
    print(f"f:Version={d["Version"]}")
    if d.get("DeviceId") in newer:
        print(f"u:Update available={d["Version"]} → {newer[d["DeviceId"]]}")
    if d.get("VersionBootloader"):
        print(f"f:Bootloader={d["VersionBootloader"]}")
    print(f":Updates via fwupd={"yes" if "updatable" in d.get("Flags", []) else "no, vendor tool or BIOS only"}")
    print(f"d:fwupd plugin={d.get("Plugin", "")}")'

echo "@@group Firmware loaded at boot"
echo "@@item Kernel log, this boot|journalctl -k"
journalctl -k -b -o cat --no-pager 2>/dev/null |
    grep -iE 'firmware.*version|fw version|fw ver|microcode: (current|updated)|loading .*firmware|firmware: ' |
    grep -viE 'firmware bug|failed|error|selinux' | head -40 |
    sed -E 's/^(([^:]|:[^ ])+): (.*)$/f:\1=\3/; t; s/^/f:kernel=/'
echo "@@item Firmware packages|rpm"
rpm -qa --qf '%{NAME}\n' 2>/dev/null | grep -E -- '-firmware$|^linux-firmware$' | sort -u | while read -r p; do
    echo "v:$p=$(pkg "$p")"
done
exit 0
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_groups_items_and_field_kinds() {
        let out = "@@group Graphics\n@@item Navi 48|GPU card1\nd:Driver=amdgpu\nf:VBIOS=113-EXT\n:VRAM=16.0 GiB\nv:Mesa=26.2.8\nu:Update available=1 → 2\n:Empty=\n:Paren=()\n@@group Empty\n@@group Storage\n@@item |nothing\n:Orphan=x\n@@item Kingston|SSD\nf:Firmware=ECFK52.8\n";
        let r = parse(out);
        assert_eq!(r.groups.len(), 2);
        let gpu = &r.groups[0].items[0];
        assert_eq!((gpu.title.as_str(), gpu.kind.as_str()), ("Navi 48", "GPU card1"));
        let kinds: Vec<FieldKind> = gpu.fields.iter().map(|f| f.kind).collect();
        assert_eq!(kinds, [FieldKind::Driver, FieldKind::Firmware, FieldKind::Plain, FieldKind::Version, FieldKind::Update]);
        assert_eq!(r.groups[1].items.len(), 1);
        assert_eq!(r.groups[1].items[0].fields[0].value, "ECFK52.8");
        assert!(r.to_text().contains("    VBIOS: 113-EXT"));
    }

    #[test]
    fn values_may_contain_equals_and_colons() {
        let r = parse("@@group Boot\n@@item Log|k\nf:amdgpu 0000:03:00.0=[drm] DMUB firmware: version=0x0A001400\n");
        let f = &r.groups[0].items[0].fields[0];
        assert_eq!(f.label, "amdgpu 0000:03:00.0");
        assert_eq!(f.value, "[drm] DMUB firmware: version=0x0A001400");
    }
}
