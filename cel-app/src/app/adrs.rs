//! The decision side of [`App`]: architecture decision records are nodes of the model, so they are
//! read through the same layers as every other element and recorded by an edit of a layer.

use std::collections::BTreeMap;

use cel_core::{Adr, Clock, Entropy, Id, NewAdr, adr_history, adrs, current_adrs};
use serde::Serialize;

use super::App;
use crate::error::Error;

/// A decision record with the chain it belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AdrView {
    pub adr: Adr,
    /// The records to follow instead, when `adr` is superseded; empty when it is not.
    pub current: Vec<Adr>,
    /// The older records `adr` replaces, directly or through others, nearest first.
    pub history: Vec<Adr>,
}

impl AdrView {
    /// The record `id` of `records` with its chain; `None` when there is no such record.
    pub fn of(records: &BTreeMap<Id, Adr>, id: &Id) -> Option<Self> {
        let adr = records.get(id)?.clone();
        let read = |ids: Vec<Id>| ids.iter().filter_map(|id| records.get(id)).cloned().collect();
        let current = if adr.superseded_by.is_empty() { Vec::new() } else { read(current_adrs(records, id)) };
        Some(Self { current, history: read(adr_history(records, id)), adr })
    }
}

impl<C: Clock + Clone, E: Entropy> App<C, E> {
    /// Every decision record of the base with `layers` merged over it; with `node`, only those that
    /// apply to it. Fails like `composed_model`, and with `Core(UnknownNode)`.
    pub fn adrs(&self, layers: &[String], node: Option<&Id>) -> Result<BTreeMap<Id, Adr>, Error> {
        let model = self.composed_model(layers)?;
        let mut records = adrs(&model.nodes, &model.edges);
        if let Some(node) = node {
            if !model.nodes.contains_key(node) {
                return Err(cel_core::Error::UnknownNode(node.clone()).into());
            }
            records.retain(|_, adr| adr.applies_to(&model, node));
        }
        Ok(records)
    }

    /// One record with its chain. Fails like `adrs`, and with `Core(UnknownAdr)`.
    pub fn adr(&self, layers: &[String], id: &Id) -> Result<AdrView, Error> {
        AdrView::of(&self.adrs(layers, None)?, id).ok_or_else(|| cel_core::Error::UnknownAdr(id.clone()).into())
    }

    /// Adds a decision record to the layer, dated by the app's clock, and returns it. Fails with
    /// what `NewAdr::to_ops` and `apply_ops` fail with.
    pub fn record_adr(&self, layer: &str, new: &NewAdr) -> Result<AdrView, Error> {
        let model = Self::branch_model(&self.base(), &self.record(layer)?);
        let ids = self.base.read().unwrap_or_else(std::sync::PoisonError::into_inner).conventions.ids.clone();
        let (id, ops) = new.to_ops(&model, self.clock.now_millis(), &ids)?;
        self.apply_ops(layer, &ops)?;
        self.adr(&[layer.to_owned()], &id)
    }
}
