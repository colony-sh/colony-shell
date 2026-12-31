//! The `factory` builtin.

use std::path::Path;

use colony_tuple::EventLog;

use serde_json::json;

use super::scout::{watch, REPO_UNWATCHED, SCOUT_REQUESTED, STAGED_MAX};
use super::{
    file, git, is_native, set_native, Filing, Item, Work, APPROVE, DROP, MERGE, RETRY, REVISE,
    START,
};
use crate::agents::{answer_ask, local_time};
use crate::builtins::BuiltinResult;
use crate::heartbeat::parse_duration;

const HELP: &str = "\
factory new <title> [--factory software|marketing|content] [--brief <file>]
                    [--in <dir>] [--base <branch>] [--image <image>]
                    [--allow-host <host>]...
                          file work against the repository you are in. Its image and hosts
                          are those of the last work filed there unless you name others.
                          software changes code, marketing writes a campaign, content writes
                          one piece; nothing is published or sent
factory list              everything on the line
factory show <n>          one piece of work: its question, its history, where to look
factory start <n>         plan work the scout staged
factory approve <n>       build its plan
factory merge <n>         merge it into its base branch
factory retry <n>         try again, when it is stuck
factory revise <n> <what> send it back to the planner with what should change
factory drop <n>          give it up; its branch stays
factory watch [<dir>] [--every <dur>] [--base <branch>] [--image <image>]
                    [--allow-host <host>]...
                          have the scout look through a repository's GitHub issues, failing
                          CI and TODOs, every day unless you say otherwise, and stage work
factory scout [<dir>]     have it look now
factory unwatch [<dir>]   stop it looking there
factory native [on|off]   run its agents and checks on this Mac, with the tools installed here,
                          instead of in containers. Each command is in a sandbox that can
                          write only to a copy of the project. Says which it is without a word";

/// `factory new|list|show|approve|merge|retry|revise|drop`. `actor` is who the log records.
pub fn builtin_factory(args: &[String], actor: &str, cwd: &Path) -> BuiltinResult {
    let sub = args.first().map_or("list", String::as_str);
    let rest = args.get(1..).unwrap_or_default();
    let outcome = EventLog::open_default()
        .map_err(|e| e.to_string())
        .and_then(|log| match sub {
            "new" => cmd_new(&log, rest, actor, cwd),
            "list" => cmd_list(&log),
            "show" => cmd_show(&log, rest),
            "watch" => cmd_watch(&log, rest, actor, cwd),
            "scout" => tell_scout(&log, rest, actor, cwd, SCOUT_REQUESTED),
            "unwatch" => tell_scout(&log, rest, actor, cwd, REPO_UNWATCHED),
            "native" => cmd_native(&log, rest, actor),
            START | APPROVE | MERGE | RETRY | REVISE | DROP => cmd_answer(&log, sub, rest, actor),
            "help" | "--help" | "-h" => {
                println!("{HELP}");
                Ok(())
            }
            other => Err(format!("unknown subcommand '{other}' (try: factory help)")),
        });
    match outcome {
        Ok(()) => BuiltinResult::Success(0),
        Err(e) => {
            eprintln!("factory {sub}: {e}");
            BuiltinResult::Failure(1)
        }
    }
}

fn cmd_new(log: &EventLog, args: &[String], actor: &str, cwd: &Path) -> Result<(), String> {
    let mut title: Vec<&str> = Vec::new();
    let mut filing = Filing::new(cwd, "");
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if !arg.starts_with("--") {
            title.push(arg);
            continue;
        }
        let value = it.next().ok_or_else(|| format!("{arg} needs a value"))?;
        match arg.as_str() {
            "--brief" => {
                filing.brief = std::fs::read_to_string(cwd.join(value))
                    .map_err(|e| format!("--brief {value}: {e}"))?;
            }
            "--factory" => filing.factory = value.parse()?,
            "--in" => filing.repo = cwd.join(value),
            "--base" => filing.base.clone_from(value),
            "--image" => filing.image.clone_from(value),
            "--allow-host" => filing.grants.push(value.clone()),
            other => return Err(format!("unknown option {other}")),
        }
    }
    filing.title = title.join(" ");
    let id = file(log, actor, filing)?;
    crate::events::ensure_daemon()?;
    let work = Work::from_log(log)?;
    let item = find(&work, &id.to_string())?;
    println!(
        "{}: filed, from the last commit on {}. The plan comes to you first.",
        item.address(),
        item.filing.base
    );
    Ok(())
}

