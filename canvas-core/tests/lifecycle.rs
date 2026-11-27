use std::collections::BTreeSet;

use canvas_core::{Error, Facts, Guard, LifecycleEvent as E, LifecycleState as S};

const NO_FACTS: Facts = Facts { has_spec: false, head_is_ancestor_of_main: false };
const ALL_FACTS: Facts = Facts { has_spec: true, head_is_ancestor_of_main: true };

/// Every combination of facts, so exhaustive checks cover each guard both ways.
fn all_facts() -> Vec<Facts> {
    let mut out = Vec::new();
    for has_spec in [false, true] {
        for head_is_ancestor_of_main in [false, true] {
            out.push(Facts { has_spec, head_is_ancestor_of_main });
        }
    }
    out
}

#[test]
fn test_valid_events_table() {
    let spec_only = Facts { has_spec: true, ..NO_FACTS };
    let merged_only = Facts { head_is_ancestor_of_main: true, ..NO_FACTS };
    let cases: Vec<(&str, S, Facts, Vec<E>)> = vec![
        ("drafting", S::Drafting, NO_FACTS, vec![E::Propose, E::Abandon]),
        ("proposed, approve blocked without a spec", S::Proposed, NO_FACTS, vec![E::Reject, E::Abandon]),
        ("proposed with a spec", S::Proposed, spec_only, vec![E::Approve, E::Reject, E::Abandon]),
        ("approved", S::Approved, NO_FACTS, vec![E::Start, E::Abandon]),
        ("implementing", S::Implementing, NO_FACTS, vec![E::RequestReview, E::Abandon]),
        (
            "in_review, merge blocked until head is in main",
            S::InReview,
            NO_FACTS,
            vec![E::ChangesRequested, E::Abandon],
        ),
        ("in_review with head in main", S::InReview, merged_only, vec![E::ChangesRequested, E::Merge, E::Abandon]),
        ("merged is terminal", S::Merged, ALL_FACTS, vec![]),
        ("abandoned is terminal", S::Abandoned, ALL_FACTS, vec![]),
    ];
    for (name, state, facts, want) in cases {
        let mut got = state.valid_events(facts);
        let mut want = want;
        got.sort();
        want.sort();
        assert_eq!(got, want, "{name}");
    }
}

#[test]
fn test_apply_rejects_blocked_events_with_the_failing_guard() {
    let cases: Vec<(&str, S, E, Facts, Guard)> = vec![
        ("approve without a spec", S::Proposed, E::Approve, NO_FACTS, Guard::HasSpec),
        (
            "merge before head is in main",
            S::InReview,
            E::Merge,
            Facts { has_spec: true, ..NO_FACTS },
            Guard::HeadIsAncestorOfMain,
        ),
    ];
    for (name, from, event, facts, guard) in cases {
        assert_eq!(from.apply(event, facts), Err(Error::GuardFailed { from, event, guard }), "{name}");
    }
}

#[test]
fn test_apply_rejects_events_the_state_does_not_accept() {
    assert_eq!(
        S::Drafting.apply(E::Merge, ALL_FACTS),
        Err(Error::InvalidTransition { from: S::Drafting, event: E::Merge })
    );
    assert_eq!(
        S::Merged.apply(E::Abandon, ALL_FACTS),
        Err(Error::InvalidTransition { from: S::Merged, event: E::Abandon })
    );
}

#[test]
fn test_apply_walks_the_happy_path() {
    let steps = [
        (E::Propose, S::Proposed),
        (E::Approve, S::Approved),
        (E::Start, S::Implementing),
        (E::RequestReview, S::InReview),
        (E::ChangesRequested, S::Implementing),
        (E::RequestReview, S::InReview),
        (E::Merge, S::Merged),
    ];
    let mut state = S::Drafting;
    for (event, want) in steps {
        state = state.apply(event, ALL_FACTS).unwrap_or_else(|e| panic!("{event} from {state}: {e}"));
        assert_eq!(state, want);
    }
    assert!(state.is_terminal());
}

/// For every state, event and combination of facts: `apply` succeeds exactly when the event is in
/// `valid_events`, and terminal states accept nothing.
#[test]
fn test_valid_events_agree_with_apply_everywhere() {
    for state in S::ALL {
        for facts in all_facts() {
            let valid = state.valid_events(facts);
            for event in E::ALL {
                assert_eq!(state.apply(event, facts).is_ok(), valid.contains(&event), "{state} {event} {facts:?}");
            }
            assert!(!state.is_terminal() || valid.is_empty(), "{state} is terminal but accepts {valid:?}");
        }
    }
}

#[test]
fn test_reachable_states_with_every_guard_satisfied() {
    let want: BTreeSet<S> = S::ALL.into_iter().collect();
    assert_eq!(S::Drafting.reachable(ALL_FACTS), want);
}

#[test]
fn test_reachable_states_are_gated_by_facts() {
    let without_spec = S::Drafting.reachable(Facts { has_spec: false, head_is_ancestor_of_main: true });
    assert!(!without_spec.contains(&S::Approved));
    assert!(!without_spec.contains(&S::Merged));
    assert!(without_spec.contains(&S::Abandoned));

    let head_not_in_main = S::Drafting.reachable(Facts { has_spec: true, head_is_ancestor_of_main: false });
    assert!(head_not_in_main.contains(&S::InReview));
    assert!(!head_not_in_main.contains(&S::Merged));
}

#[test]
fn test_abandoned_is_reachable_from_every_non_terminal_state() {
    for state in S::ALL.into_iter().filter(|s| !s.is_terminal()) {
        for facts in all_facts() {
            assert!(state.reachable(facts).contains(&S::Abandoned), "{state} {facts:?}");
        }
    }
}

#[test]
fn test_names_round_trip_through_str_and_json() {
    for state in S::ALL {
        assert_eq!(state.as_str().parse::<S>(), Ok(state));
        assert_eq!(serde_json::to_string(&state).expect("encodes"), format!("\"{}\"", state.as_str()));
        assert_eq!(serde_json::from_str::<S>(&format!("\"{state}\"")).expect("decodes"), state);
    }
    for event in E::ALL {
        assert_eq!(event.as_str().parse::<E>(), Ok(event));
        assert_eq!(serde_json::from_str::<E>(&format!("\"{event}\"")).expect("decodes"), event);
    }
    assert_eq!("InReview".parse::<S>(), Err(Error::UnknownState("InReview".into())));
    assert_eq!("go".parse::<E>(), Err(Error::UnknownEvent("go".into())));
}
