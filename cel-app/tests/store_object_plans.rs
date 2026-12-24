//! Plans and releases shared through the object-store backend, against the in-process S3 server, and
//! their one-time move out of the git directory.

mod common;

use cel_app::{
    DivergedReason, LocalDirStore, ModelStore, NarrationLimits, PlanStore, RecordsAdvance, RecordsReceipt, RemoteState,
};
use cel_core::{Author, NewMessage, Plan, Release, Topic};
use common::remote_rig::{GitKind, Peer, bare_remote, bucket_peer, git_peer};
use common::s3_server::S3Server;

const BUCKET: &str = "plan-tests";
const PLAN_KEY: &str = "models/plans/work.json";

fn server() -> S3Server {
    S3Server::start(BUCKET).expect("server")
}

fn remote(peer: &Peer) -> &dyn RemoteState {
    peer.store.remote().expect("a remote")
}

fn plans(peer: &Peer) -> PlanStore {
    PlanStore::in_dir(peer.store.plans_dir().expect("plans dir").expect("a place for plans"))
}

fn plan(name: &str, title: &str) -> Plan {
    Plan::new(name, title).expect("plan")
}

fn retitle(peer: &Peer, title: &str) {
    plans(peer).modify("work", |plan| Ok(Plan { title: title.to_owned(), ..plan.clone() })).expect("modify");
}

fn title(peer: &Peer) -> Option<String> {
    plans(peer).get("work").expect("get").map(|plan| plan.title)
}

fn push(peer: &Peer) -> RecordsReceipt {
    remote(peer).push_records().expect("push")
}

fn pull(peer: &Peer) -> RecordsAdvance {
    remote(peer).fetch().expect("fetch");
    remote(peer).advance_records(&NarrationLimits::default()).expect("advance")
}

/// Two developers who both have the plan `work`, level with the bucket.
fn shared(server: &S3Server) -> (Peer, Peer) {
    let (a, b) = (bucket_peer(server, 1), bucket_peer(server, 11));
    plans(&a).create(&plan("work", "first")).expect("create");
    assert_eq!(push(&a).pushed, ["plans/work"]);
    assert_eq!(pull(&b).advanced, ["plans/work"]);
    (a, b)
}

#[test]
fn test_object_store_plans_and_releases_travel_and_then_rest() {
    let server = server();
    let (a, b) = (bucket_peer(&server, 1), bucket_peer(&server, 11));
    plans(&a).create_release(&Release::new("v2", "Two").expect("release")).expect("create");
    plans(&a).create(&Plan { release: Some("v2".to_owned()), ..plan("work", "first") }).expect("create");
    let mut ahead = remote(&a).record_standing().expect("standing").ahead;
    ahead.sort();
    assert_eq!(ahead, ["plans/work", "releases/v2"]);
    assert_eq!(push(&a).pushed, ["releases/v2", "plans/work"], "the release a plan ships with goes first");

    let arrived = pull(&b);
    assert_eq!(arrived.arrived_plans().collect::<Vec<_>>(), ["work"]);
    assert_eq!(arrived.arrived_releases().collect::<Vec<_>>(), ["v2"]);
    assert_eq!(arrived.arrived_layers().count(), 0, "a plan is no layer");
    assert_eq!(plans(&b).list().expect("list"), plans(&a).list().expect("list"));
    assert_eq!(plans(&b).list_releases().expect("list"), plans(&a).list_releases().expect("list"));

    for peer in [&a, &b] {
        assert!(push(peer).pushed.is_empty(), "nothing changed, nothing is sent");
        assert_eq!(pull(peer), RecordsAdvance::default());
    }
    retitle(&b, "second");
    assert_eq!(push(&b).pushed, ["plans/work"]);
    pull(&a);
    assert_eq!(title(&a).as_deref(), Some("second"));
}

#[test]
fn test_object_store_an_unchanged_plan_is_not_downloaded_again() {
    let server = server();
    let (_a, b) = shared(&server);
    let gets = || server.requests().iter().filter(|line| line.starts_with("GET ") && line.contains(PLAN_KEY)).count();
    let before = gets();
    pull(&b);
    assert_eq!(gets(), before);
}

#[test]
fn test_object_store_a_removed_plan_is_removed_everywhere_and_its_name_can_be_used_again() {
    let server = server();
    let (a, b) = shared(&server);
    plans(&a).delete("work").expect("delete");
    assert_eq!(push(&a).pushed, ["plans/work"]);
    assert!(server.object(PLAN_KEY).is_some(), "the removal is an object, not an absence");
    assert_eq!(pull(&b).advanced, ["plans/work"]);
    assert_eq!(title(&b), None);
    assert!(push(&b).pushed.is_empty());

    plans(&b).create(&plan("work", "again")).expect("create");
    assert_eq!(push(&b).pushed, ["plans/work"]);
    pull(&a);
    assert_eq!(title(&a).as_deref(), Some("again"));
}

