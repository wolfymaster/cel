//! What every `LayerStore` that outlives the process promises, run over each of them.

mod common;

use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};

use cel_app::{
    Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, AppConfig, Description, Error,
    FileLayerStore, GitLayerStore, GitRepo, LayerOrigin, LayerRecord, LayerStore, Narration, RepoConfig, Services,
    StoreConfig,
};
use cel_core::{LifecycleState, diff};
use common::remote_rig::{self, BUCKET};
use common::s3_server::S3Server;
use common::*;

/// A place that keeps layer records, and a way to open another handle onto the same place.
struct Place {
    /// What must outlive the handles: the directory, or the bucket's server and working copy.
    _keep: Box<dyn std::any::Any>,
    open: Box<dyn Fn() -> Arc<dyn LayerStore>>,
}

type Make = fn() -> Place;

fn git_place() -> Place {
    let dir = tempfile::tempdir().expect("tempdir");
    cel_extract::run_git(dir.path(), &["init", "-q", "-b", "main"], &cel_extract::GitConfig::default())
        .expect("git init");
    let path = dir.path().to_path_buf();
    let open = Box::new(move || {
        let repo = GitRepo::new(&path, &AppConfig::default(), &RepoConfig::default()).expect("repo");
        Arc::new(GitLayerStore::new(repo)) as Arc<dyn LayerStore>
    });
    Place { _keep: Box::new(dir), open }
}

fn file_place() -> Place {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("layers");
    let open = Box::new(move || {
        Arc::new(FileLayerStore::new(path.clone(), &StoreConfig::default(), Services::system().expect("services")))
            as Arc<dyn LayerStore>
    });
    Place { _keep: Box::new(dir), open }
}

/// The layer store of an object-store developer, whose records live next to the bucket's cache.
fn bucket_place() -> Place {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let peer = remote_rig::bucket_peer(&server, 1);
    let store = Arc::clone(&peer.store);
    let open = Box::new(move || store.layer_store().expect("layer store"));
    Place { _keep: Box::new((server, peer)), open }
}

const PLACES: [(&str, Make); 3] = [("git", git_place), ("file", file_place), ("bucket", bucket_place)];

fn fresh(name: &str) -> LayerRecord {
    LayerRecord {
        name: name.to_owned(),
        origin: LayerOrigin::Draft,
        state: LifecycleState::Drafting,
        changes: Default::default(),
        spec: None,
        spec_base: None,
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_000,
        narration: Default::default(),
        branches: Vec::new(),
        pushed: None,
        version: 0,
    }
}

fn branch_record(name: &str) -> LayerRecord {
    LayerRecord { origin: LayerOrigin::Branch, ..fresh(name) }
}

/// A record with a change of every kind and a spec with non-ASCII text.
fn busy(name: &str) -> LayerRecord {
    let base = base_model();
    let mut branch = base.clone();
    branch.nodes.insert(id("cache"), node("cache", "store", Some("api"), &["area:core"]));
    branch.nodes.get_mut(&id("db")).expect("db").notes = "now with notes".to_owned();
    branch.edges.remove(&id("e2"));
    branch.machines.insert(id("flow"), flow_chart(&["idle", "busy", "done"]));
    LayerRecord {
        state: LifecycleState::Proposed,
        changes: diff(&base, &branch),
        spec: Some("# Spec\n\nDo the thing.\n\nUnicode: caf\u{e9}\n".to_owned()),
        spec_base: Some("xxh3:000000000000002a".to_owned()),
        updated_at: 1_700_000_005_000,
        ..fresh(name)
    }
}

#[test]
fn test_layer_store_put_round_trips_every_field_through_another_handle() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        let stored = store.put(busy("feat/x")).expect(label);
        assert_eq!(stored.version, 1, "{label}");
        assert_eq!(stored.changes.len(), 4, "{label}: the fixture covers every kind of change");
        for reader in [store, (place.open)()] {
            assert_eq!(reader.get("feat/x").expect(label), Some(stored.clone()), "{label}");
            assert_eq!(reader.list().expect(label).records, std::slice::from_ref(&stored), "{label}");
        }
        let without = (place.open)().put(LayerRecord { spec: None, ..stored }).expect(label);
        assert_eq!(without.version, 2, "{label}");
        assert_eq!((place.open)().get("feat/x").expect(label).expect("some").spec, None, "{label}");
    }
}