fn cmd_watch(log: &EventLog, args: &[String], actor: &str, cwd: &Path) -> Result<(), String> {
    let mut filing = Filing::new(cwd, "");
    let mut every = 24 * 3600;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if !arg.starts_with("--") {
            filing.repo = cwd.join(arg);
            continue;
        }
        let value = it.next().ok_or_else(|| format!("{arg} needs a value"))?;
        match arg.as_str() {
            "--every" => {
                every = parse_duration(value)
                    .filter(|s| *s >= 60)
                    .ok_or_else(|| format!("bad duration '{value}' (use 30m, 6h, 1d)"))?;
            }
            "--base" => filing.base.clone_from(value),
            "--image" => filing.image.clone_from(value),
            "--allow-host" => filing.grants.push(value.clone()),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let watch = watch(log, actor, filing, every)?;
    crate::events::ensure_daemon()?;
    println!(
        "watching {} on {}. What the scout finds waits for you in factory list.",
        watch.filing.repo.display(),
        watch.filing.base
    );
    Ok(())
}

/// Append a one-repository event about a watched repository.
fn tell_scout(
    log: &EventLog,
    args: &[String],
    actor: &str,
    cwd: &Path,
    kind: &str,
) -> Result<(), String> {
    let dir = args
        .first()
        .map_or_else(|| cwd.to_path_buf(), |d| cwd.join(d));
    // A repository that is gone can still be unwatched by the path it had.
    let repo = git::top(&dir).unwrap_or(dir);
    let work = Work::from_log(log)?;
    if !work.watches.contains_key(&repo) {
        return Err(format!("{} is not watched (factory watch)", repo.display()));
    }
    if kind == SCOUT_REQUESTED && work.staged(&repo) >= STAGED_MAX {
        return Err(format!(
            "{STAGED_MAX} finds already wait for you there; start or drop some first"
        ));
    }
    log.append(actor, kind, None, None, json!({ "repo": repo }))
        .map_err(|e| e.to_string())?;
    crate::events::ensure_daemon()?;
    println!(
        "{}: {}",
        repo.display(),
        if kind == SCOUT_REQUESTED {
            "looking"
        } else {
            "no longer watched"
        }
    );
    Ok(())
}

fn cmd_native(log: &EventLog, args: &[String], actor: &str) -> Result<(), String> {
    let native = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => is_native(log)?,
        ["on"] => set_native(log, actor, true).map(|_| true)?,
        ["off"] => set_native(log, actor, false).map(|_| false)?,
        _ => return Err("usage: factory native [on|off]".to_string()),
    };
    println!(
        "The factory runs {}.{}",
        if native {
            "on this Mac, with the tools installed here"
        } else {
            "in containers"
        },
        if args.is_empty() {
            ""
        } else {
            " What is running now ends where it started."
        }
    );
    Ok(())
}

fn find<'a>(work: &'a Work, n: &str) -> Result<&'a Item, String> {
    n.parse()
        .ok()
        .and_then(|id| work.get(id))
        .ok_or_else(|| format!("no work '{n}' (see factory list)"))
}

fn cmd_list(log: &EventLog) -> Result<(), String> {
    let work = Work::from_log(log)?;
    for watch in work.watches.values() {
        let last = watch
            .last_ms
            .map_or_else(|| "not yet".to_string(), local_time);
        let said = if watch.active {
            "looking now"
        } else {
            &watch.said
        };
        println!("watching {}: {last} {said}", watch.filing.repo.display());
    }
    if work.iter().next().is_none() {
        println!("Nothing on the line. File work with: factory new <title>");
        return Ok(());
    }
    println!(
        "{:>4}  {:<10}  {:<26}  {:<9}  TITLE",
        "N", "STATE", "WITH", "FACTORY"
    );
    for item in work.iter() {
        let with = match (item.open_ask(), &item.active) {
            (Some(_), _) => "you",
            (None, Some(who)) => who,
            (None, None) => "-",
        };
        println!(
            "{:>4}  {:<10}  {with:<26}  {:<9}  {}",
            item.id,
            item.state.to_string(),
            item.filing.factory.name(),
            item.filing.title
        );
    }
    Ok(())
}

fn cmd_show(log: &EventLog, args: &[String]) -> Result<(), String> {
    let [n] = args else {
        return Err("usage: factory show <n>".to_string());
    };
    let work = Work::from_log(log)?;
    let item = find(&work, n)?;
    println!("{}  {}", item.address(), item.filing.title);
    println!(
        "{} into {} of {}",
        item.branch(),
        item.filing.base,
        item.filing.repo.display()
    );
    if let Some(ask) = item.open_ask() {
        println!("\n{}", ask.question);
        if ask.options.is_empty() {
            println!("  factory {REVISE} {n} <what>");
        }
        for option in &ask.options {
            let what = if option == REVISE { " <what>" } else { "" };
            println!("  factory {option} {n}{what}");
        }
    }
    println!();
    for step in &item.history {
        println!(
            "{}  {:<10}  {}",
            local_time(step.at),
            step.state.to_string(),
            step.why
        );
    }
    if item.plan.is_some() {
        println!("\ncolony open {}/plan", item.address());
    }
    if item.commit.is_some() {
        println!("colony open {}/diff", item.address());
    }
    Ok(())
}

fn cmd_answer(log: &EventLog, verb: &str, args: &[String], actor: &str) -> Result<(), String> {
    let (n, words) = args
        .split_first()
        .filter(|(_, words)| words.is_empty() == (verb != REVISE))
        .ok_or_else(|| {
            let what = if verb == REVISE { " <what>" } else { "" };
            format!("usage: factory {verb} <n>{what}")
        })?;
    let work = Work::from_log(log)?;
    let item = find(&work, n)?;
    let ask = item
        .open_ask()
        .ok_or_else(|| format!("{n} is at {}, not waiting on you", item.state))?;
    let answer = match verb {
        // The question "What should change?" takes the words as they are.
        REVISE if ask.options.is_empty() => words.join(" "),
        REVISE => format!("{REVISE}: {}", words.join(" ")),
        // Any text answers that question, so a stray `drop` must not.
        _ if ask.options.is_empty() => {
            return Err(format!(
                "{n} asks what should change: factory {REVISE} {n} <what>"
            ))
        }
        verb => verb.to_string(),
    };
    answer_ask(log, actor, &ask.address, &answer)?;
    crate::events::ensure_daemon()?;
    println!("{}: {verb}", item.address());
    Ok(())
}
