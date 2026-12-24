//! `cel check`: format errors, the model rules of cel-core and the resolution of every
//! node's code refs at HEAD.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use cel_app::{Describes, Freshness, TreeEntry, TreeListing, check_store_place, freshness, scopes_in};
use cel_core::{
    Cel, CodeRef, CodeScope, Codebase, Id, Layer, Loaded, Manifest, Model, RULES_PATH, Rule, RuleDef, RuleName,
    Warning, deserialize_cel, serialize_cel,
};
use cel_extract::{Extraction, Ownership, Registry, Symbol, normalize_source};
use cel_rules::{EngineRegistry, Violation, merge_checked_against};
use serde::{Serialize, Serializer};

use crate::error::Error;
use crate::filter::{PathFilter, compile_glob, has_glob_chars};
use crate::repo::Repo;
use crate::report::Reporter;
use crate::rules::{self, RuleSelection};
use crate::sync::extract_at;

/// Markdown file extensions, whose symbols are headings.
const MARKDOWN_EXTENSIONS: [&str; 2] = [".md", ".markdown"];
/// Files larger than this are not searched for a symbol: they are data, not source.
const MAX_SEARCHED_FILE_BYTES: usize = 1024 * 1024;
/// How many characters of a commit id messages show; git's own default abbreviation is similar.
const SHORT_COMMIT_LEN: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Severity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// The rule behind an issue: one of cel-core's model rules or one this command owns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RuleId {
    /// A `.cel/` that cannot be loaded.
    Format,
    /// A `.cel/` without a manifest.
    LegacyV0,
    /// A code ref that does not resolve at HEAD.
    CodeRefUnresolved,
    /// Code refs that could not be checked at all.
    CodeRefsUnchecked,
    /// The model covers several repositories and is kept inside one of them.
    ModelInCodebase,
    /// An extracted module, in the manifest's extract scope, that no node's code refs reach and
    /// no node's refs sit above: the diagram has no home for it.
    UnownedModule,
    /// A `.cel/` file that differs from what the canonical serializer writes (`--ci` only).
    NotCanonical,
    /// A stored model that describes a commit other than the code's `HEAD`.
    StaleModel,
    Model(Rule),
}

impl RuleId {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleId::Format => "format",
            RuleId::LegacyV0 => "legacy-v0",
            RuleId::CodeRefUnresolved => "code-ref-unresolved",
            RuleId::CodeRefsUnchecked => "code-refs-unchecked",
            RuleId::ModelInCodebase => "model-in-codebase",
            RuleId::UnownedModule => "unowned-module",
            RuleId::NotCanonical => "not-canonical",
            RuleId::StaleModel => "stale-model",
            RuleId::Model(rule) => rule.as_str(),
        }
    }
}

impl fmt::Display for RuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for RuleId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Issue {
    pub subject: Option<String>,
    pub rule: RuleId,
    pub severity: Severity,
    pub message: String,
}

/// `path` or `path#symbol`, after `codebase: ` when it names one: how a code ref is spelled in messages.
pub fn ref_label(code_ref: &CodeRef) -> String {
    let codebase = code_ref.codebase.as_deref().map_or_else(String::new, |name| format!("{name}: "));
    let symbol = if code_ref.symbol.is_empty() { String::new() } else { format!("#{}", code_ref.symbol) };
    format!("{codebase}{}{symbol}", code_ref.path)
}

/// Everything `check` found, sorted so equal repositories give equal reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    pub errors: usize,
    pub warnings: usize,
    pub issues: Vec<Issue>,
}

impl CheckReport {
    fn new(mut issues: Vec<Issue>) -> Self {
        issues.sort();
        issues.dedup();
        let errors = issues.iter().filter(|i| i.severity == Severity::Error).count();
        Self { errors, warnings: issues.len() - errors, issues }
    }

    /// True when nothing at error severity was found; warnings are allowed.
    pub fn passes(&self) -> bool {
        self.errors == 0
    }

    fn render_issues(&self) -> String {
        let mut text = String::new();
        for issue in &self.issues {
            let subject = issue.subject.as_deref().map(|s| format!(" {s}")).unwrap_or_default();
            text.push_str(&format!("{}[{}]{}: {}\n", issue.severity, issue.rule, subject, issue.message));
        }
        text
    }

    pub fn render_text(&self) -> String {
        format!("{}{} errors, {} warnings\n", self.render_issues(), self.errors, self.warnings)
    }
}

fn issue(rule: RuleId, severity: Severity, subject: Option<String>, message: String) -> Issue {
    Issue { subject, rule, severity, message }
}

/// How strictly `.cel/` is judged beyond being loadable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckMode {
    /// Format, model rules and code refs.
    Standard,
    /// `Standard`, plus every file must be byte-identical to the canonical serialization of the
    /// loaded model. Reads only the working tree and HEAD; never touches the network.
    Ci,
}

