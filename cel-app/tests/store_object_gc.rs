//! Garbage collection of abandoned drafts in the object-store backend, against the in-process S3
//! server: what is collected, what is kept, and that a failed or repeated run converges.

mod common;

use std::time::Duration;

use cel_app::{Error, LayerGcConfig, LayerGcReport, LayerOrigin};
use cel_core::LifecycleState;
use common::remote_rig::{GitKind, Peer, bare_remote, bucket_peer, git_peer};
use common::s3_server::S3Server;

const BUCKET: &str = "gc-tests";
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

fn config() -> LayerGcConfig {
    LayerGcConfig { older_than: TTL }
}

/// Stores the draft `name` in `state`, last touched at `updated_at`, with the spec `spec`, and sends it.
fn send_draft(peer: &Peer, name: &str, state: LifecycleState, updated_at: u64, spec: Option<&str>) {
    peer.edit_draft(name, |record| {
        record.state = state;
        record.updated_at = updated_at;
        record.spec = spec.map(str::to_owned);
        record.spec_base = spec.map(|_| "base".to_owned());
    });
    let receipt = peer.store.remote().expect("remote").push_records().expect("push");
    assert!(receipt.warnings.is_empty(), "{:?}", receipt.warnings);
}

fn gc(peer: &Peer, dry_run: bool) -> LayerGcReport {
    peer.store.remote().expect("remote").gc_abandoned_layers(&config(), dry_run).expect("gc")
}

fn record_keys(server: &S3Server, layer: &str) -> Vec<String> {
    let needle = format!("records/drafts/{layer}/");
    server.keys().into_iter().filter(|key| key.contains(&needle)).collect()
}

fn object_count(server: &S3Server) -> usize {
    server.keys().iter().filter(|key| key.contains("objects/")).count()
}

/// A peer whose clock is `days` days past the epoch.
fn peer_at(server: &S3Server, days: u64) -> Peer {
    let peer = bucket_peer(server, 1);
    peer.clock.set(days * DAY_MS);
    peer
}

#[test]
fn test_gc_deletes_old_abandoned_drafts_with_their_versions_and_specs() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let peer = peer_at(&server, 30);
    send_draft(&peer, "old", LifecycleState::Drafting, DAY_MS, Some("# spec of old"));
    send_draft(&peer, "old", LifecycleState::Abandoned, 2 * DAY_MS, Some("# spec of old"));
    send_draft(&peer, "recent", LifecycleState::Abandoned, 29 * DAY_MS, Some("# spec of recent"));
    send_draft(&peer, "live", LifecycleState::Drafting, DAY_MS, Some("# spec of live"));
    assert_eq!(record_keys(&server, "old").len(), 2);
    assert_eq!(object_count(&server), 3);

    let report = gc(&peer, false);

    assert_eq!(report.removed.len(), 1, "{report:?}");
    assert_eq!((report.removed[0].name.as_str(), report.removed[0].versions, report.removed[0].objects), ("old", 2, 1));
    assert!(report.failed.is_empty() && report.unreadable.is_empty(), "{report:?}");
    assert!(record_keys(&server, "old").is_empty());
    assert_eq!(record_keys(&server, "recent").len(), 1, "an abandoned layer inside the TTL stays");
    assert_eq!(record_keys(&server, "live").len(), 1, "a layer that is not abandoned stays");
    assert_eq!(object_count(&server), 2);
}

#[test]
fn test_gc_dry_run_reports_and_deletes_nothing() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let peer = peer_at(&server, 30);
    send_draft(&peer, "old", LifecycleState::Abandoned, DAY_MS, Some("# spec"));
    let before = server.keys();

    let report = gc(&peer, true);

    assert!(report.dry_run);
    assert_eq!(report.removed.len(), 1);
    assert_eq!(server.keys(), before);
}

#[test]
fn test_gc_is_idempotent_and_finishes_a_half_collected_layer() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let peer = peer_at(&server, 30);
    send_draft(&peer, "old", LifecycleState::Drafting, DAY_MS, None);
    send_draft(&peer, "old", LifecycleState::Abandoned, DAY_MS, None);
    server.fail_deletes("models/records/drafts/old/v00000000000000000002", 500);

    let first = gc(&peer, false);
    assert_eq!(first.failed.len(), 1, "{first:?}");
    assert!(first.removed.is_empty());
    assert_eq!(record_keys(&server, "old").len(), 1, "only the newest, abandoned, version is left");

    server.clear_faults();
    let second = gc(&peer, false);
    assert_eq!(second.removed.len(), 1, "{second:?}");
    assert!(record_keys(&server, "old").is_empty());

    let third = gc(&peer, false);
    assert!(third.removed.is_empty() && third.failed.is_empty(), "{third:?}");
}

#[test]
fn test_gc_keeps_a_spec_object_that_a_surviving_record_names() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let peer = peer_at(&server, 30);
    send_draft(&peer, "old", LifecycleState::Abandoned, DAY_MS, Some("# shared spec"));
    send_draft(&peer, "live", LifecycleState::Drafting, DAY_MS, Some("# shared spec"));
    assert_eq!(object_count(&server), 1);

    let report = gc(&peer, false);

    assert_eq!(report.removed[0].objects, 0, "{report:?}");
    assert_eq!(object_count(&server), 1);
}

#[test]
fn test_gc_leaves_branch_layer_records_and_unreadable_records_alone() {
    let server = S3Server::start(BUCKET).expect("s3 server");
    let peer = peer_at(&server, 30);
    peer.store
        .layer_store()
        .expect("layers")
        .put(cel_app::LayerRecord {
            name: "feature".into(),
            origin: LayerOrigin::Branch,
            state: LifecycleState::Abandoned,
            changes: Default::default(),
            spec: None,
            spec_base: None,
            created_at: 1,
            updated_at: 1,
            narration: Default::default(),
            branches: Vec::new(),
            pushed: None,
            version: 0,
        })
        .expect("put");
    peer.store.remote().expect("remote").push_records().expect("push");
    server.put_object("models/records/drafts/broken/v00000000000000000001/record.json", b"not json");

    let report = gc(&peer, false);

    assert!(report.removed.is_empty(), "{report:?}");
    assert_eq!(report.unreadable.len(), 1, "{report:?}");
    assert!(server.keys().iter().any(|key| key.contains("records/layers/feature/")));
    assert!(server.keys().iter().any(|key| key.contains("records/drafts/broken/")));
}

#[test]
fn test_gc_on_a_git_remote_is_unsupported() {
    let remote = bare_remote();
    let peer = git_peer(GitKind::HiddenRefs, remote.path(), 1);
    let result = peer.store.remote().expect("remote").gc_abandoned_layers(&config(), false);
    assert!(matches!(result, Err(Error::LayerGcUnsupported)), "{result:?}");
}
