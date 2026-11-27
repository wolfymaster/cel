use canvas_core::{
    ChartDiff, Error, Id, State, StateFault, StateField, StateKind, Statechart, Transition, TransitionField, Trigger,
    diff_charts, spec_skeleton,
};

fn id(raw: &str) -> Id {
    Id::new(raw).expect("test ids are valid")
}

fn state(raw_id: &str, name: &str, kind: StateKind) -> State {
    State {
        id: id(raw_id),
        name: name.to_owned(),
        kind,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: Vec::new(),
        states: Vec::new(),
    }
}

fn on(raw_id: &str, event: &str, target: &str) -> Transition {
    Transition {
        id: id(raw_id),
        trigger: Trigger::Event(event.to_owned()),
        target: Some(id(target)),
        guard: None,
        actions: Vec::new(),
    }
}

fn compound(raw_id: &str, name: &str, initial: &str, children: Vec<State>) -> State {
    State { initial: Some(id(initial)), states: children, ..state(raw_id, name, StateKind::Compound) }
}

/// door: closed (entry log) --OPEN [can_open] / beep--> open --CLOSE--> closed
fn door() -> Statechart {
    let mut closed = state("s_closed", "closed", StateKind::Atomic);
    closed.entry = vec!["log".into()];
    closed.transitions = vec![Transition {
        guard: Some("can_open".into()),
        actions: vec!["beep".into()],
        ..on("t_open", "OPEN", "s_open")
    }];
    let mut open = state("s_open", "open", StateKind::Atomic);
    open.transitions = vec![on("t_close", "CLOSE", "s_closed")];
    Statechart { root: compound("s_root", "door", "s_closed", vec![closed, open]) }
}

fn find_state<'a>(chart: &'a mut Statechart, raw_id: &str) -> &'a mut State {
    fn walk<'a>(state: &'a mut State, target: &Id) -> Option<&'a mut State> {
        if &state.id == target {
            return Some(state);
        }
        state.states.iter_mut().find_map(|child| walk(child, target))
    }
    walk(&mut chart.root, &id(raw_id)).expect("state exists in fixture")
}

fn state_names<T>(items: &[T], name: impl Fn(&T) -> &str) -> Vec<String> {
    items.iter().map(|i| name(i).to_owned()).collect()
}

fn modified_states(diff: &ChartDiff) -> Vec<(String, Vec<StateField>)> {
    diff.states.modified.iter().map(|m| (m.after.id.to_string(), m.fields.clone())).collect()
}

fn modified_transitions(diff: &ChartDiff) -> Vec<(String, Vec<TransitionField>)> {
    diff.transitions.modified.iter().map(|m| (m.after.id.to_string(), m.fields.clone())).collect()
}

#[test]
fn test_diff_identical_and_reordered_charts_are_empty() {
    assert!(diff_charts(&door(), &door()).expect("valid").is_empty());

    let mut reordered = door();
    reordered.root.states.reverse();
    assert!(diff_charts(&door(), &reordered).expect("valid").is_empty());
}

#[test]
fn test_diff_added_state_and_transitions() {
    let mut after = door();
    let mut locked = state("s_locked", "locked", StateKind::Atomic);
    locked.transitions = vec![on("t_unlock", "UNLOCK", "s_closed")];
    after.root.states.push(locked);
    find_state(&mut after, "s_closed").transitions.push(on("t_lock", "LOCK", "s_locked"));

    let diff = diff_charts(&door(), &after).expect("valid");
    assert_eq!(state_names(&diff.states.added, |s| &s.name), ["locked"]);
    assert!(diff.states.removed.is_empty());
    assert_eq!(state_names(&diff.transitions.added, |t| t.id.as_str()), ["t_lock", "t_unlock"]);
}

#[test]
fn test_diff_removed_state_and_its_transitions() {
    let mut after = door();
    after.root.states.retain(|s| s.id != id("s_open"));
    find_state(&mut after, "s_closed").transitions.clear();

    let diff = diff_charts(&door(), &after).expect("valid");
    assert_eq!(state_names(&diff.states.removed, |s| &s.name), ["open"]);
    assert_eq!(state_names(&diff.transitions.removed, |t| t.id.as_str()), ["t_close", "t_open"]);
}

