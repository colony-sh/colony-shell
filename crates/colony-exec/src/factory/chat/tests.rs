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
    let first = say(&log, "ade", " hi ").unwrap();
    let second = say(&log, "ade", "and?").unwrap();
    assert_eq!(waiting(), Some(second));
    post(&log, first, Said::default()).unwrap();
    assert_eq!(waiting(), Some(second));
    failed(&log, second, "no").unwrap();
    assert_eq!(waiting(), None);
    assert!(say(&log, "ade", "  ").is_err());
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
    assert!(work.chat.directions(&repo).contains("- Only bugs"));
    end_direction(&log, "ade", work.chat.directions[0].id).unwrap();
    assert_eq!(Work::from_log(&log).unwrap().chat.directions(&repo), "");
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
        query(&log, repo, &[sql.to_string()]).unwrap()["results"][0].clone()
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
