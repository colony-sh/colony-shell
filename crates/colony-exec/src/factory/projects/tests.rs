use super::super::chat;
use super::super::tests::{log, repo};
use super::super::{file, scout, Filing};
use super::*;
use crate::agents::AGENT_CREATED;

fn agent(log: &EventLog, name: &str, on_work: bool) {
    let spec = json!({
        "charter": "c", "every_secs": 60, "mode": "notify", "workdir": "/", "timeout_secs": 1,
        "max_tool_calls": 1, "token_budget": 1, "daily_tokens": 1, "on_work": on_work,
    });
    let about = crate::agents::agent_address(name);
    log.append("me", AGENT_CREATED, Some(&about), None, spec)
        .unwrap();
}

fn draft(name: &str, repos: &[&PathBuf], agents: &[&str]) -> Draft {
    Draft {
        id: None,
        name: name.to_string(),
        goals: format!("Goals of {name}"),
        repos: repos.iter().map(|r| (*r).clone()).collect(),
        agents: agents.iter().map(|a| (*a).to_string()).collect(),
    }
}

/// Two repositories with the same folder name, in different places.
fn two_repos(dir: &Path) -> (PathBuf, PathBuf) {
    let at = |name: &str| {
        let parent = dir.join(name);
        std::fs::create_dir(&parent).unwrap();
        repo(&parent).canonicalize().unwrap()
    };
    (at("x"), at("y"))
}

fn work(log: &EventLog) -> Work {
    Work::from_log(log).unwrap()
}

#[test]
fn what_a_project_takes_in_leaves_the_other() {
    let (dir, log) = log();
    let (x, y) = two_repos(dir.path());
    agent(&log, "a", false);
    let one = save(
        &log,
        "ade",
        draft(" One\n thing ", &[&x, &y, &x], &["a", "a"]),
    )
    .unwrap();
    let two = save(&log, "ade", draft("Two", &[&y], &["a"])).unwrap();
    let now = work(&log);
    assert_eq!(now.projects.len(), 2);
    assert_eq!(now.projects[0].name, "One thing");
    assert_eq!(now.projects[0].repos.as_slice(), std::slice::from_ref(&x));
    assert!(now.projects[0].agents.is_empty());
    assert_eq!(now.project_of(&y).unwrap().id, two);
    assert_eq!(now.project_of_agent("a").unwrap().id, two);

    // Saving again changes that project and makes no new one.
    let again = Draft {
        id: Some(one),
        ..draft("One", &[], &[])
    };
    assert_eq!(save(&log, "ade", again).unwrap(), one);
    let now = work(&log);
    assert_eq!((now.projects.len(), now.projects[0].id), (2, one));
    assert!(now.project_of(&x).is_none());
}

#[test]
fn a_project_is_refused_with_the_reason() {
    let (dir, log) = log();
    let (x, _) = two_repos(dir.path());
    agent(&log, "factory-builder", true);
    save(&log, "ade", draft("One", &[&x], &[])).unwrap();
    let refused = |d: Draft| save(&log, "ade", d).unwrap_err();
    assert!(refused(draft("  ", &[], &[])).contains("no name"));
    assert!(refused(draft("one", &[], &[])).contains("already a project named One"));
    assert!(refused(draft("Two", &[], &["b"])).contains("no agent named b"));
    assert!(refused(draft("Two", &[], &["factory-builder"])).contains("every project"));
    let not_git = dir.path().to_path_buf();
    refused(draft("Two", &[&not_git], &[]));
    let long = Draft {
        goals: "x".repeat(GOALS_MAX + 1),
        ..draft("Two", &[], &[])
    };
    assert!(refused(long).contains("goals are longer"));
    let gone = Draft {
        id: Some(99),
        ..draft("Two", &[], &[])
    };
    assert_eq!(refused(gone), "no project 99");
    assert_eq!(work(&log).projects.len(), 1);
}

#[test]
fn a_repository_that_is_gone_does_not_stop_a_save_and_can_leave() {
    let (dir, log) = log();
    let (x, y) = two_repos(dir.path());
    let id = save(&log, "ade", draft("One", &[&x, &y], &[])).unwrap();
    std::fs::remove_dir_all(&x).unwrap();
    let with = |repos: &[&PathBuf]| Draft {
        id: Some(id),
        ..draft("Renamed", repos, &[])
    };
    save(&log, "ade", with(&[&x, &y])).unwrap();
    assert_eq!(work(&log).projects[0].repos, [x.clone(), y.clone()]);
    save(&log, "ade", with(&[&y])).unwrap();
    assert_eq!(work(&log).projects[0].repos, [y]);
    assert!(save(&log, "ade", with(&[&x])).is_err());
}

