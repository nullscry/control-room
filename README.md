<p align="center">
  <img src="art/logo.svg" alt="control-room logo: a spanner working on a glowing hat on an anvil, with cogs around it" width="300">
</p>

<h1 align="center"><img src="art/name.svg" alt="control-room" width="640"></h1>

<p align="center">
  <b>One window for the few Linux machines you actually own.</b><br>
  <i>See what is running, what is broken and what needs attention, and fix it with a click.</i>
</p>

<p align="center">
  <a href="https://github.com/nullscry/control-room/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/nullscry/control-room/ci.yml?branch=main&amp;style=for-the-badge&amp;label=CI&amp;logo=github" alt="CI"></a>
  <a href="https://github.com/nullscry/control-room/releases/latest"><img src="https://img.shields.io/github/v/release/nullscry/control-room?style=for-the-badge&amp;color=FF9A2E" alt="Latest release"></a>
  <a href="https://copr.fedorainfracloud.org/coprs/nullscry/haberdasher/package/control-room/"><img src="https://img.shields.io/badge/dynamic/json?url=https%3A%2F%2Fcopr.fedorainfracloud.org%2Fapi_3%2Fpackage%3Fownername%3Dnullscry%26projectname%3Dhaberdasher%26packagename%3Dcontrol-room%26with_latest_succeeded_build%3Dtrue&amp;query=%24.builds.latest_succeeded.source_package.version&amp;label=COPR&amp;logo=fedora&amp;logoColor=white&amp;color=51A2DA&amp;style=for-the-badge" alt="Version in COPR"></a>
  <a href="#license"><img src="https://img.shields.io/badge/License-MIT_or_Apache_2.0-2FC98F?style=for-the-badge" alt="License: MIT or Apache 2.0"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#what-it-does">What it does</a> ·
  <a href="#configure">Configure</a> ·
  <a href="#command-line">Command line</a> ·
  <a href="#development">Development</a>
</p>

<p align="center">
  <img src="docs/screenshots/overview.png" alt="Overview page" width="900">
</p>

