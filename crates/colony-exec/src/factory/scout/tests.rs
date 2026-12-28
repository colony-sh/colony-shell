use super::*;

fn filing(repo: &Path) -> Filing {
    Filing {
        base: "main".into(),
        image: "i".into(),
        ..Filing::new(repo, "")
    }
}

#[test]
fn a_workflow_fails_when_its_newest_finished_run_did() {
    let run = |id: u64, name: &str, end: &str| {
        json!({"databaseId": id, "workflowName": name, "conclusion": end,
               "headSha": "0123456789abcdef", "url": format!("u{id}")})
    };
    let runs = json!([
        run(9, "Fixed", "success"),
        run(8, "Fixed", "failure"),
        run(7, "Broken", ""),
        run(6, "Broken", "cancelled"),
        run(5, "Broken", "failure"),
        run(4, "Broken", "success"),
    ]);
    let failing = read_failures(&runs).unwrap();
    assert_eq!(failing.len(), 1);
    assert_eq!(
        (failing[0].0, failing[0].1.key.as_str()),
        (5, "ci:Broken@0123456789")
    );
    assert!(read_failures(&json!({"message": "no"})).is_err());
}

#[test]
fn only_findings_with_a_real_and_new_source_are_staged() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("a.rs"),
        "fn a() {}\n    // TODO: handle empty\n",
    )
    .unwrap();
    let leads = read_issues(&json!([
        {"number": 1, "title": "t", "body": null, "labels": [{"name": "bug"}], "url": "https://x/1"},
        {"number": 2, "title": "t", "body": "b", "labels": [], "url": "https://x/2"},
    ]))
    .unwrap();
    let base = filing(dir.path());
    // Issue 2 was dropped before.
    let log = EventLog::open(&dir.path().join("m.db")).unwrap();
    let old = Filing {
        source: Some("issue#2".into()),
        title: "old".into(),
        ..base.clone()
    };
    log.append(
        "s",
        super::super::WORK_FILED,
        Some(&super::super::work_address(1)),
        None,
        serde_json::to_value(old).unwrap(),
    )
    .unwrap();
    let work = Work::from_log(&log).unwrap();
    assert_eq!(work.get(1).unwrap().state, State::Staged);

    let entry = |source: &str, line: &str| json!({"source": source, "line": line, "title": source, "brief": "b"});
    let found = json!([
        entry("issue#1", ""),
        entry("issue#1", ""),
        entry("issue#2", ""),
        entry("issue#3", ""),
        entry("todo:a.rs", "// TODO: handle empty"),
        entry("todo:a.rs", "// TODO: made up"),
        entry("todo:../m.db", "x"),
        entry("todo:/etc/hosts", "127.0.0.1\tlocalhost"),
    ]);
    let (staged, refused) = accept(&found.to_string(), &leads, dir.path(), &work, &base).unwrap();
    let sources: Vec<_> = staged.iter().filter_map(|f| f.source.as_deref()).collect();
    assert_eq!(sources, ["issue#1", "todo:a.rs@// TODO: handle empty"]);
    assert!(staged[0].brief.ends_with("Found in: https://x/1"));
    assert_eq!(refused.len(), 4);
    assert!(accept("not json", &leads, dir.path(), &work, &base).is_err());
}

#[test]
fn a_failing_workflow_is_not_staged_again_while_work_on_it_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let log = EventLog::open(&dir.path().join("m.db")).unwrap();
    let filed = Filing {
        source: Some("ci:Test@aaa".into()),
        title: "t".into(),
        ..filing(dir.path())
    };
    let about = super::super::work_address(1);
    log.append(
        "s",
        super::super::WORK_FILED,
        Some(&about),
        None,
        serde_json::to_value(filed).unwrap(),
    )
    .unwrap();
    let is_known = |key: &str| known(&Work::from_log(&log).unwrap(), dir.path(), key);
    assert!(is_known("ci:Test@bbb") && !is_known("ci:Lint@bbb"));
    log.append(
        "d",
        super::super::WORK_MOVED,
        Some(&about),
        None,
        json!({"from": "staged", "to": "dropped", "why": "w"}),
    )
    .unwrap();
    assert!(is_known("ci:Test@aaa") && !is_known("ci:Test@bbb"));
}

#[test]
fn a_watch_is_due_at_once_then_every_interval_or_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let log = EventLog::open(&dir.path().join("m.db")).unwrap();
    let watch = Watch {
        filing: filing(dir.path()),
        every_secs: 60,
        last_ms: None,
        asked: false,
        active: false,
        said: String::new(),
    };
    let put = |kind: &str, data: Value| log.append("t", kind, None, None, data).unwrap();
    let now = || {
        Work::from_log(&log)
            .unwrap()
            .watches
            .values()
            .next()
            .cloned()
    };
    let repo = json!({ "repo": dir.path() });
    put(REPO_WATCHED, serde_json::to_value(&watch).unwrap());
    assert!(now().unwrap().due(0));
    put(SCOUT_STARTED, repo.clone());
    let started = now().unwrap().last_ms.unwrap();
    assert!(!now().unwrap().due(i64::MAX));
    put(
        SCOUT_ENDED,
        json!({ "repo": dir.path(), "said": "staged 1" }),
    );
    assert!(!now().unwrap().due(started + 59_999) && now().unwrap().due(started + 60_000));
    put(SCOUT_REQUESTED, repo.clone());
    assert!(now().unwrap().due(started));
    put(REPO_UNWATCHED, repo);
    assert_eq!(now(), None);
}
