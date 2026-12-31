//! A run's container: where a named agent's commands execute, through Colony's shell.
//!
//! Each run gets three podman objects, named after the run and the event log it belongs
//! to (`<log>` is a hash of the log's path, so two logs on one machine never share a
//! name), and removes them when it ends:
//!
//! | Object | What it is |
//! |---|---|
//! | `colony-<log>-<agent>-<run>` | the run's container, from the agent's image |
//! | `colony-<log>-<agent>-<run>-net` | an internal network: no route out |
//! | `colony-<log>-<agent>-<run>-proxy` | `colony-events proxy` on that network and the outside one, letting through only the agent's granted hosts |
//!
//! The agent's workdir, less every secret file ([`SECRET_NAMES`], [`SECRET_SUFFIXES`],
//! [`SECRET_DIRS`], and `.env.*` but `.env.example`), is copied to a staging directory
//! (`~/.colony/runs/<container>`), mounted read-only at `/base`, and copied into `/work` in
//! the container's own layer, its scratch worktree: everything a run writes stays in the
//! container, its diff is `/base` against `/work`, and no secret file ever enters it. The
//! skipped paths (never their contents) are recorded with the container's start.
//!
//! Both containers run with a user namespace (their root is uid 200000 in the podman VM),
//! every capability dropped, `no-new-privileges`, and pid and memory limits.
//!
//! A run whose image is [`NATIVE`] has none of this: it runs on this Mac, see [`crate::native`].
// ponytail: copy, not an overlay mount: a rootful podman's overlay volumes are root-owned and
// unwritable from a user namespace; use `:O` if the machine goes rootless.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::native::{self, Native, NATIVE};

/// The image `agent new --image run` means.
pub const DEFAULT_IMAGE: &str = "localhost/colony-run:latest";

/// The port the proxy listens on in the VM.
pub const PROXY_PORT: u16 = 3128;

/// The flags every container a run makes is started with.
const HARDENING: [&str; 11] = [
    // A run never pulls: the daemon reaches no registry without a grant.
    "--pull=never",
    "--uidmap=0:200000:65536",
    "--gidmap=0:200000:65536",
    "--cap-drop=ALL",
    "--security-opt=no-new-privileges",
    "--pids-limit=512",
    "--memory=1g",
    "--label=colony.run=1",
    "--log-driver=k8s-file",
    "--stop-timeout=1",
    "--init",
];

/// Git on a job's baseline: a directory outside `/work`, and no settings but its own.
const JOB_GIT: &str =
    "git --git-dir=\"${TMPDIR:-/tmp}/colony-job.git\" --work-tree=\"${COLONY_WORK:-/work}\" \
                       -c user.name=colony -c user.email=colony@localhost -c core.autocrlf=false";
/// Longest patch a job hands back, in bytes.
const PATCH_MAX: usize = 5_000_000;
/// What the output of [`Sandbox::bash`] ends with, before the exit code.
const END: &str = "\\ncolony-end:";
/// Longest one check may run, in seconds.
const CHECK_SECS: u64 = 900;

/// The podman command: `COLONY_PODMAN`, else `podman` on PATH.
pub fn podman() -> Command {
    Command::new(std::env::var("COLONY_PODMAN").unwrap_or_else(|_| "podman".to_string()))
}

fn run(cmd: &mut Command) -> Result<Output, String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("podman: {e}"))?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(format!(
            "podman: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// On macOS podman runs in a VM, and nothing starts it at login or after it stops: when
/// podman cannot be reached, start the VM before the run needs it. Elsewhere podman is
/// native and there is nothing to start.
fn ensure_machine() -> Result<(), String> {
    if !cfg!(target_os = "macos")
        || run(podman().args(["info", "--format", "{{.Host.Arch}}"])).is_ok()
    {
        return Ok(());
    }
    tracing::info!("podman is not reachable; starting its machine");
    run(podman().args(["machine", "start"]))
        .map(|_| ())
        .map_err(|e| format!("podman is not reachable and its machine did not start: {e}"))
}

/// A run's container, its network and its proxy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sandbox {
    pub container: String,
    pub network: String,
    pub proxy: String,
    /// Workdir paths left out as secrets, relative to it.
    pub skipped: Vec<String>,
}

/// One request the proxy saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub host: String,
    pub port: u16,
    pub allowed: bool,
}

