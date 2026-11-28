//! The git-held stores' remote half: fetching, pushing under a lease, the records that travel with
//! a model, the local working state and the transport allowlist. Remotes are local bare
//! repositories. What a pull does with these is in `sync_remotes.rs`.

mod common;

use std::fs;

use canvas_app::Lineage;
use canvas_app::{
    ConflictChange, ElementConflict, Error, Expected, LockId, LockMode, LockOperation, LockRequest, ModelAt, Pulled,
    Revision, Serial, StateMeta, WorkingState, WriteRequest,
};
use common::remote_rig::{GitKind, Peer, bare_remote, git_peer, git_peer_named};
use common::store_support::{branch, git_in, model_files, model_files_with_elements};

const KINDS: [(&str, GitKind); 2] = [("hidden-refs", GitKind::HiddenRefs), ("sidecar", GitKind::Sidecar)];

fn meta(serial: u64) -> StateMeta {
    StateMeta {
        lineage: "0123456789abcdef0123456789abcdef".parse::<Lineage>().expect("lineage"),
        serial: Serial::new(serial).expect("serial"),
        describes: None,
    }
}

fn save(peer: &Peer, name: &str, guide: &str, expected: &Expected, serial: u64) -> Revision {
    let files = model_files_with_elements(guide);
    peer.store
        .write(&WriteRequest {
            branch: &branch(name),
            files: &files,
            meta: Some(&meta(serial)),
            expected,
            merged_from: None,
            when_ms: 1,
        })
        .expect("write")
}

fn remote(peer: &Peer) -> &dyn canvas_app::RemoteState {
    peer.store.remote().expect("a remote")
}

#[test]
fn test_remote_push_then_fetch_delivers_the_model() {
    for (name, kind) in KINDS {
        let shared = bare_remote();
        let (a, b) = (git_peer(kind, shared.path(), 1), git_peer(kind, shared.path(), 2));
        let on = branch("main");
        let first = save(&a, "main", "one", &Expected::Absent, 1);
        let local = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
        let pushed = remote(&a).push(&on, &local, None).expect("push");
        assert_eq!(pushed.revision, first, "{name}");
        assert_eq!(remote(&a).read_remote(&on).expect("tracked").expect("pushed model").revision, first, "{name}");

        assert!(remote(&b).read_remote(&on).expect("before fetch").is_none(), "{name}: nothing before a fetch");
        remote(&b).fetch().expect("fetch");
        let seen = remote(&b).read_remote(&on).expect("read").expect("model");
        assert_eq!(seen.content, local.content, "{name}");
        assert_eq!(seen.meta, local.meta, "{name}");
        assert_eq!(remote(&b).remote_branches().expect("branches"), vec![on.clone()], "{name}");
        assert!(b.store.read(&ModelAt::Working { branch: &on }).expect("local").is_none(), "{name}: fetch is not pull");
        let old = remote(&b).read_remote_at(&on, &first).expect("at").expect("version");
        assert_eq!(old.content, local.content, "{name}");
    }
}

#[test]
fn test_remote_push_is_refused_when_the_remote_moved() {
    for (name, kind) in KINDS {
        let shared = bare_remote();
        let (a, b) = (git_peer(kind, shared.path(), 1), git_peer(kind, shared.path(), 2));
        let on = branch("main");
        let v1 = save(&a, "main", "one", &Expected::Absent, 1);
        let model = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
        remote(&a).push(&on, &model, None).expect("first push");

        remote(&b).fetch().expect("fetch");
        let theirs = remote(&b).read_remote(&on).expect("read").expect("model");
        let v2 = save(&a, "main", "two", &Expected::At(v1.clone()), 2);
        let updated = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
        remote(&a).push(&on, &updated, Some(&v1)).expect("a moves the remote on");

        save(&b, "main", "mine", &Expected::Absent, 2);
        let mine = b.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
        let result = remote(&b).push(&on, &mine, Some(&theirs.revision));
        assert!(matches!(result, Err(Error::StalePush { .. })), "{name}: {result:?}");
        remote(&b).fetch().expect("fetch");
        assert_eq!(remote(&b).read_remote(&on).expect("read").expect("model").revision, v2, "{name}: untouched");

        let create = remote(&b).push(&on, &mine, None);
        assert!(matches!(create, Err(Error::StalePush { .. })), "{name}: creating over an existing one: {create:?}");
    }
}

