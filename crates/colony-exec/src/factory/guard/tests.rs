use super::*;
use crate::factory::tests::{log, patch, sh};
use crate::factory::{file, git, Factory, Filing, Work};

const MANIFEST: &str = r#"
[app]
name = "tock"
purpose = "a time log"
licence = "MIT"
[build]
toolchain = "sh"
command = "true"
checks = ["sh core.sh"]
[open]
paths = ["app/", "changes/"]
[core]
why = "the rest"
[permissions]
note = "all of yours"
"#;

/// A copy of an app, with work 1 filed on it and its worktree open.
struct Bench {
    dir: tempfile::TempDir,
    source: Source,
    item: Item,
    tree: Tree,
}

impl Bench {
    fn new(factory: Factory) -> Self {
        let (dir, log) = log();
        let maker = dir.path().join("maker");
        std::fs::create_dir_all(maker.join("app")).unwrap();
        std::fs::write(maker.join("GRAFT.toml"), MANIFEST).unwrap();
        sh(
            &maker,
            "echo core > core.sh; echo day > app/day.sh; echo week > app/week.sh; \
             git init -q -b main; git add -A; git -c user.name=t -c user.email=t@t commit -qm one",
        );
        let packed = colony_graft::pack(&maker, "1.2.3").unwrap();
        let source = Source::read(&packed.archive).unwrap();
        let repo = dir.path().join("copy");
        source.eject(&repo).unwrap();
        sh(&repo, "git config user.name t; git config user.email t@t");
        let filing = Filing {
            factory,
            ..Filing::new(&repo, "Show the month, too!")
        };
        file(&log, "me", filing).unwrap();
        let mut item = Work::from_log(&log).unwrap().get(1).unwrap().clone();
        item.plan = Some(Plan {
            spec: "People ask for months.".into(),
            checks: vec!["sh app/month.sh".into()],
            scenarios: vec!["## Sealed".into()],
        });
        let repo = item.filing.repo.clone();
        let mut tree = Tree::new(&repo, dir.path().join("tree"), item.branch());
        tree.open("main", false).unwrap();
        tree.guard = Guard::with(Ok(source.clone()), &item, &tree.dir).unwrap();
        Self {
            dir,
            source,
            item,
            tree,
        }
    }

    fn guard(&self) -> &Guard {
        self.tree.guard.as_ref().unwrap()
    }

    fn change(&self, script: &str) -> Result<(), String> {
        let work = self.dir.path().join("work");
        git::export(&self.tree.dir, &self.tree.head().unwrap(), &work).unwrap();
        self.tree.commit_patch(&patch(&work, script), "change")
    }
}

const COPIED: &str = "mkdir -p changes/show-the-month-too-1; \
    echo app/week.sh > changes/show-the-month-too-1/copied";

#[test]
fn a_change_to_an_open_part_is_saved_with_its_reason_checks_and_what_it_copied() {
    let bench = Bench::new(Factory::Software);
    let build = format!("{COPIED}; echo month > app/month.sh; rm app/day.sh");
    bench.change(&build).unwrap();
    let read = |name: &str| {
        let folder = bench.tree.dir.join("changes/show-the-month-too-1");
        std::fs::read_to_string(folder.join(name)).unwrap()
    };
    assert_eq!(
        read("reason.md"),
        "# Show the month, too!\n\nPeople ask for months.\n"
    );
    let saved: toml::Value = toml::from_str(&read("change.toml")).unwrap();
    assert_eq!(saved["based_on"].as_str(), Some("1.2.3"));
    assert_eq!(saved["checks"][0].as_str(), Some("sh app/month.sh"));
    assert_eq!(
        saved["files"].as_array().unwrap(),
        &["app/day.sh", "app/month.sh"].map(toml::Value::from)
    );
    assert_eq!(sh(&bench.tree.dir, "git status --porcelain"), "");
    let head = bench.tree.head().unwrap();
    assert_eq!(bench.guard().refuses(&bench.tree.dir, &head), None);
    let note = bench.guard().note(&bench.tree);
    assert!(note.contains("tock 1.2.3") && note.contains("copied code from app/week.sh"));

    // A second attempt names all the files of the change, and cannot rewrite its record.
    bench
        .change("echo y > app/year.sh; echo x > changes/show-the-month-too-1/change.toml")
        .unwrap();
    assert!(read("change.toml").contains("app/month.sh") && read("change.toml").contains("year"));
}

