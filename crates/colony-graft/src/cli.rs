//! The `graft` builtin.

use std::path::Path;
use std::process::Command;

use crate::{carried, Error, Result, Source};

const HELP: &str = "\
graft about                    what this Colony carries, and what a copy may change
graft eject <dir>              write its source to a new git repository
graft check [<dir>] [--build]  compare a copy with what its maker shipped; with --build,
                               also build it and run its checks, on this machine
graft sign <dir> --version <v> --key <file>
                               for the maker: write and sign the list of a release's files";

/// Run `graft` with `args` from the folder `cwd`. Returns the exit status.
pub fn run(args: &[String], cwd: &Path) -> i32 {
    let sub = args.first().map_or("about", String::as_str);
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    let outcome = match sub {
        "about" => about(),
        "eject" => eject(&rest, cwd),
        "check" => check(&rest, cwd),
        "sign" => sign(&rest, cwd),
        "help" | "--help" | "-h" => {
            println!("{HELP}");
            Ok(())
        }
        other => Err(usage(format!("unknown subcommand '{other}'"))),
    };
    match outcome {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("graft {sub}: {e}");
            1
        }
    }
}

fn usage(why: impl std::fmt::Display) -> Error {
    Error::Malformed(format!("{why} (try: graft help)"))
}

fn list(lines: &[String]) {
    for line in lines {
        println!("  {line}");
    }
}

fn about() -> Result<()> {
    let source = carried()?;
    let (files, bytes) = source.size();
    let app = &source.manifest.app;
    println!(
        "{} {} carries its own source: {files} files, {:.1} MB",
        app.name,
        source.lock.version,
        bytes as f64 / 1e6
    );
    println!("{}", app.purpose);
    println!("commit:  {}", source.lock.commit);
    println!("licence: {}", app.licence);
    let signed = if source.is_signed()? {
        "signed by its maker"
    } else {
        "not signed: a build between releases"
    };
    println!("release: {signed}");
    println!("open:");
    list(&source.lock.open);
    println!("protected: {}", source.manifest.core.why.trim());
    Ok(())
}

fn eject(args: &[&str], cwd: &Path) -> Result<()> {
    let [dir] = args else {
        return Err(usage("name the folder to write to"));
    };
    if dir.starts_with('-') {
        return Err(usage(format!("unknown option {dir}")));
    }
    let source = carried()?;
    let to = cwd.join(dir);
    source.eject(&to)?;
    println!(
        "wrote {} files to {}, a new git repository, starting from {} {}",
        source.size().0,
        to.display(),
        source.lock.app,
        source.lock.version
    );
    println!("open:");
    list(&source.lock.open);
    println!("next: read GRAFT.md");
    Ok(())
}

fn check(args: &[&str], cwd: &Path) -> Result<()> {
    let mut dir = None;
    let mut build = false;
    for arg in args {
        match *arg {
            "--build" => build = true,
            other if other.starts_with('-') || dir.is_some() => {
                return Err(usage(format!("did not expect {other}")))
            }
            other => dir = Some(other),
        }
    }
    let dir = cwd.join(dir.unwrap_or("."));
    let source = carried()?;
    let checked = source.check(&dir)?;
    if !checked.core.is_empty() {
        println!("protected parts:");
        list(&checked.core);
        let n = checked.core.len();
        return Err(Error::Refused(format!(
            "{n} change{} outside the open parts",
            if n == 1 { "" } else { "s" }
        )));
    }
    if checked.open.is_empty() {
        println!("the same as {} {}", source.lock.app, checked.version);
    } else {
        println!("changes to {} {}:", source.lock.app, checked.version);
        list(&checked.open);
        println!("the protected parts are as shipped");
    }
    if build {
        run_checks(&source, &dir)?;
    }
    Ok(())
}

/// Build the copy in `dir` and run its checks, as this program's own manifest says to: the
/// copy's manifest is the same, or it would have been refused.
fn run_checks(source: &Source, dir: &Path) -> Result<()> {
    let build = &source.manifest.build;
    for command in std::iter::once(&build.command).chain(&build.checks) {
        println!("$ {command}");
        let failed = |said: String| Error::Command {
            command: command.clone(),
            said,
        };
        let status = Command::new("sh")
            .args(["-c", command])
            .current_dir(dir)
            .status()
            .map_err(|e| failed(e.to_string()))?;
        if !status.success() {
            return Err(failed(status.to_string()));
        }
    }
    println!("it builds, and its checks pass");
    Ok(())
}

fn sign(args: &[&str], cwd: &Path) -> Result<()> {
    let (mut dir, mut version, mut key) = (None, None, None);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let slot = match *arg {
            "--version" => &mut version,
            "--key" => &mut key,
            other if other.starts_with('-') => {
                return Err(usage(format!("unknown option {other}")))
            }
            other => {
                dir = Some(other);
                continue;
            }
        };
        *slot = Some(
            *it.next()
                .ok_or_else(|| usage(format!("{arg} needs a value")))?,
        );
    }
    let (Some(dir), Some(version), Some(key)) = (dir, version, key) else {
        return Err(usage("it needs a folder, --version and --key"));
    };
    let [lock, signature] = crate::sign(&cwd.join(dir), version, &cwd.join(key))?;
    println!("wrote {} and {}", lock.display(), signature.display());
    Ok(())
}
