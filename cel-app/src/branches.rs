//! The branches a layer's code is written on, one or more in each codebase it touches.

use cel_core::{Clock, Entropy};

use crate::app::{App, LayerInfo};
use crate::codebases::Code;
use crate::error::Error;
use crate::event::AppChange;
use crate::store::LayerRecord;

/// Most branches one layer may be linked to; a stored record with more is corrupt.
pub(crate) const MAX_BRANCHES: usize = 100;

/// A branch of a codebase that holds code of a layer, as last seen.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LinkedBranch {
    pub codebase: String,
    pub branch: String,
    /// The branch's last known commit, which still says whether it was merged once it is deleted.
    pub commit: String,
    /// Whether the codebase's default branch had everything on `commit`.
    pub merged: bool,
}

impl LinkedBranch {
    pub(crate) fn is(&self, codebase: &str, branch: &str) -> bool {
        self.codebase == codebase && self.branch == branch
    }
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    /// Links `branch` (see `Code::branch`) to the layer, or replaces what was known of it. Leaves
    /// the layer's changes, spec and `updated_at` alone. Fails with `UnknownLayer`, `LayerTerminal`
    /// and `TooManyBranches`.
    pub fn link_branch(&self, layer: &str, branch: LinkedBranch) -> Result<LayerInfo, Error> {
        self.write_branches(layer, |branches| {
            branches.retain(|known| !known.is(&branch.codebase, &branch.branch));
            if branches.len() >= MAX_BRANCHES {
                return Err(Error::TooManyBranches { limit: MAX_BRANCHES });
            }
            branches.push(branch.clone());
            branches.sort();
            Ok(())
        })
    }

    /// Takes a branch off the layer. Fails with `UnknownLayer`, `LayerTerminal` and `BranchNotLinked`.
    pub fn unlink_branch(&self, layer: &str, codebase: &str, branch: &str) -> Result<LayerInfo, Error> {
        self.write_branches(layer, |branches| {
            let before = branches.len();
            branches.retain(|known| !known.is(codebase, branch));
            if branches.len() == before {
                return Err(Error::BranchNotLinked { codebase: codebase.to_owned(), branch: branch.to_owned() });
            }
            Ok(())
        })
    }

    /// Looks again at every branch of the codebase in `code` that an open layer is linked to, and
    /// stores what changed. Returns the branches that could not be looked at, each with why: they
    /// keep what was last known. Blocks on git.
    pub fn refresh_branches(&self, code: &Code) -> Result<Vec<(LinkedBranch, Error)>, Error> {
        let mut failed = Vec::new();
        for layer in self.layers()?.into_iter().filter(|layer| !layer.terminal) {
            for known in layer.branches.into_iter().filter(|known| code.scope.codebase() == Some(&known.codebase)) {
                match code.branch_now(&known) {
                    Ok(now) if now == known => {}
                    Ok(now) => {
                        self.write_branches(&layer.name, |branches| {
                            // Unlinked in the meantime: nothing to update.
                            if let Some(stored) = branches.iter_mut().find(|b| b.is(&now.codebase, &now.branch)) {
                                *stored = now.clone();
                            }
                            Ok(())
                        })?;
                    }
                    Err(error) => failed.push((known, error)),
                }
            }
        }
        Ok(failed)
    }

    /// Edits the linked branches as one compare-and-swap write, run again on the fresh record when
    /// it loses a race, as narration is.
    fn write_branches(
        &self,
        layer: &str,
        edit: impl Fn(&mut Vec<LinkedBranch>) -> Result<(), Error>,
    ) -> Result<LayerInfo, Error> {
        let edit = |record: &LayerRecord| {
            if record.state.is_terminal() {
                return Err(Error::LayerTerminal { layer: layer.to_owned(), state: record.state });
            }
            let mut branches = record.branches.clone();
            edit(&mut branches)?;
            Ok(((), LayerRecord { branches, ..record.clone() }))
        };
        self.write_aside(layer, AppChange::BranchesChanged, edit)?;
        self.layer(layer)
    }
}