fn narrated(name: &str) -> LayerRecord {
    let annotation = |raw: &str, anchor| Annotation {
        id: id(raw),
        anchor,
        kind: AnnotationKind::Gap,
        severity: AnnotationSeverity::Must,
        status: AnnotationStatus::Resolved,
        status_by: Some("triager".to_owned()),
        text: "No cache invalidation\non write.".to_owned(),
        author: "reviewer".to_owned(),
        created_at: 1_700_000_001_000,
        updated_at: 1_700_000_002_000,
    };
    LayerRecord {
        narration: Narration {
            description: Some(Description {
                text: "Adds a cache.".to_owned(),
                author: "agent-1".to_owned(),
                updated_at: 1_700_000_003_000,
                changes_digest: "xxh3:000000000000002a".to_owned(),
            }),
            annotations: vec![annotation("a1", Anchor::Layer), annotation("a2", Anchor::Node(id("cache")))],
        },
        ..busy(name)
    }
}

#[test]
fn test_layer_store_put_round_trips_narration_and_keeps_the_version_contract() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        let one = store.put(narrated("feat/x")).expect(label);
        assert_eq!((place.open)().get("feat/x").expect(label), Some(one.clone()), "{label}");

        let two = store.put(LayerRecord { narration: Narration::default(), ..one.clone() }).expect(label);
        let stale = store.put(LayerRecord { narration: narrated("feat/x").narration, ..one });
        assert!(matches!(stale, Err(Error::StaleVersion { expected: 1, actual: 2, .. })), "{label}: {stale:?}");
        let read = (place.open)().get("feat/x").expect(label).expect("some");
        assert_eq!(read, two, "{label}: the refused write left the narration alone");
        assert_eq!(read.narration, Narration::default(), "{label}");
    }
}

#[test]
fn test_layer_store_put_follows_the_version_contract() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        assert!(matches!(store.put(LayerRecord { version: 3, ..fresh("a") }), Err(Error::UnknownLayer(n)) if n == "a"));
        assert!(store.list().expect(label).records.is_empty(), "{label}: a refused write stores nothing");

        let one = store.put(fresh("a")).expect(label);
        assert!(matches!(store.put(fresh("a")), Err(Error::LayerExists(n)) if n == "a"), "{label}");
        let two = store.put(LayerRecord { state: LifecycleState::Approved, ..one.clone() }).expect(label);
        assert_eq!(two.version, 2, "{label}");
        let stale = store.put(LayerRecord { state: LifecycleState::Abandoned, ..one });
        assert!(matches!(stale, Err(Error::StaleVersion { expected: 1, actual: 2, .. })), "{label}: {stale:?}");
        assert_eq!(store.get("a").expect(label), Some(two), "{label}");
        for bad in ["bad name", "", "a..b", "a/", ".a"] {
            assert!(matches!(store.put(fresh(bad)), Err(Error::InvalidLayerName { .. })), "{label}: {bad:?}");
        }
        assert!(store.get("../escape").expect(label).is_none(), "{label}");
    }
}

#[test]
fn test_layer_store_remove_frees_the_name() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        let stored = store.put(busy("a")).expect(label);
        assert_eq!(store.remove("a").expect(label), stored, "{label}");
        assert!(store.get("a").expect(label).is_none(), "{label}");
        assert!(store.list().expect(label).records.is_empty(), "{label}");
        assert!(matches!(store.remove("a"), Err(Error::UnknownLayer(n)) if n == "a"), "{label}");
        assert!(matches!(store.put(LayerRecord { version: 1, ..fresh("a") }), Err(Error::UnknownLayer(_))), "{label}");
        store.put(fresh("a")).expect("the name is free again");
    }
}

#[test]
fn test_layer_store_a_name_never_has_two_live_records() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        store.put(fresh("x")).expect(label);
        assert!(matches!(store.put(branch_record("x")), Err(Error::LayerExists(_))), "{label}: a live draft blocks it");
        store.remove("x").expect(label);
        store.put(branch_record("x")).expect("a branch layer may take a removed draft's name");
        assert_eq!(store.get("x").expect(label).expect("some").origin, LayerOrigin::Branch, "{label}");
        assert!(matches!(store.put(fresh("x")), Err(Error::LayerExists(_))), "{label}");
    }
}

