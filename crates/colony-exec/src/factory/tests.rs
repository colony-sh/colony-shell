use std::process::Command;

use serde_json::Value;

use super::line::{builder_brief, read_plan, read_verdicts, request, station, with_claims};
use super::*;
use crate::agents::answer_ask;

pub(super) fn log() -> (tempfile::TempDir, EventLog) {
    let dir = tempfile::tempdir().unwrap();
    let log = EventLog::open(&dir.path().join("m.db")).unwrap();
    (dir, log)
}

fn sh(dir: &Path, script: &str) -> String {
    let out = Command::new("sh")
        .args(["-ec", script])
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{script}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub(super) fn repo(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir(&repo).unwrap();
    sh(
        &repo,
        "git init -q -b main; git config user.name t; git config user.email t@t; \
         echo one > a.txt; echo 'out/' > .gitignore; git add -A; git commit -qm one",
    );
    repo
}

fn emit(log: &EventLog, about: &Address, kind: &str, data: Value) {
    log.append("daemon", kind, Some(about), None, data).unwrap();
}

fn moved(log: &EventLog, data: Value) {
    emit(log, &work_address(1), WORK_MOVED, data);
}

fn ask(log: &EventLog, n: u64, options: &[&str]) -> String {
    ask_on(log, 1, n, options)
}

pub(super) fn ask_on(log: &EventLog, id: u64, n: u64, options: &[&str]) -> String {
    let address = format!("colony://local/data/work/{id}/ask/{n}");
    let report = json!({
        "headline": "h", "status": "needs_you", "body": "b", "evidence": [], "view": "reports",
        "asks": [{ "address": address, "question": "q", "options": options }],
    });
    emit(log, &work_address(id), REPORT_POSTED, report);
    address
}

fn item(log: &EventLog) -> Item {
    Work::from_log(log).unwrap().get(1).unwrap().clone()
}

#[test]
fn work_is_the_fold_of_its_events() {
    let (dir, log) = log();
    let repo = repo(dir.path());
    assert_eq!(
        file(&log, "me", Filing::new(&repo, " Add\n a flag ")).unwrap(),
        1
    );
    let it = item(&log);
    assert_eq!(
        (it.state, it.filing.title.as_str()),
        (State::Plan, "Add a flag")
    );
    assert_eq!(it.filing.base, "main");

    emit(
        &log,
        &work_address(1),
        WORK_STARTED,
        json!({"state": "plan", "agent": "factory-planner"}),
    );
    assert_eq!(item(&log).active.as_deref(), Some("factory-planner"));
    // Its run is the work's. One of an agent that is not on it is not.
    let run = crate::agents::run_address("factory-planner", 7);
    let other = crate::agents::run_address("lead-miner", 7);
    emit(&log, &run, HEARTBEAT_FIRED, json!({"beat": 7}));
    emit(&log, &other, HEARTBEAT_FIRED, json!({"beat": 7}));
    assert_eq!(item(&log).runs[0].ended, None);
    let answer = json!({"outcome": "acted", "tokens": 9});
    emit(&log, &run, HEARTBEAT_ANSWERED, answer);
    let runs = item(&log).runs;
    assert_eq!((runs.len(), runs[0].tokens), (1, 9));
    assert_eq!(
        (&runs[0].address, runs[0].state),
        (&run.to_string(), State::Plan)
    );
    assert!(runs[0].ended.is_some());
    moved(
        &log,
        json!({"from": "plan", "to": "plan", "why": "w", "failed": true, "feedback": "f"}),
    );
    let it = item(&log);
    assert_eq!((it.fails, it.feedback.as_str(), it.active), (1, "f", None));

    moved(
        &log,
        json!({"from": "plan", "to": "plan_gate", "why": "planned"}),
    );
    // A move from a state it is not in changes nothing.
    moved(
        &log,
        json!({"from": "plan", "to": "merged", "why": "stale"}),
    );
    let it = item(&log);
    assert_eq!(
        (it.state, it.feedback.as_str(), it.fails),
        (State::PlanGate, "", 1)
    );

    ask(&log, 1, &["approve", "revise", "drop"]);
    moved(
        &log,
        json!({"from": "plan_gate", "to": "build", "why": "approved"}),
    );
    let it = item(&log);
    assert_eq!((it.state, it.fails, it.ask), (State::Build, 0, None));

    // Stuck keeps the feedback for a retry, and where the retry goes.
    moved(
        &log,
        json!({"from": "build", "to": "stuck", "why": "w", "failed": true, "feedback": "x", "then": "build"}),
    );
    moved(
        &log,
        json!({"from": "stuck", "to": "build", "why": "retry"}),
    );
    let it = item(&log);
    assert_eq!((it.feedback.as_str(), it.fails), ("x", 0));
}

#[test]
fn a_gate_takes_one_of_its_answers_once() {
    let (dir, log) = log();
    let repo = repo(dir.path());
    file(&log, "me", Filing::new(&repo, "t")).unwrap();
    moved(
        &log,
        json!({"from": "plan", "to": "plan_gate", "why": "planned"}),
    );
    let first = ask(&log, 1, &["approve", "revise", "drop"]);
    assert!(answer_ask(&log, "me", &first, "merge")
        .unwrap_err()
        .contains("approve"));
    answer_ask(&log, "me", &first, "Revise: use TOML ").unwrap();
    assert_eq!(item(&log).answer.as_deref(), Some("revise: use TOML"));
    assert!(answer_ask(&log, "me", &first, "approve")
        .unwrap_err()
        .contains("already"));

    let second = ask(&log, 2, &[]);
    assert!(answer_ask(&log, "me", &first, "approve")
        .unwrap_err()
        .contains("no open ask"));
    answer_ask(&log, "me", &second, "anything").unwrap();
    // The feed has both questions with their answers.
    let feed = crate::viewport::read_feed(&log).unwrap();
    assert!(feed.needs_you.is_empty());
    assert_eq!(feed.feed[0].asks[0].answer.as_deref(), Some("anything"));
    assert_eq!(
        (feed.feed[0].agent.as_str(), feed.feed[0].run),
        ("factory", 1)
    );
}

#[test]
fn a_dismissed_gate_stays_where_it_is_and_still_takes_an_answer() {
    let (dir, log) = log();
    let repo = repo(dir.path());
    file(&log, "me", Filing::new(&repo, "t")).unwrap();
    moved(
        &log,
        json!({"from": "plan", "to": "plan_gate", "why": "planned"}),
    );
    let gate = ask(&log, 1, &["approve", "revise", "drop"]);
    crate::agents::dismiss(&log, "me", &gate).unwrap();
    let it = item(&log);
    assert_eq!((it.state, it.answer.as_deref()), (State::PlanGate, None));
    assert!(it.dismissed.is_some() && it.open_ask().is_some());
    let needs_you = || crate::viewport::read_feed(&log).unwrap().needs_you.len();
    assert_eq!(needs_you(), 0);

    answer_ask(&log, "me", &gate, "approve").unwrap();
    assert_eq!(item(&log).answer.as_deref(), Some("approve"));

    // The next question is news.
    ask(&log, 2, &["merge", "revise", "drop"]);
    assert!(item(&log).dismissed.is_none());
    assert_eq!(needs_you(), 1);
}

#[test]
fn filing_checks_the_repository_and_carries_its_image_and_hosts() {
    let (dir, log) = log();
    let repo = repo(dir.path());
    let filing = |f: fn(&mut Filing)| {
        let mut filing = Filing::new(&repo, "t");
        f(&mut filing);
        file(&log, "me", filing)
    };
    assert!(filing(|f| f.title.clear()).unwrap_err().contains("empty"));
    assert!(filing(|f| f.base = "nope".into())
        .unwrap_err()
        .contains("no branch nope"));
    assert!(filing(|f| f.grants = vec!["bad host".into()])
        .unwrap_err()
        .contains("bad host"));
    assert!(file(&log, "me", Filing::new(dir.path(), "t")).is_err());

    let of = |id| {
        Work::from_log(&log)
            .unwrap()
            .get(id)
            .unwrap()
            .filing
            .clone()
    };
    filing(|f| {
        f.image = "node:1".into();
        f.grants = vec!["registry.npmjs.org".into()];
    })
    .unwrap();
    assert_eq!(filing(|_| ()).unwrap(), 2);
    assert_eq!((of(2).image.as_str(), of(2).grants.len()), ("node:1", 1));
    filing(|f| f.image = "rust:1".into()).unwrap();
    assert_eq!((of(3).image.as_str(), of(3).grants.len()), ("rust:1", 0));
}

#[test]
fn a_plan_needs_a_spec_checks_and_three_scenarios() {
    let f = |s: &str| Some(s.to_string());
    let scenarios = "intro\n## One\ndo a\nsee b\n## Two\nx\n## Three\ny\n";
    let plan = read_plan(&[
        f("# Spec\n"),
        f("# lint\nmake test\n\n make lint \n"),
        f(scenarios),
    ])
    .unwrap();
    assert_eq!(plan.checks, ["make test", "make lint"]);
    assert_eq!(
        plan.scenarios,
        ["## One\ndo a\nsee b", "## Two\nx", "## Three\ny"]
    );
    for (files, want) in [
        ([None, f("a"), f(scenarios)], "spec.md is missing"),
        ([f("s"), f("# none"), f(scenarios)], "has 0"),
        ([f("s"), f("a"), f("## One\n## Two")], "has 2"),
    ] {
        assert!(read_plan(&files).unwrap_err().contains(want), "{want}");
    }
}

#[test]
fn a_scenario_without_a_verdict_voids_the_run() {
    let text = "I will report SCENARIO 1: PASS or FAIL\n\
                SCENARIO 1: PASS - at first\n\
                - **SCENARIO 1: FAIL - `--to-c` printed nothing**\n\
                scenario 2: pass \u{2014} fine\n\
                SCENARIO 9: PASS - no such one\n";
    assert_eq!(
        read_verdicts(text, 2).unwrap(),
        [
            (false, "`--to-c` printed nothing".to_string()),
            (true, "\u{2014} fine".to_string())
        ]
    );
    assert!(read_verdicts(text, 3).unwrap_err().contains("scenario 3"));
    assert!(read_verdicts("all good", 1).is_err());
}

#[test]
fn the_builder_is_not_told_the_scenarios() {
    let (dir, log) = log();
    let repo = repo(dir.path());
    file(&log, "me", Filing::new(&repo, "t")).unwrap();
    let plan = Plan {
        spec: "the spec".into(),
        checks: vec!["make test".into()],
        scenarios: vec!["## Sealed\nsecret steps".into()],
    };
    let brief = builder_brief(&item(&log), &plan);
    assert!(brief.contains("the spec") && brief.contains("make test"));
    assert!(!brief.contains("secret steps") && !brief.to_lowercase().contains("scenario"));
    assert!(!include_str!("builder.md")
        .to_lowercase()
        .contains("scenario"));
}

#[test]
fn each_factory_has_its_own_stations_and_software_is_logged_as_before() {
    let (dir, log) = log();
    let repo = repo(dir.path());
    file(&log, "me", Filing::new(&repo, "t")).unwrap();
    let marketing = Filing {
        factory: "marketing".parse().unwrap(),
        ..Filing::new(&repo, "t")
    };
    file(&log, "me", marketing).unwrap();
    assert!("sales".parse::<Factory>().unwrap_err().contains("content"));

    let filed = log.after(0, 10).unwrap();
    assert!(filed[0].data.get("factory").is_none());
    assert_eq!(filed[1].data["factory"], "marketing");
    let work = Work::from_log(&log).unwrap();
    let of = |id| work.get(id).unwrap().filing.factory;
    assert_eq!((of(1), of(2)), (Factory::Software, Factory::Marketing));

    let mut names = std::collections::HashSet::new();
    for factory in Factory::ALL {
        for state in [State::Plan, State::Build, State::Verify] {
            assert!(names.insert(station(factory, state).unwrap().agent));
        }
        assert!(station(factory, State::Merge).is_none());
    }
    assert!(!include_str!("writer.md")
        .to_lowercase()
        .contains("scenario"));
}

#[test]
fn a_plan_for_writing_always_has_its_claims_looked_up() {
    let plan = Plan {
        spec: "s".into(),
        checks: vec!["c".into()],
        scenarios: vec!["## One".into(), "## every claim holds\nnot really".into()],
    };
    assert_eq!(with_claims(Factory::Software, plan.clone()), plan);
    // Planned again from what it was, it still has the one, in the daemon's words.
    let once = with_claims(Factory::Content, plan);
    assert_eq!(once.scenarios.len(), 2);
    assert!(once.scenarios[1].contains("Look up each one"));
    assert_eq!(with_claims(Factory::Content, once.clone()), once);
}

#[test]
fn what_you_ask_to_change_is_part_of_the_request() {
    let (dir, log) = log();
    let repo = repo(dir.path());
    file(&log, "me", Filing::new(&repo, "t")).unwrap();
    let failed =
        json!({"from": "plan", "to": "plan", "why": "w", "failed": true, "feedback": "not yours"});
    moved(&log, failed);
    for (to, words) in [
        ("plan_gate", "The price is 9"),
        ("merge_gate", "Name the button"),
    ] {
        moved(&log, json!({"from": "plan", "to": to, "why": "w"}));
        moved(
            &log,
            json!({"from": to, "to": "plan", "why": "w", "feedback": words}),
        );
    }
    let asked = request(&item(&log));
    assert!(asked.contains("The price is 9") && asked.contains("Name the button"));
    assert!(!asked.contains("not yours"));
}

/// A patch as a station's container makes it.
fn patch(work: &Path, change: &str) -> Vec<u8> {
    sh(work, "rm -rf ../base.git; G='git --git-dir=../base.git --work-tree=.'; $G init -q; $G add -A -f; $G -c user.name=c -c user.email=c@c commit -qm base");
    sh(work, change);
    Command::new("sh")
        .args(["-ec", "G='git --git-dir=../base.git --work-tree=.'; $G add -A; $G diff --cached --binary --no-renames HEAD"])
        .current_dir(work)
        .output()
        .unwrap()
        .stdout
}

#[test]
fn a_patch_is_committed_on_a_branch_and_merged_by_fast_forward() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    // Hooks never run: this one would refuse every commit.
    sh(&repo, "printf '#!/bin/sh\\nexit 1\\n' > .git/hooks/pre-commit; chmod +x .git/hooks/pre-commit; mkdir .factory; echo old > .factory/scenarios.md; git add -A; git commit -qnm two");
    let tree = git::Tree::new(&repo, dir.path().join("tree"), "factory/1".into());
    tree.open("main", false).unwrap();
    assert!(!tree.ahead_of("main").unwrap());

    let work = dir.path().join("work");
    git::export(&tree.dir, &tree.head().unwrap(), &work).unwrap();
    assert!(
        work.join("a.txt").exists()
            && !work.join(".factory").exists()
            && !work.join(".git").exists()
    );
    let change = patch(
        &work,
        "printf 'a\\0b' > bin; mkdir -p d out; echo x > 'd/new file'; echo junk > out/x; rm a.txt",
    );
    assert_eq!(tree.leftover("main"), None);
    tree.commit_patch(&change, "change").unwrap();
    assert_eq!(tree.leftover("main"), tree.head().ok());
    assert!(!tree.landed("main"));
    assert_eq!(
        sh(&tree.dir, "git show --name-status --format= HEAD"),
        "D\ta.txt\nA\tbin\nA\td/new file"
    );
    assert_eq!(std::fs::read(tree.dir.join("bin")).unwrap(), b"a\0b");

    // Nothing in the repository changed yet; uncommitted work in the way stops the merge.
    assert!(repo.join("a.txt").exists());
    std::fs::write(repo.join("bin"), "mine").unwrap();
    assert!(tree.fast_forward("main").unwrap_err().contains("bin"));
    assert_eq!(std::fs::read(repo.join("bin")).unwrap(), b"mine");
    std::fs::remove_file(repo.join("bin")).unwrap();
    tree.fast_forward("main").unwrap();
    assert!(tree.landed("main"));
    assert!(!repo.join("a.txt").exists());
    tree.remove(true);
    assert_eq!(
        sh(
            &repo,
            "git branch --format='%(refname:short)'; git status --porcelain"
        ),
        "main"
    );
}