/// Checks the working tree's `.cel/` against HEAD. Fails only when the repository cannot be
/// read; every problem with the model itself becomes an issue.
pub fn check(repo: &Repo, reporter: &Reporter, mode: CheckMode) -> Result<CheckReport, Error> {
    check_cel(repo, reporter, mode).map(|checked| checked.report)
}

/// One error per file whose text is not what `serialize_cel` writes for the loaded cel,
/// per file the serializer would write that is absent, and per file it would not write.
fn canonical_issues(files: &BTreeMap<String, String>, cel: &Cel) -> Result<Vec<Issue>, Error> {
    let canonical = serialize_cel(cel)?;
    let paths: BTreeSet<&String> = files.keys().chain(canonical.keys()).collect();
    let problem = |path: &String| match (files.get(path), canonical.get(path)) {
        (Some(have), Some(want)) if have != want => {
            Some("is not in canonical form (sorted keys, 2-space indent, trailing newline)")
        }
        (Some(_), None) => Some("is not a file the canonical serialization writes"),
        (None, Some(_)) => Some("is missing; the canonical serialization writes it"),
        _ => None,
    };
    Ok(paths
        .into_iter()
        .filter_map(|path| {
            let message = format!("{path} {}", problem(path)?);
            Some(issue(RuleId::NotCanonical, Severity::Error, Some(path.clone()), message))
        })
        .collect())
}

/// A warning when the stored model describes other code than the working branch's head, saying
/// how the two relate, or that this could not be judged. Never an error: freshness is advice. The
/// in-repo model is committed with its code and never has this to say.
fn stale_model_issue(repo: &Repo, describes: &Describes) -> Result<Option<Issue>, Error> {
    let Some(head) = repo.code_head()? else {
        return Ok(None);
    };
    let (described, short_head) = (describes.commit(), short(&head));
    let message = match freshness(repo.cel_repo(), describes, &head, repo.store_config()) {
        Ok(Freshness::Current) => return Ok(None),
        Ok(Freshness::Behind { commits }) => {
            format!("model describes {}, code is at {short_head} ({commits} commits later)", short(described))
        }
        Ok(Freshness::Rebased { equivalent }) => format!(
            "model describes {}, which was rebased to {}; code is at {short_head}",
            short(described),
            short(&equivalent)
        ),
        Ok(Freshness::ForeignProject) => format!("model describes {}, a commit of another project", short(described)),
        Ok(Freshness::CommitMissing) => {
            format!("model describes {}, which is not in this repository; fetch it to compare", short(described))
        }
        Ok(Freshness::NotInHistory) => {
            format!("model describes {}, which is not in the history of the code at {short_head}", short(described))
        }
        Ok(Freshness::Shallow) => {
            "cannot judge whether the model is current: this is a shallow clone (fetch the full history, for \
             example fetch-depth: 0)"
                .to_owned()
        }
        Err(e) => format!("cannot judge whether the model is current: {e}"),
    };
    Ok(Some(issue(RuleId::StaleModel, Severity::Warning, None, message)))
}

/// The first characters of a commit id, enough to recognise it.
fn short(commit: &str) -> &str {
    commit.get(..SHORT_COMMIT_LEN).unwrap_or(commit)
}

/// What `check` found, plus what the rules need from the same read of `.cel/`.
struct Checked {
    report: CheckReport,
    /// `None` when the cel could not be loaded.
    cel: Option<Cel>,
    /// Names of the files under `.cel/rules/`, known even when the cel fails to load.
    rule_files: Vec<RuleName>,
}

/// Whether the model points into repositories by name. `repo` need not be one of them.
fn lists_codebases(cel: &Cel) -> bool {
    cel.manifest.as_ref().is_some_and(|manifest| !manifest.codebases().is_empty())
}

/// What `check` leaves out of a project that lists codebases, of which only those of `scopes` are in
/// this repository.
fn unchecked_issues(cel: &Cel, listed: &[Codebase], scopes: &[CodeScope]) -> Vec<Issue> {
    let unchecked = |message| issue(RuleId::CodeRefsUnchecked, Severity::Warning, None, message);
    let here = |codebase: &Codebase| scopes.iter().any(|scope| scope.codebase() == Some(&codebase.name));
    let elsewhere: Vec<&str> = listed.iter().filter(|c| !here(c)).map(|c| c.name.as_str()).collect();
    let mut issues = Vec::new();
    if !elsewhere.is_empty() {
        issues.push(unchecked(format!(
            "code refs into {} were not checked: this repository does not hold that code, so run check in the one that does",
            elsewhere.join(", ")
        )));
    }
    let packs = cel.manifest.as_ref().is_some_and(|manifest| !manifest.rule_packs().is_empty());
    if lists_codebases(cel) && (packs || cel.rules.values().any(RuleDef::reads_source)) {
        issues.push(unchecked(
            "rules about source files were not checked: check cannot read them per codebase yet".to_owned(),
        ));
    }
    issues
}