#[test]
fn a_change_to_anything_else_is_refused_and_leaves_nothing() {
    let bench = Bench::new(Factory::Software);
    let head = bench.tree.head().unwrap();
    for (script, want) in [
        ("echo x >> core.sh", "core.sh was changed"),
        ("echo x > new.sh", "new.sh is new"),
        (
            "sed -i.b s/app/./ GRAFT.toml; rm *.b",
            "GRAFT.toml was changed",
        ),
        ("echo >> GRAFT.lock", "GRAFT.lock is neither"),
        ("rm GRAFT.lock", "GRAFT.lock is not there"),
        ("ln -s ../core.sh app/link", "app/link is a link"),
        ("chmod +x core.sh", "core.sh was changed"),
        (
            "mkdir -p changes/other-9; echo x > changes/other-9/copied",
            "belongs to another change",
        ),
    ] {
        let why = bench.change(&format!("{COPIED}; {script}")).unwrap_err();
        assert!(why.contains(want), "{script}: {why}");
        assert_eq!(
            sh(&bench.tree.dir, "git status --porcelain"),
            "",
            "{script}"
        );
    }
    // Nor is what is saved written through a link.
    let out = "mkdir ../out; mkdir changes; ln -s ../../out changes/show-the-month-too-1";
    assert!(bench.change(out).unwrap_err().contains("is a link"));
    assert_eq!(
        std::fs::read_dir(bench.dir.path().join("out"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(bench.tree.head().unwrap(), head);
}

#[test]
fn a_builder_has_to_say_what_it_copied() {
    let bench = Bench::new(Factory::Software);
    let why = bench.change("echo x > app/x.sh").unwrap_err();
    assert!(why.contains("changes/show-the-month-too-1/copied is missing"));
    let all = |_: &str| true;
    assert_eq!(sources("None\n", all).unwrap(), [""; 0]);
    assert_eq!(
        sources("# from\n./a.rs\n\n b.rs \n", all).unwrap(),
        ["a.rs", "b.rs"]
    );
    assert!(sources("\n", all).unwrap_err().contains("says nothing"));
    assert!(sources("a.rs\nnone", |p| p == "a.rs")
        .unwrap_err()
        .contains("no file none"));
    // Text has nothing to copy a fix into, and is kept to the open parts all the same.
    let bench = Bench::new(Factory::Content);
    bench.change("echo x > app/x.md").unwrap();
    assert!(!bench.tree.dir.join("changes").exists());
    assert!(bench.change("echo x > x.md").is_err());
}

#[test]
fn what_got_on_the_branch_another_way_is_refused_before_it_lands() {
    let bench = Bench::new(Factory::Software);
    sh(
        &bench.tree.dir,
        "echo x >> core.sh; git -c user.name=t -c user.email=t@t commit -qam mine",
    );
    let head = bench.tree.head().unwrap();
    let why = bench.guard().refuses(&bench.tree.dir, &head).unwrap();
    assert!(why.contains("core.sh was changed") && why.contains("- app/"));
}

#[test]
fn a_copy_that_cannot_be_judged_takes_no_change_and_other_projects_are_left_alone() {
    let bench = Bench::new(Factory::Software);
    let repo = &bench.item.filing.repo;
    let guard = |source| Guard::with(source, &bench.item, repo);
    let none = guard(Err("this Colony carries no source".into()));
    assert!(none.unwrap_err().contains("carries no source"));
    sh(repo, "echo x >> core.sh; git commit -qam mine");
    let why = guard(Ok(bench.source.clone())).unwrap_err();
    assert!(why.contains("core.sh was changed") && why.contains("main cannot be judged"));
    sh(repo, "git rm -q GRAFT.lock; git commit -qm out");
    assert!(guard(Err("no matter".into())).unwrap().is_none());
}

#[test]
fn the_plan_has_the_makers_checks_once_and_the_stations_know_the_open_parts() {
    let bench = Bench::new(Factory::Software);
    let plan = bench.item.plan.clone().unwrap();
    let once = bench.guard().with_checks(plan);
    assert_eq!(once.checks, ["sh core.sh", "sh app/month.sh"]);
    assert_eq!(bench.guard().with_checks(once.clone()), once);
    let (planner, builder) = (bench.guard().planner_brief(), bench.guard().builder_brief());
    assert!(planner.contains("- app/") && planner.contains("sh core.sh"));
    assert!(builder.contains("- app/") && builder.contains("changes/show-the-month-too-1/copied"));
    assert!(!builder.to_lowercase().contains("scenario"));
}

#[test]
fn a_change_has_a_plain_name() {
    assert_eq!(name("  Zoë's ../ prompt", 7), "zo-s-prompt-7");
    assert_eq!(name("¿?", 7), "change-7");
    assert!(name(&"long ".repeat(30), 7).len() < 45);
}
