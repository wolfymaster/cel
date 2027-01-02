use std::collections::BTreeSet;

use cel_core::{LifecycleEvent, LifecycleState, Ref};

/// Published after every successful mutation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppEvent {
    /// `None` for changes that belong to no layer: the base and the review state.
    pub layer: Option<String>,
    /// The layer record's version after the change, so a subscriber can tell whether the state it
    /// fetched already includes this event. `None` when `layer` is `None`.
    pub version: Option<u64>,
    pub change: AppChange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppChange {
    /// Every diagram may have changed.
    BaseSet,
    LayerCreated,
    LayerLoaded,
    /// A layer's branch model was replaced; its diff, and so every diagram showing it, may have
    /// changed.
    LayerReplaced,
    /// The layer no longer exists. The event's version is the last one the layer had.
    LayerRemoved,
    /// `touched` is every element the layer's branch gained, lost or altered, so a view can patch
    /// only those ids.
    OpsApplied {
        touched: BTreeSet<Ref>,
    },
    Transitioned {
        from: LifecycleState,
        event: LifecycleEvent,
        to: LifecycleState,
    },
    SpecGenerated,
    /// The layer's description or annotations changed; its structure did not.
    NarrationChanged,
    /// The branches linked to the layer, or what is known of them, changed; its structure did not.
    BranchesChanged,
    /// The layer was pushed to a branch of the project's repository. Its changes, spec and state stay.
    LayerPushed,
    /// The layer's record was brought in from the store's remote, fast-forwarded or merged:
    /// anything about the layer may have changed.
    RecordArrived,
    /// The review queue or the code-element id map changed.
    ReviewChanged,
    /// The plan `name` was created, changed or deleted; fetch it again. Plans belong to no layer,
    /// so the event's `layer` and `version` are `None`.
    PlanChanged {
        name: String,
    },
    /// The release `name` was created, changed, shipped or deleted, or a plan joined or left it.
    /// Releases belong to no layer.
    ReleaseChanged {
        name: String,
    },
    /// An agent described what a code change does to some nodes; no model changed.
    ChangeSummariesSet,
}