fn check_cel(repo: &Repo, reporter: &Reporter, mode: CheckMode) -> Result<Checked, Error> {
    let unloaded = |report| Checked { report, cel: None, rule_files: Vec::new() };
    let (files, meta) = match repo.working_model() {
        Ok(Some(model)) => (model.files, model.meta),
        Ok(None) => return Err(Error::NoCel(repo.toplevel().display().to_string())),
        Err(Error::App(cel_app::Error::UnsupportedEntry(path))) => {
            return Ok(unloaded(format_failure(format!("{path}: not a regular file"))));
        }
        Err(Error::App(cel_app::Error::NotUtf8(path))) => {
            return Ok(unloaded(format_failure(format!("{path}: not valid UTF-8"))));
        }
        Err(other) => return Err(other),
    };
    let rule_files = files
        .keys()
        .filter_map(|path| path.strip_prefix(RULES_PATH)?.strip_prefix('/')?.strip_suffix(".json"))
        .filter_map(|stem| RuleName::new(stem).ok())
        .collect();
    let Loaded { cel, warnings } = match deserialize_cel(&files) {
        Ok(loaded) => loaded,
        Err(e) => return Ok(Checked { report: format_failure(e.to_string()), cel: None, rule_files }),
    };
    let mut issues = Vec::new();
    for warning in &warnings {
        match warning {
            Warning::LegacyV0 => issues.push(issue(
                RuleId::LegacyV0,
                Severity::Warning,
                None,
                "no cel.json: format v0, only format and code ref checks run".to_string(),
            )),
        }
    }
    if let Some(manifest) = &cel.manifest {
        issues.extend(model_issues(manifest, &cel.model));
        issues.extend(cel_core::check_rule_codebases(manifest, &cel.rules).into_iter().map(finding_issue));
        match check_store_place(&**repo.store(), manifest) {
            Ok(()) => {}
            Err(e @ cel_app::Error::StoreInCodebase { .. }) => {
                issues.push(issue(RuleId::ModelInCodebase, Severity::Error, None, e.to_string()));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let listed = cel.manifest.as_ref().map(Manifest::codebases).unwrap_or_default();
    let scopes = scopes_in(repo.cel_repo(), listed)?;
    issues.extend(unchecked_issues(&cel, listed, &scopes));
    issues.extend(code_ref_issues(repo, &cel.model, &scopes, reporter)?);
    issues.extend(unowned_module_issues(repo, &cel.model, cel.manifest.as_ref(), &scopes, reporter)?);
    if let Some(describes) = meta.and_then(|meta| meta.describes) {
        issues.extend(stale_model_issue(repo, &describes)?);
    }
    if mode == CheckMode::Ci {
        issues.extend(canonical_issues(&files, &cel)?);
    }
    Ok(Checked { report: CheckReport::new(issues), cel: Some(cel), rule_files })
}

/// `check` and the architecture rules in one report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RulesReport {
    pub findings: CheckReport,
    pub violations: Vec<Violation>,
}

impl RulesReport {
    /// True when the findings pass and no `must` rule is violated; `should` violations are allowed.
    pub fn passes(&self) -> bool {
        self.findings.passes() && !rules::has_must(&self.violations)
    }

    /// Issues, then the violations under their own header, then one closing summary line.
    pub fn render_text(&self) -> String {
        let mut text = self.findings.render_issues();
        if !self.violations.is_empty() {
            text.push_str("rule violations:\n");
            for violation in &self.violations {
                text.push_str(&format!("  {}", rules::render_violation(violation)));
            }
        }
        text.push_str(&format!(
            "{} errors, {} warnings, {} rule violations\n",
            self.findings.errors,
            self.findings.warnings,
            self.violations.len()
        ));
        text
    }
}

/// `check`, then the rules selected by `selection` over the model. Rules are those of the
/// cel, the packs its manifest pins (found under `packs_dir`, by default `rule-packs/` in the
/// repository) and the files in `rules_dir`. A missing or mismatched pack is an error. A name in
/// `selection` that matches none of them is an error even when the cel cannot be loaded; such a
/// cel has no model to run rules on, so its report has no violations. Engines that read source
/// files read the working tree.
pub fn check_rules(
    repo: &Repo,
    reporter: &Reporter,
    selection: &RuleSelection,
    rules_dir: Option<&Path>,
    packs_dir: Option<&Path>,
    mode: CheckMode,
) -> Result<RulesReport, Error> {
    let mut extra = rules_dir.map(rules::load_rule_dir).transpose()?.unwrap_or_default();
    let Checked { report: findings, cel, rule_files } = check_cel(repo, reporter, mode)?;
    if let Some(manifest) = cel.as_ref().and_then(|cel| cel.manifest.as_ref()) {
        let default_dir = repo.toplevel().join(rules::DEFAULT_PACKS_DIR);
        let packs = rules::resolve_packs(manifest.rule_packs(), packs_dir.unwrap_or(&default_dir))?;
        extra = rules::overlay(extra, packs)?;
    }
    if let RuleSelection::Named(names) = selection {
        let missing = names.iter().find(|name| !rule_files.contains(name) && !extra.contains_key(*name));
        if let Some(name) = missing {
            return Err(cel_rules::Error::UnknownRule(name.clone()).into());
        }
    }
    let Some(cel) = cel else {
        return Ok(RulesReport { findings, violations: Vec::new() });
    };
    let registry = if lists_codebases(&cel) {
        EngineRegistry::with_defaults()?
    } else {
        EngineRegistry::with_source_root(repo.toplevel().to_path_buf())?
    };
    let all_rules = rules::overlay(cel.rules, extra)?;
    let conventions = cel.manifest.map(|m| m.conventions().clone()).unwrap_or_default();
    let violations = rules::rule_set(&all_rules, &conventions, &registry, selection)?.run(&cel.model)?;
    Ok(RulesReport { findings, violations })
}

/// The stored layers `names`, in the order given, as the overlays `merge` takes. A name no
/// store knows is an error: gating a PR against a layer that is not there must not pass.
pub(crate) fn load_layers(repo: &Repo, names: &[String]) -> Result<Vec<Layer>, Error> {
    let store = repo.store().layer_store()?;
    names
        .iter()
        .map(|name| {
            let record = store.get(name)?.ok_or_else(|| cel_app::Error::UnknownLayer(name.clone()))?;
            Ok(Layer { name: record.name, changes: record.changes })
        })
        .collect()
}

/// `check` of the working tree's `.cel/` plus the rules over that model with the stored layers
/// laid over it. `violations` are all of the merged model's; `new_violations` are the ones the
/// layers introduce, which the base does not have.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LayersReport {
    pub layers: Vec<String>,
    pub findings: CheckReport,
    pub violations: Vec<Violation>,
    pub new_violations: Vec<Violation>,
}

impl LayersReport {
    /// True when the findings pass and the merged model breaks no `must` rule.
    pub fn passes(&self) -> bool {
        self.findings.passes() && !rules::has_must(&self.violations)
    }

    pub fn render_text(&self) -> String {
        let mut text = self.findings.render_issues();
        for (header, violations) in
            [("rule violations:", &self.violations), ("new rule violations:", &self.new_violations)]
        {
            if violations.is_empty() {
                continue;
            }
            text.push_str(header);
            text.push('\n');
            for violation in violations {
                text.push_str(&format!("  {}", rules::render_violation(violation)));
            }
        }
        text.push_str(&format!(
            "layers {}: {} errors, {} warnings, {} rule violations ({} new)\n",
            self.layers.join(", "),
            self.findings.errors,
            self.findings.warnings,
            self.violations.len(),
            self.new_violations.len()
        ));
        text
    }
}

/// `check_rules` against the model with the stored layers `layers` merged over it. A cel that
/// cannot be loaded has no model to merge into, so its report has no violations.
pub fn check_layers(
    repo: &Repo,
    reporter: &Reporter,
    layers: &[String],
    selection: &RuleSelection,
    rules_dir: Option<&Path>,
    mode: CheckMode,
) -> Result<LayersReport, Error> {
    let extra = rules_dir.map(rules::load_rule_dir).transpose()?.unwrap_or_default();
    let overlays = load_layers(repo, layers)?;
    let Checked { report: findings, cel, rule_files } = check_cel(repo, reporter, mode)?;
    if let RuleSelection::Named(names) = selection {
        let missing = names.iter().find(|name| !rule_files.contains(name) && !extra.contains_key(*name));
        if let Some(name) = missing {
            return Err(cel_rules::Error::UnknownRule(name.clone()).into());
        }
    }
    let layers = layers.to_vec();
    let Some(cel) = cel else {
        return Ok(LayersReport { layers, findings, violations: Vec::new(), new_violations: Vec::new() });
    };
    let all_rules = rules::overlay(cel.rules, extra)?;
    let conventions = cel.manifest.map(|m| m.conventions().clone()).unwrap_or_default();
    let registry = EngineRegistry::with_defaults()?;
    let rule_set = rules::rule_set(&all_rules, &conventions, &registry, selection)?;
    let base_violations = rule_set.run(&cel.model)?;
    let checked = merge_checked_against(&cel.model, &overlays, &rule_set, &base_violations)?;
    let violations = rule_set.run(&checked.merged.model)?;
    Ok(LayersReport { layers, findings, violations, new_violations: checked.new_violations })
}

fn format_failure(message: String) -> CheckReport {
    CheckReport::new(vec![issue(RuleId::Format, Severity::Error, None, message)])
}

fn model_issues(manifest: &Manifest, model: &Model) -> Vec<Issue> {
    cel_core::check(manifest, model).into_iter().map(finding_issue).collect()
}

fn finding_issue(finding: cel_core::Finding) -> Issue {
    Issue {
        subject: finding.subject.map(|s| s.to_string()),
        rule: RuleId::Model(finding.rule),
        severity: match finding.severity {
            cel_core::Severity::Error => Severity::Error,
            cel_core::Severity::Warning => Severity::Warning,
        },
        message: finding.message,
    }
}

/// Every code ref that points into one of `scopes`, with its node, as written and with the path the
/// repository has.
fn refs_in<'a>(model: &'a Model, scopes: &'a [CodeScope]) -> impl Iterator<Item = (&'a Id, &'a CodeRef, CodeRef)> {
    let refs = model.nodes.values().flat_map(|n| n.code_refs.iter().map(move |r| (&n.id, r)));
    refs.filter_map(|(node, r)| Some((node, r, scopes.iter().find_map(|scope| scope.in_repository(r))?)))
}

