//! How a branch name is spelled in a file name or a bucket key.

use super::types::BranchName;

/// The branch as one path segment: `%` and `/` are escaped, so any valid branch name is a safe
/// single key component.
pub(super) fn encode_branch(branch: &BranchName) -> String {
    branch.as_str().replace('%', "%25").replace('/', "%2F")
}

/// The inverse of `encode_branch`; anything it would not have produced is refused.
pub(super) fn decode_branch(encoded: &str) -> Option<BranchName> {
    let decoded = encoded.replace("%2F", "/").replace("%25", "%");
    let branch = BranchName::new(&decoded).ok()?;
    (encode_branch(&branch) == encoded).then_some(branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_branch_encoding_round_trips_and_refuses_strangers() {
        for name in ["main", "feature/x", "a/b/c", "v1.2"] {
            let branch = BranchName::new(name).unwrap();
            assert_eq!(decode_branch(&encode_branch(&branch)), Some(branch), "{name}");
        }
        assert_eq!(encode_branch(&BranchName::new("a/b").unwrap()), "a%2Fb");
        for bad in ["a/b", "a%2fb", "a%zz", "%252F", "", ".hidden", "a%25b"] {
            assert_eq!(decode_branch(bad), None, "{bad:?}");
        }
    }
}
