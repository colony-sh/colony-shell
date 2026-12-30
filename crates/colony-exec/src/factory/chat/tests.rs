use super::super::tests::{ask_on, log, repo};
use super::super::{work_address, WORK_FILED, WORK_MOVED};
use super::*;

/// Work 1 staged, 2 at the plan gate, 3 stuck, each with its question open.
fn line(log: &EventLog, repo: &Path) {
    for (id, state) in [(1, "staged"), (2, "plan_gate"), (3, "stuck")] {
        let about = work_address(id);
        let mut data =
            json!({ "title": format!("t{id}"), "repo": repo, "base": "main", "image": "i" });
        if state == "staged" {
            data["source"] = json!("issue#1");
        }
        log.append("ade", WORK_FILED, Some(&about), None, data)
            .unwrap();
        if state != "staged" {
            let data =
                json!({ "from": "plan", "to": state, "why": "w", "failed": state == "stuck" });
            log.append("daemon", WORK_MOVED, Some(&about), None, data)
                .unwrap();
        }
        ask_on(log, id, 1, &[START, "approve", RETRY, REVISE, DROP]);
    }
}

fn reply(value: Value) -> Reply {
    serde_json::from_value(value).unwrap()
}

#[test]
fn a_message_waits_until_an_answer_that_covers_it() {
    let (_dir, log) = log();
    let waiting = || Work::from_log(&log).unwrap().chat.waiting();
    assert_eq!(waiting(), None);
    let first = say(&log, "ade", " hi ", None).unwrap();
    let second = say(&log, "ade", "and?", None).unwrap();
    assert_eq!(waiting(), Some(second));
    post(&log, first, Said::default()).unwrap();
    assert_eq!(waiting(), Some(second));
    failed(&log, second, "no").unwrap();
    assert_eq!(waiting(), None);
    assert!(say(&log, "ade", "  ", None).is_err());
}

#[test]
fn it_stages_for_the_factory_it_names() {
    let (dir, log) = log();
    let repo = repo(dir.path()).canonicalize().unwrap();
    line(&log, &repo);
    let said = accept(
        &log,
        reply(json!({
            "say": "ok",
            "stage": [
                { "title": "Launch it", "repo": "repo", "factory": "marketing", "start": true },
                { "title": "Sell it", "repo": "repo", "factory": "sales" },
            ],
        })),
        7,
    )
    .unwrap();
    assert_eq!(said.staged, [4]);
    assert!(
        said.notes[0].contains("no factory 'sales'"),
        "{:?}",
        said.notes
    );
    let detail = said.actions[0].detail.as_deref().unwrap();
    assert!(
        detail.starts_with("For the marketing factory. In repo."),
        "{detail}"
    );
    let work = Work::from_log(&log).unwrap();
    assert_eq!(work.get(4).unwrap().filing.factory.name(), "marketing");
    assert!(brief(&work, 7).contains("\"Launch it\" in repo (marketing): staged"));
    let rows = query(
        &log,
        None,
        None,
        &["SELECT factory, COUNT(*) FROM work GROUP BY 1".into()],
    );
    assert_eq!(
        rows.unwrap()["results"][0]["rows"],
        json!([["marketing", 1], ["software", 3]])
    );
}

