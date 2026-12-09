//! Control Room core: registry, host probes, health rules, scripts and jobs.
//! Has no GUI dependency so other frontends can reuse it.

pub mod exec;
pub mod hardware;
pub mod maintenance;
pub mod merge;
pub mod network;
pub mod probe;
pub mod registry;
pub mod scripts;
pub mod settings;
pub mod syncthing;
pub mod vault;

/// Anything matching this is never shown, probed or run.
pub fn is_private(text: &str) -> bool {
    text.to_lowercase().contains("example-private")
}