/// One error per code ref into the code of `scopes` that does not resolve at HEAD.
pub(crate) fn code_ref_issues(
    repo: &Repo,
    model: &Model,
    scopes: &[CodeScope],
    reporter: &Reporter,
) -> Result<Vec<Issue>, Error> {
    let refs: Vec<(String, &CodeRef, CodeRef)> =
        refs_in(model, scopes).map(|(node, code_ref, here)| (format!("node:{node}"), code_ref, here)).collect();
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let Some(commit) = repo.head()? else {
        reporter.warn("the repository has no commits; code refs were not checked");
        return Ok(vec![issue(
            RuleId::CodeRefsUnchecked,
            Severity::Warning,
            None,
            "the repository has no commits, so code refs were not checked".to_string(),
        )]);
    };
    let resolver = Resolver::new(repo, &commit, refs.iter().map(|(_, _, here)| here), reporter)?;
    Ok(refs
        .iter()
        .filter_map(|(subject, code_ref, here)| {
            resolver.problem(here).map(|problem| {
                issue(
                    RuleId::CodeRefUnresolved,
                    Severity::Error,
                    Some(subject.clone()),
                    format!("code ref {}: {problem}", ref_label(code_ref)),
                )
            })
        })
        .collect())
}

/// One warning per extracted module of `scopes` in the manifest's extract scope that no node owns, so code
/// the diagram forgot to mention shows up instead of passing silently. Without commits there is
/// nothing to extract; `code_ref_issues` already says so.
pub(crate) fn unowned_module_issues(
    repo: &Repo,
    model: &Model,
    manifest: Option<&Manifest>,
    scopes: &[CodeScope],
    reporter: &Reporter,
) -> Result<Vec<Issue>, Error> {
    if scopes.is_empty() {
        return Ok(Vec::new());
    }
    let Some(commit) = repo.head()? else {
        return Ok(Vec::new());
    };
    let filter = match manifest {
        Some(m) => PathFilter::new(&m.extract().include, &m.extract().exclude)?,
        None => PathFilter::allow_all(),
    };
    let in_scope = |path: &str| filter.allows(path) && scopes.iter().any(|scope| scope.holds(path));
    let extraction = extract_at(repo, &commit, &Registry::standard(), reporter)?;
    let refs: Vec<(&Id, CodeRef)> = refs_in(model, scopes).map(|(node, _, here)| (node, here)).collect();
    let ownership = Ownership::build(&extraction, refs.iter().map(|(node, r)| (*node, r)));
    // A package-level module is a directory, which file globs never match; it is in scope when
    // one of its files is.
    let scoped_packages: BTreeSet<&str> =
        extraction.sources.iter().filter(|(file, _)| in_scope(file)).map(|(_, module)| module.as_str()).collect();
    Ok(ownership
        .homeless()
        .filter(|module| in_scope(module) || scoped_packages.contains(module))
        .map(|module| {
            issue(
                RuleId::UnownedModule,
                Severity::Warning,
                Some(module.to_string()),
                format!("no node's code refs cover {module} or sit in a directory above it"),
            )
        })
        .collect())
}

