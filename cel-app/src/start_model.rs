//! The first model of a project whose model a server keeps in a directory of its own.

use std::collections::BTreeMap;
use std::path::Path;

use cel_core::{
    Cel, Codebase, Conventions, ExtractSettings, Manifest, Model, Project, Vocabulary, deserialize_cel, serialize_cel,
};

use crate::config::{AppConfig, RepoConfig, StoreConfig};
use crate::error::Error;
use crate::repo::GitRepo;
use crate::store::{
    BranchName, Expected, ModelAt, Serial, Services, StateMeta, StoreRegistry, StoreSpec, WriteRequest,
};

/// Whether `start_model` left the project with the codebases asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Started {
    Yes,
    /// There is a model already, which lists others. It was not touched.
    ListsOthers,
}

/// Gives the project checked out at `path` an empty model that lists `codebases`, in the store
/// `spec`, unless it has a model.
pub fn start_model(path: &Path, spec: &StoreSpec, name: &str, codebases: &[Codebase]) -> Result<Started, Error> {
    let services = Services::system()?;
    let repo = GitRepo::new(path, &AppConfig::default(), &RepoConfig::default())?;
    let branch = BranchName::new(&repo.default_branch(None, None)?)?;
    let store = StoreRegistry::builtin().open(spec, repo, None, StoreConfig::default(), services.clone())?;
    if let Some(stored) = store.read(&ModelAt::Branch(&branch))? {
        let manifest = deserialize_cel(&stored.files)?.cel.manifest;
        let same = manifest.is_some_and(|manifest| manifest.codebases() == codebases);
        return Ok(if same { Started::Yes } else { Started::ListsOthers });
    }
    let project = Project { name: name.to_owned(), description: String::new(), default_branch: None };
    let manifest = Manifest::new(project, Vocabulary::starter(), Conventions::default(), ExtractSettings::default())?
        .with_codebases(codebases.to_vec())?;
    let files =
        serialize_cel(&Cel { manifest: Some(manifest), guide: None, model: Model::new(), rules: BTreeMap::new() })?;
    let meta = StateMeta { lineage: services.lineage()?, serial: Serial::FIRST, describes: Vec::new() };
    store.write(&WriteRequest {
        branch: &branch,
        files: &files,
        meta: Some(&meta),
        expected: &Expected::Absent,
        merged_from: None,
        when_ms: services.now_millis(),
    })?;
    Ok(Started::Yes)
}