#[test]
fn test_remote_layer_records_travel_with_the_model() {
    for (name, kind) in KINDS {
        let shared = bare_remote();
        let (a, b) = (git_peer(kind, shared.path(), 1), git_peer(kind, shared.path(), 2));
        let on = branch("main");
        save(&a, "main", "one", &Expected::Absent, 1);
        let record = git_in(
            &a.models_repo,
            &[
                "commit-tree",
                "-m",
                "record",
                &git_in(&a.models_repo, &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"]),
            ],
        );
        git_in(&a.models_repo, &["update-ref", "refs/canvas/layers/feature", &record]);
        let model = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
        remote(&a).push(&on, &model, None).expect("push");

        remote(&b).fetch().expect("fetch");
        let fetched = git_in(&b.models_repo, &["rev-parse", "refs/canvas/remotes/origin/layers/feature"]);
        assert_eq!(fetched, record, "{name}");
    }
}

#[test]
fn test_remote_records_of_a_remote_not_called_origin_stay_out_of_origins_namespace() {
    let shared = bare_remote();
    let (a, b) = (
        git_peer_named(GitKind::HiddenRefs, shared.path(), "team", 1),
        git_peer_named(GitKind::HiddenRefs, shared.path(), "team", 2),
    );
    // A real `origin` somewhere else, whose fetched records must survive the `team` fetch.
    let elsewhere = bare_remote();
    git_in(&b.project_dir, &["remote", "add", "origin", elsewhere.path().to_str().expect("utf8")]);
    let origins_copy = git_in(
        &b.models_repo,
        &[
            "commit-tree",
            "-m",
            "origin's",
            &git_in(&b.models_repo, &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"]),
        ],
    );
    git_in(&b.models_repo, &["update-ref", "refs/canvas/remotes/origin/layers/kept", &origins_copy]);

    let on = branch("main");
    save(&a, "main", "one", &Expected::Absent, 1);
    let tree = git_in(&a.models_repo, &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"]);
    let record = git_in(&a.models_repo, &["commit-tree", &tree, "-m", "record"]);
    git_in(&a.models_repo, &["update-ref", "refs/canvas/layers/feature", &record]);
    let model = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
    remote(&a).push(&on, &model, None).expect("push");

    remote(&b).fetch().expect("fetch");
    assert_eq!(git_in(&b.models_repo, &["rev-parse", "refs/canvas/remotes/team/layers/feature"]), record);
    let origin_refs = git_in(&b.models_repo, &["for-each-ref", "--format=%(refname)", "refs/canvas/remotes/origin/"]);
    assert_eq!(origin_refs, "refs/canvas/remotes/origin/layers/kept", "the team fetch left origin's copies alone");
}

#[test]
fn test_remote_a_refusal_that_is_not_a_race_names_the_ref_and_why() {
    let shared = bare_remote();
    let a = git_peer(GitKind::Sidecar, shared.path(), 1);
    let on = branch("main");
    let first = save(&a, "main", "one", &Expected::Absent, 1);
    let model = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
    remote(&a).push(&on, &model, None).expect("push");
    // The bare repository's HEAD is main, and git refuses to delete the branch HEAD names.
    let refused = remote(&a).push_delete(&on, &first);
    assert!(
        matches!(&refused, Err(Error::PushRejected { reference, reason })
            if reference == "refs/heads/main" && reason.contains("current branch")),
        "{refused:?}"
    );
}

#[test]
fn test_remote_delete_propagates_through_a_fetch() {
    for (name, kind) in KINDS {
        let shared = bare_remote();
        let (a, b) = (git_peer(kind, shared.path(), 1), git_peer(kind, shared.path(), 2));
        let on = branch("other");
        let v1 = save(&a, "other", "one", &Expected::Absent, 1);
        let model = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
        remote(&a).push(&on, &model, None).expect("push");
        remote(&b).fetch().expect("fetch");
        assert!(remote(&b).read_remote(&on).expect("read").is_some(), "{name}");

        let stale = remote(&a).push_delete(&on, &Revision::of_version(9));
        assert!(stale.is_err(), "{name}: a wrong lease deletes nothing");
        remote(&a).push_delete(&on, &v1).expect("delete");
        assert!(remote(&a).read_remote(&on).expect("read").is_none(), "{name}: tracking dropped at once");
        remote(&b).fetch().expect("fetch");
        assert!(remote(&b).read_remote(&on).expect("read").is_none(), "{name}: the prune follows");
        assert!(remote(&b).remote_branches().expect("branches").is_empty(), "{name}");
    }
}

#[test]
fn test_remote_working_state_round_trips_and_stays_local() {
    for (name, kind) in KINDS {
        let shared = bare_remote();
        let a = git_peer(kind, shared.path(), 1);
        let on = branch("main");
        assert_eq!(remote(&a).working_state(&on).expect("none yet"), WorkingState::default(), "{name}");

        let state = WorkingState {
            pulled: Some(Pulled {
                revision: Revision::of_version(3),
                content: model_content("x"),
                serial: Serial::new(4).expect("serial"),
            }),
            conflicts: vec![ElementConflict {
                target: "node:api".parse().expect("target"),
                ours: ConflictChange::Modified,
                theirs: ConflictChange::Removed,
            }],
            tombstone: true,
        };
        remote(&a).set_working_state(&on, &WorkingState::default(), &state).expect("set");
        assert_eq!(remote(&a).working_state(&on).expect("get"), state, "{name}");
        let refs = git_in(&a.models_repo, &["for-each-ref", "--format=%(refname)", "refs/canvas/state/"]);
        assert_eq!(refs, "refs/canvas/state/main", "{name}");

        save(&a, "main", "one", &Expected::Absent, 1);
        let model = a.store.read(&ModelAt::Working { branch: &on }).expect("read").expect("model");
        remote(&a).push(&on, &model, None).expect("push");
        let upstream = git_in(shared.path(), &["for-each-ref", "--format=%(refname)"]);
        assert!(!upstream.contains("state"), "{name}: state never travels: {upstream}");

        remote(&a).set_working_state(&on, &state, &WorkingState::default()).expect("clear");
        let refs = git_in(&a.models_repo, &["for-each-ref", "--format=%(refname)", "refs/canvas/state/"]);
        assert!(refs.is_empty(), "{name}: the default state leaves no ref: {refs}");
    }
}

fn model_content(guide: &str) -> canvas_app::ContentId {
    canvas_app::ContentId::of_files(&model_files(guide))
}

#[test]
fn test_remote_working_state_refuses_hostile_files() {
    let pulled = |revision: &str, content: &str, serial: u64| {
        format!(
            r#"{{"conflicts":[],"pulled":{{"content":"{content}","revision":"{revision}","serial":{serial}}},"tombstone":false,"version":1}}"#
        )
    };
    let conflicts = |count: usize| {
        let one = r#"{"ours":"added","target":"node:a","theirs":"added"}"#;
        format!(r#"{{"conflicts":[{}],"pulled":null,"tombstone":false,"version":1}}"#, vec![one; count].join(","))
    };
    let target = |target: &str| {
        format!(
            r#"{{"conflicts":[{{"ours":"added","target":"{target}","theirs":"added"}}],"pulled":null,"tombstone":false,"version":1}}"#
        )
    };
    let cases: Vec<(&str, String)> = vec![
        ("not json", "{".to_owned()),
        ("unknown key", r#"{"conflicts":[],"extra":1,"pulled":null,"tombstone":false,"version":1}"#.to_owned()),
        ("unknown version", r#"{"conflicts":[],"pulled":null,"tombstone":false,"version":9}"#.to_owned()),
        ("control characters in a target", target("node:a\\nb")),
        ("a target of no known kind", target("what:x")),
        ("a file target that climbs out", target("file:../x")),
        ("an empty file target", target("file:")),
        ("a bad revision", pulled("a b", "0123456789abcdef", 1)),
        ("a bad content id", pulled("s1", "not hex!", 1)),
        ("serial zero", pulled("s1", "0123456789abcdef", 0)),
        ("too many conflicts", conflicts(10_001)),
        ("an oversized file", format!("{}{}", conflicts(1), " ".repeat(1 << 21))),
    ];
    for (name, kind) in KINDS {
        let shared = bare_remote();
        let a = git_peer(kind, shared.path(), 1);
        let on = branch("main");
        save(&a, "main", "one", &Expected::Absent, 1);
        for (why, text) in &cases {
            let blob = {
                fs::write(a.models_repo.join("state.tmp"), text).expect("write");
                git_in(&a.models_repo, &["hash-object", "-w", "state.tmp"])
            };
            let tree = git_in_input(&a.models_repo, &format!("100644 blob {blob}\tstate.json\n"));
            let commit = git_in(&a.models_repo, &["commit-tree", &tree, "-m", "forged"]);
            git_in(&a.models_repo, &["update-ref", "refs/canvas/state/main", &commit]);
            let result = remote(&a).working_state(&on);
            assert!(matches!(result, Err(Error::InvalidWorkingState { .. })), "{name}/{why}: {result:?}");
        }

        // A state commit that holds no state file at all.
        let empty = git_in_input(&a.models_repo, "");
        let commit = git_in(&a.models_repo, &["commit-tree", &empty, "-m", "forged"]);
        git_in(&a.models_repo, &["update-ref", "refs/canvas/state/main", &commit]);
        let result = remote(&a).working_state(&on);
        assert!(matches!(result, Err(Error::InvalidWorkingState { .. })), "{name}/missing file: {result:?}");
    }
}

fn git_in_input(repo: &std::path::Path, input: &str) -> String {
    let out =
        canvas_extract::run_git_with_input(repo, &["mktree"], input.as_bytes(), &canvas_extract::GitConfig::default())
            .expect("mktree");
    String::from_utf8(out).expect("utf8").trim().to_owned()
}

#[test]
fn test_remote_locks_are_atomic_and_have_nothing_to_clear() {
    for (name, kind) in KINDS {
        let shared = bare_remote();
        let a = git_peer(kind, shared.path(), 1);
        let on = branch("main");
        let remote = remote(&a);
        assert_eq!(remote.lock_mode(), LockMode::Atomic, "{name}");
        let id: LockId = "0123456789abcdef0123456789abcdef".parse().expect("id");
        let request = LockRequest {
            id: &id,
            branch: &on,
            owner: "me",
            operation: LockOperation::Pull,
            now_ms: 1,
            ttl: std::time::Duration::from_secs(1),
        };
        assert!(remote.acquire(&request).expect("acquire").is_none(), "{name}");
        assert!(remote.current_lock(&on).expect("current").is_none(), "{name}");
        let held = canvas_app::LockInfo {
            id: id.clone(),
            branch: on.clone(),
            owner: "me".to_owned(),
            operation: LockOperation::Pull,
            created_ms: 1,
            expires_ms: 2,
            version: "v1".parse().expect("version"),
        };
        remote.release(&held).expect("release");
        let result = remote.force_unlock(&id);
        assert!(matches!(result, Err(Error::LocksAtomic { .. })), "{name}: {result:?}");
    }
}

#[test]
fn test_remote_refuses_transports_that_run_programs() {
    let marker = tempfile::tempdir().expect("temp dir");
    let pwned = marker.path().join("pwned");
    let a = git_peer(GitKind::HiddenRefs, bare_remote().path(), 1);
    let helper = format!("ext::sh -c touch% {}", pwned.display());
    git_in(&a.project_dir, &["remote", "set-url", "origin", &helper]);
    let result = remote(&a).fetch();
    assert!(matches!(result, Err(Error::GitFailed { .. })), "{result:?}");
    assert!(!pwned.exists(), "the helper program ran");
}

#[test]
fn test_remote_errors_do_not_quote_credentials_in_urls() {
    let a = git_peer(GitKind::HiddenRefs, bare_remote().path(), 1);
    git_in(&a.project_dir, &["remote", "set-url", "origin", "https://someone-secret@127.0.0.1:9/o/r.git"]);
    let err = remote(&a).fetch().expect_err("nothing listens there");
    let Error::GitFailed { stderr, .. } = &err else {
        panic!("expected git's own failure: {err:?}");
    };
    assert!(stderr.contains("127.0.0.1:9"), "git quoted the URL, so the redaction is exercised: {stderr}");
    assert!(!stderr.contains("someone-secret"), "{stderr}");
}

#[test]
fn test_remote_none_for_a_hidden_refs_store_without_a_remote_name() {
    let (_dir, project) = common::store_support::scratch_git();
    let spec = "hidden-refs".parse().expect("spec");
    let store = canvas_app::StoreRegistry::builtin()
        .open(
            &spec,
            project,
            None,
            canvas_app::StoreConfig::default(),
            canvas_app::Services::system().expect("services"),
        )
        .expect("store");
    assert!(store.remote().is_none());
}

#[test]
fn test_store_refs_in_project_is_true_only_where_the_refs_are_the_projects() {
    let shared = bare_remote();
    for (name, kind, expected) in [("hidden-refs", GitKind::HiddenRefs, true), ("sidecar", GitKind::Sidecar, false)] {
        let peer = git_peer(kind, shared.path(), 1);
        assert_eq!(peer.store.refs_in_project(), expected, "{name}");
    }
}
