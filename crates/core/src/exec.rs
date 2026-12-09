use crate::registry::{Host, Scope, Service};
use crate::settings::write_private;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_JOB_LINES: usize = 5000;

pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Builds a command that runs a bash script on the host.
pub fn host_command(host: &Host, script: &str) -> Command {
    match &host.ssh {
        None => {
            let mut cmd = Command::new("bash");
            cmd.arg("-c").arg(script);
            cmd
        }
        Some(target) => {
            let control = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".into());
            let mut cmd = Command::new("ssh");
            cmd.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=6"])
                .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=120"])
                .arg("-o")
                .arg(format!("ControlPath={control}/control-room-ssh-%C"))
                .arg(target)
                .arg(format!("bash -c {}", quote(script)));
            cmd
        }
    }
}

/// Runs a script and returns stdout, killing it after the timeout.
pub fn capture(host: &Host, script: &str, timeout: Duration) -> Result<String, String> {
    let mut child = host_command(host, script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let out = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let err = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let started = std::time::Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timed out".into());
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    // ssh exits 255 on connection failure; the probe itself always exits 0.
    if status.code() == Some(255) {
        return Err(stderr.lines().last().unwrap_or("ssh failed").to_string());
    }
    Ok(stdout)
}

fn sudo(host: &Host, scope: Scope) -> &'static str {
    match (scope, host.ssh.is_some()) {
        (Scope::System, true) => "sudo -n ",
        _ => "",
    }
}

fn scope_flag(scope: Scope) -> &'static str {
    match scope {
        Scope::System => "",
        Scope::User => " --user",
    }
}

/// `verb` is start, stop or restart. Local system units use the desktop's
/// polkit prompt, so no password is ever stored or passed through the app.
pub fn unit_script(host: &Host, service: &Service, verb: &str, unit: &str) -> String {
    format!(
        "{}systemctl{} {verb} {} && echo 'Done: {verb} {}'",
        sudo(host, service.scope),
        scope_flag(service.scope),
        quote(unit),
        unit.replace('\'', ""),
    )
}

pub fn logs_script(host: &Host, service: &Service) -> Option<String> {
    service.logs.then(|| {
        format!(
            "{}journalctl{} -u {} -n 300 --no-pager -o short-iso",
            sudo(host, service.scope),
            scope_flag(service.scope),
            quote(&service.worker_unit()),
        )
    })
}

/// Status and this boot's log for a failed unit. Ollama logs can contain chat
/// content, so they are never fetched.
pub fn failure_script(host: &Host, scope: Scope, unit: &str) -> Option<String> {
    if unit.to_lowercase().contains("ollama") || crate::is_private(unit) {
        return None;
    }
    let (sudo, flag, name) = (sudo(host, scope), scope_flag(scope), quote(unit));
    Some(format!(
        "{sudo}systemctl{flag} status --no-pager --full -n 0 {name} 2>&1; echo; {sudo}journalctl{flag} -u {name} -b -n 80 --no-pager -o short-iso 2>&1"
    ))
}

/// Opens Claude Code on the problem. It reads the logs itself, under the
/// privacy rules in CLAUDE.md, and must ask before changing anything.
pub fn ask_claude_script(host: &Host, scope: Scope, unit: &str) -> String {
    let scope_name = match scope {
        Scope::System => "system",
        Scope::User => "user",
    };
    let reach = host.ssh.as_ref().map_or("this PC".to_string(), |ssh| format!("{} (use `ssh {ssh}`)", host.name));
    let prompt = format!(
        "The systemd {scope_name} unit `{unit}` on {reach} is failing. Read its status and logs, then explain in plain language what it does, why it failed, and whether it matters. Do not change anything until I approve a fix."
    );
    format!("cd \"$HOME/dev/desktop-setup\" && \"$HOME/.local/bin/claude\" {}", quote(&prompt))
}

/// Password dialog for `sudo` in local jobs. Jobs have no terminal, and sudo
/// then runs `SUDO_ASKPASS` by itself, so the password goes from the desktop's
/// dialog straight to sudo and never through the app.
pub fn askpass() -> Option<&'static str> {
    ["/usr/bin/ksshaskpass", "/usr/libexec/openssh/ssh-askpass"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
}