/// A repo-relative path that stays inside the repository.
fn is_inside_repo(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && path.split('/').all(|s| s != ".." && !s.is_empty())
}

/// Longest run of `#` that opens a markdown heading.
const MAX_HEADING_LEVEL: usize = 6;

/// The text of every ATX heading of a markdown document: one to six `#`, a space, the text,
/// optional closing `#`s. Lines inside fenced code blocks are not headings.
fn headings(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut fence: Option<char> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"].iter().find(|m| trimmed.starts_with(**m)).and_then(|m| m.chars().next());
        if let Some(marker) = marker {
            fence = match fence {
                Some(open) if open == marker => None,
                None => Some(marker),
                other => other,
            };
            continue;
        }
        if fence.is_some() {
            continue;
        }
        let level = line.chars().take_while(|c| *c == '#').count();
        if (1..=MAX_HEADING_LEVEL).contains(&level) && line[level..].starts_with(' ') {
            found.push(line[level..].trim().trim_end_matches('#').trim_end().to_string());
        }
    }
    found
}

/// A markdown symbol is a heading: the text of one heading equals the symbol (which may itself
/// be written with its `#` marks).
pub(crate) fn has_heading(text: &str, symbol: &str) -> bool {
    heading_set(text).contains(heading_wanted(symbol))
}

