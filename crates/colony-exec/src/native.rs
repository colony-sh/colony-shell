//! A run on this Mac instead of in a container, with the tools installed here.
//!
//! [`crate::sandbox::Sandbox`] uses this when a run's image is [`NATIVE`]. The run gets a
//! scratch directory of its own and macOS's sandbox (`sandbox-exec`) around every command:
//!
//! | Path | What it is |
//! |---|---|
//! | `~/.colony/t/<hash>/work` | the copy of the project, `$COLONY_WORK` |
//! | `~/.colony/t/<hash>/home`, `tmp` | the run's `$HOME` and `$TMPDIR` |
//! | `~/.colony/runs/<run>/` | what the run cannot reach: the sandbox's rules, its environment, the proxy's log |
//!
//! A command can write only below the scratch directory. In your home directory it can read
//! only that and the tools on your PATH, which is asked of your login shell at every start, so
//! a tool you install is there for the next run. It reaches this machine's own ports, less
//! the viewport's (which takes answers), and the hosts it was granted, through the same proxy
//! a container has. It cannot open apps, read the keychain or use another program's socket.
//!
//! Unlike a container it has no memory or process limit, and what it leaves running is found
//! by the files it holds open.
// ponytail: macOS only; on Linux bubblewrap can do the same when someone wants it.

use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use sha2::{Digest, Sha256};

/// The image that means: no container, this Mac.
pub const NATIVE: &str = "native";

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
/// Longest the login shell gets to say its PATH, and the proxy its port.
const SHELL_SECS: u64 = 15;
const PROXY_SECS: u64 = 10;
/// Files in your home directory a run never reads, even among a tool's own.
const SECRETS: &str = r"/(\.env|\.netrc|\.npmrc|\.pypirc|\.git-credentials|id_[a-z0-9_]+|auth\.json|\.?credentials(\.json|\.toml)?)$";

/// What is said to an agent whose run is not in a container.
pub const NOTE: &str = "\n\n# Where commands run\n\nThere is no container. Commands run on the \
    person's Mac, in a sandbox, with the tools installed there: `command -v <tool>` says what is. \
    Wherever you are told of the container, it is this. Commands start in $COLONY_WORK, the copy \
    of the project; what you are told is in /work is there. Another run has it somewhere else, so \
    use relative paths or $COLONY_WORK in anything you write down, never the full path. You can \
    write only in $COLONY_WORK, $HOME and $TMPDIR, not in /tmp. This is macOS, so the Unix tools \
    are the BSD ones and there is no `timeout`.\n";

/// Whether this machine can run without a container.
pub fn supported() -> Result<(), String> {
    if cfg!(target_os = "macos") && Path::new(SANDBOX_EXEC).exists() {
        Ok(())
    } else {
        Err("running without a container needs macOS and its sandbox-exec".to_string())
    }
}

/// One run's place on this Mac, found again by the run's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Native {
    /// The daemon's side.
    dir: PathBuf,
    /// The run's side. Short, as a Unix socket's path has at most 104 bytes.
    root: PathBuf,
}

