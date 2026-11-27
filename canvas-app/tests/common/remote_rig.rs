//! Developers sharing one remote: each `Peer` is a project clone with its own store, clock and
//! entropy, all pointed at the same place. Remotes are local bare repositories, so nothing here
//! touches a network.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use canvas_app::{GitRepo, ModelStore, Services, StoreConfig, StoreRegistry, StoreSpec};
use canvas_extract::{GitConfig, run_git};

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

fn services(seed: u8) -> (FakeClock, Services) {
    let clock = FakeClock::default();
    clock.set(1_700_000_000_000);
    // Distinct seeds keep two peers' lineages and lock ids apart.
    let services = Services::new(clock.clone(), CountingEntropy(seed));
    (clock, services)
}

/// A developer whose models travel through the bare repository `remote`. `seed` tells peers apart.
pub fn git_peer(kind: GitKind, remote: &Path, seed: u8) -> Peer {
    let (project_dir, project) = scratch_git();
    let (clock, services) = services(seed);
    let mut keep = Vec::new();
    let (spec, working_copy, models_repo) = match kind {
        GitKind::HiddenRefs => {
            git_in(project_dir.path(), &["remote", "add", "origin", remote.to_str().expect("utf8")]);
            ("hidden-refs:origin".to_owned(), None, project_dir.path().to_path_buf())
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
