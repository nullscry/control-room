# control-room

Native Rust/egui control panel for a few Linux machines: this PC plus hosts
reached over SSH. It gathers systemd services, checks, actions, `~/.local/bin`
scripts, network devices, Syncthing conflicts, maintenance and run history.
Machine-specific notes, if any, are in `CLAUDE.local.md` (not committed).

## Layout

- `crates/core`: no GUI. `probe` (one-round-trip bash probe, `@@section`
  parsing, findings), `registry`, `exec` (jobs, logs, terminals), `network`,
  `syncthing`, `settings`, `scripts`, `maintenance`, `hardware`.
- `crates/app`: egui 0.37 UI (`main.rs`, `network_page.rs`, `syncthing_page.rs`,
  `maintenance_page.rs`, `hardware_page.rs`). UI tests use `egui_kittest`.
- `system/`: the root health helper and its timers, embedded in the binary and
  installed per host from the Maintenance page (`/usr/local/libexec`,
  `/etc/systemd/system`). Bump `VERSION` there and `HELPER_VERSION` together.
- `contrib/`: optional standalone scripts (`update-all`, `clean-all`,
  `needs-restart`), linked from `~/.local/bin`, not embedded. The Maintenance page
  parses `clean-all --report`, so change its keys and `parse_clean` together.
- `packaging/control-room.spec`, `.packit.yaml`: publishing a GitHub release (tag
  `v1.2.3`, same as the version in `Cargo.toml`) builds the RPM in the COPR project
  `nullscry/haberdasher`. Libraries loaded at run time and the programs the app
  calls are listed by hand in the spec.
- `registry.example.toml`: sample hosts, services, actions and checks. The real
  one is `~/.config/control-room/registry.toml`; the example is embedded as the
  fallback and used by the tests. A check exits 0 ok, 1 warn, anything else
  bad, and its last stdout line is the detail. An action with `network = true`
  is shown on the Network page (and on the Overview while the internet is down)
  instead of its host tab, and runs locally. A host with `machine = "<hostname>"`
  only appears on that machine.

## Build

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release
```

- CLI: `--check`, `--network`, `--syncthing`, `--maintenance`, `--hardware`,
  `--watch-network`, `--notify`, `--page <id>`, `--run "<safe action>"`.
- A running GUI keeps the old build and registry until it is reopened.

## Behaviour to keep

- Actions and Maintenance buttons run as jobs in the output dock. Local jobs
  run under `setsid` with `SUDO_ASKPASS`, so `sudo` asks with a desktop dialog
  and the password never passes through the app. Closing the window while jobs
  run asks first, since jobs die with the app.
- egui's fonts lack ✓ ⚠ ⟳ →: the app loads a Nerd Font for monospace and
  DejaVu Sans as a symbol fallback (via `fc-match`).
- Disk health (SMART, btrfs device errors, scrub) comes from the root helper,
  which writes `/var/lib/control-room/health` every 6 hours. The normal probe
  reads that file, so disk problems also reach the Overview.
- Caches are cleared one at a time, local machine only: `~/.cache/*`,
  `~/.var/app/*/cache`, Steam shader cache and the Trash. Each row says what
  clearing costs (safe / slow to rebuild / keep): common caches are built in
  (`KNOWN_CACHES`), and a machine's own ones go in the registry as `[[cache]]`.
  Spotify is shown but never offered, whatever the registry says, because its
  cache folder holds the offline downloads. Cleanup never removes rpm-ostree
  deployments.
- The Hardware page collects no serial numbers or MAC addresses.
- Ollama logs are never fetched. Any service can set `logs = false`.
- Custom device names stay out of the repo, in
  `~/.local/share/control-room-shared/device-names.json`. Scan data is per
  machine in `~/.local/state/control-room/devices.json`.
- Never pass passwords through the app. Local system units use polkit.
- Heavily colorized UI. Risky or disruptive actions ask first. No forced page
  switches, and no windows popping up on their own.
