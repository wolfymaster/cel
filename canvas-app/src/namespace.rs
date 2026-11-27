//! The hidden-ref namespaces canvas owns. Nothing else spells these names. None of them is under
//! `refs/heads` or `refs/remotes`, so branch listings never show them, and `canvas_refs` (layer
//! records only) never returns models or state.

/// Local layer records of layers that have a branch: `<prefix><branch>`.
pub const CANVAS_LAYERS_PREFIX: &str = "refs/canvas/layers/";
/// Local layer records of layers without a branch: `<prefix><name>`.
pub const CANVAS_DRAFTS_PREFIX: &str = "refs/canvas/drafts/";
/// Fetched copies of `origin`'s layer records.
pub const CANVAS_REMOTE_LAYERS_PREFIX: &str = "refs/canvas/remotes/origin/layers/";
/// Fetched copies of `origin`'s draft records.
pub const CANVAS_REMOTE_DRAFTS_PREFIX: &str = "refs/canvas/remotes/origin/drafts/";

/// Local models of the hidden-refs store: `<prefix><branch>`, one commit per version, the tree
/// root holding `.canvas/`.
pub const CANVAS_MODELS_PREFIX: &str = "refs/canvas/models/";
/// Holds one sub-namespace per remote: fetched copies of that remote's models and records live
/// under `<prefix><remote>/`.
pub const CANVAS_REMOTES_PREFIX: &str = "refs/canvas/remotes/";
/// What each local model was last synchronised with; never fetched or pushed.
pub const CANVAS_STATE_PREFIX: &str = "refs/canvas/state/";

/// Where the fetched copies of `remote`'s models are kept: `<prefix><branch>`.
pub fn remote_models_prefix(remote: &str) -> String {
    format!("{CANVAS_REMOTES_PREFIX}{remote}/models/")
}

/// Fetch refspecs that bring the hidden canvas refs of `origin` into the fetched-copy namespace.
/// A forced fetch straight into the local names would overwrite unpushed local records, so
/// fetched copies land under `refs/canvas/remotes/origin/` (as `refs/remotes/origin/` does for
/// branches) and the store prefers the local ref. Both namespaces sit outside `refs/heads` and
/// `refs/remotes`, so branch listings never show them. Must agree with the prefixes above.
pub const CANVAS_FETCH_REFSPECS: [&str; 2] = [
    "+refs/canvas/layers/*:refs/canvas/remotes/origin/layers/*",
    "+refs/canvas/drafts/*:refs/canvas/remotes/origin/drafts/*",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remote_models_prefix_sits_under_the_remotes_namespace() {
        assert_eq!(remote_models_prefix("origin"), "refs/canvas/remotes/origin/models/");
        assert!(CANVAS_REMOTE_LAYERS_PREFIX.starts_with(CANVAS_REMOTES_PREFIX));
    }

    #[test]
    fn test_fetch_refspecs_map_each_local_prefix_to_its_fetched_prefix() {
        let pairs = [
            (CANVAS_LAYERS_PREFIX, CANVAS_REMOTE_LAYERS_PREFIX, CANVAS_FETCH_REFSPECS[0]),
            (CANVAS_DRAFTS_PREFIX, CANVAS_REMOTE_DRAFTS_PREFIX, CANVAS_FETCH_REFSPECS[1]),
        ];
        for (local, fetched, refspec) in pairs {
            assert_eq!(refspec, format!("+{local}*:{fetched}*"));
        }
    }
}
