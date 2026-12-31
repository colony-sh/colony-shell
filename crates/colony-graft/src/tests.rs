use std::path::{Path, PathBuf};
use std::process::Command;

use crate::manifest::plain;
use crate::pack::git;
use crate::{pack, sign, Error, Manifest, Source, LOCK, MANIFEST, SIGNATURE};

const TOML: &str = r#"
[app]
name = "tock"
purpose = "a time log"
licence = "MIT"
[maker]
key = "KEY"
[build]
toolchain = "sh"
command = "true"
[open]
paths = ["src/app/", "changes/", "src/list.rs"]
[core]
why = "the rest"
[permissions]
note = "all of yours"
[source]
leave_out = ["junk/", "big.png"]
"#;

struct Repo {
    dir: tempfile::TempDir,
}

impl Repo {
    /// The maker's repository, with `key` in its manifest.
    fn new(key: &str) -> Self {
        let repo = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        repo.put(MANIFEST, &TOML.replace("KEY", key));
        repo.put("src/core.rs", "core\n");
        repo.put("src/app/report.rs", "report\n");
        repo.put("src/list.rs", "list\n");
        repo.put("junk/scan.json", "{}\n");
        repo.put("big.png", "png\n");
        repo.put("run.sh", "#!/bin/sh\n");
        let set = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(repo.path().join("run.sh"), set).unwrap();
        repo.put(".gitignore", "secret\n");
        repo.put("secret", "hunter2\n");
        git(repo.path(), &["init", "-q", "-b", "main"]).unwrap();
        repo.commit();
        repo
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn put(&self, name: &str, content: &str) {
        put(self.path(), name, content);
    }

    fn commit(&self) {
        git(self.path(), &["add", "-A"]).unwrap();
        let args = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "c",
        ];
        git(self.path(), &args).unwrap();
    }

    fn source(&self) -> Source {
        Source::read(&pack(self.path(), "1.0.0").unwrap().archive).unwrap()
    }
}

fn put(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// A copy of `source`, in a folder that goes with the first value.
fn copy_of(source: &Source) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy");
    source.eject(&copy).unwrap();
    (dir, copy)
}

fn key(dir: &Path, name: &str) -> (PathBuf, String) {
    let path = dir.join(name);
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "t", "-f"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(made.success());
    let public = std::fs::read_to_string(path.with_extension("pub")).unwrap();
    (path, public.trim().to_string())
}

fn refused(source: &Source, copy: &Path) -> bool {
    matches!(source.check(copy), Err(Error::Refused(_)))
}

#[test]
fn the_source_is_what_git_tracks_less_what_is_left_out() {
    let source = Repo::new("").source();
    let names: Vec<&str> = source.files.keys().map(String::as_str).collect();
    let want = [
        ".gitignore",
        LOCK,
        MANIFEST,
        "run.sh",
        "src/app/report.rs",
        "src/core.rs",
        "src/list.rs",
    ];
    assert_eq!(names, want);
    assert!(source.files["run.sh"].exec);
    assert!(!source.lock.files.contains_key(LOCK));
}

#[test]
fn a_copy_of_a_copy_is_the_same_file_for_file() {
    let source = Repo::new("").source();
    let (_keep, copy) = copy_of(&source);
    let again = Source::read(&pack(&copy, "9.9.9").unwrap().archive).unwrap();
    assert_eq!(again.files, source.files);
    assert_eq!(again.lock.version, "1.0.0");
}

#[test]
fn a_build_of_a_changed_copy_keeps_the_makers_lock() {
    let source = Repo::new("").source();
    let (_keep, copy) = copy_of(&source);
    put(&copy, "src/app/report.rs", "mine\n");
    put(&copy, "src/app/new.rs", "new\n");
    git(&copy, &["add", "-A"]).unwrap();
    let built = Source::read(&pack(&copy, "1.0.0").unwrap().archive).unwrap();
    assert_eq!(built.lock, source.lock);
    assert_eq!(built.files["src/app/report.rs"].content, b"mine\n");
    assert!(built.files.contains_key("src/app/new.rs"));
}

