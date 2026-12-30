//! Storing private keys, and trying them on a remote with an ssh address. A script stands in for ssh:
//! it lets in the keys it is told to and runs git's own server side.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use cel_app::{AppConfig, CancelFlag, Error, GitRepo, RepoConfig, SshKeys, clone_project, is_ssh};

const URL: &str = "git@host.test:acme/app.git";
const TIMEOUT: Duration = Duration::from_secs(20);

fn git(dir: &Path, args: &[&str]) {
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"];
    let output = Command::new("git").arg("-C").arg(dir).args(identity).args(args).output().expect("git runs");
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

fn key(dir: &Path, name: &str, options: &[&str]) -> String {
    let file = dir.join(name);
    let made = Command::new("ssh-keygen").arg("-q").args(options).arg("-f").arg(&file).status();
    assert!(made.expect("ssh-keygen runs").success());
    fs::read_to_string(&file).expect("key")
}

const PLAIN: [&str; 4] = ["-t", "ed25519", "-N", ""];

struct Rig {
    dir: tempfile::TempDir,
    keys: Arc<SshKeys>,
}

impl Rig {
    /// A repository behind the stand-in for ssh, which lets nobody in yet.
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        fs::create_dir(&source).expect("mkdir");
        git(&source, &["init", "-q", "-b", "main"]);
        git(&source, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let script = dir.path().join("ssh");
        // `default` in `allowed` stands for the keys of the user that runs it.
        let text = format!(
            "#!/bin/sh\ncd '{}'\nkey=$(printf '%s\\n' \"$@\" | sed -n 's/^IdentityFile=\"\\(.*\\)\"$/\\1/p' | sed 's/%%/%/g')\nkey=${{key:-default}}\n\
             echo \"$key\" >> tries\nif [ -e down ]; then echo 'ssh: connect to host host.test port 22: refused' >&2; exit 255; fi\n\
             if [ \"$key\" = default ]; then [ -e allowed/default ] && exec git upload-pack source; fi\n\
             for one in allowed/*; do cmp -s \"$key\" \"$one\" && exec git upload-pack source; done\n\
             echo 'git@host.test: Permission denied (publickey).' >&2\nexit 255\n",
            dir.path().display()
        );
        fs::write(&script, text).expect("script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
        fs::create_dir(dir.path().join("allowed")).expect("mkdir");
        let work = dir.path().join("work");
        fs::create_dir(&work).expect("mkdir");
        // Clones are made below `work`, so git reads its settings.
        git(&work, &["init", "-q"]);
        git(&work, &["config", "core.sshCommand", script.to_str().expect("utf8")]);
        let keys = Arc::new(SshKeys::new(dir.path().join("it's kept 5%")));
        Self { dir, keys }
    }

    fn stored(&self, name: &str, added_at: u64) -> String {
        self.keys.add(name, &key(self.dir.path(), name, &PLAIN), added_at).expect("stored").id()
    }

    fn allow(&self, name: &str) {
        fs::copy(self.dir.path().join(name), self.dir.path().join("allowed").join(name)).expect("allow");
    }

    fn clone_as(&self, name: &str) -> Result<(), Error> {
        let work = self.dir.path().join("work");
        clone_project(&work, name, URL, Some(&self.keys), TIMEOUT, &CancelFlag::default())
    }

    /// The keys offered since the last look: ids, or `default`.
    fn tries(&self) -> Vec<String> {
        let file = self.dir.path().join("tries");
        let text = fs::read_to_string(&file).unwrap_or_default();
        let _ = fs::remove_file(&file);
        let id =
            |line: &str| line.strip_suffix("/key").map_or(line, |dir| dir.rsplit('/').next().unwrap_or(dir)).to_owned();
        text.lines().map(id).collect()
    }
}

#[test]
fn test_the_key_that_is_let_in_is_found_and_goes_first_the_next_time() {
    let rig = Rig::new();
    let ids = [("first", 1), ("second", 2), ("third", 3)].map(|(name, added_at)| rig.stored(name, added_at));
    rig.allow("third");

    rig.clone_as("app").expect("cloned");
    assert_eq!(rig.tries(), ids, "in order, one connection each");

    let path = rig.dir.path().join("work/app");
    let script = rig.dir.path().join("ssh");
    git(&path, &["config", "core.sshCommand", script.to_str().expect("utf8")]);
    let config = RepoConfig { ssh_keys: Some(Arc::clone(&rig.keys)), ..RepoConfig::default() };
    let repo = GitRepo::new(&path, &AppConfig::default(), &config).expect("repo");
    repo.fetch(true).expect("fetched");
    assert_eq!(rig.tries(), [ids[2].clone()], "a fetch starts with the key that worked");
}

#[test]
fn test_the_setup_of_the_servers_own_user_still_works_beside_stored_keys() {
    let rig = Rig::new();
    let id = rig.stored("other", 1);
    fs::write(rig.dir.path().join("allowed/default"), "").expect("allow");
    rig.clone_as("app").expect("cloned");
    assert_eq!(rig.tries(), [id, "default".to_owned()]);
    rig.clone_as("again").expect("cloned");
    assert_eq!(rig.tries(), ["default"]);
}

#[test]
fn test_refused_keys_are_counted_and_nothing_is_left_behind() {
    let rig = Rig::new();
    rig.stored("a", 1);
    let refused = rig.clone_as("app").expect_err("nobody is let in").to_string();
    assert!(refused.contains("the stored SSH key was not accepted: "), "{refused}");
    rig.tries();
    rig.stored("b", 2);
    let refused = rig.clone_as("app").expect_err("nobody is let in").to_string();
    assert!(refused.contains("none of the 2 stored SSH keys was accepted: "), "{refused}");
    assert!(refused.contains("Permission denied (publickey)"), "{refused}");
    assert_eq!(rig.tries().len(), 3);
    assert!(!rig.dir.path().join("work/app").exists());
}

#[test]
fn test_a_host_that_cannot_be_reached_ends_the_search() {
    let rig = Rig::new();
    rig.stored("a", 1);
    rig.stored("b", 2);
    fs::write(rig.dir.path().join("down"), "").expect("down");
    let failed = rig.clone_as("app").expect_err("down").to_string();
    assert!(failed.contains("connect to host") && !failed.contains("accepted"), "{failed}");
    assert_eq!(rig.tries().len(), 1);
}

#[test]
fn test_a_stored_key_is_private_listed_and_removed() {
    let rig = Rig::new();
    let text = key(rig.dir.path(), "laptop", &PLAIN);
    // As a paste arrives from Windows, without its last line end.
    let stored = rig.keys.add("  My laptop ", &text.trim_end().replace('\n', "\r\n"), 5).expect("stored");
    assert_eq!((stored.name.as_str(), stored.added_at), ("My laptop", 5));
    assert!(stored.fingerprint.starts_with("SHA256:") && stored.public_key.starts_with("ssh-ed25519 "));
    assert_eq!(rig.keys.list().expect("list"), std::slice::from_ref(&stored));

    let home = rig.dir.path().join("it's kept 5%");
    let mode = |path: PathBuf| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(mode(home.clone()), 0o700);
    assert_eq!(mode(home.join(stored.id())), 0o700);
    assert_eq!(mode(home.join(stored.id()).join("key")), 0o600);
    assert_eq!(fs::read_to_string(home.join(stored.id()).join("key")).expect("key"), text);

    let twice = rig.keys.add("again", &text, 6).expect_err("stored already").to_string();
    assert!(twice.contains("My laptop"), "{twice}");
    assert!(!rig.keys.remove("../source").expect("no such key"));
    assert!(rig.keys.remove(&stored.id()).expect("removed"));
    assert_eq!(rig.keys.list().expect("list"), []);
    assert_eq!(fs::read_dir(&home).expect("dir").count(), 0, "nothing of the key is left");
}

#[test]
fn test_what_is_not_a_usable_private_key_is_refused_without_quoting_it() {
    let rig = Rig::new();
    let locked = key(rig.dir.path(), "locked", &["-t", "ed25519", "-N", "secret"]);
    let locked_pem = key(rig.dir.path(), "pem", &["-t", "rsa", "-b", "2048", "-m", "PEM", "-N", "secret"]);
    let plain = key(rig.dir.path(), "plain", &PLAIN);
    let public = fs::read_to_string(rig.dir.path().join("plain.pub")).expect("public");
    let half = format!("{}\n-----END OPENSSH PRIVATE KEY-----", &plain[..plain.len() / 2]);
    let large = format!("{plain}{}", "x".repeat(40_000));
    let long_name = "n".repeat(65);
    let cases: [(&str, &str, &str, &str); 9] = [
        ("a passphrase", "k", &locked, "passphrase"),
        ("a passphrase, older format", "k", &locked_pem, "passphrase"),
        ("the public half", "k", &public, "public half"),
        ("a PuTTY key", "k", "PuTTY-User-Key-File-3: ssh-ed25519", "PuTTYgen"),
        ("other text", "k", "hello", "not a private key"),
        ("a cut key", "k", &half, "could not be read"),
        ("too much", "k", &large, "too large"),
        ("no name", " ", &plain, "name"),
        ("a long name", &long_name, &plain, "name"),
    ];
    for (case, name, text, says) in cases {
        let error = rig.keys.add(name, text, 1).expect_err(case);
        assert!(matches!(&error, Error::SshKeyRefused(why) if why.contains(says)), "{case}: {error}");
        let secret = text.lines().nth(1).unwrap_or("hello");
        assert!(!format!("{error} {error:?} {:?}", rig.keys).contains(secret), "{case}: quotes the key");
    }
    assert_eq!(rig.keys.list().expect("list"), []);
    let older = key(rig.dir.path(), "older", &["-t", "rsa", "-b", "2048", "-m", "PEM", "-N", ""]);
    assert!(rig.keys.add("older", &older, 1).expect("stored").public_key.starts_with("ssh-rsa "));
}

#[test]
fn test_is_ssh_cases() {
    for (url, expected) in [
        ("ssh://git@host/a", true),
        ("git@host:a/b.git", true),
        ("host:a", true),
        ("https://host/a", false),
        ("git://host/a", false),
        ("/a:b/c", false),
        ("./a", false),
    ] {
        assert_eq!(is_ssh(url), expected, "{url}");
    }
}