#[test]
fn a_patch_may_not_touch_git_or_the_factory_or_leave_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let tree = git::Tree::new(&repo, dir.path().join("tree"), "factory/1".into());
    tree.open("main", false).unwrap();
    let head = tree.head().unwrap();
    for path in [
        ".git/hooks/x",
        ".GIT/config",
        ".factory/checks",
        ".Factory/checks",
        "../out",
        "/tmp/colony-out",
    ] {
        let patch = format!(
            "diff --git a/{path} b/{path}\nnew file mode 100755\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n+x\n"
        );
        assert!(tree.commit_patch(patch.as_bytes(), "m").is_err(), "{path}");
        assert_eq!(sh(&tree.dir, "git status --porcelain"), "", "{path}");
    }
    assert_eq!(tree.head().unwrap(), head);
    // Nor write through a link out of the tree.
    let link = "diff --git a/l b/l\nnew file mode 120000\n--- /dev/null\n+++ b/l\n@@ -0,0 +1 @@\n+..\n\\ No newline at end of file\n\
                diff --git a/l/out b/l/out\nnew file mode 100644\n--- /dev/null\n+++ b/l/out\n@@ -0,0 +1 @@\n+x\n";
    assert!(tree.commit_patch(link.as_bytes(), "m").is_err());
    assert!(!dir.path().join("out").exists());
}