/// Every heading of `text`, for asking `heading_wanted` symbols of one document many times
/// without scanning it again each time.
pub(crate) fn heading_set(text: &str) -> BTreeSet<String> {
    headings(text).into_iter().collect()
}

/// The heading text a markdown symbol names.
pub(crate) fn heading_wanted(symbol: &str) -> &str {
    symbol.trim_start_matches('#').trim().trim_end_matches('#').trim_end()
}

/// What HEAD holds for the paths the refs name, read once: a listing of the trees involved and
/// the text of the files a symbol must be found in.
struct Resolver {
    entries: BTreeMap<String, TreeEntry>,
    /// UTF-8 text of the files read, by path.
    texts: BTreeMap<String, String>,
    /// Files that were asked for but are not (or not small) UTF-8 text.
    unsearchable: BTreeSet<String>,
    /// The extraction of the whole tree at HEAD, for every registered language a symbol ref
    /// points into; empty when no ref needs one.
    extraction: Extraction,
    registry: Registry,
}

impl Resolver {
    fn new<'a>(
        repo: &Repo,
        commit: &str,
        refs: impl Iterator<Item = &'a CodeRef>,
        reporter: &Reporter,
    ) -> Result<Self, Error> {
        let app = repo.cel_repo();
        let refs: Vec<&CodeRef> = refs.filter(|r| is_inside_repo(&r.path)).collect();
        let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect::<BTreeSet<_>>().into_iter().collect();
        let needs_whole_tree = paths.iter().any(|p| has_glob_chars(p));
        let listing = if paths.is_empty() {
            TreeListing::default()
        } else if needs_whole_tree {
            app.list_tree(commit, &[])?
        } else {
            app.list_tree(commit, &paths)?
        };
        if !listing.unreadable.is_empty() {
            reporter.warn(&format!("skipping {} path(s) at HEAD that are not valid UTF-8", listing.unreadable.len()));
        }
        let entries: BTreeMap<String, TreeEntry> = listing.entries.into_iter().map(|e| (e.path.clone(), e)).collect();

        let mut to_read: BTreeSet<String> = BTreeSet::new();
        for code_ref in refs.iter().filter(|r| !r.symbol.is_empty()) {
            match entries.get(&code_ref.path) {
                Some(entry) if entry.is_regular_file() => {
                    to_read.insert(code_ref.path.clone());
                }
                Some(_) => {}
                None => to_read.extend(files_under(&entries, &code_ref.path).map(|e| e.path.clone())),
            }
        }
        let blobs = app.read_blobs(commit, &to_read.into_iter().collect::<Vec<_>>())?;
        let mut texts = BTreeMap::new();
        let mut unsearchable = BTreeSet::new();
        for (path, bytes) in blobs {
            match bytes.filter(|b| b.len() <= MAX_SEARCHED_FILE_BYTES).map(String::from_utf8) {
                Some(Ok(text)) => {
                    texts.insert(path, normalize_source(&text));
                }
                _ => {
                    unsearchable.insert(path);
                }
            }
        }
        let registry = Registry::standard();
        let needs_extraction = texts.keys().chain(&unsearchable).any(|p| registry.spec_for_source(p).is_some());
        let extraction =
            if needs_extraction { extract_at(repo, commit, &registry, reporter)? } else { Extraction::default() };
        Ok(Self { entries, texts, unsearchable, extraction, registry })
    }

    fn has_symbol(&self, path: &str, symbol: &str) -> bool {
        self.extraction
            .symbols
            .iter()
            .any(|s| (s.module == path || s.file.as_deref() == Some(path)) && s.answers_to(symbol))
    }

    /// Why `code_ref` does not resolve, or `None` when it does. A file resolves when it is a
    /// regular blob at HEAD and, with a symbol, the symbol is an extracted symbol of it (the
    /// extraction covers the whole tree, so Go packages and Rust crates have their context), a
    /// heading of it (markdown) or text in it. A source file the extractor skipped (a Go test or
    /// generated file, a Rust file no crate root reaches) has no symbols: it is searched as text,
    /// and the failure says it was not extracted. A symbol defined in another file of the same Go
    /// package, or in the only other module that has the name, is reported with that location.
    /// A directory resolves when it holds a file and, with a symbol, any file under it satisfies
    /// the same test. A glob resolves when it matches a file; its symbol is not checked.
    fn problem(&self, code_ref: &CodeRef) -> Option<String> {
        let (path, symbol) = (code_ref.path.as_str(), code_ref.symbol.as_str());
        if !is_inside_repo(path) {
            return Some("path is not a repository-relative file path".to_string());
        }
        if let Some(entry) = self.entries.get(path) {
            return self.file_problem(entry, symbol);
        }
        let mut members = files_under(&self.entries, path).peekable();
        if members.peek().is_some() {
            if symbol.is_empty() {
                return None;
            }
            let found = members.any(|m| {
                self.has_symbol(&m.path, symbol) || self.texts.get(&m.path).is_some_and(|text| text.contains(symbol))
            });
            return (!found).then(|| {
                format!(
                    "{symbol:?} is neither an extracted symbol of a source module nor text in any file under \
                     directory {path} at HEAD"
                )
            });
        }
        if has_glob_chars(path) {
            return match compile_glob(path) {
                Err(e) => Some(format!("invalid glob: {e}")),
                Ok(matcher) => (!self.entries.keys().any(|p| matcher.is_match(p)))
                    .then(|| "glob matches no file at HEAD".to_string()),
            };
        }
        Some("no such file or directory at HEAD".to_string())
    }

    fn file_problem(&self, entry: &TreeEntry, symbol: &str) -> Option<String> {
        if !entry.is_regular_file() {
            return Some("not a regular file at HEAD (a symlink or submodule)".to_string());
        }
        if symbol.is_empty() {
            return None;
        }
        let path = entry.path.as_str();
        let Some(text) = self.texts.get(path) else {
            debug_assert!(self.unsearchable.contains(path));
            return Some("file is not small UTF-8 text, so its symbols cannot be found".to_string());
        };
        let skipped = self.extraction.skipped.iter().any(|s| s.path == path);
        if self.registry.spec_for_source(path).is_some_and(|spec| spec.lists_module(path) || skipped) {
            return self.source_problem(path, text, symbol);
        }
        let found = if MARKDOWN_EXTENSIONS.iter().any(|ext| path.ends_with(ext)) {
            has_heading(text, symbol)
        } else {
            text.contains(symbol)
        };
        (!found).then(|| format!("{symbol:?} not found in the file at HEAD"))
    }

    /// Why `symbol` is not a symbol of the source file `path`. A file the extractor skipped has
    /// no symbols, so it is searched as text instead (a symbol in a test file or an unreachable
    /// module is still the reference the author meant) and the failure says why it was not
    /// extracted. Otherwise, when the name is defined elsewhere, the message names where: in the
    /// same Go package, or in the only other module that has it.
    fn source_problem(&self, path: &str, text: &str, symbol: &str) -> Option<String> {
        if self.has_symbol(path, symbol) {
            return None;
        }
        if let Some(skipped) = self.extraction.skipped.iter().find(|s| s.path == path) {
            return (!text.contains(symbol)).then(|| {
                format!(
                    "{symbol:?} not found: the file is not extracted ({}) and its text does not contain the name",
                    skipped.reason
                )
            });
        }
        if let Some(dup) = self.extraction.duplicates.iter().find(|d| d.dropped_file == path && d.name == symbol) {
            return Some(format!(
                "{symbol:?} is a duplicate of the declaration kept in {}; this file's copy is not extracted",
                dup.kept_file
            ));
        }
        let own_module = self.extraction.sources.get(path).map_or(path, String::as_str);
        let elsewhere: Vec<&Symbol> = self
            .extraction
            .symbols
            .iter()
            .filter(|s| s.answers_to(symbol) && s.file.as_deref() != Some(path))
            .collect();
        let same_package: Vec<&Symbol> = elsewhere.iter().copied().filter(|s| s.module == own_module).collect();
        let other_modules: BTreeSet<&str> = elsewhere.iter().map(|s| s.module.as_str()).collect();
        let found_in = if !same_package.is_empty() {
            same_package
        } else if other_modules.len() == 1 {
            elsewhere
        } else {
            Vec::new()
        };
        if found_in.is_empty() {
            return Some(format!("{symbol:?} not found in the file at HEAD"));
        }
        let places: BTreeSet<&str> = found_in.iter().map(|s| s.file.as_deref().unwrap_or(&s.module)).collect();
        Some(format!(
            "{symbol:?} is defined in {}, not in this file",
            places.into_iter().collect::<Vec<_>>().join(", ")
        ))
    }
}