#[test]
fn test_object_store_a_plan_the_bucket_lost_is_kept_and_sent_again() {
    let server = server();
    let (a, _b) = shared(&server);
    assert_eq!(server.remove_prefix("models/plans/"), 1);
    pull(&a);
    assert_eq!(title(&a).as_deref(), Some("first"));
    assert_eq!(push(&a).pushed, ["plans/work"]);
    assert!(server.object(PLAN_KEY).is_some());
}

#[test]
fn test_object_store_a_plan_whose_changes_clash_keeps_both_versions() {
    let server = server();
    let (a, b) = shared(&server);
    retitle(&a, "from a");
    retitle(&b, "from b");
    push(&a);
    let lost = push(&b);
    assert!(lost.pushed.is_empty(), "{lost:?}");
    assert!(matches!(lost.warnings.as_slice(), [warning] if warning.contains("plans/work")), "{lost:?}");

    for _ in 0..2 {
        let clash = DivergedReason::PlanClash("both sides changed the title".to_owned());
        assert_eq!(pull(&b).diverged, [("plans/work".to_owned(), clash)]);
        assert!(push(&b).pushed.is_empty(), "a plan whose changes clash is never sent over the other");
    }
    assert_eq!(remote(&b).record_standing().expect("standing").diverged, ["plans/work"]);
    assert_eq!(title(&b).as_deref(), Some("from b"));
    pull(&a);
    assert_eq!(title(&a).as_deref(), Some("from a"));

    retitle(&b, "from a");
    assert!(pull(&b).diverged.is_empty(), "the same text on both sides settles it");
    retitle(&b, "after");
    assert_eq!(push(&b).pushed, ["plans/work"]);
}

#[test]
fn test_object_store_a_plan_changed_on_both_sides_is_combined_and_sent() {
    let server = server();
    let (a, b) = shared(&server);
    retitle(&a, "from a");
    let post = |peer: &Peer, text: &str, at| {
        let line = NewMessage::new(Author::User, Topic::General, text);
        plans(peer).modify("work", |plan| Ok(plan.post(&line, at)?)).expect("post");
    };
    post(&a, "from a", 1);
    post(&b, "from b", 2);
    push(&a);
    let merged = pull(&b);
    assert_eq!((merged.merged.as_slice(), merged.diverged.len()), (["plans/work".to_owned()].as_slice(), 0));
    assert_eq!(merged.arrived_plans().collect::<Vec<_>>(), ["work"]);
    assert_eq!(push(&b).pushed, ["plans/work"]);
    pull(&a);
    let both = plans(&a).get("work").expect("get").expect("work");
    assert_eq!(Some(&both), plans(&b).get("work").expect("get").as_ref());
    assert_eq!(both.title, "from a");
    assert_eq!(both.messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["from a", "from b"]);
}

#[test]
fn test_object_store_two_plans_made_under_one_name_are_not_mixed() {
    let server = server();
    let (a, b) = (bucket_peer(&server, 1), bucket_peer(&server, 11));
    plans(&a).create(&plan("work", "one")).expect("create");
    plans(&b).create(&plan("work", "another")).expect("create");
    push(&a);
    let pulled = pull(&b);
    assert!(matches!(pulled.diverged.as_slice(), [(_, DivergedReason::PlanClash(_))]), "{pulled:?}");
    assert_eq!(title(&b).as_deref(), Some("another"));
}

#[test]
fn test_object_store_a_plan_removed_here_and_changed_there_is_left_alone() {
    let server = server();
    let (a, b) = shared(&server);
    plans(&a).delete("work").expect("delete");
    retitle(&b, "still needed");
    push(&a);
    assert_eq!(pull(&b).diverged, [("plans/work".to_owned(), DivergedReason::RemovedOnOneSide)]);
    assert_eq!(title(&b).as_deref(), Some("still needed"));
}

#[test]
fn test_object_store_a_plan_whose_answer_was_lost_counts_as_sent() {
    let server = server();
    let (a, b) = shared(&server);
    retitle(&a, "second");
    server.lose_next_answer(PLAN_KEY);
    let sent = push(&a);
    assert_eq!((sent.pushed, sent.warnings), (vec!["plans/work".to_owned()], Vec::new()));
    pull(&b);
    assert_eq!(title(&b).as_deref(), Some("second"));
}