#[test]
fn a_conflict_with_base_is_left_for_the_builder() {
    let dir = tempfile::tempdir().unwrap();
    let repo = repo(dir.path());
    let tree = git::Tree::new(&repo, dir.path().join("tree"), "factory/1".into());
    tree.open("main", false).unwrap();
    let work = dir.path().join("work");
    git::export(&tree.dir, &tree.head().unwrap(), &work).unwrap();
    tree.commit_patch(&patch(&work, "echo theirs > a.txt"), "m")
        .unwrap();
    sh(&repo, "echo mine > a.txt; git commit -qam mine");
    assert!(tree.behind("main").unwrap());
    assert_eq!(tree.merge_base("main").unwrap(), ["a.txt"]);
    assert!(!tree.behind("main").unwrap());
    assert!(!tree.conflict_markers("main").is_empty());
    git::export(&tree.dir, &tree.head().unwrap(), &work).unwrap();
    tree.commit_patch(&patch(&work, "echo both > a.txt"), "m")
        .unwrap();
    assert!(tree.conflict_markers("main").is_empty());
    tree.fast_forward("main").unwrap();
    assert_eq!(
        std::fs::read_to_string(repo.join("a.txt")).unwrap(),
        "both\n"
    );

    // A branch this line did not make is not taken over.
    let other = git::Tree::new(&repo, dir.path().join("other"), "main".into());
    assert!(other
        .open("main", false)
        .unwrap_err()
        .contains("already exists"));
}
