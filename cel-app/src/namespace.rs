//! The hidden-ref namespaces cel owns. Nothing else spells these names. None of them is under
//! `refs/heads` or `refs/remotes`, so branch listings never show them, and `cel_refs` (layer
//! records only) never returns models or state.

/// Local layer records of layers that have a branch: `<prefix><branch>`.
pub const CEL_LAYERS_PREFIX: &str = "refs/cel/layers/";
/// Local layer records of layers without a branch: `<prefix><name>`.
pub const CEL_DRAFTS_PREFIX: &str = "refs/cel/drafts/";
/// Fetched copies of `origin`'s layer records.
pub const CEL_REMOTE_LAYERS_PREFIX: &str = "refs/cel/remotes/origin/layers/";
/// Fetched copies of `origin`'s draft records.
pub const CEL_REMOTE_DRAFTS_PREFIX: &str = "refs/cel/remotes/origin/drafts/";

/// Local models of the hidden-refs store: `<prefix><branch>`, one commit per version, the tree
/// root holding `.cel/`.
pub const CEL_MODELS_PREFIX: &str = "refs/cel/models/";

/// Local bookkeeping of a branch's model against its remote: `<prefix><branch>`. Never fetched
/// and never pushed.
pub const CEL_STATE_PREFIX: &str = "refs/cel/state/";

/// Where the fetched copies of the models of `remote` land in the repository that holds them.
pub fn remote_models_prefix(remote: &str) -> String {
    format!("refs/cel/remotes/{remote}/models/")
}

/// Where the fetched copies of the layer records of `remote` land.
pub fn remote_layers_prefix(remote: &str) -> String {
    format!("refs/cel/remotes/{remote}/layers/")
}

/// Where the fetched copies of the draft records of `remote` land.
pub fn remote_drafts_prefix(remote: &str) -> String {
    format!("refs/cel/remotes/{remote}/drafts/")
}

/// Fetch refspecs that bring the hidden cel refs of `origin` into the fetched-copy namespace.
/// A forced fetch straight into the local names would overwrite unpushed local records, so
/// fetched copies land under `refs/cel/remotes/origin/` (as `refs/remotes/origin/` does for
/// branches) and the store prefers the local ref. Both namespaces sit outside `refs/heads` and
/// `refs/remotes`, so branch listings never show them. Must agree with the prefixes above.
pub const CEL_FETCH_REFSPECS: [&str; 2] =
    ["+refs/cel/layers/*:refs/cel/remotes/origin/layers/*", "+refs/cel/drafts/*:refs/cel/remotes/origin/drafts/*"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remote_prefixes_of_origin_are_the_constants() {
        assert_eq!(remote_layers_prefix("origin"), CEL_REMOTE_LAYERS_PREFIX);
        assert_eq!(remote_drafts_prefix("origin"), CEL_REMOTE_DRAFTS_PREFIX);
    }

    #[test]
    fn test_fetch_refspecs_map_each_local_prefix_to_its_fetched_prefix() {
        let pairs = [
            (CEL_LAYERS_PREFIX, CEL_REMOTE_LAYERS_PREFIX, CEL_FETCH_REFSPECS[0]),
            (CEL_DRAFTS_PREFIX, CEL_REMOTE_DRAFTS_PREFIX, CEL_FETCH_REFSPECS[1]),
        ];
        for (local, fetched, refspec) in pairs {
            assert_eq!(refspec, format!("+{local}*:{fetched}*"));
        }
    }
}
