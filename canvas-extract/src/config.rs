use crate::error::Error;

/// Reconciliation tunables. Percent values are whole numbers in 0..=100.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconcileConfig {
    /// Renames git reports below this similarity are ignored. 50 is git's own `-M` default, so
    /// by default nothing git reports is dropped.
    pub min_git_similarity: u8,
    /// A module inherits the id of (or is called a split/merge of) another module when at least
    /// this share of its symbols came from it. The spike used a simple majority.
    pub lineage_share_percent: u8,
    /// Review score of a same-module symbol whose body hash survived under a new name. Scores only
    /// rank the queue; the spike marked every such match probable without ranking.
    pub symbol_rename_score: u8,
    /// Review score of a symbol whose body hash survived in another module; lower than a rename
    /// because two files can share a body by coincidence.
    pub symbol_move_score: u8,
}

impl Default for ReconcileConfig {
    fn default() -> Self {
        Self { min_git_similarity: 50, lineage_share_percent: 50, symbol_rename_score: 90, symbol_move_score: 80 }
    }
}

impl ReconcileConfig {
    pub fn validate(&self) -> Result<(), Error> {
        let fields = [
            ("min_git_similarity", self.min_git_similarity),
            ("lineage_share_percent", self.lineage_share_percent),
            ("symbol_rename_score", self.symbol_rename_score),
            ("symbol_move_score", self.symbol_move_score),
        ];
        for (name, value) in fields {
            if value > 100 {
                return Err(Error::InvalidConfig(format!("{name} is {value}, expected 0 to 100")));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config_is_valid() {
        assert!(ReconcileConfig::default().validate().is_ok());
    }

    #[test]
    fn test_config_validate_names_the_bad_field() {
        let base = ReconcileConfig::default();
        let cases = [
            ("min_git_similarity", ReconcileConfig { min_git_similarity: 101, ..base.clone() }),
            ("lineage_share_percent", ReconcileConfig { lineage_share_percent: 200, ..base.clone() }),
            ("symbol_rename_score", ReconcileConfig { symbol_rename_score: 101, ..base.clone() }),
            ("symbol_move_score", ReconcileConfig { symbol_move_score: 255, ..base.clone() }),
        ];
        for (field, config) in cases {
            match config.validate() {
                Err(Error::InvalidConfig(message)) => assert!(message.contains(field), "{message}"),
                other => panic!("{field}: {other:?}"),
            }
        }
        let edge = ReconcileConfig { min_git_similarity: 100, lineage_share_percent: 0, ..base };
        assert!(edge.validate().is_ok());
    }
}
