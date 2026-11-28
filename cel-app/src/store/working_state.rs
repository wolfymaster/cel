//! The text of a branch's working state: one sorted-key JSON line, shared by every backend that
//! keeps the working state in a file or a commit.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::types::{
    BranchName, ConflictChange, ConflictTarget, ContentId, ElementConflict, Pulled, Revision, Serial, WorkingState,
};
use crate::error::Error;

const STATE_VERSION: u32 = 1;
const MAX_CONFLICTS: usize = 10_000;
const MAX_TARGET_LEN: usize = 512;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConflictWire {
    ours: String,
    target: String,
    theirs: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PulledWire {
    content: String,
    revision: String,
    serial: u64,
}

/// Fields stay in alphabetical order: that is what makes the file's keys sorted.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateWire {
    conflicts: Vec<ConflictWire>,
    pulled: Option<PulledWire>,
    tombstone: bool,
    version: u32,
}

fn state_to_wire(state: &WorkingState) -> StateWire {
    StateWire {
        conflicts: state
            .conflicts
            .iter()
            .map(|c| ConflictWire {
                ours: c.ours.to_string(),
                target: c.target.to_string(),
                theirs: c.theirs.to_string(),
            })
            .collect(),
        pulled: state.pulled.as_ref().map(|p| PulledWire {
            content: p.content.to_string(),
            revision: p.revision.to_string(),
            serial: p.serial.get(),
        }),
        tombstone: state.tombstone,
        version: STATE_VERSION,
    }
}

/// Reads untrusted state: whoever can write the repository wrote it.
fn state_from_wire(branch: &BranchName, wire: StateWire) -> Result<WorkingState, Error> {
    let bad = |reason: String| Error::InvalidWorkingState { branch: branch.to_string(), reason };
    if wire.version != STATE_VERSION {
        return Err(bad(format!("version {} is not supported", wire.version)));
    }
    if wire.conflicts.len() > MAX_CONFLICTS {
        return Err(bad(format!("more than {MAX_CONFLICTS} conflicts")));
    }
    let mut conflicts = Vec::with_capacity(wire.conflicts.len());
    for c in wire.conflicts {
        if c.target.is_empty() || c.target.len() > MAX_TARGET_LEN || c.target.chars().any(char::is_control) {
            return Err(bad("a conflict target is empty, too long or has control characters".to_owned()));
        }
        conflicts.push(ElementConflict {
            target: c.target.parse::<ConflictTarget>().map_err(|e| bad(e.to_string()))?,
            ours: ConflictChange::from_str(&c.ours).map_err(|e| bad(e.to_string()))?,
            theirs: ConflictChange::from_str(&c.theirs).map_err(|e| bad(e.to_string()))?,
        });
    }
    let pulled = wire
        .pulled
        .map(|p| -> Result<Pulled, Error> {
            Ok(Pulled {
                revision: Revision::from_str(&p.revision)?,
                content: ContentId::from_str(&p.content)?,
                serial: Serial::new(p.serial)?,
            })
        })
        .transpose()
        .map_err(|e| bad(e.to_string()))?;
    Ok(WorkingState { pulled, conflicts, tombstone: wire.tombstone })
}

/// `state` as the text of a state file: one JSON line.
pub(super) fn working_state_to_text(branch: &BranchName, state: &WorkingState) -> Result<String, Error> {
    let mut text = serde_json::to_string(&state_to_wire(state))
        .map_err(|e| Error::InvalidWorkingState { branch: branch.to_string(), reason: e.to_string() })?;
    text.push('\n');
    Ok(text)
}

/// The state a state file's `text` holds. The text is untrusted.
pub(super) fn working_state_from_text(branch: &BranchName, text: &str) -> Result<WorkingState, Error> {
    let wire: StateWire = serde_json::from_str(text)
        .map_err(|e| Error::InvalidWorkingState { branch: branch.to_string(), reason: e.to_string() })?;
    state_from_wire(branch, wire)
}