#[test]
fn changes_to_the_open_parts_pass() {
    let source = Repo::new("").source();
    let (_keep, copy) = copy_of(&source);
    assert_eq!(source.check(&copy).unwrap().open, Vec::<String>::new());
    put(&copy, "src/app/report.rs", "mine\n");
    put(&copy, "changes/mine/why.md", "because\n");
    std::fs::remove_file(copy.join("src/list.rs")).unwrap();
    put(&copy, "target/debug/junk", "built\n");
    let checked = source.check(&copy).unwrap();
    let want = [
        "changes/mine/why.md is new",
        "src/app/report.rs was changed",
        "src/list.rs was removed",
    ];
    assert_eq!(checked.open, want);
    assert_eq!(checked.core, Vec::<String>::new());
}

#[test]
fn changes_to_the_rest_do_not() {
    let source = Repo::new("").source();
    let (_keep, copy) = copy_of(&source);
    put(&copy, "src/core.rs", "looser\n");
    // Git does not know this one, and cargo would still read it.
    put(&copy, ".git/info/exclude", ".cargo\n");
    put(&copy, ".cargo/config.toml", "[build]\n");
    put(&copy, "src/application.rs", "not in src/app/\n");
    let wider = std::fs::read_to_string(copy.join(MANIFEST)).unwrap();
    put(&copy, MANIFEST, &wider.replace("src/app/", "src/"));
    std::fs::remove_file(copy.join(".gitignore")).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o644);
    std::fs::set_permissions(copy.join("run.sh"), mode).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", copy.join("src/app/link.rs")).unwrap();
    let want = [
        ".cargo/config.toml is new and outside the open parts",
        "GRAFT.toml was changed",
        "run.sh was changed",
        "src/app/link.rs is a link or a special file",
        "src/application.rs is new and outside the open parts",
        "src/core.rs was changed",
        ".gitignore was removed",
    ];
    assert_eq!(source.check(&copy).unwrap().core, want);
}

#[test]
fn a_copy_cannot_vouch_for_itself() {
    let source = Repo::new("").source();
    let (_keep, copy) = copy_of(&source);
    let lock = std::fs::read_to_string(copy.join(LOCK)).unwrap();
    put(&copy, LOCK, &lock.replace("src/app/", "src/"));
    assert!(refused(&source, &copy));
}

#[test]
fn only_the_makers_signature_counts() {
    let keys = tempfile::tempdir().unwrap();
    let (private, public) = key(keys.path(), "maker");
    let (other, _) = key(keys.path(), "other");
    let maker = Repo::new(&public);
    let before = maker.source();
    assert!(!before.is_signed().unwrap());

    maker.put("src/core.rs", "core, fixed\n");
    maker.commit();
    sign(maker.path(), "1.1.0", &private).unwrap();
    let release = maker.source();
    assert_eq!(release.lock.version, "1.1.0");
    assert!(release.is_signed().unwrap());

    // The older build takes the newer copy on its maker's word, and nobody else's.
    let (_keep, copy) = copy_of(&release);
    assert_eq!(before.check(&copy).unwrap().version, "1.1.0");
    put(&copy, "src/core.rs", "core\n");
    assert_eq!(before.check(&copy).unwrap().core.len(), 1);
    sign(&copy, "1.1.0", &other).unwrap();
    assert!(refused(&before, &copy));
    std::fs::remove_file(copy.join(SIGNATURE)).unwrap();
    assert!(refused(&before, &copy));
}

#[test]
fn with_no_key_nothing_is_signed() {
    let keys = tempfile::tempdir().unwrap();
    let (private, _) = key(keys.path(), "maker");
    let maker = Repo::new("");
    sign(maker.path(), "1.1.0", &private).unwrap();
    assert!(!maker.source().is_signed().unwrap());
}