/// The regular files at or under the directory `dir` in a listing sorted by path.
fn files_under<'a>(entries: &'a BTreeMap<String, TreeEntry>, dir: &str) -> impl Iterator<Item = &'a TreeEntry> {
    let prefix = format!("{dir}/");
    entries
        .range(prefix.clone()..)
        .take_while(move |(path, _)| path.starts_with(&prefix))
        .map(|(_, e)| e)
        .filter(|e| e.is_regular_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_has_heading_table() {
        let text = "# Title\n\nbody\n## Sub heading ##\nnot # a heading\n#nospace\n####### seven\n```\n# in code\n```\n~~~sh\n# also code\n~~~\n###### Six\n";
        for (symbol, want) in [
            ("Title", true),
            ("# Title", true),
            ("Sub heading", true),
            ("## Sub heading ##", true),
            ("a heading", false),
            ("nospace", false),
            ("seven", false),
            ("in code", false),
            ("also code", false),
            ("Six", true),
            ("body", false),
        ] {
            assert_eq!(has_heading(text, symbol), want, "{symbol}");
        }
    }

    #[test]
    fn test_is_inside_repo_table() {
        for (path, want) in
            [("src/a.rs", true), ("../x", false), ("/etc/passwd", false), ("a//b", false), ("", false), ("a\\b", false)]
        {
            assert_eq!(is_inside_repo(path), want, "{path}");
        }
    }

    #[test]
    fn test_has_symbol_matches_module_or_defining_file() {
        let symbol = Symbol {
            module: "svc/store".into(),
            name: "Open".into(),
            kind: cel_extract::SymbolKind::Function,
            file: Some("svc/store/db.go".into()),
            body_hash: 1,
            lines: None,
            local_name: None,
        };
        let resolver = Resolver {
            entries: BTreeMap::new(),
            texts: BTreeMap::new(),
            unsearchable: BTreeSet::new(),
            extraction: Extraction { symbols: vec![symbol], ..Extraction::default() },
            registry: Registry::standard(),
        };
        for (path, name, want) in [
            ("svc/store", "Open", true),
            ("svc/store/db.go", "Open", true),
            ("svc/store/other.go", "Open", false),
            ("svc/store/db.go", "Close", false),
        ] {
            assert_eq!(resolver.has_symbol(path, name), want, "{path} {name}");
        }
    }

    fn empty_cel(guide: Option<&str>) -> Cel {
        Cel { manifest: None, guide: guide.map(str::to_string), model: Model::new(), rules: BTreeMap::new() }
    }

    #[test]
    fn test_canonical_issues_name_missing_and_extra_files() {
        let cases = [
            ("identical", empty_cel(Some("g")), vec![(".cel/guide.md", "g")], Vec::new()),
            ("differing text", empty_cel(Some("g")), vec![(".cel/guide.md", "h")], vec![".cel/guide.md"]),
            ("missing file", empty_cel(Some("g")), Vec::new(), vec![".cel/guide.md"]),
            ("extra file", empty_cel(None), vec![(".cel/stray.json", "{}")], vec![".cel/stray.json"]),
        ];
        for (name, cel, files, want) in cases {
            let files = files.into_iter().map(|(p, t)| (p.to_string(), t.to_string())).collect();
            let got: Vec<String> =
                canonical_issues(&files, &cel).unwrap().into_iter().filter_map(|i| i.subject).collect();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn test_canonical_issue_messages_per_kind() {
        let cases = [
            (
                "differing",
                Some("h"),
                Some("g"),
                ".cel/guide.md is not in canonical form (sorted keys, 2-space indent, trailing newline)",
            ),
            ("missing", None, Some("g"), ".cel/guide.md is missing; the canonical serialization writes it"),
            ("extra", Some("h"), None, ".cel/guide.md is not a file the canonical serialization writes"),
        ];
        for (name, have, want, message) in cases {
            let files: BTreeMap<String, String> =
                have.into_iter().map(|t| (".cel/guide.md".to_string(), t.to_string())).collect();
            let issues = canonical_issues(&files, &empty_cel(want)).unwrap();
            assert_eq!(issues.len(), 1, "{name}");
            assert_eq!(issues[0].message, message, "{name}");
        }
    }
}