pub fn open_terminal(script: &str) -> Result<(), String> {
    let mut child = Command::new("kitty")
        .args(["--hold", "bash", "-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not open kitty: {e}"))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

pub fn desktop_notification(title: &str, body: &str) -> Result<(), String> {
    let status = Command::new("notify-send")
        .args(["--app-name=Control Room", "--icon=utilities-system-monitor", title, body])
        .status()
        .map_err(|e| e.to_string())?;
    status.success().then_some(()).ok_or_else(|| "notify-send failed".to_string())
}

/// Harmless ssh notice when two connections start at the same moment.
fn is_ssh_noise(line: &str) -> bool {
    line.starts_with("ControlSocket ") && line.contains("already exists, disabling multiplexing")
}

pub fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobStatus {
    Running,
    Ok,
    Failed(Option<i32>),
    /// The app closed while this was running, so its result is unknown.
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub title: String,
    pub lines: Vec<String>,
    pub status: JobStatus,
    /// Unix time in seconds.
    pub started: u64,
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

struct JobStore {
    next_id: u64,
    jobs: Vec<Job>,
    max_runs: usize,
    saved_lines: usize,
    path: Option<PathBuf>,
}

#[derive(Clone)]
pub struct Jobs {
    inner: Arc<Mutex<JobStore>>,
    save_lock: Arc<Mutex<()>>,
}

impl Jobs {
    /// Opens the saved history. A run left "running" by a closed app is
    /// marked interrupted, and an unreadable file is set aside, not erased.
    pub fn load(path: Option<PathBuf>, max_runs: usize, saved_lines: usize) -> Self {
        let mut jobs: Vec<Job> = Vec::new();
        if let Some(file) = &path
            && let Ok(data) = std::fs::read(file)
        {
            match serde_json::from_slice(&data) {
                Ok(saved) => jobs = saved,
                Err(_) => {
                    let _ = std::fs::rename(file, file.with_extension("json.bad"));
                }
            }
        }
        jobs.truncate(max_runs);
        for job in &mut jobs {
            if job.status == JobStatus::Running {
                job.status = JobStatus::Interrupted;
            }
        }
        let next_id = jobs.iter().map(|j| j.id).max().unwrap_or(0);
        Self {
            inner: Arc::new(Mutex::new(JobStore { next_id, jobs, max_runs, saved_lines, path })),
            save_lock: Arc::default(),
        }
    }

    pub fn snapshot(&self) -> Vec<Job> {
        self.inner.lock().map(|g| g.jobs.clone()).unwrap_or_default()
    }

    pub fn set_limits(&self, max_runs: usize, saved_lines: usize) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.max_runs = max_runs;
            guard.saved_lines = saved_lines;
            guard.jobs.truncate(max_runs);
        }
        self.save();
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.jobs.retain(|j| j.status == JobStatus::Running);
        }
        self.save();
    }

    fn save(&self) {
        let Ok(_writer) = self.save_lock.lock() else { return };
        let Ok((path, saved)) = self.inner.lock().map(|guard| {
            let keep = guard.saved_lines;
            let saved: Vec<Job> = guard
                .jobs
                .iter()
                .map(|job| Job {
                    lines: job.lines[job.lines.len().saturating_sub(keep)..].to_vec(),
                    ..job.clone()
                })
                .collect();
            (guard.path.clone(), saved)
        }) else {
            return;
        };
        let Some(path) = path else { return };
        match serde_json::to_vec(&saved) {
            Ok(data) => {
                if let Err(error) = write_private(&path, &data) {
                    eprintln!("control-room: could not save history: {error}");
                }
            }
            Err(error) => eprintln!("control-room: could not save history: {error}"),
        }
    }

    fn push_line(&self, id: u64, line: String) {
        if is_ssh_noise(&line) {
            return;
        }
        if let Ok(mut guard) = self.inner.lock()
            && let Some(job) = guard.jobs.iter_mut().find(|j| j.id == id)
        {
            if job.lines.len() >= MAX_JOB_LINES {
                job.lines.remove(0);
            }
            job.lines.push(strip_ansi(&line));
        }
    }

    fn finish(&self, id: u64, status: JobStatus) {
        if let Ok(mut guard) = self.inner.lock()
            && let Some(job) = guard.jobs.iter_mut().find(|j| j.id == id)
        {
            job.status = status;
        }
        self.save();
    }

    /// Runs a script in the background, streaming its output into the job.
    pub fn spawn(
        &self,
        host: &Host,
        title: String,
        script: String,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> u64 {
        let id = {
            let mut guard = self.inner.lock().expect("jobs lock");
            guard.next_id += 1;
            let id = guard.next_id;
            guard.jobs.insert(
                0,
                Job { id, title, lines: Vec::new(), status: JobStatus::Running, started: unix_now() },
            );
            let max_runs = guard.max_runs;
            guard.jobs.truncate(max_runs);
            id
        };
        self.save();
        let jobs = self.clone();
        let host = host.clone();
        let notify = Arc::new(notify);
        std::thread::spawn(move || {
            let mut command = host_command(&host, &script);
            if host.ssh.is_none()
                && let Some(askpass) = std::env::var_os("SUDO_ASKPASS").map(PathBuf::from).or_else(|| askpass().map(PathBuf::from))
            {
                // Without a terminal of its own, sudo asks through the dialog even
                // when the app was started from a terminal.
                command = Command::new("setsid");
                command.args(["-w", "bash", "-c", &script]).env("SUDO_ASKPASS", askpass);
            }
            let child = command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            let mut child = match child {
                Ok(child) => child,
                Err(e) => {
                    jobs.push_line(id, format!("Could not start: {e}"));
                    jobs.finish(id, JobStatus::Failed(None));
                    notify();
                    return;
                }
            };
            let mut readers = Vec::new();
            let streams: [Option<Box<dyn Read + Send>>; 2] = [
                child.stdout.take().map(|s| Box::new(s) as _),
                child.stderr.take().map(|s| Box::new(s) as _),
            ];
            for stream in streams.into_iter().flatten() {
                let jobs = jobs.clone();
                let notify = notify.clone();
                readers.push(std::thread::spawn(move || {
                    for line in BufReader::new(stream).lines().map_while(Result::ok) {
                        jobs.push_line(id, line);
                        notify();
                    }
                }));
            }
            let status = child.wait();
            for reader in readers {
                let _ = reader.join();
            }
            jobs.finish(
                id,
                match status {
                    Ok(s) if s.success() => JobStatus::Ok,
                    Ok(s) => JobStatus::Failed(s.code()),
                    Err(_) => JobStatus::Failed(None),
                },
            );
            notify();
        });
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_handles_single_quotes() {
        assert_eq!(quote("a'b"), "'a'\\''b'");
    }

    fn job(id: u64, status: JobStatus, lines: usize) -> Job {
        Job {
            id,
            title: format!("job {id}"),
            lines: (0..lines).map(|n| n.to_string()).collect(),
            status,
            started: 100,
        }
    }

    #[test]
    fn history_survives_restart_within_limits() {
        let dir = std::env::temp_dir().join(format!("control-room-test-{}", std::process::id()));
        let path = dir.join("history.json");
        let jobs = Jobs::load(Some(path.clone()), 3, 2);
        {
            let mut store = jobs.inner.lock().unwrap();
            store.jobs = vec![job(5, JobStatus::Running, 4), job(4, JobStatus::Ok, 1), job(3, JobStatus::Ok, 1), job(2, JobStatus::Ok, 1)];
            store.jobs.truncate(3);
        }
        jobs.save();
        let loaded = Jobs::load(Some(path.clone()), 2, 2).snapshot();
        assert_eq!(loaded.iter().map(|j| j.id).collect::<Vec<_>>(), [5, 4]);
        assert_eq!(loaded[0].status, JobStatus::Interrupted);
        assert_eq!(loaded[0].lines, ["2", "3"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ssh_multiplex_notice_is_hidden() {
        assert!(is_ssh_noise("ControlSocket /run/user/1000/x already exists, disabling multiplexing"));
        assert!(!is_ssh_noise("4601 /app/lib/kodi/kodi.bin"));
    }

    #[test]
    fn strip_ansi_removes_colors() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m\r"), "red");
    }
}
