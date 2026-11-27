mod common;
mod strategies;

use std::cell::Cell;

use canvas_core::{
    ApplyError, Layer, Model, Ref, apply_op, apply_ops, compose, deserialize, diff, materialize, merge, serialize,
};
use common::evolve;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use strategies::{model, model_and_moves, ops, short_ops};

const CASES: u32 = 300;
const OVERLAP_CASES: u32 = 1000;
/// Minimum number of runs that must land in each branch of a property, so a generator that
/// quietly stops producing overlaps or rejections cannot make the properties pass vacuously.
const MIN_PER_BRANCH: u32 = 20;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(CASES))]

    /// P1: one batch behaves exactly like the same ops applied one at a time, including which op
    /// fails and why.
    #[test]
    fn test_apply_ops_batch_equals_stepwise(base in model(), list in ops()) {
        let batch = apply_ops(&base, &list);

        let mut current = base.clone();
        let mut step_failure = None;
        for (index, op) in list.iter().enumerate() {
            match apply_op(&current, op) {
                Ok(next) => current = next,
                Err(e) => {
                    step_failure = Some(ApplyError { index, source: e.source });
                    break;
                }
            }
        }

        match batch {
            Ok(model) => {
                prop_assert_eq!(step_failure, None);
                prop_assert_eq!(current, model);
            }
            Err(e) => prop_assert_eq!(step_failure, Some(e)),
        }
    }

    /// P3: patching the base with a diff reproduces the branch, and a diff against itself is empty.
    #[test]
    fn test_diff_round_trips_through_materialize((base, moves) in model_and_moves(), list in ops()) {
        let branch = evolve(&evolve(&base, &moves), &list);
        let layer = Layer { name: "L".into(), changes: diff(&base, &branch) };
        prop_assert_eq!(materialize(&base, &compose(&[layer])), branch);
        prop_assert!(diff(&base, &base).is_empty());
    }

    /// P2: a single layer composes back to its branch with no conflicts and no semantic issues.
    #[test]
    fn test_compose_single_layer_reproduces_branch(base in model(), list in ops()) {
        let branch = evolve(&base, &list);
        let layer = Layer { name: "L".into(), changes: diff(&base, &branch) };
        let merged = merge(&base, &[layer]);
        prop_assert_eq!(merged.model, branch);
        prop_assert!(merged.conflicts.is_empty());
        prop_assert!(merged.issues.is_empty());
    }

    /// P5: serialization is deterministic regardless of insertion order, and round-trips.
    #[test]
    fn test_serialize_is_deterministic_and_round_trips(m in model()) {
        let files = serialize(&m).expect("serializes");

        let mut reversed = Model::new();
        for node in m.nodes.values().rev() {
            reversed.nodes.insert(node.id.clone(), node.clone());
        }
        for edge in m.edges.values().rev() {
            reversed.edges.insert(edge.id.clone(), edge.clone());
        }
        for (node, chart) in m.machines.iter().rev() {
            reversed.machines.insert(node.clone(), chart.clone());
        }
        prop_assert_eq!(serialize(&reversed).expect("serializes"), files.clone());

        for text in files.values() {
            let well_formed = text.ends_with('\n') && text.trim_end().ends_with('}');
            prop_assert!(well_formed);
        }
        let back = deserialize(&files).expect("round trips");
        prop_assert_eq!(serialize(&back).expect("serializes"), files);
        prop_assert_eq!(back, m);
    }
}

/// Results of `apply_ops` are valid models, and both the accepting and the rejecting path occur.
#[test]
fn test_apply_ops_results_are_valid_and_both_outcomes_occur() {
    let (accepted, rejected) = (Cell::new(0u32), Cell::new(0u32));
    let mut runner = TestRunner::new(Config::with_cases(CASES));
    runner
        .run(&(model(), short_ops()), |(base, list)| {
            match apply_ops(&base, &list) {
                Ok(model) => {
                    accepted.set(accepted.get() + 1);
                    prop_assert!(model.validate().is_empty());
                }
                Err(_) => rejected.set(rejected.get() + 1),
            }
            Ok(())
        })
        .expect("property holds");
    assert!(accepted.get() > MIN_PER_BRANCH, "too few accepted batches: {}", accepted.get());
    assert!(rejected.get() > MIN_PER_BRANCH, "too few rejected batches: {}", rejected.get());
}

/// P4: layers touching disjoint elements commute; overlapping layers report exactly the shared
/// refs, in either order. The final check is the spike's finding: disjoint layers can still merge
/// into an inconsistent model, and `merge` must say so instead of returning it silently.
#[test]
fn test_compose_disjoint_layers_commute_and_overlaps_conflict() {
    let (disjoint, overlapping, disjoint_but_invalid) = (Cell::new(0u32), Cell::new(0u32), Cell::new(0u32));
    let mut runner = TestRunner::new(Config::with_cases(OVERLAP_CASES));
    runner
        .run(&(model(), ops(), ops()), |(base, ops_a, ops_b)| {
            let a = Layer { name: "A".into(), changes: diff(&base, &evolve(&base, &ops_a)) };
            let b = Layer { name: "B".into(), changes: diff(&base, &evolve(&base, &ops_b)) };
            let shared: Vec<Ref> = a.changes.keys().filter(|r| b.changes.contains_key(*r)).cloned().collect();

            let ab = merge(&base, &[a.clone(), b.clone()]);
            let ba = merge(&base, &[b, a]);
            prop_assert_eq!(&ab.conflicts, &shared);
            prop_assert_eq!(&ba.conflicts, &shared);
            prop_assert_eq!(ab.issues.is_empty(), ab.model.validate().is_empty());

            if shared.is_empty() {
                disjoint.set(disjoint.get() + 1);
                prop_assert_eq!(&ab.model, &ba.model);
                if !ab.issues.is_empty() {
                    disjoint_but_invalid.set(disjoint_but_invalid.get() + 1);
                }
            } else {
                overlapping.set(overlapping.get() + 1);
            }
            Ok(())
        })
        .expect("property holds");
    assert!(disjoint.get() > MIN_PER_BRANCH, "too few disjoint pairs: {}", disjoint.get());
    assert!(overlapping.get() > MIN_PER_BRANCH, "too few overlapping pairs: {}", overlapping.get());
    assert!(
        disjoint_but_invalid.get() > 0,
        "generator never produced the semantic-conflict case ({} disjoint pairs)",
        disjoint.get()
    );
}