#[test]
fn it_stages_on_its_own_and_the_rest_waits_for_a_yes() {
    let (dir, log) = log();
    let repo = repo(dir.path()).canonicalize().unwrap();
    line(&log, &repo);
    let said = accept(
        &log,
        reply(json!({
            "say": "ok",
            "stage": [{ "title": "New", "brief": "x".repeat(1010), "repo": "repo", "start": true }, { "title": "Else", "repo": "/etc" }],
            "do": [
                { "do": "start", "work": 1 }, { "do": "start", "work": 2 }, { "do": "drop", "work": 2 },
                { "do": "revise", "work": 2, "what": "x" }, { "do": "approve", "work": 2 },
                { "do": "retry", "work": 3 }, { "do": "scout", "repo": "repo" },
                { "do": "order", "work": [3, 1] }, { "do": "direct", "text": "Only bugs" },
            ],
            "show": [2, 99],
        })),
        7,
    )
    .unwrap();
    assert_eq!(said.staged, [4]);
    assert_eq!(said.show, [2]);
    let texts: Vec<&str> = said.actions.iter().map(|a| a.text.as_str()).collect();
    // Nothing about work 2: its question is only yours.
    assert_eq!(
        texts,
        [
            "Start #4 New",
            "Start #1 t1",
            "Try #3 t3 again",
            "Do first: #3 t3, then #1 t1",
            "Standing direction: Only bugs"
        ]
    );
    // What starting it hands on is there to read, and says when it is cut.
    let detail = said.actions[0].detail.as_deref().unwrap();
    assert!(
        detail.starts_with("In repo. The container reaches no hosts. Brief: xxx"),
        "{detail}"
    );
    assert!(
        detail.ends_with("… and 10 more characters, in its details"),
        "{detail}"
    );
    assert!(said.actions[2].detail.is_none());
    assert_eq!(said.notes.len(), 6, "{:?}", said.notes);

    post(&log, 7, said).unwrap();
    let work = Work::from_log(&log).unwrap();
    assert_eq!(work.get(4).unwrap().state, State::Staged);
    assert!(work.iter().all(|i| i.answer.is_none()));
    let id = work.chat.messages.last().unwrap().id;
    let results = decide(&log, "ade", id, true).unwrap();
    // The line has not asked about work 4 yet, so that one is refused and says so.
    assert_eq!(
        results[0],
        "Not done: Start #4 New. #4 is not waiting on you"
    );
    assert!(
        results[1..].iter().all(|r| r.starts_with("Done: ")),
        "{results:?}"
    );
    assert!(decide(&log, "ade", id, true).is_err());

    let work = Work::from_log(&log).unwrap();
    assert_eq!(work.get(1).unwrap().answer.as_deref(), Some(START));
    assert_eq!(work.get(2).unwrap().answer, None);
    assert_eq!(work.get(3).unwrap().answer.as_deref(), Some(RETRY));
    let queue: Vec<u64> = work.queue().iter().map(|i| i.id).collect();
    assert_eq!(queue, [3, 1, 2, 4]);
    assert!(work.standing(&repo).contains("- Only bugs"));
    end_direction(&log, "ade", work.chat.directions[0].id).unwrap();
    assert_eq!(Work::from_log(&log).unwrap().standing(&repo), "");
}

#[test]
fn a_no_does_nothing() {
    let (dir, log) = log();
    line(&log, &repo(dir.path()));
    let said = accept(
        &log,
        reply(json!({ "say": "", "do": [{ "do": "drop", "work": 1 }] })),
        1,
    );
    post(&log, 1, said.unwrap()).unwrap();
    let id = Work::from_log(&log).unwrap().chat.messages[0].id;
    assert!(decide(&log, "ade", id, false).unwrap().is_empty());
    assert_eq!(Work::from_log(&log).unwrap().get(1).unwrap().answer, None);
    assert!(decide(&log, "ade", id, true).is_err());
}