#[test]
fn test_layer_store_branch_records_belong_to_the_watcher_and_drafts_never_do() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        for record in [branch_record("feat/x"), branch_record("gone"), fresh("idea"), fresh("main")] {
            store.put(record).expect(label);
        }
        assert_eq!(store.branch_layers().expect(label).into_iter().collect::<Vec<_>>(), ["feat/x", "gone"], "{label}");
        assert!(matches!(store.remove_branch("idea"), Err(Error::LayerExists(_))), "{label}");
        assert!(store.get("idea").expect(label).is_some(), "{label}: a refused removal removes nothing");
        assert!(matches!(store.remove_branch("nope"), Err(Error::UnknownLayer(_))), "{label}");

        let keep: BTreeSet<String> = ["feat/x".to_owned()].into();
        let pruned = store.prune_orphans(&keep).expect(label);
        assert_eq!(pruned.removed, ["gone"], "{label}");
        assert!(pruned.failed.is_empty(), "{label}");
        let left: Vec<String> = store.list().expect(label).records.into_iter().map(|r| r.name).collect();
        assert_eq!(left, ["feat/x", "idea", "main"], "{label}: drafts are never pruned");
        store.remove_branch("feat/x").expect(label);
        assert!(store.get("feat/x").expect(label).is_none(), "{label}");
    }
}

#[test]
fn test_layer_store_concurrent_writers_have_exactly_one_winner() {
    for (label, make) in PLACES {
        let place = make();
        let creators = Arc::new(Barrier::new(4));
        let created: Vec<_> = (0..4)
            .map(|_| {
                let store = (place.open)();
                let barrier = Arc::clone(&creators);
                std::thread::spawn(move || {
                    barrier.wait();
                    store.put(fresh("race")).is_ok()
                })
            })
            .collect();
        let winners = created.into_iter().map(|t| t.join().expect("thread")).filter(|won| *won).count();
        assert_eq!(winners, 1, "{label}: one create wins");

        let current = (place.open)().get("race").expect(label).expect("some");
        let updaters = Arc::new(Barrier::new(4));
        let updated: Vec<_> = (0..4)
            .map(|_| {
                let (store, barrier, base) = ((place.open)(), Arc::clone(&updaters), current.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    store.put(LayerRecord { state: LifecycleState::Proposed, ..base }).is_ok()
                })
            })
            .collect();
        let winners = updated.into_iter().map(|t| t.join().expect("thread")).filter(|won| *won).count();
        assert_eq!(winners, 1, "{label}: one update wins");
        assert_eq!((place.open)().get("race").expect(label).expect("some").version, 2, "{label}");
    }
}

#[test]
fn test_layer_store_a_store_with_no_remote_copies_seeds_nothing() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        store.put(branch_record("feat")).expect(label);
        assert!(store.seed_from_remote("feat").expect(label).is_none(), "{label}");
    }
}

#[test]
fn test_layer_store_a_recreated_name_continues_the_numbering() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        let one = store.put(fresh("a")).expect(label);
        let two = store.put(LayerRecord { state: LifecycleState::Approved, ..one.clone() }).expect(label);
        store.remove("a").expect(label);
        let again = store.put(fresh("a")).expect("the name is free");
        assert_eq!(again.version, 3, "{label}: continues after the removed version {}", two.version);
        let stale = store.put(LayerRecord { state: LifecycleState::Abandoned, ..two });
        assert!(matches!(stale, Err(Error::StaleVersion { expected: 2, actual: 3, .. })), "{label}: {stale:?}");
    }
}

#[test]
fn test_layer_store_a_removal_racing_a_write_never_resurrects_the_layer() {
    for (label, make) in PLACES {
        let place = make();
        for round in 0..40 {
            let name = format!("race-{round}");
            let first = (place.open)().put(fresh(&name)).expect(label);
            let barrier = Arc::new(Barrier::new(2));
            let remover = {
                let (store, barrier, name) = ((place.open)(), Arc::clone(&barrier), name.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    store.remove(&name)
                })
            };
            let writer = {
                let (store, barrier) = ((place.open)(), Arc::clone(&barrier));
                let update = LayerRecord { state: LifecycleState::Proposed, ..first };
                std::thread::spawn(move || {
                    barrier.wait();
                    store.put(update)
                })
            };
            let (removed, written) = (remover.join().expect("thread"), writer.join().expect("thread"));
            let left = (place.open)().get(&name).expect(label);
            match (removed, written) {
                // The write landed first and the removal took the new version, or the removal took
                // the old one and the write was refused: either way nothing is left.
                (Ok(_), _) => assert!(left.is_none(), "{label}/{name}: a removed layer came back: {left:?}"),
                (Err(_), Ok(_)) => assert_eq!(left.map(|r| r.version), Some(2), "{label}/{name}"),
                (Err(removal), Err(write)) => panic!("{label}/{name}: both lost: {removal:?} {write:?}"),
            }
        }
    }
}

