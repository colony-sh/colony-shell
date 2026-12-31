use super::*;

#[test]
fn the_path_is_what_the_marks_hold() {
    let said = "zsh: command not found: x\n__COLONY_PATH__/a/bin:/b__COLONY_END__bye\n";
    assert_eq!(marked(said).as_deref(), Some("/a/bin:/b"));
    assert_eq!(marked("__COLONY_PATH____COLONY_END__"), None);
    assert_eq!(marked("nothing"), None);
}

#[test]
fn the_proxy_says_its_port_first() {
    assert_eq!(listening(r#"{"listening":"127.0.0.1:4312"}"#), Some(4312));
    assert_eq!(
        listening(r#"{"host":"a.b","port":443,"allowed":true}"#),
        None
    );
}

#[test]
fn a_process_holds_the_run_when_a_file_of_its_is_below_it() {
    let said =
        "p12\nfcwd\nn/h/t/ab/work\np13\nfcwd\nn/h/t/abc\nf1\nn/dev/null\np14\nftxt\nn/h/t/ab\n";
    let found = holding(said, Path::new("/h/t/ab"));
    assert_eq!(found.into_iter().collect::<Vec<_>>(), [12, 14]);
}

#[test]
fn a_tool_is_opened_and_what_it_knows_of_you_is_not() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap().join("home");
    let file = |p: &str| {
        let p = home.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "").unwrap();
    };
    let link = |to: &str, at: &str| {
        let at = home.join(at);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(home.join(to), at).unwrap();
    };
    // Installed as Blood is: links into a toolchain.
    file(".blood/toolchains/v1/blood");
    link(".blood/toolchains/v1/blood", ".blood/bin/blood");
    // A tool that keeps its sign-in beside its bin.
    file(".grok/bin/grok");
    file(".grok/lib/x");
    file(".grok/history");
    // A version manager's.
    file(".local/share/mise/installs/node/22/bin/node");
    // Links out of ~/.local/bin, one to a file in the home directory itself.
    file(".local/share/claude/versions/1");
    link(".local/share/claude/versions/1", ".local/bin/claude");
    file("mine.sh");
    link("mine.sh", ".local/bin/mine");
    file("bin/own");

    let path = [
        ".blood/bin",
        ".grok/bin",
        ".local/share/mise/installs/node/22/bin",
        ".local/bin",
        "bin",
        "not/there",
    ]
    .map(|d| home.join(d).display().to_string())
    .join(":");
    let mut found = BTreeSet::new();
    for tool in tools(&path, &home) {
        if let Ok(rel) = tool.strip_prefix(&home) {
            found.insert(rel.display().to_string());
        }
    }
    assert_eq!(
        found.into_iter().collect::<Vec<_>>(),
        [
            ".blood/bin",
            ".blood/toolchains/v1",
            ".grok/bin",
            ".grok/lib",
            ".local/bin",
            ".local/share/claude/versions",
            ".local/share/mise/installs/node/22",
            ".local/share/mise/installs/node/22/bin",
            "bin",
            "mine.sh",
        ]
    );
}

#[test]
fn a_command_past_its_limit_is_ended_with_what_it_started() {
    let mut quick = Command::new("sh");
    quick.args(["-c", "echo hi"]);
    let said = output_within(&mut quick, Duration::from_secs(10)).unwrap();
    assert_eq!(said.as_deref(), Some(b"hi\n".as_slice()));
    let started = std::time::Instant::now();
    let mut slow = Command::new("sh");
    slow.args(["-c", "sleep 30 & sleep 30"]);
    assert_eq!(
        output_within(&mut slow, Duration::from_millis(300)).unwrap(),
        None
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// The sandbox itself, on the one system that has it.
#[cfg(target_os = "macos")]
mod fence {
    use super::*;

    /// A place whose rules are for the PATH given, without a proxy.
    fn place(path: &str) -> (tempfile::TempDir, Native) {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().canonicalize().unwrap();
        let native = Native {
            dir: at.join("run"),
            root: at.join("t"),
        };
        native.make("", |to| std::fs::create_dir(to)).unwrap();
        let env = environment(&native.root, path, 1, true);
        std::fs::write(
            native.dir.join("env.json"),
            serde_json::to_string(&env).unwrap(),
        )
        .unwrap();
        std::fs::write(native.rules(), rules(&native.root, path, Some(1))).unwrap();
        (tmp, native)
    }

    fn sh(native: &Native, script: &str) -> (bool, String) {
        let out = native
            .exec()
            .args(["/bin/bash", "-c", script])
            .output()
            .unwrap();
        let said = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&said).to_string(),
        )
    }

    #[test]
    fn it_writes_in_its_own_place_only() {
        let (tmp, native) = place("/usr/bin:/bin");
        let (ok, said) = sh(
            &native,
            "echo a > f && echo b > $HOME/f && echo c > $TMPDIR/f && cat f && pwd",
        );
        assert!(ok, "{said}");
        for closed in ["../../f", "/tmp/colony-fence-test", "../../run/rules.sb"] {
            let (ok, said) = sh(&native, &format!("echo x > {closed}"));
            assert!(!ok, "{closed}: {said}");
        }
        assert!(!tmp.path().join("f").exists());
    }

    #[test]
    fn it_reads_a_tool_of_yours_and_not_your_files() {
        let home = dirs::home_dir().unwrap();
        let mine = tempfile::tempdir_in(&home).unwrap();
        std::fs::create_dir(mine.path().join("bin")).unwrap();
        let tool = mine.path().join("bin/greet");
        std::fs::write(&tool, "#!/bin/sh\necho greetings\n").unwrap();
        let _ = Command::new("chmod").arg("+x").arg(&tool).status();
        let secret = mine.path().join("notes");
        std::fs::write(&secret, "private").unwrap();
        std::fs::write(mine.path().join("bin/auth.json"), "private").unwrap();

        let path = format!("{}:/usr/bin:/bin", mine.path().join("bin").display());
        let (_tmp, native) = place(&path);
        assert_eq!(sh(&native, "greet"), (true, "greetings\n".to_string()));
        for closed in [secret, mine.path().join("bin/auth.json"), home] {
            let (ok, said) = sh(&native, &format!("ls {0}/ || cat {0}", closed.display()));
            assert!(!ok && !said.contains("private\n"), "{closed:?}: {said}");
        }
        assert!(!sh(&native, "env").1.contains("API_KEY"));
    }

    #[test]
    fn it_reaches_its_own_servers_and_no_socket_of_yours() {
        let (tmp, native) = place("/usr/bin:/bin");
        let own = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = own.local_addr().unwrap().port();
        let dial = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
        assert!(sh(&native, &dial).0);
        // The viewport's port is closed.
        let rules_now = rules(&native.root, "/usr/bin:/bin", Some(port));
        std::fs::write(native.rules(), rules_now).unwrap();
        assert!(!sh(&native, &dial).0);

        let _yours = std::os::unix::net::UnixListener::bind(tmp.path().join("ade.sock")).unwrap();
        let (ok, said) = sh(&native, "nc -U ../../ade.sock < /dev/null");
        assert!(!ok, "{said}");
    }

    #[test]
    fn what_it_leaves_running_ends_with_it() {
        let (_tmp, native) = place("/usr/bin:/bin");
        let (ok, said) = sh(&native, "nohup sleep 300 > log 2>&1 & echo $!");
        assert!(ok, "{said}");
        let pid: i32 = said.trim().parse().unwrap();
        // SAFETY: signal 0 only asks whether the process is there.
        let alive = || unsafe { libc::kill(pid, 0) } == 0;
        assert!(alive());
        native.remove();
        for _ in 0..50 {
            if !alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive());
        assert!(!native.root.exists() && !native.dir.exists());
    }
}
