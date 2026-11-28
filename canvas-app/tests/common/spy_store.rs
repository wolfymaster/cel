//! A store that forwards to another and calls a hook after every read: to count reads, or to let
//! a local edit land in the gap after a caller's check.

use std::sync::Arc;

use canvas_app::{
    BackendId, BranchName, ContentId, Error, LayerStore, ModelAt, ModelStore, RemoteState, Revision, StoredModel,
    WriteRequest,
};

pub struct SpyStore {
    inner: Arc<dyn ModelStore>,
    after_read: Box<dyn Fn(&ModelAt<'_>) + Send + Sync>,
}

impl SpyStore {
    pub fn new(inner: Arc<dyn ModelStore>, after_read: impl Fn(&ModelAt<'_>) + Send + Sync + 'static) -> Self {
        Self { inner, after_read: Box::new(after_read) }
    }
}

impl ModelStore for SpyStore {
    fn backend(&self) -> BackendId {
        self.inner.backend()
    }
    fn location(&self) -> &str {
        self.inner.location()
    }
    fn keeps_meta(&self) -> bool {
        self.inner.keeps_meta()
    }
    fn refs_in_project(&self) -> bool {
        self.inner.refs_in_project()
    }
    fn tracks_checkout(&self) -> bool {
        self.inner.tracks_checkout()
    }
    fn forks_base_model(&self) -> bool {
        self.inner.forks_base_model()
    }
    fn branches(&self) -> Result<Vec<BranchName>, Error> {
        self.inner.branches()
    }
    fn content_at(&self, at: &ModelAt<'_>) -> Result<Option<ContentId>, Error> {
        self.inner.content_at(at)
    }
    fn read(&self, at: &ModelAt<'_>) -> Result<Option<StoredModel>, Error> {
        let model = self.inner.read(at)?;
        (self.after_read)(at);
        Ok(model)
    }
    fn write(&self, req: &WriteRequest<'_>) -> Result<Revision, Error> {
        self.inner.write(req)
    }
    fn delete(&self, branch: &BranchName, expected: &Revision, when_ms: u64) -> Result<(), Error> {
        self.inner.delete(branch, expected, when_ms)
    }
    fn layer_store(&self) -> Result<Arc<dyn LayerStore>, Error> {
        self.inner.layer_store()
    }
    fn remote(&self) -> Option<&dyn RemoteState> {
        self.inner.remote()
    }
}