#[test]
fn test_layer_store_remove_branch_never_takes_a_draft_that_took_the_name() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        store.put(branch_record("x")).expect(label);
        store.remove("x").expect(label);
        store.put(fresh("x")).expect("a draft takes the name");
        assert!(matches!(store.remove_branch("x"), Err(Error::LayerExists(_))), "{label}");
        assert_eq!(store.get("x").expect(label).map(|r| r.origin), Some(LayerOrigin::Draft), "{label}");
    }
}

#[test]
fn test_layer_store_remove_seen_removes_only_the_record_it_saw() {
    for (label, make) in PLACES {
        let place = make();
        let store = (place.open)();
        let seen = store.put(fresh("x")).expect(label);
        let newer = store.put(seen.clone()).expect(label);
        let stale = store.remove_seen(&seen);
        assert!(matches!(stale, Err(Error::StaleVersion { .. })), "{label}: {stale:?}");
        assert_eq!(store.get("x").expect(label), Some(newer.clone()), "{label}");
        assert!(
            matches!(
                store.remove_seen(&LayerRecord { name: "none".into(), ..newer.clone() }),
                Err(Error::UnknownLayer(_))
            ),
            "{label}"
        );

        let as_branch = LayerRecord { origin: LayerOrigin::Branch, ..newer.clone() };
        assert!(matches!(store.remove_seen(&as_branch), Err(Error::LayerExists(_))), "{label}");
        assert_eq!(store.get("x").expect(label), Some(newer.clone()), "{label}");

        assert_eq!(store.remove_seen(&newer).expect(label), newer, "{label}");
        assert!(store.get("x").expect(label).is_none(), "{label}");
    }
}

#[cfg(unix)]
#[test]
fn test_file_layer_store_refuses_planted_links_and_odd_entries() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let layers = dir.path().join("layers");
    let config = StoreConfig {
        model_limits: cel_app::ModelLimits { max_bytes: 1 << 16, ..Default::default() },
        ..StoreConfig::default()
    };
    let open = || FileLayerStore::new(layers.clone(), &config, Services::system().expect("services"));

    // A symlinked store directory.
    symlink(elsewhere.path(), &layers).expect("link");
    assert!(matches!(open().get("a"), Err(Error::StoreLayout { .. })));
    assert!(matches!(open().put(fresh("a")), Err(Error::StoreLayout { .. })));
    assert!(matches!(open().list(), Err(Error::StoreLayout { .. })));
    fs::remove_file(&layers).expect("unlink");

    // A symlinked version directory, an oversize record and a directory that is no layer's.
    open().put(fresh("link")).expect("put");
    open().put(fresh("big")).expect("put");
    open().put(fresh("lie")).expect("put");
    fs::create_dir_all(layers.join("not a layer")).expect("odd dir");
    let real = layers.join("link/v1");
    fs::rename(&real, elsewhere.path().join("v1")).expect("move away");
    symlink(elsewhere.path().join("v1"), &real).expect("link");
    fs::write(layers.join("big/v1/record.json"), vec![b' '; 1 << 17]).expect("oversize");
    fs::rename(layers.join("lie/v1"), layers.join("lie/v7")).expect("renumber");

    let listing = open().list().expect("list");
    assert!(listing.records.is_empty(), "{:?}", listing.records);
    let mut unreadable: Vec<_> = listing.unreadable.iter().map(|(name, _)| name.as_str()).collect();
    unreadable.sort();
    assert_eq!(unreadable, ["big", "lie", "link", "not a layer"]);
    for name in ["big", "lie", "link"] {
        let got = open().get(name);
        assert!(matches!(got, Err(Error::StoreLayout { .. })), "{name}: {got:?}");
    }
}