#[test]
fn deleting_ends_its_directions_and_leaves_the_rest() {
    let (dir, log) = log();
    let (x, _) = two_repos(dir.path());
    let id = save(&log, "ade", draft("One", &[&x], &[])).unwrap();
    let number = file(&log, "me", Filing::new(&x, "t")).unwrap();
    chat::direct(&log, "ade", "for it", None, Some(id)).unwrap();
    chat::direct(&log, "ade", "for all", None, None).unwrap();
    remove(&log, "ade", id).unwrap();
    let now = work(&log);
    assert!(now.projects.is_empty() && now.get(number).is_some());
    let told = now.standing(&x);
    assert!(
        told.contains("for all") && !told.contains("for it"),
        "{told}"
    );
    assert!(remove(&log, "ade", id).is_err());

    // A save already on its way when it was deleted does not bring it back.
    let late = serde_json::to_value(Draft {
        id: Some(id),
        ..draft("One", &[&x], &[])
    });
    log.append("ade", PROJECT_SAVED, None, None, late.unwrap())
        .unwrap();
    assert!(work(&log).projects.is_empty());
}

#[test]
fn each_reader_is_told_its_own_project_and_no_other() {
    let (dir, log) = log();
    let (x, y) = two_repos(dir.path());
    for name in ["a", "b", "free"] {
        agent(&log, name, false);
    }
    chat::direct(&log, "ade", "for all", None, None).unwrap();
    // With no project, all is as it was before there were any.
    let before = "\n# Standing directions from the person\n\n- for all\n";
    assert_eq!(work(&log).standing(&x), before);
    assert_eq!(for_agent(&log, "a").unwrap(), "");

    let one = save(&log, "ade", draft("One", &[&x], &["a"])).unwrap();
    let two = save(&log, "ade", draft("Two", &[&y], &["b"])).unwrap();
    chat::direct(&log, "ade", "for one", None, Some(one)).unwrap();
    chat::direct(&log, "ade", "for two", None, Some(two)).unwrap();
    chat::direct(&log, "ade", "for y", Some(y.clone()), Some(one)).unwrap();
    let now = work(&log);
    let told = [
        (now.standing(&x), "one", vec!["One", "for one", "for all"]),
        (
            now.standing(&y),
            "two",
            vec!["Two", "for two", "for all", "for y"],
        ),
        (
            for_agent(&log, "a").unwrap(),
            "one",
            vec!["One", "for one", "for all"],
        ),
        (
            for_agent(&log, "b").unwrap(),
            "two",
            vec!["Two", "for two", "for all"],
        ),
    ];
    for (text, whose, has) in told {
        for words in ["One", "Two", "for one", "for two", "for all", "for y"] {
            let there = text.contains(words);
            assert_eq!(there, has.contains(&words), "{whose}: {words} in {text}");
        }
        assert!(text.contains("Goals of"));
    }
    assert_eq!(for_agent(&log, "free").unwrap(), "");
    // A repository in none is told only what holds everywhere.
    let id = Some(one);
    save(
        &log,
        "ade",
        Draft {
            id,
            ..draft("One", &[], &[])
        },
    )
    .unwrap();
    assert_eq!(work(&log).standing(&x), before);
}

#[test]
fn it_lists_every_repository_and_whether_it_is_watched() {
    let (dir, log) = log();
    let (x, y) = two_repos(dir.path());
    save(&log, "ade", draft("One", &[&x], &[])).unwrap();
    scout::watch(&log, "ade", Filing::new(&y, ""), 60).unwrap();
    let repos = json(&log).unwrap()["repos"].clone();
    assert_eq!(
        repos,
        json!([{ "repo": x, "watched": false }, { "repo": y, "watched": true }])
    );
    scout::unwatch(&log, "ade", &y).unwrap();
    assert!(scout::unwatch(&log, "ade", &y).is_err());
    assert_eq!(json(&log).unwrap()["repos"].as_array().unwrap().len(), 1);
}