#[test]
fn test_diff_transition_changes_are_modifications_not_remove_plus_add() {
    type Edit = fn(&mut Transition);
    let cases: Vec<(&str, Edit, Vec<TransitionField>)> = vec![
        ("guard changed", |t| t.guard = Some("is_unlocked".into()), vec![TransitionField::Guard]),
        ("guard removed", |t| t.guard = None, vec![TransitionField::Guard]),
        ("target changed", |t| t.target = Some(id("s_closed")), vec![TransitionField::Target]),
        ("made internal", |t| t.target = None, vec![TransitionField::Target]),
        ("actions reordered", |t| t.actions = vec!["buzz".into(), "beep".into()], vec![TransitionField::Actions]),
        ("event renamed", |t| t.trigger = Trigger::Event("PUSH".into()), vec![TransitionField::Trigger]),
        (
            "guard and target together",
            |t| {
                t.guard = Some("g2".into());
                t.target = Some(id("s_closed"));
            },
            vec![TransitionField::Target, TransitionField::Guard],
        ),
    ];
    for (name, edit, want) in cases {
        let mut after = door();
        edit(&mut find_state(&mut after, "s_closed").transitions[0]);
        let diff = diff_charts(&door(), &after).expect("valid");
        assert_eq!(modified_transitions(&diff), [("t_open".to_owned(), want)], "{name}");
        assert!(diff.transitions.added.is_empty() && diff.transitions.removed.is_empty(), "{name}");
        assert!(diff.states.is_empty(), "{name}");
    }
}

#[test]
fn test_diff_rename_is_one_modified_state_and_no_transition_churn() {
    let mut after = door();
    find_state(&mut after, "s_closed").name = "shut".into();

    let diff = diff_charts(&door(), &after).expect("valid");
    assert_eq!(modified_states(&diff), [("s_closed".to_owned(), vec![StateField::Name])]);
    assert!(diff.states.added.is_empty() && diff.states.removed.is_empty());
    assert!(diff.transitions.is_empty(), "inbound transitions target the id, so they do not change");
}

#[test]
fn test_diff_state_changes_report_only_the_changed_fields() {
    type Edit = fn(&mut State);
    let cases: Vec<(&str, Edit, Vec<StateField>)> = vec![
        ("entry added", |s| s.entry.push("start_timer".into()), vec![StateField::Entry]),
        ("exit added", |s| s.exit.push("stop_timer".into()), vec![StateField::Exit]),
        ("entry cleared", |s| s.entry.clear(), vec![StateField::Entry]),
    ];
    for (name, edit, want) in cases {
        let mut after = door();
        edit(find_state(&mut after, "s_closed"));
        let diff = diff_charts(&door(), &after).expect("valid");
        assert_eq!(modified_states(&diff), [("s_closed".to_owned(), want)], "{name}");
    }
}

/// player and volume run in parallel; stopped, playing, on and off are nested one level down.
fn media() -> Statechart {
    let mut stopped = state("s_stopped", "stopped", StateKind::Atomic);
    stopped.transitions = vec![on("t_play", "PLAY", "s_playing")];
    let mut playing = state("s_playing", "playing", StateKind::Atomic);
    playing.transitions = vec![on("t_stop", "STOP", "s_stopped")];
    let player = compound("s_player", "player", "s_stopped", vec![stopped, playing]);

    let mut on_state = state("s_on", "on", StateKind::Atomic);
    on_state.transitions = vec![on("t_mute", "MUTE", "s_off"), on("t_jump", "JUMP", "s_playing")];
    let off = state("s_off", "off", StateKind::Atomic);
    let volume = compound("s_volume", "volume", "s_on", vec![on_state, off]);

    Statechart { root: State { states: vec![player, volume], ..state("s_root", "media", StateKind::Parallel) } }
}

#[test]
fn test_canonical_flattens_nested_and_parallel_states_with_parents() {
    let flat = media().canonical().expect("valid");
    let parent_of = |raw: &str| flat.states[&id(raw)].parent.as_ref().map(ToString::to_string);
    assert_eq!(flat.states.len(), 7);
    assert_eq!(parent_of("s_root"), None);
    assert_eq!(parent_of("s_player"), Some("s_root".into()));
    assert_eq!(parent_of("s_playing"), Some("s_player".into()));
    assert_eq!(parent_of("s_off"), Some("s_volume".into()));
    assert_eq!(flat.transitions[&id("t_jump")].target, Some(id("s_playing")), "targets cross branches by id");
}

#[test]
fn test_diff_moved_state_is_one_modified_state_and_its_transitions_are_untouched() {
    let mut after = media();
    let off = {
        let volume = find_state(&mut after, "s_volume");
        let index = volume.states.iter().position(|s| s.id == id("s_off")).expect("off is in volume");
        volume.states.remove(index)
    };
    find_state(&mut after, "s_player").states.push(off);

    let diff = diff_charts(&media(), &after).expect("valid");
    assert_eq!(modified_states(&diff), [("s_off".to_owned(), vec![StateField::Parent])]);
    assert!(diff.states.added.is_empty() && diff.states.removed.is_empty());
    assert!(diff.transitions.is_empty(), "t_mute targets s_off by id, which did not change");
}