impl Native {
    pub fn named(run: &str) -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        // The sandbox sees real paths.
        let colony = home.canonicalize().unwrap_or(home).join(".colony");
        let hash = hex::encode(&Sha256::digest(run.as_bytes())[..5]);
        Self {
            dir: colony.join("runs").join(run),
            root: colony.join("t").join(hash),
        }
    }

    /// Whether the run was started here. It was not: it is in a container, or gone.
    pub fn exists(&self) -> bool {
        self.rules().exists()
    }

    fn rules(&self) -> PathBuf {
        self.dir.join("rules.sb")
    }

    pub fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    /// Make the run's place. `copy` fills the directory it is given with the project.
    pub fn start(
        &self,
        grants: &[String],
        copy: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> Result<(), String> {
        supported()?;
        let path = login_path();
        self.make(&path, copy)
            .map_err(|e| format!("{}: {e}", self.root.display()))?;
        let port = self.proxy(grants)?;
        let env = environment(&self.root, &path, port, grants.is_empty());
        let env = serde_json::to_string(&env).map_err(|e| e.to_string())?;
        std::fs::write(self.dir.join("env.json"), env)
            .and_then(|()| std::fs::write(self.rules(), rules(&self.root, &path, viewport_port())))
            .map_err(|e| format!("{}: {e}", self.dir.display()))
    }

    fn make(
        &self,
        path: &str,
        copy: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        for dir in [&self.dir, &self.root] {
            dir.parent().map_or(Ok(()), crate::sandbox::private_dir)?;
            crate::sandbox::private_dir(dir)?;
        }
        for dir in ["home", "tmp", "cargo"] {
            std::fs::create_dir_all(self.root.join(dir))?;
        }
        copy(&self.work())?;
        // Crates you have are there without the network, in a copy, so that no run can change
        // what you or another run builds with. On APFS the copy shares the blocks.
        if std::env::split_paths(path).any(|dir| dir.join("cargo").exists()) {
            for part in ["registry/index", "registry/cache", "git/db"] {
                let Some(from) = cargo_home().map(|c| c.join(part)).filter(|p| p.is_dir()) else {
                    continue;
                };
                let to = self.root.join("cargo").join(part);
                std::fs::create_dir_all(&to)?;
                // Best effort: what is missing is fetched, if its host is granted.
                let _ = Command::new("/bin/cp")
                    .args(["-cR"])
                    .arg(from.join("."))
                    .arg(&to)
                    .stderr(Stdio::null())
                    .status();
            }
        }
        Ok(())
    }

    /// Start the run's proxy outside the sandbox. Returns its port.
    fn proxy(&self, grants: &[String]) -> Result<u16, String> {
        let log = self.proxy_log();
        let out = std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        let mut child = Command::new(beside("colony-events"))
            .args(["proxy", "--listen", "127.0.0.1:0", "--allow"])
            .arg(grants.join(","))
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("the proxy did not start: {e}"))?;
        std::fs::write(self.dir.join("proxy.pid"), child.id().to_string())
            .map_err(|e| e.to_string())?;
        // Reap it once `remove` ends it.
        std::thread::spawn(move || child.wait());
        for _ in 0..PROXY_SECS * 20 {
            let said = std::fs::read_to_string(&log).unwrap_or_default();
            if let Some(port) = said.lines().find_map(listening) {
                return Ok(port);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err("the proxy did not start in time".to_string())
    }

    pub fn proxy_log(&self) -> PathBuf {
        self.dir.join("proxy.log")
    }

    /// A command in the sandbox, to be given a program and its arguments. It leads a process
    /// group of its own.
    pub fn exec(&self) -> Command {
        let mut cmd = Command::new(SANDBOX_EXEC);
        let env: Vec<(String, String)> = std::fs::read_to_string(self.dir.join("env.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        cmd.arg("-f")
            .arg(self.rules())
            .env_clear()
            .envs(env)
            .current_dir(self.work())
            .process_group(0);
        cmd
    }

    /// End everything the run left and remove its files.
    pub fn remove(&self) {
        // Twice: a process can start another while the first list is read.
        for _ in 0..2 {
            self.holders().into_iter().for_each(kill);
        }
        if let Some(pid) = self.proxy_pid() {
            kill(pid);
        }
        for dir in [&self.root, &self.dir] {
            if std::fs::remove_dir_all(dir).is_err() && dir.exists() {
                // Something in it is read-only, as a Go module cache is.
                let _ = Command::new("/bin/chmod")
                    .args(["-RP", "u+rwX"])
                    .arg(dir)
                    .stderr(Stdio::null())
                    .status();
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// The processes with a file or their directory below the scratch directory.
    // ponytail: a process that left the directory and holds no file in it is missed. It stays in
    // the sandbox, so it can do nothing but run.
    fn holders(&self) -> Vec<i32> {
        // SAFETY: geteuid takes nothing and cannot fail.
        let me = unsafe { libc::geteuid() };
        let out = Command::new("/usr/sbin/lsof")
            .args(["-nP", "-w", "-Fpn", "-u", &me.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Ok(out) = out else { return Vec::new() };
        let own = i32::try_from(std::process::id()).unwrap_or(0);
        holding(&String::from_utf8_lossy(&out.stdout), &self.root)
            .into_iter()
            .filter(|pid| *pid != own)
            .collect()
    }

    /// The run's proxy, if the process of that number still is one.
    fn proxy_pid(&self) -> Option<i32> {
        let pid = std::fs::read_to_string(self.dir.join("proxy.pid")).ok()?;
        let out = Command::new("/bin/ps")
            .args(["-o", "command=", "-p", pid.trim()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .contains("colony-events proxy --listen 127.0.0.1:0")
            .then(|| pid.trim().parse().ok())?
    }
}

/// Kill one process.
fn kill(pid: i32) {
    if pid > 1 {
        // SAFETY: kill takes two numbers and touches no memory; a pid of 0, 1 or less, which
        // would mean more than one process, is refused above.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// Kill a process [`Native::exec`] started, and all it started that stayed in its group.
pub fn kill_group(leader: u32) {
    if let Some(group) = i32::try_from(leader).ok().filter(|g| *g > 1) {
        // SAFETY: as in `kill`; the group is one we made, with `process_group(0)`.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
}

/// Run a command, for at most `limit`. `None`: it ran past that, and was ended with its group.
pub fn output_within(cmd: &mut Command, limit: Duration) -> std::io::Result<Option<Vec<u8>>> {
    let mut child = cmd
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut pipe = child.stdout.take();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut said = Vec::new();
        if let Some(pipe) = &mut pipe {
            let _ = pipe.read_to_end(&mut said);
        }
        let _ = tx.send(said);
    });
    let said = rx.recv_timeout(limit).ok();
    if said.is_none() {
        kill_group(child.id());
    }
    child.wait()?;
    Ok(said)
}

/// A program of Colony's: the one beside this one, else the one on PATH.
fn beside(name: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok())
        .map(|exe| exe.with_file_name(name))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

/// The shell a run's commands go through.
pub fn colony() -> PathBuf {
    beside("colony")
}

/// The port in the line the proxy starts with.
fn listening(line: &str) -> Option<u16> {
    let said: serde_json::Value = serde_json::from_str(line).ok()?;
    said["listening"].as_str()?.rsplit_once(':')?.1.parse().ok()
}

/// The port of the viewport, where an ask can be answered.
fn viewport_port() -> Option<u16> {
    let url = std::fs::read_to_string(crate::viewport::url_file()).ok()?;
    let port: String = url
        .trim()
        .trim_end_matches('/')
        .rsplit_once(':')?
        .1
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    port.parse().ok()
}

fn cargo_home() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".cargo")))
}

fn rustup_home() -> Option<PathBuf> {
    std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".rustup")))
        .and_then(|p| p.canonicalize().ok())
}

/// The shell of your account. Not `$SHELL`: a daemon that Colony started has Colony there.
fn login_shell() -> Option<String> {
    // SAFETY: getpwuid returns null or a record that stays valid until the next call to it or
    // its like. The shell is copied out at once, and the daemon calls none of them elsewhere.
    let shell = unsafe {
        let me = libc::getpwuid(libc::getuid()).as_ref()?;
        std::ffi::CStr::from_ptr(me.pw_shell.as_ref()?)
    };
    let shell = shell.to_str().ok()?.trim();
    (!shell.is_empty()).then(|| shell.to_string())
}

/// The PATH your login shell sets up now. The daemon's own is the one of the day it was
/// installed. Falls back to that.
fn login_path() -> String {
    let shell = login_shell().unwrap_or_else(|| "/bin/zsh".to_string());
    // Interactive, since tools set PATH in the rc file.
    let mut cmd = Command::new(shell);
    cmd.args([
        "-l",
        "-i",
        "-c",
        "printf '__COLONY_PATH__%s__COLONY_END__' \"$PATH\"",
    ]);
    let own = std::env::var("PATH").unwrap_or_default();
    let said = output_within(&mut cmd, Duration::from_secs(SHELL_SECS))
        .ok()
        .flatten()
        .and_then(|out| marked(&String::from_utf8_lossy(&out)))
        .unwrap_or_else(|| {
            tracing::warn!("the login shell did not say its PATH; using the daemon's");
            own
        });
    let mut seen = BTreeSet::new();
    let dirs = std::env::split_paths(&said)
        .filter(|dir| dir.is_absolute() && dir.is_dir() && seen.insert(dir.clone()));
    std::env::join_paths(dirs).map_or(said.clone(), |p| p.to_string_lossy().to_string())
}

/// What is between the marks. An interactive shell may print a banner around it.
fn marked(said: &str) -> Option<String> {
    let (_, rest) = said.split_once("__COLONY_PATH__")?;
    let (path, _) = rest.split_once("__COLONY_END__")?;
    (!path.is_empty()).then(|| path.to_string())
}

/// All a command's environment. Nothing of the daemon's is passed on: it holds your keys.
fn environment(root: &Path, path: &str, proxy: u16, offline: bool) -> Vec<(String, String)> {
    let at = |name: &str| root.join(name).display().to_string();
    let proxy = format!("http://127.0.0.1:{proxy}");
    let mut env = vec![
        ("PATH", path.to_string()),
        ("HOME", at("home")),
        ("TMPDIR", at("tmp")),
        ("COLONY_WORK", at("work")),
        ("COLONY_SANDBOX", "1".to_string()),
        ("CARGO_HOME", at("cargo")),
        ("LANG", "en_US.UTF-8".to_string()),
        ("SHELL", "/bin/bash".to_string()),
        ("TERM", "dumb".to_string()),
        ("USER", "colony".to_string()),
        ("NO_PROXY", "localhost,127.0.0.1,::1".to_string()),
        ("no_proxy", "localhost,127.0.0.1,::1".to_string()),
    ];
    for name in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
        env.push((name, proxy.clone()));
    }
    if let Some(rustup) = rustup_home() {
        env.push(("RUSTUP_HOME", rustup.display().to_string()));
    }
    if offline {
        env.push(("CARGO_NET_OFFLINE", "true".to_string()));
    }
    env.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// The sandbox's rules. The last one that matches holds, so what is opened comes after what
/// is closed. Every rule about reading names `file-read*`: one that names a part of it would
/// win over a later one that names it all.
fn rules(root: &Path, path: &str, viewport: Option<u16>) -> String {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/Users"));
    let home = home.canonicalize().unwrap_or(home);
    let mut out = String::from(
        r#"(version 1)
(deny default)
(allow process-exec process-fork)
(allow process-info* (target same-sandbox))
(allow signal (target same-sandbox))
(allow sysctl-read)
(allow ipc-posix-sem ipc-posix-shm*)
(allow pseudo-tty)
(allow mach-lookup
  (global-name "com.apple.system.opendirectoryd.libinfo")
  (global-name "com.apple.trustd.agent"))
(allow file-read*)
(deny file-read* (subpath "/Users") (subpath "/Volumes")
  (subpath "/private/tmp") (subpath "/private/var/folders") (subpath "/private/var/root"))
"#,
    );
    out.push_str(&format!("(deny file-read* (subpath {}))\n", quoted(&home)));
    for tool in tools(path, &home) {
        let kind = if tool.is_dir() { "subpath" } else { "literal" };
        out.push_str(&format!("(allow file-read* ({kind} {}))\n", quoted(&tool)));
    }
    out.push_str(&format!(
        r#"(deny file-read* (require-all (subpath {}) (regex #"{SECRETS}")))
(allow file-read* file-write* (subpath {root}))
(allow file-read* file-write* file-ioctl (literal "/dev/null") (literal "/dev/zero") (literal "/dev/tty")
  (literal "/dev/ptmx") (regex #"^/dev/ttys[0-9]+$") (regex #"^/dev/fd/"))
(allow file-read-metadata)
(allow network-bind network-inbound (local ip "localhost:*"))
(allow network-outbound (remote ip "localhost:*"))
(allow network-bind network-inbound network-outbound (subpath {root}))
"#,
        quoted(&home),
        root = quoted(root),
    ));
    if let Some(port) = viewport {
        out.push_str(&format!(
            "(deny network-outbound (remote ip \"localhost:{port}\"))\n"
        ));
    }
    out
}

/// A path as the sandbox's rules write it.
fn quoted(path: &Path) -> String {
    let path = path.display().to_string();
    format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
}

/// What a tool's `bin` needs beside it.
const BESIDE_BIN: [&str; 5] = ["lib", "libexec", "share", "include", "etc"];

/// What of your home directory (and other closed places) the tools on `path` live in.
fn tools(path: &str, home: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    let closed = |p: &Path| {
        ["/Users", "/Volumes", "/private/tmp", "/private/var"]
            .iter()
            .any(|c| p.starts_with(c))
            || p.starts_with(home)
    };
    for dir in std::env::split_paths(path) {
        let Ok(dir) = dir.canonicalize() else {
            continue;
        };
        if closed(&dir) {
            around(&dir, home, &mut found);
        }
        // A command is often a link into the place its tool is installed.
        let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
        for real in entries
            .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
            .filter_map(|e| e.path().canonicalize().ok())
            .filter(|real| closed(real) && !real.starts_with(&dir))
        {
            match real.parent() {
                // A tool's directory. Your home directory itself, or one over it, is not one.
                Some(parent) if real.is_file() && !home.starts_with(parent) => {
                    around(parent, home, &mut found);
                }
                _ if real.is_file() => {
                    found.insert(real);
                }
                _ => {}
            }
        }
    }
    found.extend(rustup_home());
    found.extend(colony().canonicalize());
    found
}

/// Open a directory of commands and, when it is a tool's `bin`, the tool. A tool whose
/// directory is `~/.<name>` keeps what it knows of you there too, so of that only what a `bin`
/// needs is opened, and of `~` and `~/.local` nothing.
fn around(dir: &Path, home: &Path, found: &mut BTreeSet<PathBuf>) {
    if home.starts_with(dir) {
        return;
    }
    found.insert(dir.to_path_buf());
    let Some(tool) = dir
        .parent()
        .filter(|_| dir.file_name().is_some_and(|n| n == "bin" || n == "sbin"))
    else {
        return;
    };
    if home.starts_with(tool) || tool == home.join(".local") {
        return;
    }
    if tool.parent() == Some(home) {
        found.extend(
            BESIDE_BIN
                .iter()
                .map(|b| tool.join(b))
                .filter(|p| p.is_dir()),
        );
    } else {
        found.insert(tool.to_path_buf());
    }
}

/// The processes `lsof -Fpn` says hold something below `root`.
fn holding(said: &str, root: &Path) -> BTreeSet<i32> {
    let mut found = BTreeSet::new();
    let mut pid = 0;
    for line in said.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().unwrap_or(0);
        } else if line
            .strip_prefix('n')
            .is_some_and(|name| Path::new(name).starts_with(root))
        {
            found.insert(pid);
        }
    }
    found
}

#[cfg(test)]
mod tests;