impl Sandbox {
    /// The names a run's objects take, for this machine's event log.
    pub fn named(agent: &str, run: u64) -> Self {
        Self::named_in(&colony_tuple::EventLog::default_path(), agent, run)
    }

    /// The names a run's objects take, for the log at `log_path`.
    pub fn named_in(log_path: &Path, agent: &str, run: u64) -> Self {
        let hash = Sha256::digest(log_path.display().to_string().as_bytes());
        let log = hex::encode(&hash[..4]);
        let container = format!("colony-{log}-{agent}-{run}");
        Self {
            network: format!("{container}-net"),
            proxy: format!("{container}-proxy"),
            container,
            skipped: Vec::new(),
        }
    }

    /// Start a run's container from `image`, with `workdir` copied into `/work` and only
    /// `grants` reachable. Anything left from an earlier attempt at the same run is
    /// removed first. On failure nothing is left behind.
    pub fn start(
        agent: &str,
        run: u64,
        image: &str,
        workdir: &Path,
        grants: &[String],
    ) -> Result<Self, String> {
        let mut sandbox = Self::named(agent, run);
        if image == NATIVE {
            sandbox.remove();
            let mut skipped = Vec::new();
            let copy = |to: &Path| copy_without_secrets(workdir, to, Path::new(""), &mut skipped);
            sandbox.native().start(grants, copy).map_err(|e| {
                sandbox.native().remove();
                e
            })?;
            sandbox.skipped = skipped;
            return Ok(sandbox);
        }
        ensure_machine()?;
        sandbox.remove();
        sandbox.skipped = sandbox.create(image, workdir, grants).map_err(|e| {
            sandbox.remove();
            e
        })?;
        Ok(sandbox)
    }

    /// The run's place on this Mac, if it is not in a container.
    fn native(&self) -> Native {
        Native::named(&self.container)
    }

    /// A command where the run is, to be given a program and its arguments.
    fn exec(&self) -> Command {
        let native = self.native();
        if native.exists() {
            return native.exec();
        }
        let mut cmd = podman();
        cmd.args(["exec", "-w", "/work", &self.container]);
        cmd
    }