#[test]
fn test_object_store_one_plan_that_does_not_send_or_read_stops_no_other() {
    let server = server();
    let (a, b) = shared(&server);
    retitle(&a, "second");
    plans(&a).create(&plan("other", "other")).expect("create");
    server.fail_prefix(PLAN_KEY, 403);
    let sent = push(&a);
    assert_eq!(sent.pushed, ["plans/other"]);
    assert!(matches!(sent.warnings.as_slice(), [warning] if warning.contains("plans/work")), "{sent:?}");
    server.clear_faults();

    server.put_object(PLAN_KEY, b"{\"schema\": \"something else\"}");
    let arrived = pull(&b);
    assert_eq!(arrived.advanced, ["plans/other"]);
    assert!(
        matches!(arrived.diverged.as_slice(), [(name, DivergedReason::Unreadable(_))] if name == "plans/work"),
        "{arrived:?}"
    );
    assert_eq!(title(&b).as_deref(), Some("first"), "the local plan stays");
    retitle(&b, "mine");
    assert!(push(&b).pushed.is_empty(), "an object this build cannot read is not overwritten");
}

#[test]
fn test_plan_store_copies_the_git_directory_plans_into_the_store_once() {
    let server = server();
    let peer = bucket_peer(&server, 1);
    let git_dir = peer.project_dir.join(".git");
    let old = PlanStore::in_git_dir(&git_dir);
    for name in ["work", "clash"] {
        old.create(&plan(name, "old")).expect("create");
    }
    old.create_release(&Release::new("v2", "Two").expect("release")).expect("create");
    plans(&peer).create(&plan("clash", "already in the store")).expect("create");

    let (moved, left) = PlanStore::open(&*peer.store, &git_dir).expect("open");
    assert_eq!(left, ["plan clash"]);
    assert_eq!(moved.get("work").expect("get"), old.get("work").expect("get"));
    assert_eq!(moved.get("clash").expect("get").expect("clash").title, "already in the store");
    assert!(moved.get_release("v2").expect("get").is_some());
    assert_eq!(old.list().expect("list").len(), 2, "the originals stay");

    moved.delete("work").expect("delete");
    let (again, left) = PlanStore::open(&*peer.store, &git_dir).expect("open");
    assert!(left.is_empty());
    assert_eq!(again.get("work").expect("get"), None, "a plan deleted since does not come back");
}

#[test]
fn test_plan_store_of_a_store_with_no_place_for_plans_is_the_git_directory() {
    let bare = bare_remote();
    let peer = git_peer(GitKind::HiddenRefs, bare.path(), 1);
    let git_dir = peer.project_dir.join(".git");
    let (store, left) = PlanStore::open(&*peer.store, &git_dir).expect("open");
    store.create(&plan("work", "w")).expect("create");
    assert!(left.is_empty());
    assert!(PlanStore::in_git_dir(&git_dir).get("work").expect("get").is_some());
}

#[test]
fn test_plan_store_in_a_new_local_dir_store_leaves_it_a_store() {
    let bare = bare_remote();
    let peer = git_peer(GitKind::HiddenRefs, bare.path(), 1);
    let dir = tempfile::tempdir().expect("temp dir");
    let place = dir.path().join("store").display().to_string();
    let open = || LocalDirStore::new(&peer.project, &place, peer.config.clone(), peer.services.clone());
    let (store, _) = PlanStore::open(&open().expect("store"), &peer.project_dir.join(".git")).expect("open");
    store.create(&plan("work", "w")).expect("create");
    assert_eq!(open().expect("still a store").branches().expect("branches"), []);
}

/// Two stores over one directory, as a server and the command line are, never lose a write.
#[test]
fn test_plan_store_two_stores_over_one_directory_lose_no_change() {
    const WRITES: usize = 40;
    let dir = tempfile::tempdir().expect("temp dir");
    PlanStore::in_dir(dir.path().to_path_buf()).create(&plan("work", "t")).expect("create");
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                let store = PlanStore::in_dir(dir.path().to_path_buf());
                for _ in 0..WRITES {
                    store
                        .modify("work", |plan| Ok(Plan { title: format!("{}x", plan.title), ..plan.clone() }))
                        .expect("modify");
                }
            });
        }
    });
    let after = PlanStore::in_dir(dir.path().to_path_buf()).get("work").expect("get").expect("work");
    assert_eq!(after.title.len(), 1 + 2 * WRITES);
}