#[test]
fn test_diff_nested_entry_change() {
    let mut after = media();
    find_state(&mut after, "s_on").entry = vec!["unmute".into()];
    let diff = diff_charts(&media(), &after).expect("valid");
    assert_eq!(modified_states(&diff), [("s_on".to_owned(), vec![StateField::Entry])]);
}

#[test]
fn test_diff_is_symmetric_in_added_and_removed() {
    let mut other = door();
    other.root.states.push(state("s_locked", "locked", StateKind::Atomic));
    find_state(&mut other, "s_closed").transitions.push(on("t_lock", "LOCK", "s_locked"));

    let forward = diff_charts(&door(), &other).expect("valid");
    let backward = diff_charts(&other, &door()).expect("valid");
    assert_eq!(forward.states.added, backward.states.removed);
    assert_eq!(forward.transitions.added, backward.transitions.removed);
}

#[test]
fn test_canonical_rejects_invalid_charts_table() {
    type Break = fn(&mut Statechart);
    type Check = fn(&Error) -> bool;
    let cases: Vec<(&str, Break, Check)> = vec![
        ("duplicate state id", |c| c.root.states[1].id = id("s_closed"), |e| matches!(e, Error::DuplicateStateId(_))),
        (
            "duplicate transition id",
            |c| c.root.states[1].transitions[0].id = id("t_open"),
            |e| matches!(e, Error::DuplicateTransitionId(_)),
        ),
        (
            "transition to unknown state",
            |c| c.root.states[0].transitions[0].target = Some(id("nowhere")),
            |e| matches!(e, Error::UnknownTarget { .. }),
        ),
        (
            "initial is not a child",
            |c| c.root.initial = Some(id("nowhere")),
            |e| matches!(e, Error::InvalidState { fault: StateFault::InitialNotChild(_), .. }),
        ),
        (
            "compound without initial",
            |c| c.root.initial = None,
            |e| matches!(e, Error::InvalidState { fault: StateFault::MissingInitial, .. }),
        ),
        (
            "atomic with children",
            |c| c.root.states[0].states.push(state("s_inner", "inner", StateKind::Atomic)),
            |e| matches!(e, Error::InvalidState { fault: StateFault::ChildrenOnLeaf(StateKind::Atomic), .. }),
        ),
        (
            "compound with no children",
            |c| {
                c.root.states[1].kind = StateKind::Compound;
                c.root.states[1].initial = None;
            },
            |e| matches!(e, Error::InvalidState { fault: StateFault::NoChildren(StateKind::Compound), .. }),
        ),
        (
            "initial on a non-compound state",
            |c| c.root.states[0].initial = Some(id("s_open")),
            |e| matches!(e, Error::InvalidState { fault: StateFault::UnexpectedInitial, .. }),
        ),
        (
            "final state with transitions",
            |c| {
                c.root.states[0].kind = StateKind::Final;
                c.root.states[0].entry.clear();
            },
            |e| matches!(e, Error::InvalidState { fault: StateFault::FinalWithTransitions, .. }),
        ),
    ];
    for (name, break_it, check) in cases {
        let mut chart = door();
        break_it(&mut chart);
        let err = chart.canonical().expect_err(name);
        assert!(check(&err), "{name}: got {err}");
        assert!(diff_charts(&door(), &chart).is_err(), "{name}: diff must refuse an invalid chart");
    }
}

#[test]
fn test_statechart_round_trips_through_json_and_rejects_unknown_fields() {
    let chart = media();
    let text = serde_json::to_string_pretty(&chart).expect("encodes");
    assert_eq!(serde_json::from_str::<Statechart>(&text).expect("decodes"), chart);

    let with_extra = text.replacen("\"root\"", "\"extra\": 1, \"root\"", 1);
    assert!(serde_json::from_str::<Statechart>(&with_extra).is_err());
}

/// The spike's snapshot case: a new locked state, a new guard on OPEN, and a new LOCK transition.
fn locked_door() -> Statechart {
    let mut after = door();
    let mut locked = state("s_locked", "locked", StateKind::Atomic);
    locked.entry = vec!["lock_it".into()];
    locked.transitions = vec![Transition { guard: Some("has_key".into()), ..on("t_unlock", "UNLOCK", "s_closed") }];
    after.root.states.push(locked);
    let closed = find_state(&mut after, "s_closed");
    closed.transitions.push(on("t_lock", "LOCK", "s_locked"));
    closed.transitions[0].guard = Some("is_unlocked".into());
    after
}