    /// Where the run's filtered copy of its workdir is staged.
    fn staging(&self) -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".colony/runs")
            .join(&self.container)
    }

    /// Returns the paths left out as secrets.
    fn create(
        &self,
        image: &str,
        workdir: &Path,
        grants: &[String],
    ) -> Result<Vec<String>, String> {
        let base = self.staging();
        let mut skipped = Vec::new();
        base.parent()
            .map_or(Ok(()), private_dir)
            .and_then(|()| copy_without_secrets(workdir, &base, Path::new(""), &mut skipped))
            .map_err(|e| format!("staging {}: {e}", workdir.display()))?;
        // No DNS server on the internal network: once the proxy joins it, that server is
        // listed first in the proxy's resolv.conf and refuses outside names (aardvark-dns
        // forwards nothing for internal networks), so every upstream connect would fail.
        // The run reaches the proxy by its address instead of its name.
        run(podman().args([
            "network",
            "create",
            "--internal",
            "--disable-dns",
            &self.network,
        ]))?;
        run(podman()
            .args(["run", "-d", "--name", &self.proxy, "--network", "podman"])
            .args(HARDENING)
            .args([image, "colony-events", "proxy", "--listen"])
            .arg(format!("0.0.0.0:{PROXY_PORT}"))
            .args(["--allow", &grants.join(",")]))?;
        run(podman().args(["network", "connect", &self.network, &self.proxy]))?;
        let proxy_url = format!("http://{}:{PROXY_PORT}", self.proxy_address()?);
        let mut cmd = podman();
        cmd.args([
            "run",
            "-d",
            "--name",
            &self.container,
            "--network",
            &self.network,
        ])
        .args(HARDENING)
        .arg("-v")
        .arg(format!("{}:/base:ro", base.display()));
        for var in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            cmd.arg("-e").arg(format!("{var}={proxy_url}"));
        }
        run(cmd.args(["-e", "COLONY_SANDBOX=1", image, "sleep", "infinity"]))?;
        run(podman().args(["exec", &self.container, "cp", "-R", "/base/.", "/work/"]))?;
        Ok(skipped)
    }

    /// The proxy's address on the run's internal network.
    fn proxy_address(&self) -> Result<String, String> {
        let format = format!(
            "{{{{(index .NetworkSettings.Networks \"{}\").IPAddress}}}}",
            self.network
        );
        let out = run(podman().args(["inspect", "-f", &format, &self.proxy]))?;
        let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if ip.is_empty() {
            return Err(format!(
                "podman: {} has no address on {}",
                self.proxy, self.network
            ));
        }
        Ok(ip)
    }

    /// What the run changed in its scratch worktree, as a unified diff. Empty if nothing.
    /// Without a container it is what changed since [`Sandbox::baseline`].
    pub fn diff(&self) -> Result<String, String> {
        if self.native().exists() {
            return self
                .patch()
                .map(|p| String::from_utf8_lossy(&p).to_string());
        }
        let out = podman()
            .args([
                "exec",
                "-w",
                "/",
                &self.container,
                "diff",
                "-ruN",
                "base",
                "work",
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("podman: {e}"))?;
        // diff exits 1 when the trees differ.
        match out.status.code() {
            Some(0 | 1) => Ok(String::from_utf8_lossy(&out.stdout).to_string()),
            _ => Err(format!(
                "diff: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    /// Run `script` with bash in the container's `/work`, with `arg` as `$1`. Returns its
    /// exit code and output. The script must be safe to run twice: a busy podman can lose
    /// the output of an exec that still says it succeeded, so the output ends with a line of
    /// its own, and is asked for again when that is missing.
    fn bash(&self, script: &str, arg: &str) -> Result<(i32, Vec<u8>), String> {
        let script = format!("( {script}\n) 2>&1; printf '{END}%d' $?");
        let mut said = String::new();
        for _ in 0..3 {
            let out = self
                .exec()
                .args(["bash", "-c", &script, "bash", arg])
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("bash: {e}"))?;
            if let Some(done) = split_end(&out.stdout) {
                return Ok(done);
            }
            said = String::from_utf8_lossy(&out.stderr).trim().to_string();
        }
        Err(format!("the command's output did not arrive: {said}"))
    }

    /// Record `/work` as it is now, as what [`Sandbox::patch`] compares with. The git
    /// directory is outside `/work`, which has none.
    pub fn baseline(&self) -> Result<(), String> {
        match self.bash(
            &format!("{JOB_GIT} init -q && {JOB_GIT} add -A -f && {JOB_GIT} commit -q --allow-empty -m base"),
            "",
        )? {
            (0, _) => Ok(()),
            (_, said) => Err(format!("baseline: {}", String::from_utf8_lossy(&said).trim())),
        }
    }

    /// What changed in `/work` since [`Sandbox::baseline`], as a git patch with binary files
    /// in it. New files the project's `.gitignore` names are left out.
    pub fn patch(&self) -> Result<Vec<u8>, String> {
        let (code, out) = self.bash(
            &format!(
                "set -o pipefail; {JOB_GIT} add -A 2>\"${{TMPDIR:-/tmp}}/colony-job.err\" || {{ cat \"${{TMPDIR:-/tmp}}/colony-job.err\"; exit 1; }}\n\
                 {JOB_GIT} diff --cached --binary --no-renames HEAD | head -c {}",
                PATCH_MAX + 1
            ),
            "",
        )?;
        if out.len() > PATCH_MAX {
            return Err(format!(
                "the change is larger than {} MB; is build output missing from .gitignore?",
                PATCH_MAX / 1_000_000
            ));
        }
        if code == 0 {
            return Ok(out);
        }
        Err(format!("patch: {}", String::from_utf8_lossy(&out).trim()))
    }

    /// The first 64 KB of a file below `/work`. `None`: it is not there.
    pub fn read(&self, path: &str) -> Result<Option<String>, String> {
        let (code, out) = self.bash("head -c 65536 -- \"$1\"", path)?;
        Ok((code == 0).then(|| String::from_utf8_lossy(&out).to_string()))
    }

    /// Run a command line in `/work` through Colony's shell. Returns its exit code (124: it
    /// ran past `CHECK_SECS`) and the end of what it printed.
    pub fn check(&self, command: &str) -> Result<(i32, String), String> {
        let native = self.native();
        if native.exists() {
            return native_check(&native, command, Duration::from_secs(CHECK_SECS));
        }
        let (code, out) = self.bash(
            &format!(
                "set -o pipefail; timeout -k 5 {CHECK_SECS} colony -c \"$1\" 2>&1 | tail -c 4000"
            ),
            command,
        )?;
        Ok((code, String::from_utf8_lossy(&out).to_string()))
    }

    /// Every request the proxy saw, in order.
    pub fn verdicts(&self) -> Vec<Verdict> {
        let native = self.native();
        if native.exists() {
            let log = std::fs::read_to_string(native.proxy_log()).unwrap_or_default();
            return parse_verdicts(&log);
        }
        let Ok(out) = run(podman().args(["logs", &self.proxy])) else {
            return Vec::new();
        };
        parse_verdicts(&String::from_utf8_lossy(&out.stdout))
    }

    /// Whether the run's container is still running. A podman that cannot be asked counts
    /// as yes: only a container podman says is gone or stopped has died.
    /// Without a container there is nothing that could stop.
    pub fn is_running(&self) -> bool {
        if self.native().exists() {
            return true;
        }
        let Ok(out) = podman()
            .args(["inspect", "-f", "{{.State.Running}}", &self.container])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return true;
        };
        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true"
    }

    /// Watch the container from another thread: if it stops, `cancel` is set, so the run
    /// stops too. [`Watch::stop`] ends the watch.
    pub fn watch(&self, cancel: Arc<AtomicBool>) -> Watch {
        let (tx, rx) = mpsc::channel::<()>();
        let sandbox = self.clone();
        let handle = std::thread::spawn(move || loop {
            match rx.recv_timeout(WATCH_EVERY) {
                Err(mpsc::RecvTimeoutError::Timeout) if !sandbox.is_running() => {
                    cancel.store(true, Ordering::SeqCst);
                    return true;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                _ => return false,
            }
        });
        Watch { tx, handle }
    }

    /// Remove the container, the proxy, the network and the staged workdir. Missing ones
    /// are fine.
    pub fn remove(&self) {
        let native = self.native();
        if native.exists() {
            native.remove();
            return;
        }
        let _ = std::fs::remove_dir_all(self.staging());
        let _ = podman()
            .args(["rm", "-f", "-t", "0", &self.container, &self.proxy])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .status();
        let _ = podman()
            .args(["network", "rm", "-f", &self.network])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .status();
    }
}

/// A command line for the run `container` names, through Colony's shell.
pub fn shell(container: &str, command: &str) -> Command {
    let native = Native::named(container);
    let mut cmd = if native.exists() {
        let mut cmd = native.exec();
        cmd.arg(native::colony());
        cmd
    } else {
        let mut cmd = podman();
        cmd.args(["exec", container, "colony"]);
        cmd
    };
    cmd.args(["-c", command]);
    cmd
}

/// Where the run `container` names has its copy of the project.
pub fn work(container: &str) -> PathBuf {
    let native = Native::named(container);
    if native.exists() {
        native.work()
    } else {
        PathBuf::from("/work")
    }
}

/// [`Sandbox::check`] on this Mac, which has no `timeout`.
fn native_check(native: &Native, command: &str, limit: Duration) -> Result<(i32, String), String> {
    let script =
        format!("set -o pipefail; \"$1\" -c \"$2\" 2>&1 | tail -c 4000; printf '{END}%d' $?");
    let mut cmd = native.exec();
    cmd.args(["bash", "-c", &script, "bash"])
        .arg(native::colony())
        .arg(command);
    let said = native::output_within(&mut cmd, limit).map_err(|e| format!("bash: {e}"))?;
    let Some(said) = said else {
        return Ok((124, format!("it ran past {}s", limit.as_secs())));
    };
    let (code, out) = split_end(&said).ok_or("the check's output did not arrive")?;
    Ok((code, String::from_utf8_lossy(&out).to_string()))
}

/// How often [`Sandbox::watch`] asks podman.
const WATCH_EVERY: Duration = Duration::from_secs(1);

/// A watch on a run's container.
pub struct Watch {
    tx: mpsc::Sender<()>,
    handle: std::thread::JoinHandle<bool>,
}

impl Watch {
    /// End the watch. `true` if the container died while it was watched.
    pub fn stop(self) -> bool {
        drop(self.tx);
        self.handle.join().unwrap_or(false)
    }
}

/// File names a run never sees, at any depth.
pub const SECRET_NAMES: &[&str] = &[
    ".env",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "id_ecdsa_sk",
    "id_ed25519_sk",
    "credentials.json",
    ".npmrc",
    ".netrc",
    ".pypirc",
];
/// File name endings a run never sees.
pub const SECRET_SUFFIXES: &[&str] = &[".pem", ".key", ".p12", ".pfx"];
/// Directories a run never sees, with all they hold.
pub const SECRET_DIRS: &[&str] = &[".aws", ".ssh", ".gnupg"];

/// Whether an entry is a secret a run must never see.
fn is_secret(name: &std::ffi::OsStr, is_dir: bool) -> bool {
    let name = name.to_string_lossy();
    if is_dir {
        return SECRET_DIRS.contains(&name.as_ref());
    }
    SECRET_NAMES.contains(&name.as_ref())
        || (name.starts_with(".env.") && name != ".env.example")
        || SECRET_SUFFIXES.iter().any(|s| name.ends_with(s))
}

/// Copy `from` to a fresh `to`, leaving out secrets at any depth; each one's path below the
/// workdir (`rel`) goes in `skipped`. Symlinks are copied as links, not followed.
// ponytail: copies the whole tree each run (node_modules, target too); add an exclude list or a
// cache when that is slow.
fn copy_without_secrets(
    from: &Path,
    to: &Path,
    rel: &Path,
    skipped: &mut Vec<String>,
) -> std::io::Result<()> {
    if rel.as_os_str().is_empty() {
        let _ = std::fs::remove_dir_all(to);
    }
    std::fs::create_dir_all(to)?;
    let mut entries: Vec<_> = std::fs::read_dir(from)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let kind = entry.file_type()?;
        let here = rel.join(entry.file_name());
        if is_secret(&entry.file_name(), kind.is_dir()) {
            skipped.push(here.display().to_string());
            continue;
        }
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&src)?, &dst)?;
        } else if kind.is_dir() {
            copy_without_secrets(&src, &dst, &here, skipped)?;
        } else if kind.is_file() {
            std::fs::copy(&src, &dst)?;
            open_to_container(&dst)?;
        }
    }
    Ok(())
}

