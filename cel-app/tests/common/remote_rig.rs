//! Developers sharing one remote: each `Peer` is a project clone with its own store, clock and
//! entropy, all pointed at the same place. Remotes are local bare repositories, so nothing here
//! touches a network.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cel_app::{
    Anchor, Annotation, AnnotationKind, AnnotationSeverity, AnnotationStatus, Description, GitRepo, LayerOrigin,
    LayerRecord, ModelStore, Pause, Services, StoreConfig, StoreRegistry, StoreSpec,
};
use cel_core::{Id, LifecycleState};
use cel_extract::{GitConfig, run_git};

use super::fake_store::{FakeRemote, FakeStore};
use super::s3_server::S3Server;
use super::store_support::{git_in, scratch_git};
use super::{CountingEntropy, FakeClock};

/// A bare repository to share models through.
pub fn bare_remote() -> tempfile::TempDir {
    let remote = tempfile::tempdir().expect("temp dir");
    run_git(remote.path(), &["init", "-q", "--bare", "-b", "main"], &GitConfig::default()).expect("bare");
    remote
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitKind {
    HiddenRefs,
    Sidecar,
}

pub struct Peer {
    pub store: Arc<dyn ModelStore>,
    pub project: GitRepo,
    pub project_dir: PathBuf,
    pub clock: FakeClock,
    pub services: Services,
    /// The repository holding this peer's model refs: the project, or a sidecar's clone.
    pub models_repo: PathBuf,
    pub config: StoreConfig,
    /// Directories that must outlive the peer.
    pub keep: Vec<tempfile::TempDir>,
}

impl Peer {
    /// The draft record `name` as this developer's store reads it (their own, or the one fetched).
    pub fn draft(&self, name: &str) -> Option<LayerRecord> {
        self.store.layer_store().expect("layer store").get(name).expect("get")
    }

    /// Creates the draft record `name`, or stores a new version of it, after `edit` changed it.
    /// Nothing but `edit` touches the record, so a test controls every timestamp.
    pub fn edit_draft(&self, name: &str, edit: impl FnOnce(&mut LayerRecord)) {
        let layers = self.store.layer_store().expect("layer store");
        let mut record = layers.get(name).expect("get").unwrap_or_else(|| LayerRecord {
            name: name.to_owned(),
            origin: LayerOrigin::Draft,
            state: LifecycleState::Drafting,
            changes: Default::default(),
            spec: None,
            spec_base: None,
            created_at: 1,
            updated_at: 1,
            narration: Default::default(),
            branches: Vec::new(),
            pushed: None,
            version: 0,
        });
        edit(&mut record);
        layers.put(record).expect("put");
    }

    /// The commit the local ref of the draft record `name` points at.
    pub fn draft_tip(&self, name: &str) -> String {
        git_in(&self.models_repo, &["rev-parse", &format!("refs/cel/drafts/{name}")])
    }
}

/// An annotation of `author`, open until a test changes it.
pub fn annotation(id: &str, author: &str, created_at: u64) -> Annotation {
    Annotation {
        id: Id::new(id).expect("id"),
        anchor: Anchor::Layer,
        kind: AnnotationKind::Note,
        severity: AnnotationSeverity::Info,
        status: AnnotationStatus::Open,
        status_by: None,
        text: format!("{id} by {author}"),
        author: author.to_owned(),
        created_at,
        updated_at: created_at,
    }
}

/// A description written by `author` at `updated_at`.
pub fn description(author: &str, updated_at: u64) -> Description {
    Description {
        text: format!("what it does, by {author}"),
        author: author.to_owned(),
        updated_at,
        changes_digest: "digest".to_owned(),
    }
}

fn services(seed: u8) -> (FakeClock, Services) {
    let clock = FakeClock::default();
    clock.set(1_700_000_000_000);
    // Distinct seeds keep two peers' lineages and lock ids apart.
    let services = Services::new(clock.clone(), CountingEntropy(seed));
    (clock, services)
}

/// A developer whose models travel through the bare repository `remote`. `seed` tells peers apart.
pub fn git_peer(kind: GitKind, remote: &Path, seed: u8) -> Peer {
    git_peer_named(kind, remote, "origin", seed)
}

/// Like `git_peer`; a hidden-refs developer reaches the bare repository as the remote `name`.
pub fn git_peer_named(kind: GitKind, remote: &Path, name: &str, seed: u8) -> Peer {
    let (project_dir, project) = scratch_git();
    let (clock, services) = services(seed);
    let mut keep = Vec::new();
    let (spec, working_copy, models_repo) = match kind {
        GitKind::HiddenRefs => {
            git_in(project_dir.path(), &["remote", "add", name, remote.to_str().expect("utf8")]);
            (format!("hidden-refs:{name}"), None, project_dir.path().to_path_buf())
        }
        GitKind::Sidecar => {
            let clones = tempfile::tempdir().expect("temp dir");
            let clone = clones.path().join("clone");
            keep.push(clones);
            (format!("sidecar:{}", remote.display()), Some(clone.clone()), clone)
        }
    };
    let spec: StoreSpec = spec.parse().expect("spec");
    let store = StoreRegistry::builtin()
        .open(&spec, project.clone(), working_copy, StoreConfig::default(), services.clone())
        .expect("store");
    let path = project_dir.path().to_path_buf();
    keep.push(project_dir);
    Peer { store, project, project_dir: path, clock, services, models_repo, config: StoreConfig::default(), keep }
}

/// The prefix `bucket_peer` keeps its keys under.
pub const BUCKET_PREFIX: &str = "models";

/// The bucket every object-store world serves.
pub const BUCKET: &str = "cel-test-bucket";

/// Credentials for the in-process S3 server, which checks none.
pub fn fake_credentials(name: &str) -> Option<OsString> {
    match name {
        "AWS_ACCESS_KEY_ID" => Some("AKIATESTKEYID".into()),
        "AWS_SECRET_ACCESS_KEY" => Some("test-secret-access-key".into()),
        _ => None,
    }
}

/// Never sleeps, so a retried request costs no time.
#[derive(Debug)]
pub struct NoPause;

impl Pause for NoPause {
    fn pause(&self, _duration: Duration) {}
}

/// The spec of a store in `server`'s bucket under `prefix`.
pub fn bucket_spec(server: &S3Server, prefix: &str) -> StoreSpec {
    format!(
        "object-store:s3://{}/{prefix}?endpoint={}&allow_http=true&path_style=true&region=us-east-1",
        server.bucket(),
        server.endpoint()
    )
    .parse()
    .expect("bucket spec")
}

/// A developer on the bucket served by `server`.
pub fn bucket_peer(server: &S3Server, seed: u8) -> Peer {
    let (project_dir, project) = scratch_git();
    let (clock, services) = services(seed);
    let services = services.with_env(fake_credentials).with_pause(Arc::new(NoPause));
    let working = tempfile::tempdir().expect("temp dir");
    let store = StoreRegistry::builtin()
        .open(
            &bucket_spec(server, BUCKET_PREFIX),
            project.clone(),
            Some(working.path().join("copy")),
            StoreConfig::default(),
            services.clone(),
        )
        .expect("store");
    let path = project_dir.path().to_path_buf();
    Peer {
        store,
        project,
        project_dir: path.clone(),
        clock,
        services,
        models_repo: path,
        config: StoreConfig::default(),
        keep: vec![project_dir, working],
    }
}

/// A developer on the in-memory remote.
fn fake_peer(remote: &Arc<FakeRemote>, seed: u8) -> Peer {
    let (project_dir, project) = scratch_git();
    let (clock, services) = services(seed);
    let store = Arc::new(FakeStore::with_remote(Arc::clone(remote)));
    let path = project_dir.path().to_path_buf();
    Peer {
        store,
        project,
        project_dir: path.clone(),
        clock,
        services,
        models_repo: path,
        config: StoreConfig::default(),
        keep: vec![project_dir],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorldKind {
    Fake,
    HiddenRefs,
    Sidecar,
    ObjectStore,
}

impl WorldKind {
    pub const ALL: [WorldKind; 4] =
        [WorldKind::Fake, WorldKind::HiddenRefs, WorldKind::Sidecar, WorldKind::ObjectStore];

    pub fn name(self) -> &'static str {
        match self {
            Self::Fake => "fake",
            Self::HiddenRefs => "hidden-refs",
            Self::Sidecar => "sidecar",
            Self::ObjectStore => "object-store",
        }
    }

    /// Whether the remote keeps locks of its own (and `force-unlock` has something to clear).
    pub fn explicit_locks(self) -> bool {
        matches!(self, Self::Fake | Self::ObjectStore)
    }

    /// Whether the remote carries layer and draft records between developers.
    pub fn shares_records(self) -> bool {
        matches!(self, Self::HiddenRefs | Self::Sidecar | Self::ObjectStore)
    }

    /// Whether the remote is a git repository: it refuses a branch name that clashes with another,
    /// and its records are commits a test can inspect with git.
    pub fn is_git(self) -> bool {
        matches!(self, Self::HiddenRefs | Self::Sidecar)
    }
}

/// One shared remote and the developers who use it.
pub struct World {
    pub kind: WorldKind,
    fake: Arc<FakeRemote>,
    bare: tempfile::TempDir,
    s3: Option<S3Server>,
    seeds: std::cell::Cell<u8>,
}

impl World {
    pub fn new(kind: WorldKind) -> Self {
        let s3 = (kind == WorldKind::ObjectStore).then(|| S3Server::start(BUCKET).expect("s3 server"));
        Self { kind, fake: FakeRemote::new(), bare: bare_remote(), s3, seeds: std::cell::Cell::new(1) }
    }

    /// The S3 server of a `WorldKind::ObjectStore` world, for tests that reach into the bucket.
    pub fn s3(&self) -> &S3Server {
        self.s3.as_ref().expect("an object-store world")
    }

    /// The in-memory remote of a `WorldKind::Fake` world, for tests that reach into it.
    pub fn fake_remote(&self) -> &Arc<FakeRemote> {
        &self.fake
    }

    /// The bare repository the git kinds share.
    pub fn bare_path(&self) -> &Path {
        self.bare.path()
    }

    pub fn peer(&self) -> Peer {
        let seed = self.seeds.get();
        self.seeds.set(seed + 10);
        match self.kind {
            WorldKind::Fake => fake_peer(&self.fake, seed),
            WorldKind::HiddenRefs => git_peer(GitKind::HiddenRefs, self.bare.path(), seed),
            WorldKind::Sidecar => git_peer(GitKind::Sidecar, self.bare.path(), seed),
            WorldKind::ObjectStore => bucket_peer(self.s3(), seed),
        }
    }
}
