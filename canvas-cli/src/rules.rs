//! Architecture rules in the command line: which rules to run, where extra rule files come from,
//! and how violations read.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::str::FromStr;

use canvas_core::{Conventions, RuleDef, RuleName, RuleSeverity};
use canvas_rules::{EngineRegistry, RuleSet, Violation};

use crate::error::Error;

/// What `--rules` selects: every rule, or only the named ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleSelection {
    All,
    Named(Vec<RuleName>),
}

impl FromStr for RuleSelection {
    type Err = Error;

    /// Comma-separated rule names; an empty value is an error, since a bare `--rules` already
    /// means all rules.
    fn from_str(raw: &str) -> Result<Self, Error> {
        raw.split(',').map(RuleName::new).collect::<Result<_, _>>().map(RuleSelection::Named).map_err(Error::from)
    }
}

/// The rule files in `dir`, parsed and validated by the loader of `.canvas/rules/` (`RuleDef`),
/// each file named `<rule name>.json`. Anything else in `dir` is an error, and errors name the
/// real path.
pub fn load_rule_dir(dir: &Path) -> Result<BTreeMap<RuleName, RuleDef>, Error> {
    let io = |source| Error::Io { path: dir.to_path_buf(), source };
    let mut rules = BTreeMap::new();
    for entry in fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        let path = entry.path();
        let shown = path.display().to_string();
        if !entry.file_type().map_err(io)?.is_file() {
            return Err(Error::UnsafePath(shown));
        }
        let unexpected = || canvas_core::Error::UnexpectedPath(shown.clone());
        let stem = (path.extension().and_then(|e| e.to_str()) == Some("json"))
            .then(|| path.file_stem().and_then(|s| s.to_str()).and_then(|s| RuleName::new(s).ok()))
            .flatten()
            .ok_or_else(unexpected)?;
        let text = fs::read_to_string(&path).map_err(|source| Error::Io { path: path.clone(), source })?;
        let rule = RuleDef::from_json(&shown, &text)?;
        if *rule.name() != stem {
            return Err(canvas_core::Error::RuleNameMismatch { path: shown, name: rule.name().clone() }.into());
        }
        rules.insert(stem, rule);
    }
    Ok(rules)
}

/// `rules` plus `extra`. A name in both is an error: silently preferring one side would let an
/// overlay change what a committed invariant means.
pub fn overlay(
    mut rules: BTreeMap<RuleName, RuleDef>,
    extra: BTreeMap<RuleName, RuleDef>,
) -> Result<BTreeMap<RuleName, RuleDef>, Error> {
    for (name, rule) in extra {
        if rules.contains_key(&name) {
            return Err(Error::DuplicateRule(name));
        }
        rules.insert(name, rule);
    }
    Ok(rules)
}

/// Builds the rule set for `selection`. Fails with `Rules(UnknownRule)` for a name with no rule.
pub fn rule_set<'a>(
    rules: &'a BTreeMap<RuleName, RuleDef>,
    conventions: &'a Conventions,
    registry: &'a EngineRegistry,
    selection: &RuleSelection,
) -> Result<RuleSet<'a>, Error> {
    let set = RuleSet::new(rules, conventions, registry);
    match selection {
        RuleSelection::All => Ok(set),
        RuleSelection::Named(names) => Ok(set.select(names)?),
    }
}

/// One line per violation: `must[rule] node:a, edge:b (invariant inv): message`; the element
/// list and the invariant are left out when the violation has none.
pub fn render_violation(violation: &Violation) -> String {
    let refs: Vec<String> = violation.element_refs.iter().map(ToString::to_string).collect();
    let refs = if refs.is_empty() { String::new() } else { format!(" {}", refs.join(", ")) };
    let invariant = violation.invariant_id.as_ref().map(|id| format!(" (invariant {id})")).unwrap_or_default();
    format!("{}[{}]{}{}: {}\n", violation.severity, violation.rule, refs, invariant, violation.message)
}

/// True when any violation is a `must`.
pub fn has_must(violations: &[Violation]) -> bool {
    violations.iter().any(|v| v.severity == RuleSeverity::Must)
}