#[test]
fn a_dashboard_only_reads_the_facts() {
    let (dir, log) = log();
    line(&log, &repo(dir.path()));
    let outside = dir.path().join("outside.db");
    let ask = |repo: Option<&str>, sql: &str| {
        query(&log, repo, None, &[sql.to_string()]).unwrap()["results"][0].clone()
    };
    let by_state = ask(
        None,
        "SELECT state, COUNT(*) FROM work GROUP BY 1 ORDER BY 1",
    );
    assert_eq!(
        by_state["rows"],
        json!([["plan_gate", 1], ["staged", 1], ["stuck", 1]])
    );
    assert_eq!(
        ask(Some("repo"), "SELECT COUNT(*) FROM work")["rows"],
        json!([[3]])
    );
    assert_eq!(
        ask(Some("other"), "SELECT COUNT(*) FROM work")["rows"],
        json!([[0]])
    );
    assert_eq!(
        ask(None, "SELECT SUM(failed) FROM steps")["rows"],
        json!([[1]])
    );
    for bad in [
        "DROP TABLE work".to_string(),
        "DELETE FROM work".to_string(),
        "PRAGMA database_list".to_string(),
        format!("ATTACH '{}' AS o", outside.display()),
        "SELECT * FROM sqlite_master; DROP TABLE work".to_string(),
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 90) \
         SELECT printf('%.*c', 60000, 'x') FROM n"
            .to_string(),
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT MAX(i) FROM n"
            .to_string(),
    ] {
        let result = ask(None, &bad);
        // Of two statements in one, only the first is ever run.
        assert!(
            result["error"].is_string() || bad.contains(';'),
            "{bad}: {result}"
        );
    }
    // A value over the limit is never made.
    let huge = ask(None, "SELECT printf('%.*c', 100000000, 'x')");
    assert_eq!(huge["rows"], json!([[null]]));
    assert!(!outside.exists());
    assert_eq!(ask(None, "SELECT COUNT(*) FROM work")["rows"], json!([[3]]));
}

#[test]
fn a_dashboard_is_kept_by_name() {
    let (_dir, log) = log();
    let board = |sql: &str| {
        reply(json!({ "say": "", "dashboard": {
            "name": "Week", "blocks": [{ "title": "t", "kind": "number", "unit": "seconds", "sql": sql }] } }))
    };
    for sql in ["SELECT 1", "SELECT 2"] {
        post(&log, 1, accept(&log, board(sql), 1).unwrap()).unwrap();
        let id = Work::from_log(&log)
            .unwrap()
            .chat
            .messages
            .last()
            .unwrap()
            .id;
        keep_dashboard(&log, "ade", id).unwrap();
    }
    let kept = Work::from_log(&log).unwrap().chat.dashboards;
    assert_eq!(
        (kept.len(), kept[0].blocks[0].sql.as_str()),
        (1, "SELECT 2")
    );
    remove_dashboard(&log, "ade", "Week").unwrap();
    assert!(Work::from_log(&log).unwrap().chat.dashboards.is_empty());
}

#[test]
fn a_question_that_takes_words_is_not_answered_with_a_choice() {
    let (dir, log) = log();
    line(&log, &repo(dir.path()));
    let actions = [
        json!({ "do": "drop", "work": 3 }),
        json!({ "do": "revise", "work": 3, "what": "x" }),
    ];
    let said = accept(&log, reply(json!({ "say": "", "do": actions })), 1).unwrap();
    post(&log, 1, said).unwrap();
    // You answered revise with no words meanwhile, so it now asks for them.
    ask_on(&log, 3, 2, &[]);
    let id = Work::from_log(&log).unwrap().chat.messages[0].id;
    let results = decide(&log, "ade", id, true).unwrap();
    assert!(
        results
            .iter()
            .all(|r| r.ends_with("#3 is asking for your words")),
        "{results:?}"
    );
    assert_eq!(Work::from_log(&log).unwrap().get(3).unwrap().answer, None);
}

fn project(log: &EventLog, name: &str, repo: &Path) -> i64 {
    let draft = crate::factory::projects::Draft {
        name: name.to_string(),
        goals: format!("Goals of {name}"),
        repos: vec![repo.to_path_buf()],
        ..Default::default()
    };
    crate::factory::projects::save(log, "ade", draft).unwrap()
}