> Built with [Claude Code](https://claude.com/claude-code): I designed it and directed the work; Claude wrote most of the code.

A native control panel for your desktop, your laptop and the little home server in
the corner.

It is written in Rust with [egui](https://github.com/emilk/egui), starts in a blink,
and needs no agent, daemon or web stack on the machines it watches. Everything comes
from one bash probe per host, run locally or over plain `ssh`.

## What it does

- **Overview.** Every host at a glance: uptime, load, RAM, CPU temperature, disks and
  the memory of each AMD or NVIDIA graphics card, coloured green to amber to red, plus
  any failed unit or check.
- **Services.** The systemd units you list, system or user, with start, stop, restart,
  autostart, logs and a link to their web UI. Units you didn't list but installed
  yourself are detected and suggested.
- **Checks and actions.** Small bash snippets from a TOML registry. A check reports
  ok, warning or bad; an action runs with a risk level that decides whether it asks
  first. A failing check can offer its fix right beside it.
- **Network.** Your connection (router and internet ping, DNS, link speed, public IP)
  and every device on the LAN, with the maker looked up from its MAC. New devices
  are flagged, and a background timer can send a desktop notification when one joins.
- **Syncthing.** Sync state in plain language, and conflicts resolved properly: keep
  the newer or older copy, or merge both line by line. The dropped copy goes to the
  Trash.
- **Maintenance.** Disk health (SMART, wear, temperature, btrfs errors and scrubs)
  from a small root helper the app installs for you, plus journal, coredump and cache
  cleanup, one confirmed step at a time.
- **Hardware.** This machine's parts with their drivers, firmware and versions, and
  firmware updates waiting in fwupd. No serial numbers or MAC addresses.
- **Scripts and activity.** Your `~/.local/bin` scripts as buttons (described by their
  `# desc:` comment), and a searchable history of every run with its output.
- **Restart reminders.** On image-based systems (rpm-ostree, such as Fedora Atomic or
  Bazzite) it notices a staged update that has waited too long for a reboot.

| | |
|---|---|
| ![Host page](docs/screenshots/host.png) | ![Network page](docs/screenshots/network.png) |
| ![Syncthing conflicts](docs/screenshots/syncthing.png) | ![Maintenance page](docs/screenshots/maintenance.png) |

## Design choices

- **Nothing new to run on your servers.** Probes are one bash script per host and one
  round trip. Remote hosts only need `ssh` and the usual tools.
- **Passwords never pass through the app.** Local system units go through polkit, and
  jobs that need `sudo` ask through your desktop's askpass dialog.
- **Risky things ask first.** Actions are `safe`, `confirm` or `danger`, and closing
  the window while jobs still run asks too, since the jobs would stop with it.
- **Private by default.** Logs of local LLM servers such as Ollama are never fetched,
  and any service can opt out with `logs = false`. Command output and history are
  stored readable only by you.

## Install

On Fedora 44 or 45 (x86_64), from [COPR](https://copr.fedorainfracloud.org/coprs/nullscry/haberdasher/):

```bash
sudo dnf copr enable nullscry/haberdasher
sudo dnf install control-room
```

On any other Linux with systemd, build it with Rust 1.95 or newer:

```bash
git clone https://github.com/nullscry/control-room
cd control-room
cargo build --release
install -m755 target/release/control-room ~/.local/bin/
```

For an entry in the application menu:

```bash
install -Dm644 art/control-room.desktop -t ~/.local/share/applications/
install -Dm644 art/logo.svg ~/.local/share/icons/hicolor/scalable/apps/control-room.svg
```

Optional tools light up more of the app: `smartctl`, `jq` and `btrfs` for disk health,
`syncthing` for its page, `fwupdmgr` for firmware updates, and `hwdata` for device makers.

### Optional scripts

[`contrib/`](contrib) has three standalone scripts the example registry uses. They are
written for Fedora, work without the app, and can be swapped for your own:

- `update-all` updates dnf packages, Flatpaks, uv tools, AppImages and firmware.
- `clean-all` frees disk space (also on rpm-ostree systems). The Maintenance page's
  Cleanup section uses its `--report` output, and is the only part of the app that
  needs one of these scripts.
- `needs-restart` says whether updates since boot need a restart or a log out.

Link them from the clone, so `git pull` updates them:

```bash
ln -s "$PWD"/contrib/{update-all,clean-all,needs-restart} ~/.local/bin/
```

The Fedora package puts them in `/usr/share/doc/control-room/contrib/`; link them from there instead.

## Configure

Describe your machines in `~/.config/control-room/registry.toml`. Start from
[`registry.example.toml`](registry.example.toml), which shows every option. It
describes a desktop and a laptop that both run the app, plus a home server (any
always-on box you reach over SSH) that both of them watch. Host ids and names are
yours to choose:

```toml
[[host]]
id = "homeserver"
name = "Home server"
ssh = "homeserver"            # an alias from ~/.ssh/config
disks = ["/", "/srv/data"]

[[service]]
host = "homeserver"
unit = "home-assistant.service"
scope = "system"
name = "Home Assistant"
group = "Home"
port = 8123                   # adds an Open button

[[check]]
host = "homeserver"
name = "Failed units"
run = '''
n=$(systemctl --failed --no-legend | wc -l)
echo "$n failed"              # the last line is shown
[ "$n" -eq 0 ] || exit 1      # 0 ok, 1 warning, anything else bad
'''
```

A host with `machine = "<hostname>"` only appears on that machine, so one registry can
be shared between a desktop and a laptop that each see themselves plus the server.
Without a registry the app shows the example. Options such as refresh intervals are
set in the app and saved to `~/.local/state/control-room/`.

## Command line

```text
control-room                      open the window
control-room --page network       open on a page (network, syncthing, maintenance, hardware, scripts, …)
control-room --run "<action>"     open and start a safe action
control-room --check              print every host's problems and checks, for scripts
control-room --network            print the network report
control-room --syncthing          print Syncthing status and conflicts
control-room --maintenance        print disk health and cleanup sizes
control-room --hardware           print the hardware report
control-room --watch-network      scan once and notify about new devices (for a timer)
control-room --notify             notify about hosts waiting for a restart (for a timer)
```

`--watch-network` and `--notify` are meant for systemd user timers, for example (with the
Fedora package, use `/usr/bin/control-room`):

```ini
# ~/.config/systemd/user/control-room-network.service
[Service]
Type=oneshot
ExecStart=%h/.local/bin/control-room --watch-network

# ~/.config/systemd/user/control-room-network.timer
[Timer]
OnBootSec=2min
OnUnitActiveSec=5min

[Install]
WantedBy=timers.target
```

## Development

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

`crates/core` holds everything without a GUI (probing, the registry, jobs, network,
Syncthing, maintenance, hardware) and `crates/app` the egui pages. UI tests drive the
real pages with [egui_kittest](https://github.com/emilk/egui/tree/main/crates/egui_kittest).
The screenshots above come from the same harness with sample data:

```bash
cargo test -p control-room screenshots -- --ignored
```

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.
