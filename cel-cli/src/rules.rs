//! Architecture rules in the command line: which rules to run, where extra rule files come from,
//! and how violations read.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::str::FromStr;

use cel_core::{Conventions, PackDef, PackPin, RuleDef, RuleName, RuleSeverity};
use cel_rules::{EngineRegistry, RuleSet, Violation};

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

/// The rule files in `dir`, parsed and validated by the loader of `.cel/rules/` (`RuleDef`),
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
        let unexpected = || cel_core::Error::UnexpectedPath(shown.clone());
        let stem = (path.extension().and_then(|e| e.to_str()) == Some("json"))
            .then(|| path.file_stem().and_then(|s| s.to_str()).and_then(|s| RuleName::new(s).ok()))
            .flatten()
            .ok_or_else(unexpected)?;
        let text = fs::read_to_string(&path).map_err(|source| Error::Io { path: path.clone(), source })?;
        let rule = RuleDef::from_json(&shown, &text)?;
        if *rule.name() != stem {
            return Err(cel_core::Error::RuleNameMismatch { path: shown, name: rule.name().clone() }.into());
        }
        rules.insert(stem, rule);
    }
    Ok(rules)
}

/// The directory under the repository top level that holds rule packs unless `--packs-dir` says
/// otherwise. Outside `.cel/`, whose loader rejects folders it does not know.
pub const DEFAULT_PACKS_DIR: &str = "rule-packs";
const PACK_FILE: &str = "pack.json";
const PACK_RULES_DIR: &str = "rules";

/// The rules of every pack in `pins`, found at `<packs_dir>/<name>/`. Each pack must be there at
/// exactly the pinned version and ship exactly the rules its `pack.json` lists; anything else is
/// an error naming the pack, never a silent fallback to another version. A rule name that two
/// packs share is a `DuplicateRule` error.
pub fn resolve_packs(pins: &[PackPin], packs_dir: &Path) -> Result<BTreeMap<RuleName, RuleDef>, Error> {
    let mut rules = BTreeMap::new();
    for pin in pins {
        let dir = packs_dir.join(pin.name.as_str());
        let manifest = dir.join(PACK_FILE);
        let text = match fs::read_to_string(&manifest) {
            Ok(text) => text,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::PackMissing { name: pin.name.clone(), version: pin.version, dir });
            }
            Err(source) => return Err(Error::Io { path: manifest, source }),
        };
        let pack = PackDef::from_json(&manifest.display().to_string(), &text)?;
        if pack.name() != &pin.name {
            return Err(Error::PackNameMismatch { name: pin.name.clone(), found: pack.name().clone(), dir });
        }
        if pack.version() != pin.version {
            return Err(Error::PackVersionMismatch {
                name: pin.name.clone(),
                pinned: pin.version,
                found: pack.version(),
                dir,
            });
        }
        let shipped = load_rule_dir(&dir.join(PACK_RULES_DIR))?;
        let listed: BTreeSet<&RuleName> = pack.rules().iter().collect();
        if let Some(missing) = pack.rules().iter().find(|rule| !shipped.contains_key(*rule)) {
            return Err(Error::PackRuleMissing { pack: pin.name.clone(), rule: missing.clone(), dir });
        }
        if let Some(extra) = shipped.keys().find(|rule| !listed.contains(rule)) {
            return Err(Error::PackRuleUnlisted { pack: pin.name.clone(), rule: extra.clone() });
        }
        rules = overlay(rules, shipped)?;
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

/// One line per violation: `must[rule] node:a, edge:b (invariant inv): message`, or `(adr adr-x)`
/// for a decision record; the element list and the source are left out when the violation has none.
pub fn render_violation(violation: &Violation) -> String {
    let refs: Vec<String> = violation.element_refs.iter().map(ToString::to_string).collect();
    let refs = if refs.is_empty() { String::new() } else { format!(" {}", refs.join(", ")) };
    let source = violation.source().map(|source| format!(" ({source})")).unwrap_or_default();
    format!("{}[{}]{}{}: {}\n", violation.severity, violation.rule, refs, source, violation.message)
}

/// True when any violation is a `must`.
pub fn has_must(violations: &[Violation]) -> bool {
    violations.iter().any(|v| v.severity == RuleSeverity::Must)
}
