use serde::Deserialize;
use std::path::PathBuf;

const DEFAULT_REGISTRY: &str = include_str!("../../../registry.example.toml");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registry {
    #[serde(default, rename = "host")]
    pub hosts: Vec<Host>,
    #[serde(default, rename = "service")]
    pub services: Vec<Service>,
    #[serde(default, rename = "action")]
    pub actions: Vec<Action>,
    #[serde(default, rename = "check")]
    pub checks: Vec<Check>,
    /// Notes on this machine's caches for the Maintenance page. They override
    /// the built-in ones.
    #[serde(default, rename = "cache")]
    pub caches: Vec<CacheNote>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub id: String,
    pub name: String,
    pub ssh: Option<String>,
    /// Hostname of the machine this entry is for. Unset means shown everywhere.
    pub machine: Option<String>,
    pub web: Option<String>,
    #[serde(default)]
    pub disks: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    System,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Expect {
    #[default]
    Active,
    Any,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub host: String,
    pub unit: String,
    pub scope: Scope,
    pub name: String,
    pub group: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub expect: Expect,
    pub port: Option<u16>,
    #[serde(default = "yes")]
    pub logs: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    Safe,
    Confirm,
    Danger,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub host: String,
    pub name: String,
    #[serde(default)]
    pub desc: String,
    pub risk: Risk,
    #[serde(default)]
    pub terminal: bool,
    /// Listed under `host`, but runs on this machine.
    #[serde(default)]
    pub local: bool,
    /// Opens in the Activity page instead of the bottom output dock.
    #[serde(default)]
    pub long_output: bool,
    /// A home-network action: shown on the Network page, and on the Overview while the
    /// internet is down, instead of under `host`. Runs on this machine.
    #[serde(default)]
    pub network: bool,
    pub run: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub host: String,
    pub name: String,
    pub run: String,
    /// Name of the action offered beside this check when it is not OK.
    pub fix: Option<String>,
}

/// How safe a cache is to clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheSafety {
    /// Rebuilt cheaply by its app.
    Safe,
    /// Safe, but costs a re-download, a recompile or a slow first run.
    Slow,
    /// Holds data that would be lost (offline downloads, saves). Never offered.
    Keep,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheNote {
    /// A folder name in ~/.cache, or a Flatpak app id. Case is ignored.
    pub name: String,
    pub desc: String,
    pub safety: CacheSafety,
}

impl Service {
    /// The unit that does the work: a timer's or path unit's service.
    pub fn worker_unit(&self) -> String {
        match self.unit.rsplit_once('.') {
            Some((stem, "timer" | "path")) => format!("{stem}.service"),
            _ => self.unit.clone(),
        }
    }

    pub fn is_trigger(&self) -> bool {
        self.unit.ends_with(".timer") || self.unit.ends_with(".path")
    }
}

impl Registry {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut registry: Registry = toml::from_str(text).map_err(|e| e.to_string())?;
        for service in &mut registry.services {
            if service.unit.to_lowercase().contains("ollama") {
                service.logs = false;
            }
        }
        for host in &registry.hosts {
            if host.id.is_empty() {
                return Err("host with empty id".into());
            }
        }
        let known = |id: &str| registry.hosts.iter().any(|h| h.id == id);
        let unknown = registry
            .services
            .iter()
            .map(|s| &s.host)
            .chain(registry.actions.iter().map(|a| &a.host))
            .chain(registry.checks.iter().map(|c| &c.host))
            .find(|id| !known(id));
        if let Some(id) = unknown {
            return Err(format!("unknown host '{id}'"));
        }
        for check in &registry.checks {
            if let Some(fix) = &check.fix
                && !registry.actions.iter().any(|a| a.host == check.host && &a.name == fix)
            {
                return Err(format!("check '{}' has unknown fix '{fix}'", check.name));
            }
        }
        Ok(registry)
    }

    /// Keeps only the hosts meant for `machine`, along with their entries.
    pub fn for_machine(mut self, machine: &str) -> Self {
        self.hosts.retain(|h| h.machine.as_deref().is_none_or(|m| m == machine));
        let ids: Vec<String> = self.hosts.iter().map(|h| h.id.clone()).collect();
        let kept = |id: &String| ids.contains(id);
        self.services.retain(|s| kept(&s.host));
        self.actions.retain(|a| kept(&a.host));
        self.checks.retain(|c| kept(&c.host));
        self
    }

    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("control-room/registry.toml"))
    }

    /// Loads the user's registry, or the built-in one if none exists, for this machine.
    pub fn load() -> Result<Self, String> {
        let registry = match Self::path().filter(|p| p.exists()) {
            Some(path) => {
                let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?
            }
            None => Self::parse(DEFAULT_REGISTRY)?,
        };
        let machine = std::fs::read_to_string("/proc/sys/kernel/hostname").map_err(|e| e.to_string())?;
        Ok(registry.for_machine(machine.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_is_valid() {
        let r = Registry::parse(DEFAULT_REGISTRY).unwrap();
        assert_eq!(r.hosts.len(), 3);
    }

    #[test]
    fn each_machine_sees_itself_and_the_shared_server() {
        for (machine, local) in [("my-desktop", "desktop"), ("my-laptop", "laptop")] {
            let r = Registry::parse(DEFAULT_REGISTRY).unwrap().for_machine(machine);
            let ids: Vec<&str> = r.hosts.iter().map(|h| h.id.as_str()).collect();
            assert_eq!(ids, [local, "homeserver"]);
            assert!(r.services.iter().all(|s| s.host == local || s.host == "homeserver"));
            assert!(r.actions.iter().any(|a| a.host == local && a.name == "Back up to HDD"));
            assert!(r.checks.iter().any(|c| c.host == local && c.name == "HDD backup"));
        }
    }

    #[test]
    fn modem_restart_is_a_network_action_on_every_machine() {
        for machine in ["my-desktop", "my-laptop"] {
            let r = Registry::parse(DEFAULT_REGISTRY).unwrap().for_machine(machine);
            assert!(r.actions.iter().any(|a| a.network && a.name == "Restart modem"));
        }
    }

    #[test]
    fn unknown_machine_keeps_only_shared_hosts() {
        let r = Registry::parse(DEFAULT_REGISTRY).unwrap().for_machine("elsewhere");
        assert_eq!(r.hosts.len(), 1);
        assert_eq!(r.hosts[0].id, "homeserver");
    }

    #[test]
    fn ollama_logs_are_always_off() {
        let r = Registry::parse(
            "[[host]]\nid='a'\nname='A'\n[[service]]\nhost='a'\nunit='ollama.service'\nscope='system'\nname='O'\ngroup='G'\nlogs=true\n",
        )
        .unwrap();
        assert!(!r.services[0].logs);
    }

    #[test]
    fn timer_worker_is_its_service() {
        let r = Registry::parse(DEFAULT_REGISTRY).unwrap();
        let t = r.services.iter().find(|s| s.unit == "podman-auto-update.timer").unwrap();
        assert_eq!(t.worker_unit(), "podman-auto-update.service");
    }
}