/// Let the container's user, who is not you, read (and run) a staged file you can. The
/// staging directory's parent is closed to other users of this machine.
fn open_to_container(file: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(file)?.permissions().mode();
    let yours = mode & 0o500;
    std::fs::set_permissions(
        file,
        std::fs::Permissions::from_mode(mode | yours >> 3 | yours >> 6),
    )
}

/// Create the directory runs are staged in, closed to other users of this machine.
pub(crate) fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Split the exit code off the end of [`Sandbox::bash`]'s output. `None`: it is not all there.
fn split_end(out: &[u8]) -> Option<(i32, Vec<u8>)> {
    let end = b"\ncolony-end:";
    let at = out.windows(end.len()).rposition(|w| w == end)?;
    let code = std::str::from_utf8(&out[at + end.len()..])
        .ok()?
        .parse()
        .ok()?;
    Some((code, out[..at].to_vec()))
}

fn parse_verdicts(text: &str) -> Vec<Verdict> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| {
            Some(Verdict {
                host: v["host"].as_str()?.to_string(),
                port: u16::try_from(v["port"].as_u64()?).ok()?,
                allowed: v["allowed"].as_bool()?,
            })
        })
        .collect()
}

/// Check a host grant: a host name, or `*.` and a domain.
pub fn check_grant(grant: &str) -> Result<String, String> {
    let g = grant.trim().to_ascii_lowercase();
    let name = g.strip_prefix("*.").unwrap_or(&g);
    let ok = !name.is_empty()
        && name.len() <= 253
        && name.contains('.')
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    if ok {
        Ok(g)
    } else {
        Err(format!(
            "bad host '{grant}' (use example.com or *.example.com)"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_files_are_open_to_the_container_and_closed_to_other_users() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let (from, runs) = (tmp.path().join("work"), tmp.path().join("runs"));
        std::fs::create_dir(&from).unwrap();
        for (name, bits) in [("notes.md", 0o600), ("run.sh", 0o700)] {
            std::fs::write(from.join(name), "x").unwrap();
            let bits = std::fs::Permissions::from_mode(bits);
            std::fs::set_permissions(from.join(name), bits).unwrap();
        }
        private_dir(&runs).unwrap();
        let to = runs.join("c");
        copy_without_secrets(&from, &to, Path::new(""), &mut Vec::new()).unwrap();
        assert_eq!(mode(&runs), 0o700);
        assert_eq!(mode(&to.join("notes.md")), 0o644);
        assert_eq!(mode(&to.join("run.sh")), 0o755);
        assert_eq!(mode(&from.join("notes.md")), 0o600);
    }

    #[test]
    fn output_without_its_end_is_not_taken_for_empty() {
        assert_eq!(split_end(b"a\n\ncolony-end:3"), Some((3, b"a\n".to_vec())));
        assert_eq!(split_end(b"\ncolony-end:0"), Some((0, Vec::new())));
        assert_eq!(split_end(b""), None);
        assert_eq!(split_end(b"half a pat"), None);
        assert_eq!(split_end(b"a\ncolony-end:"), None);
    }

    #[test]
    fn a_runs_objects_are_named_after_it() {
        let s = Sandbox::named_in(Path::new("/h/a.db"), "lead-miner", 3);
        let log = &s.container["colony-".len().."colony-".len() + 8];
        assert_eq!(s.container, format!("colony-{log}-lead-miner-3"));
        assert_eq!(s.network, format!("{}-net", s.container));
        assert_eq!(s.proxy, format!("{}-proxy", s.container));
        let other = Sandbox::named_in(Path::new("/h/b.db"), "lead-miner", 3);
        assert_ne!(s.container, other.container, "two logs never share a name");
    }

    #[test]
    fn the_staged_copy_has_no_secret_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        for d in ["app", ".ssh", ".aws", "certs"] {
            std::fs::create_dir_all(src.join(d)).unwrap();
        }
        let secrets = [
            ".env",
            ".env.local",
            "app/.env",
            "certs/server.pem",
            "certs/tls.key",
            "id_ed25519",
            "app/credentials.json",
            ".npmrc",
            ".ssh/config",
            ".aws/credentials",
        ];
        let kept = [
            "keep.txt",
            "app/main.rs",
            ".envrc",
            ".env.example",
            "id_ed25519.pub",
            "keyboard.rs",
        ];
        for f in secrets.iter().chain(&kept) {
            std::fs::write(src.join(f), "x").unwrap();
        }
        std::os::unix::fs::symlink("/etc/hosts", src.join("link")).unwrap();
        let to = dir.path().join("to");
        let mut skipped = Vec::new();
        copy_without_secrets(&src, &to, Path::new(""), &mut skipped).unwrap();
        for f in kept {
            assert!(to.join(f).is_file(), "{f} was left out");
        }
        for f in secrets {
            assert!(!to.join(f).exists(), "{f} was copied");
        }
        assert!(to
            .join("link")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        skipped.sort();
        assert_eq!(
            skipped,
            [
                ".aws",
                ".env",
                ".env.local",
                ".npmrc",
                ".ssh",
                "app/.env",
                "app/credentials.json",
                "certs/server.pem",
                "certs/tls.key",
                "id_ed25519"
            ]
        );
    }

    #[test]
    fn verdicts_are_read_from_the_proxy_log() {
        let log = "{\"host\":\"example.com\",\"port\":443,\"allowed\":false}\nnoise\n{\"host\":\"a.b\",\"port\":80,\"allowed\":true}\n";
        assert_eq!(
            parse_verdicts(log),
            [
                Verdict {
                    host: "example.com".into(),
                    port: 443,
                    allowed: false
                },
                Verdict {
                    host: "a.b".into(),
                    port: 80,
                    allowed: true
                },
            ]
        );
    }

    #[test]
    fn grants_are_host_names() {
        assert_eq!(
            check_grant("News.YCombinator.com").unwrap(),
            "news.ycombinator.com"
        );
        assert_eq!(check_grant("*.reddit.com").unwrap(), "*.reddit.com");
        for bad in [
            "",
            "*",
            "*.",
            "localhost",
            "a b.com",
            "http://x.com",
            "x.com:443",
            "*.*.x.com",
        ] {
            assert!(check_grant(bad).is_err(), "{bad}");
        }
    }
}