#[test]
fn eject_leaves_a_folder_in_use_alone() {
    let source = Repo::new("").source();
    let dir = tempfile::tempdir().unwrap();
    source.eject(&dir.path().join("a/b")).unwrap();
    assert!(matches!(source.eject(dir.path()), Err(Error::Refused(_))));
    let log = git(&dir.path().join("a/b"), &["status", "--porcelain"]).unwrap();
    assert!(log.is_empty());
}

#[test]
fn a_path_that_leaves_the_source_is_not_one() {
    for path in [
        "",
        "/etc",
        "a/../b",
        "./a",
        "a//b",
        ".git/config",
        "a/.GIT/x",
        "a\\b",
    ] {
        assert!(plain(path).is_err(), "{path}");
    }
    assert!(plain(".github/workflows/ci.yml").is_ok());
    assert!(Manifest::parse(&TOML.replace("src/app/", "../")).is_err());
}

/// The manifest at the top of this repository.
#[test]
fn colonys_own_manifest_reads() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = std::fs::read_to_string(root.join(MANIFEST)).unwrap();
    let manifest = Manifest::parse(&text).unwrap();
    for path in &manifest.open.paths {
        assert!(path == "changes/" || root.join(path).exists(), "{path}");
    }
}

/// Commit all there is in the copy and compare the commit.
fn check_commit(source: &Source, copy: &Path) -> crate::Result<crate::Checked> {
    git(copy, &["add", "-A", "-f"]).unwrap();
    let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
    let commit = ["commit", "-q", "--allow-empty", "-m", "c"];
    git(copy, &[&who[..], &commit[..]].concat()).unwrap();
    source.check_tree(copy, "HEAD")
}

#[test]
fn a_commit_is_compared_as_a_folder_is() {
    let source = Repo::new("").source();
    let (_keep, copy) = copy_of(&source);
    assert!(crate::is_copy(&copy, "HEAD"));
    assert_eq!(check_commit(&source, &copy).unwrap().core, [""; 0]);

    put(&copy, "src/app/new.rs", "");
    put(&copy, "src/app/report.rs", "no line end");
    let checked = check_commit(&source, &copy).unwrap();
    assert_eq!(checked, source.check(&copy).unwrap());
    let open = ["src/app/new.rs is new", "src/app/report.rs was changed"];
    assert_eq!(
        (checked.open, checked.core),
        (open.map(String::from).to_vec(), vec![])
    );

    // Only what is committed counts, and all of it: a folder's check passes over target/.
    put(&copy, "src/core.rs", "mine\n");
    assert!(source.check_tree(&copy, "HEAD").unwrap().core.is_empty());
    git(&copy, &["checkout", "-q", "src/core.rs"]).unwrap();
    put(&copy, "target/x", "x");
    std::os::unix::fs::symlink("../core.rs", copy.join("src/app/link")).unwrap();
    let set = std::os::unix::fs::PermissionsExt::from_mode(0o644);
    std::fs::set_permissions(copy.join("run.sh"), set).unwrap();
    assert_eq!(
        check_commit(&source, &copy).unwrap().core,
        [
            "run.sh was changed",
            "src/app/link is a link or a special file",
            "target/x is new and outside the open parts",
        ]
    );
    std::fs::remove_file(copy.join(LOCK)).unwrap();
    let gone = check_commit(&source, &copy);
    assert!(matches!(gone, Err(Error::Refused(_))) && !crate::is_copy(&copy, "HEAD"));
}

#[test]
fn a_list_judges_a_copy_and_cannot_hand_one_out() {
    let repo = Repo::new("");
    let source = repo.source();
    let list = crate::pack_list(repo.path(), "1.0.0").unwrap().archive;
    let list = Source::read(&list).unwrap();
    assert_eq!((list.size().0, &list.lock), (2, &source.lock));
    let (_keep, copy) = copy_of(&source);
    assert!(list.check(&copy).unwrap().core.is_empty());
    put(&copy, "src/core.rs", "mine\n");
    assert_eq!(list.check(&copy).unwrap().core, ["src/core.rs was changed"]);
    let to = copy.with_file_name("again");
    assert!(matches!(list.eject(&to), Err(Error::NoSource)) && !to.exists());
}
