use crate::is_private;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const MAX_SCRIPT_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone)]
pub struct Script {
    pub name: String,
    pub path: PathBuf,
    pub desc: Option<String>,
}

pub fn bin_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/bin"))
}

fn is_tool_shim(path: &Path) -> bool {
    std::fs::canonicalize(path)
        .map(|target| {
            let text = target.to_string_lossy();
            text.contains("/.local/share/uv/tools/") || text.contains("/.local/share/claude/")
        })
        .unwrap_or(true)
}

/// Reads the `# desc:` header, or else the first plain comment.
pub fn description(head: &str) -> Option<String> {
    let lines: Vec<&str> = head.lines().take(6).skip(1).collect();
    let clean = |text: &str| Some(text.trim().to_string()).filter(|t| !t.is_empty());
    lines
        .iter()
        .find_map(|l| l.strip_prefix("# desc:"))
        .and_then(clean)
        .or_else(|| lines.iter().find_map(|l| l.strip_prefix('#')).and_then(clean))
}

pub fn discover(dir: &Path) -> Vec<Script> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_private(&name) || name.ends_with(".bak") || is_tool_shim(&path) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if !meta.is_file() || meta.len() > MAX_SCRIPT_BYTES || meta.permissions().mode() & 0o111 == 0 {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else { continue };
        let mut head = Vec::new();
        if file.take(2048).read_to_end(&mut head).is_err() || !head.starts_with(b"#!") {
            continue;
        }
        let desc = description(&String::from_utf8_lossy(&head));
        out.push(Script { name, path, desc });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_desc_header() {
        assert_eq!(
            description("#!/bin/bash\n# other\n# desc: real one\n").as_deref(),
            Some("real one")
        );
        assert_eq!(description("#!/bin/bash\n# fallback\n").as_deref(), Some("fallback"));
        assert_eq!(description("#!/bin/bash\nset -e\n"), None);
    }
}