#[test]
fn test_spec_skeleton_matches_expected_text() {
    let want = "\
# Implementation spec: door

## Added states

- [ ] `locked` (atomic, id `s_locked`): entry `lock_it`; exit (none)

## Removed states

_none_

## Modified states

_none_

## Added transitions

- [ ] `closed` --LOCK--> `locked`
- [ ] `locked` --UNLOCK--> `closed` [guard `has_key`]

## Removed transitions

_none_

## Modified transitions

- [ ] `closed` --OPEN--> `open` [guard `is_unlocked`] / `beep` (changed `guard`)

## Guards to implement or review

- [ ] `has_key`
- [ ] `is_unlocked`
";
    assert_eq!(spec_skeleton("door", &door(), &locked_door()).expect("valid"), want);
}

#[test]
fn test_spec_skeleton_is_stable_under_reordering() {
    let mut reordered = locked_door();
    reordered.root.states.reverse();
    for s in &mut reordered.root.states {
        s.transitions.reverse();
    }
    assert_eq!(
        spec_skeleton("door", &door(), &reordered).expect("valid"),
        spec_skeleton("door", &door(), &locked_door()).expect("valid")
    );
}

#[test]
fn test_spec_skeleton_names_removed_states_from_the_old_chart() {
    let mut after = door();
    after.root.states.retain(|s| s.id != id("s_open"));
    find_state(&mut after, "s_closed").transitions.clear();
    let text = spec_skeleton("door", &door(), &after).expect("valid");
    assert!(text.contains("- [ ] `open`: remove and migrate inbound transitions"), "{text}");
    assert!(text.contains("- [ ] `open` --CLOSE--> `closed`"), "{text}");
}

/// `s_closed` with two `always` transitions whose order is their priority.
fn prioritized() -> Statechart {
    let mut chart = door();
    let closed = find_state(&mut chart, "s_closed");
    closed.transitions = vec![
        Transition { trigger: Trigger::Always, ..on("t_first", "", "s_open") },
        Transition { trigger: Trigger::Always, ..on("t_second", "", "s_closed") },
        on("t_open", "OPEN", "s_open"),
    ];
    chart
}

#[test]
fn test_diff_reordered_transitions_are_reported_as_order() {
    let mut swapped = prioritized();
    find_state(&mut swapped, "s_closed").transitions.swap(0, 1);

    let diff = diff_charts(&prioritized(), &swapped).expect("valid");
    let changed: Vec<(String, Vec<TransitionField>)> = modified_transitions(&diff);
    assert_eq!(
        changed,
        vec![
            ("t_first".to_owned(), vec![TransitionField::Order]),
            ("t_second".to_owned(), vec![TransitionField::Order]),
        ]
    );
    assert!(diff.states.is_empty());

    let skeleton = spec_skeleton("order", &prioritized(), &swapped).expect("valid");
    assert!(skeleton.contains("(changed `order`)"), "{skeleton}");
}

#[test]
fn test_diff_adding_or_removing_a_sibling_is_not_a_reorder() {
    let mut without_middle = prioritized();
    find_state(&mut without_middle, "s_closed").transitions.remove(1);
    let diff = diff_charts(&prioritized(), &without_middle).expect("valid");
    assert!(modified_transitions(&diff).is_empty());
    assert_eq!(diff.transitions.removed.len(), 1);
}

#[test]
fn test_diff_reorder_and_edit_report_both_fields() {
    let mut changed = prioritized();
    let transitions = &mut find_state(&mut changed, "s_closed").transitions;
    transitions.swap(0, 1);
    transitions[1].guard = Some("g".into());
    let diff = diff_charts(&prioritized(), &changed).expect("valid");
    assert_eq!(
        modified_transitions(&diff),
        vec![
            ("t_first".to_owned(), vec![TransitionField::Guard, TransitionField::Order]),
            ("t_second".to_owned(), vec![TransitionField::Order]),
        ]
    );
}

#[test]
fn test_spec_skeleton_escapes_backticks_in_code_spans() {
    let mut chart = door();
    find_state(&mut chart, "s_open").name = "a`b".to_owned();
    find_state(&mut chart, "s_closed").name = "`edge`".to_owned();
    let skeleton = spec_skeleton("t", &door(), &chart).expect("valid");
    assert!(skeleton.contains("``a`b``"), "{skeleton}");
    assert!(skeleton.contains("`` `edge` ``"), "{skeleton}");
}