#[test]
fn a_direction_said_in_a_project_is_for_it() {
    let (dir, log) = log();
    let repo = repo(dir.path()).canonicalize().unwrap();
    let id = project(&log, "One", &repo);
    let upto = say(&log, "ade", "only bugs here", Some(id)).unwrap();
    assert!(say(&log, "ade", "hi", Some(99)).is_err());
    let actions = json!([
        { "do": "direct", "text": "here" },
        { "do": "direct", "text": "everywhere", "project": null },
        { "do": "direct", "text": "there", "repo": "repo" },
        { "do": "direct", "text": "nowhere", "project": 99 },
    ]);
    // The repository is known from the project: no work was ever filed there.
    let stage = json!([{ "title": "New", "repo": "repo" }]);
    let said = accept(
        &log,
        reply(json!({ "say": "", "stage": stage, "do": actions })),
        upto,
    )
    .unwrap();
    let texts: Vec<&str> = said.actions.iter().map(|a| a.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "Standing direction for the project One: here",
            "Standing direction: everywhere",
            "Standing direction in repo: there",
        ]
    );
    assert_eq!(said.staged, [1]);
    assert_eq!(said.notes, ["Left out an action: no project 99"]);
    post(&log, upto, said).unwrap();
    let message = Work::from_log(&log)
        .unwrap()
        .chat
        .messages
        .last()
        .unwrap()
        .id;
    decide(&log, "ade", message, true).unwrap();
    let kept: Vec<Option<i64>> = Work::from_log(&log)
        .unwrap()
        .chat
        .directions
        .iter()
        .map(|d| d.project)
        .collect();
    assert_eq!(kept, [Some(id), None, None]);

    // Deleted before the answer came: the direction does not become one for everything.
    crate::factory::projects::remove(&log, "ade", id).unwrap();
    let late = reply(json!({ "say": "", "do": [{ "do": "direct", "text": "here" }] }));
    let said = accept(&log, late, upto).unwrap();
    assert!(said.actions.is_empty());
}

#[test]
fn the_coordinator_is_told_of_projects_only_when_there_are_any() {
    let (dir, log) = log();
    let repo = repo(dir.path()).canonicalize().unwrap();
    line(&log, &repo);
    let first = say(&log, "ade", "hi", None).unwrap();
    let told = brief(&Work::from_log(&log).unwrap(), first);
    assert!(!told.to_lowercase().contains("project"), "{told}");
    let export = dir.path().join("export");
    snapshot(&log, &Work::from_log(&log).unwrap(), &export).unwrap();
    let state = std::fs::read_to_string(export.join("state.json")).unwrap();
    assert!(!state.contains("project"), "{state}");

    let id = project(&log, "One", &repo);
    let upto = say(&log, "ade", "what needs me?", Some(id)).unwrap();
    let told = brief(&Work::from_log(&log).unwrap(), upto);
    for part in [
        &format!("- id {id}, One: repositories repo; agents none; goals \"Goals of One\""),
        "hi\n\n(In the project One.) what needs me?",
    ] {
        assert!(told.contains(part), "{part} is not in {told}");
    }
}

#[test]
fn figures_are_counted_by_project() {
    let (dir, log) = log();
    let at = |name: &str| {
        let parent = dir.path().join(name);
        std::fs::create_dir(&parent).unwrap();
        repo(&parent).canonicalize().unwrap()
    };
    // Two repositories with one folder name, in different projects.
    let (x, y) = (at("x"), at("y"));
    line(&log, &x);
    file(&log, "me", Filing::new(&y, "t4")).unwrap();
    let one = project(&log, "One", &x);
    let count = |only: Option<i64>| {
        let sql = "SELECT COUNT(*), MAX(project) FROM work".to_string();
        query(&log, None, only, &[sql]).unwrap()
    };
    assert_eq!(count(Some(one))["results"][0]["rows"], json!([[3, "One"]]));
    let none = Some(crate::factory::projects::NO_PROJECT);
    assert_eq!(count(none)["results"][0]["rows"], json!([[1, null]]));
    assert_eq!(count(None)["results"][0]["rows"], json!([[4, "One"]]));
    let two = project(&log, "Two", &y);
    assert_eq!(count(Some(two))["results"][0]["rows"], json!([[1, "Two"]]));
    assert_eq!(count(Some(two))["repos"], json!(["repo"]));
    assert_eq!(count(none)["repos"], json!([]));
}
