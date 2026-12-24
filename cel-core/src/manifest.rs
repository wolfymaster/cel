//! The `.cel/cel.json` manifest: a project's vocabulary, conventions and extraction
//! settings. A `Manifest` value is always valid; every way to build one validates.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use xxhash_rust::xxh3::xxh3_64;

use crate::codebase::{Codebase, validate_codebases};
use crate::error::Error;
use crate::packs::PackPin;
use crate::schema::{Id, MAX_ID_LEN};
use crate::serialize::MANIFEST_PATH;

/// Hex digits of the hash that ends a shortened slug: the top 32 bits of its XXH3-64, which is
/// fixed by its specification, so ids stay the same on every build and platform.
const SLUG_HASH_HEX: usize = 8;

/// The format of a project whose references all mean one, unnamed repository.
pub const FORMAT_VERSION_V1: FormatVersion = FormatVersion(1);
/// The format of a project that lists its codebases. Everything else is as in version 1; the
/// number keeps a build that knows only one repository from misreading the references.
pub const FORMAT_VERSION_V2: FormatVersion = FormatVersion(2);
/// Default lower bound on the children of a container node.
pub const DEFAULT_MIN_CHILDREN: u32 = 3;
/// Default upper bound on the children of a container node.
pub const DEFAULT_MAX_CHILDREN: u32 = 8;
/// Default separator between the words of a generated id.
pub const DEFAULT_ID_SEPARATOR: char = '-';

/// Separators that are legal inside an id and cannot be confused with its letters and digits.
const ID_SEPARATORS: [char; 2] = ['-', '_'];
const COLOR_LEN: usize = 7;

/// The manifest's `format_version`. Only versions 1 and 2 can be built, from a number or from JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct FormatVersion(u32);

impl JsonSchema for FormatVersion {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("FormatVersion")
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({ "type": "integer", "enum": [1, 2] })
    }
}

impl TryFrom<u32> for FormatVersion {
    type Error = Error;

    fn try_from(raw: u32) -> Result<Self, Error> {
        if [FORMAT_VERSION_V1.0, FORMAT_VERSION_V2.0].contains(&raw) {
            Ok(Self(raw))
        } else {
            Err(Error::UnsupportedFormatVersion(raw))
        }
    }
}

impl From<FormatVersion> for u32 {
    fn from(version: FormatVersion) -> Self {
        version.0
    }
}

/// How the renderer outlines a node kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    #[default]
    Box,
    Rounded,
    Pill,
    Cylinder,
    Pipe,
    Hexagon,
}

/// Which vocabulary list a name error is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VocabularyList {
    NodeKind,
    EdgeKind,
    Area,
}

impl fmt::Display for VocabularyList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            VocabularyList::NodeKind => "node kind",
            VocabularyList::EdgeKind => "edge kind",
            VocabularyList::Area => "area",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// The branch the model is read from by default; absent means the repository's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeKindDef {
    pub name: String,
    #[serde(default)]
    pub shape: Shape,
    #[serde(default)]
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EdgeKindDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

/// An area is named by the tag `area:<name>` on a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AreaDef {
    pub name: String,
    /// `#rrggbb`.
    pub color: String,
    #[serde(default)]
    pub description: String,
}

/// A level is named by the tag `level:<depth>` on a node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LevelDef {
    pub depth: u32,
    pub name: String,
}

/// Node kinds every project starts with: name, shape, what it stands for.
const NODE_KINDS: &[(&str, Shape, &str)] = &[
    ("system", Shape::Rounded, "The whole product or a large part of it, as one box."),
    ("service", Shape::Box, "A deployable process that runs on its own."),
    ("module", Shape::Box, "A cohesive part of a service or library with one concern."),
    ("library", Shape::Box, "Code shared by several components, not deployed alone."),
    ("handler", Shape::Pill, "An entrypoint that reacts to a request, message or schedule."),
    ("store", Shape::Cylinder, "A database, cache or file area that holds state."),
    ("queue", Shape::Pipe, "A channel that carries messages between components."),
    ("protocol", Shape::Hexagon, "A contract between components: an API, schema or message format."),
    ("actor", Shape::Pill, "A person or outside system that interacts with the product."),
    ("invariant", Shape::Rounded, "A rule the code must keep."),
    ("group", Shape::Rounded, "A container that only organises other nodes."),
];

/// Edge kinds every project starts with: name, what it says.
const EDGE_KINDS: &[(&str, &str)] = &[
    ("calls", "The source invokes the target synchronously."),
    ("depends", "The source needs the target to build or run."),
    ("reads", "The source reads state the target holds."),
    ("writes", "The source changes state the target holds."),
    ("publishes", "The source sends messages to the target."),
    ("subscribes", "The source receives messages from the target."),
    ("constrains", "The source invariant governs the target."),
];

/// Abstraction levels: depth and name.
const LEVELS: &[(u32, &str)] = &[(1, "system"), (2, "component"), (3, "part")];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Vocabulary {
    #[serde(default)]
    pub node_kinds: Vec<NodeKindDef>,
    #[serde(default)]
    pub edge_kinds: Vec<EdgeKindDef>,
    #[serde(default)]
    pub areas: Vec<AreaDef>,
    #[serde(default)]
    pub levels: Vec<LevelDef>,
}

impl Vocabulary {
    /// The kinds and levels a new project starts with.
    pub fn starter() -> Self {
        Self {
            node_kinds: NODE_KINDS
                .iter()
                .map(|(name, shape, description)| NodeKindDef {
                    name: name.to_string(),
                    shape: *shape,
                    description: description.to_string(),
                })
                .collect(),
            edge_kinds: EDGE_KINDS
                .iter()
                .map(|(name, description)| EdgeKindDef { name: name.to_string(), description: description.to_string() })
                .collect(),
            areas: Vec::new(),
            levels: LEVELS.iter().map(|(depth, name)| LevelDef { depth: *depth, name: name.to_string() }).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdRules {
    /// `-` or `_`.
    #[serde(default = "default_separator")]
    pub separator: char,
}

impl Default for IdRules {
    fn default() -> Self {
        Self { separator: DEFAULT_ID_SEPARATOR }
    }
}

fn default_separator() -> char {
    DEFAULT_ID_SEPARATOR
}

fn default_min_children() -> u32 {
    DEFAULT_MIN_CHILDREN
}

fn default_max_children() -> u32 {
    DEFAULT_MAX_CHILDREN
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Conventions {
    #[serde(default = "default_min_children")]
    pub min_children: u32,
    #[serde(default = "default_max_children")]
    pub max_children: u32,
    #[serde(default)]
    pub ids: IdRules,
}

impl Default for Conventions {
    fn default() -> Self {
        Self { min_children: DEFAULT_MIN_CHILDREN, max_children: DEFAULT_MAX_CHILDREN, ids: IdRules::default() }
    }
}

/// What the extractor reads. Globs are plain strings here; the extractor owns their syntax.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtractSettings {
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// The unvalidated shape of `cel.json`. Exists so deserialization funnels through
/// `Manifest::new`; the published schema is this shape under the name `Manifest`.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "Manifest")]
struct ManifestFields {
    /// Read as a bare number so an unsupported version surfaces as its own error.
    #[schemars(with = "FormatVersion")]
    format_version: u32,
    project: Project,
    #[serde(default)]
    vocabulary: Vocabulary,
    #[serde(default)]
    conventions: Conventions,
    #[serde(default)]
    extract: ExtractSettings,
    #[serde(default)]
    rule_packs: Vec<PackPin>,
    #[serde(default)]
    codebases: Vec<Codebase>,
}

/// A validated manifest. The fields are private so no value can exist, or be edited into
/// existence, without passing `Manifest::new`; read them through the accessors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "ManifestFields")]
#[schemars(with = "ManifestFields")]
pub struct Manifest {
    format_version: FormatVersion,
    project: Project,
    vocabulary: Vocabulary,
    conventions: Conventions,
    extract: ExtractSettings,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    rule_packs: Vec<PackPin>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    codebases: Vec<Codebase>,
}

impl TryFrom<ManifestFields> for Manifest {
    type Error = Error;

    fn try_from(raw: ManifestFields) -> Result<Self, Error> {
        let version = FormatVersion::try_from(raw.format_version)?;
        let manifest = Manifest::new(raw.project, raw.vocabulary, raw.conventions, raw.extract)?
            .with_rule_packs(raw.rule_packs)?
            .with_codebases(raw.codebases)?;
        if manifest.format_version != version {
            return Err(Error::CodebaseVersion(raw.format_version));
        }
        Ok(manifest)
    }
}

impl Manifest {
    /// Builds a version 1 manifest. Fails with the first broken rule: empty project name, a
    /// default branch that is not a safe branch name (`[A-Za-z0-9._/-]` only, no `..`, no leading
    /// `-` or `/`, no trailing `/`, no `.lock` suffix), empty or duplicate kind and area names
    /// (compared after trimming), area names that are not slugs, colors that are not `#rrggbb`,
    /// empty level names, duplicate level depths, child bounds outside `1 <= min <= max`, or an
    /// id separator other than `-` and `_`.
    pub fn new(
        project: Project,
        vocabulary: Vocabulary,
        conventions: Conventions,
        extract: ExtractSettings,
    ) -> Result<Self, Error> {
        if project.name.trim().is_empty() {
            return Err(Error::EmptyProjectName);
        }
        if let Some(branch) = &project.default_branch
            && !is_safe_branch(branch)
        {
            return Err(Error::InvalidDefaultBranch(branch.clone()));
        }
        unique_names(VocabularyList::NodeKind, vocabulary.node_kinds.iter().map(|k| k.name.as_str()))?;
        unique_names(VocabularyList::EdgeKind, vocabulary.edge_kinds.iter().map(|k| k.name.as_str()))?;
        unique_names(VocabularyList::Area, vocabulary.areas.iter().map(|a| a.name.as_str()))?;
        for area in &vocabulary.areas {
            if !is_slug(&area.name) {
                return Err(Error::InvalidAreaName(area.name.clone()));
            }
            if !is_color(&area.color) {
                return Err(Error::InvalidColor(area.color.clone()));
            }
        }
        let mut depths = BTreeSet::new();
        for level in &vocabulary.levels {
            if level.name.trim().is_empty() {
                return Err(Error::EmptyLevelName(level.depth));
            }
            if !depths.insert(level.depth) {
                return Err(Error::DuplicateLevelDepth(level.depth));
            }
        }
        conventions.validate()?;
        Ok(Self {
            format_version: FORMAT_VERSION_V1,
            project,
            vocabulary,
            conventions,
            extract,
            rule_packs: Vec::new(),
            codebases: Vec::new(),
        })
    }

    /// Pins the rule packs this model relies on. Fails with `DuplicatePackPin` when a pack is
    /// pinned twice, since two versions of one pack cannot both apply.
    pub fn with_rule_packs(mut self, pins: Vec<PackPin>) -> Result<Self, Error> {
        let mut seen = BTreeSet::new();
        if let Some(twice) = pins.iter().find(|pin| !seen.insert(&pin.name)) {
            return Err(Error::DuplicatePackPin(twice.name.clone()));
        }
        self.rule_packs = pins;
        Ok(self)
    }

    /// Lists the repositories the model points into, which makes this a version 2 manifest; an empty
    /// list makes it version 1 again. Fails with `InvalidCodebase` for a name that is not a slug or
    /// is used twice, a repository URL `validate_repo_url` refuses, an unsafe default branch, a
    /// folder outside the repository, or two codebases in the same place.
    pub fn with_codebases(mut self, codebases: Vec<Codebase>) -> Result<Self, Error> {
        validate_codebases(&codebases)?;
        self.format_version = if codebases.is_empty() { FORMAT_VERSION_V1 } else { FORMAT_VERSION_V2 };
        self.codebases = codebases;
        Ok(self)
    }

    pub fn format_version(&self) -> &FormatVersion {
        &self.format_version
    }

    pub fn project(&self) -> &Project {
        &self.project
    }

    pub fn vocabulary(&self) -> &Vocabulary {
        &self.vocabulary
    }

    pub fn conventions(&self) -> &Conventions {
        &self.conventions
    }

    pub fn extract(&self) -> &ExtractSettings {
        &self.extract
    }

    pub fn rule_packs(&self) -> &[PackPin] {
        &self.rule_packs
    }

    /// Empty for a project of one repository that never listed it.
    pub fn codebases(&self) -> &[Codebase] {
        &self.codebases
    }

    /// Parses and validates `cel.json` text. Malformed JSON, unknown fields and every
    /// `Manifest::new` failure are errors.
    pub fn from_json(text: &str) -> Result<Self, Error> {
        let fields: ManifestFields = serde_json::from_str(text)
            .map_err(|e| Error::BadJson { path: MANIFEST_PATH.to_owned(), reason: e.to_string() })?;
        Manifest::try_from(fields)
    }
}

impl Conventions {
    fn validate(&self) -> Result<(), Error> {
        if self.min_children < 1 || self.min_children > self.max_children {
            return Err(Error::InvalidChildBounds { min: self.min_children, max: self.max_children });
        }
        self.ids.validate()
    }
}

impl IdRules {
    fn validate(&self) -> Result<(), Error> {
        if ID_SEPARATORS.contains(&self.separator) { Ok(()) } else { Err(Error::InvalidSeparator(self.separator)) }
    }
}

fn unique_names<'a>(list: VocabularyList, names: impl Iterator<Item = &'a str>) -> Result<(), Error> {
    let mut seen = BTreeSet::new();
    for name in names.map(str::trim) {
        if name.is_empty() {
            return Err(Error::EmptyVocabularyName(list));
        }
        if !seen.insert(name) {
            return Err(Error::DuplicateVocabularyName { list, name: name.to_owned() });
        }
    }
    Ok(())
}

/// A branch name that is safe to hand to git as a ref and as a command-line argument.
pub(crate) fn is_safe_branch(branch: &str) -> bool {
    let chars_ok = branch.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'));
    chars_ok
        && !branch.is_empty()
        && !branch.contains("..")
        && !branch.starts_with(['-', '/'])
        && !branch.ends_with('/')
        && !branch.ends_with(".lock")
}

pub(crate) fn is_slug(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn is_color(value: &str) -> bool {
    value.len() == COLOR_LEN && value.starts_with('#') && value[1..].chars().all(|c| c.is_ascii_hexdigit())
}

/// Builds an id from `prefix`, the separator and a slug of `name`: ASCII letters lowercased,
/// every run of other characters (spaces, punctuation, non-ASCII) collapsed to one separator,
/// separators trimmed from both ends. A slug that would push the id past the id length limit is
/// cut at the last separator that fits (or mid-word when the first word alone is too long) and
/// ends in the separator and `SLUG_HASH_HEX` hex digits of the whole slug, so two long names that
/// share their first words still get different ids. A slug that fits is used as is.
/// Deterministic: the same inputs always give the same id.
///
/// `prefix` must already be lowercase; it may itself contain the separator.
///
/// Fails with `InvalidSeparator` for bad rules, `EmptySlug` when `name` has no ASCII letters or
/// digits, and `InvalidId` when `prefix` has uppercase letters or characters outside an id, or is
/// too long to leave room for a slug. The joined id always contains the separator, so it can
/// never equal a reserved Windows stem.
pub fn slug_id(prefix: &str, name: &str, rules: &IdRules) -> Result<Id, Error> {
    rules.validate()?;
    if prefix.chars().any(|c| c.is_ascii_uppercase()) {
        return Err(Error::InvalidId(prefix.to_owned()));
    }
    let separator = rules.separator;
    let mut slug = String::new();
    let mut pending_separator = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_separator && !slug.is_empty() {
                slug.push(separator);
            }
            pending_separator = false;
            slug.push(c.to_ascii_lowercase());
        } else {
            pending_separator = true;
        }
    }
    if slug.is_empty() {
        return Err(Error::EmptySlug(name.to_owned()));
    }
    let budget = MAX_ID_LEN
        .checked_sub(prefix.len() + separator.len_utf8())
        .filter(|budget| *budget > 0)
        .ok_or_else(|| Error::InvalidId(prefix.to_owned()))?;
    if slug.len() > budget {
        let suffix = format!("{separator}{:0width$x}", xxh3_64(slug.as_bytes()) >> 32, width = SLUG_HASH_HEX);
        let keep = budget
            .checked_sub(suffix.len())
            .filter(|keep| *keep > 0)
            .ok_or_else(|| Error::InvalidId(prefix.to_owned()))?;
        let ends_on_boundary = slug.as_bytes()[keep] == separator as u8;
        let cut = if ends_on_boundary { keep } else { slug[..keep].rfind(separator).unwrap_or(keep) };
        slug.truncate(cut);
        slug.push_str(&suffix);
    }
    Id::new(format!("{prefix}{separator}{slug}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"{"format_version": 1, "project": {"name": "demo"}}"#;

    fn with(edit: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut value: serde_json::Value = serde_json::from_str(MINIMAL).expect("json");
        edit(&mut value);
        value.to_string()
    }

    #[test]
    fn test_from_json_minimal_manifest_gets_defaults() {
        let manifest = Manifest::from_json(MINIMAL).expect("valid");
        assert_eq!(manifest.conventions, Conventions::default());
        assert_eq!(manifest.conventions.min_children, DEFAULT_MIN_CHILDREN);
        assert_eq!(manifest.conventions.ids.separator, '-');
        assert_eq!(manifest.vocabulary, Vocabulary::default());
        assert_eq!(manifest.project.default_branch, None);
    }

    #[test]
    fn test_from_json_shape_defaults_to_box_and_reads_snake_case() {
        let text = with(|v| {
            v["vocabulary"] = serde_json::json!({"node_kinds": [{"name": "a"}, {"name": "b", "shape": "hexagon"}]});
        });
        let kinds = Manifest::from_json(&text).expect("valid").vocabulary.node_kinds;
        assert_eq!([kinds[0].shape, kinds[1].shape], [Shape::Box, Shape::Hexagon]);
    }

    #[test]
    fn test_codebases_make_a_version_2_manifest_and_are_validated() {
        let read = |codebases: serde_json::Value| {
            Manifest::from_json(&with(|v| {
                v["format_version"] = 2.into();
                v["codebases"] = codebases;
            }))
        };
        let shop = serde_json::json!([
            {"name": "backend", "repo": "https://h/shop"},
            {"name": "frontend", "repo": "https://h/shop", "folder": "web", "default_branch": "main"},
        ]);
        let manifest = read(shop.clone()).expect("two codebases");
        assert_eq!(manifest.format_version, FORMAT_VERSION_V2);
        assert_eq!(serde_json::to_value(&manifest).expect("json")["codebases"], shop);
        let single = manifest.with_codebases(Vec::new()).expect("none");
        assert_eq!(single.format_version, FORMAT_VERSION_V1);
        assert!(serde_json::to_value(&single).expect("json").get("codebases").is_none());

        let a = serde_json::json!({"name": "a", "repo": "https://h/a"});
        for (bad, reason) in [
            (serde_json::json!([{"name": "Web App", "repo": "https://h/a"}]), "lowercase"),
            (serde_json::json!([a, {"name": "a", "repo": "https://h/b"}]), "used twice"),
            (serde_json::json!([a, {"name": "b", "repo": "https://h/a"}]), "same repo and folder"),
            (serde_json::json!([{"name": "a", "repo": "https://token@h/a"}]), "credentials"),
            (serde_json::json!([{"name": "a", "repo": "https://h/a", "folder": "../b"}]), "folder"),
            (serde_json::json!([{"name": "a", "repo": "https://h/a", "default_branch": "-x"}]), "default_branch"),
        ] {
            let error = read(bad.clone()).expect_err("refused");
            assert!(matches!(error, Error::InvalidCodebase { .. }), "{bad}: {error}");
            assert!(error.to_string().contains(reason), "{bad}: {error}");
        }
    }

    #[test]
    fn test_from_json_invalid_manifests_table() {
        type Matcher = fn(&Error) -> bool;
        let cases: Vec<(&str, String, Matcher)> = vec![
            ("version 3", with(|v| v["format_version"] = 3.into()), |e| {
                matches!(e, Error::UnsupportedFormatVersion(3))
            }),
            ("version 2 without codebases", with(|v| v["format_version"] = 2.into()), |e| {
                matches!(e, Error::CodebaseVersion(2))
            }),
            (
                "version 1 with codebases",
                with(|v| v["codebases"] = serde_json::json!([{"name": "a", "repo": "https://h/a"}])),
                |e| matches!(e, Error::CodebaseVersion(1)),
            ),
            ("version 0", with(|v| v["format_version"] = 0.into()), |e| {
                matches!(e, Error::UnsupportedFormatVersion(0))
            }),
            ("empty project name", with(|v| v["project"]["name"] = " ".into()), |e| {
                matches!(e, Error::EmptyProjectName)
            }),
            (
                "empty default branch",
                with(|v| v["project"]["default_branch"] = "".into()),
                |e| matches!(e, Error::InvalidDefaultBranch(b) if b.is_empty()),
            ),
            ("branch with a space", with(|v| v["project"]["default_branch"] = "a b".into()), |e| {
                matches!(e, Error::InvalidDefaultBranch(_))
            }),
            ("branch with dots", with(|v| v["project"]["default_branch"] = "a..b".into()), |e| {
                matches!(e, Error::InvalidDefaultBranch(_))
            }),
            ("branch with leading slash", with(|v| v["project"]["default_branch"] = "/a".into()), |e| {
                matches!(e, Error::InvalidDefaultBranch(_))
            }),
            ("branch with trailing slash", with(|v| v["project"]["default_branch"] = "a/".into()), |e| {
                matches!(e, Error::InvalidDefaultBranch(_))
            }),
            ("branch ending in .lock", with(|v| v["project"]["default_branch"] = "a.lock".into()), |e| {
                matches!(e, Error::InvalidDefaultBranch(_))
            }),
            ("branch with a shell character", with(|v| v["project"]["default_branch"] = "a;b".into()), |e| {
                matches!(e, Error::InvalidDefaultBranch(_))
            }),
            (
                "whitespace-only node kind",
                with(|v| v["vocabulary"] = serde_json::json!({"node_kinds": [{"name": "  "}]})),
                |e| matches!(e, Error::EmptyVocabularyName(VocabularyList::NodeKind)),
            ),
            (
                "node kinds equal after trimming",
                with(|v| v["vocabulary"] = serde_json::json!({"node_kinds": [{"name": "a"}, {"name": " a "}]})),
                |e| matches!(e, Error::DuplicateVocabularyName { list: VocabularyList::NodeKind, name } if name == "a"),
            ),
            (
                "empty level name",
                with(|v| v["vocabulary"] = serde_json::json!({"levels": [{"depth": 2, "name": " "}]})),
                |e| matches!(e, Error::EmptyLevelName(2)),
            ),
            (
                "dash default branch",
                with(|v| v["project"]["default_branch"] = "-x".into()),
                |e| matches!(e, Error::InvalidDefaultBranch(b) if b == "-x"),
            ),
            ("empty node kind", with(|v| v["vocabulary"] = serde_json::json!({"node_kinds": [{"name": ""}]})), |e| {
                matches!(e, Error::EmptyVocabularyName(VocabularyList::NodeKind))
            }),
            (
                "duplicate node kind",
                with(|v| v["vocabulary"] = serde_json::json!({"node_kinds": [{"name": "a"}, {"name": "a"}]})),
                |e| matches!(e, Error::DuplicateVocabularyName { list: VocabularyList::NodeKind, name } if name == "a"),
            ),
            (
                "duplicate edge kind",
                with(|v| v["vocabulary"] = serde_json::json!({"edge_kinds": [{"name": "a"}, {"name": "a"}]})),
                |e| matches!(e, Error::DuplicateVocabularyName { list: VocabularyList::EdgeKind, .. }),
            ),
            (
                "empty area",
                with(|v| v["vocabulary"] = serde_json::json!({"areas": [{"name": "", "color": "#000000"}]})),
                |e| matches!(e, Error::EmptyVocabularyName(VocabularyList::Area)),
            ),
            (
                "duplicate area",
                with(|v| {
                    v["vocabulary"] = serde_json::json!({"areas": [
                        {"name": "x", "color": "#000000"}, {"name": "x", "color": "#000000"}]});
                }),
                |e| matches!(e, Error::DuplicateVocabularyName { list: VocabularyList::Area, .. }),
            ),
            (
                "area not a slug",
                with(|v| v["vocabulary"] = serde_json::json!({"areas": [{"name": "Core", "color": "#000000"}]})),
                |e| matches!(e, Error::InvalidAreaName(n) if n == "Core"),
            ),
            (
                "short color",
                with(|v| v["vocabulary"] = serde_json::json!({"areas": [{"name": "x", "color": "#fff"}]})),
                |e| matches!(e, Error::InvalidColor(c) if c == "#fff"),
            ),
            (
                "color without hash",
                with(|v| v["vocabulary"] = serde_json::json!({"areas": [{"name": "x", "color": "aabbcc0"}]})),
                |e| matches!(e, Error::InvalidColor(_)),
            ),
            (
                "color not hex",
                with(|v| v["vocabulary"] = serde_json::json!({"areas": [{"name": "x", "color": "#gggggg"}]})),
                |e| matches!(e, Error::InvalidColor(_)),
            ),
            (
                "duplicate level depth",
                with(|v| {
                    v["vocabulary"] =
                        serde_json::json!({"levels": [{"depth": 1, "name": "a"}, {"depth": 1, "name": "b"}]})
                }),
                |e| matches!(e, Error::DuplicateLevelDepth(1)),
            ),
            ("min below one", with(|v| v["conventions"] = serde_json::json!({"min_children": 0})), |e| {
                matches!(e, Error::InvalidChildBounds { min: 0, max: DEFAULT_MAX_CHILDREN })
            }),
            (
                "min above max",
                with(|v| v["conventions"] = serde_json::json!({"min_children": 5, "max_children": 4})),
                |e| matches!(e, Error::InvalidChildBounds { min: 5, max: 4 }),
            ),
            ("bad separator", with(|v| v["conventions"] = serde_json::json!({"ids": {"separator": "."}})), |e| {
                matches!(e, Error::InvalidSeparator('.'))
            }),
            (
                "unknown field",
                with(|v| v["extra"] = 1.into()),
                |e| matches!(e, Error::BadJson { path, .. } if path == MANIFEST_PATH),
            ),
            ("not json", "{".to_owned(), |e| matches!(e, Error::BadJson { .. })),
        ];
        for (name, text, matcher) in cases {
            let err = Manifest::from_json(&text).expect_err(name);
            assert!(matcher(&err), "{name}: got {err:?}");
        }
    }

    #[test]
    fn test_slug_id_table() {
        let dash = IdRules::default();
        let underscore = IdRules { separator: '_' };
        let bad_rules = IdRules { separator: '.' };
        let long_words = "word ".repeat(30);
        let x = |count: usize| "x".repeat(count);
        let (x60, x61) = (x(60), x(61));
        let at_boundary = format!("{} {}", x(51), "y".repeat(9));
        let cut_back = format!("{} {}", x(49), "y".repeat(11));
        let cut_back_underscore = format!("{} {}", x(50), "y".repeat(10));
        let ok = |id: &str| Ok(id.to_owned());
        type SlugCase<'a> = (&'a str, &'a str, &'a str, &'a IdRules, Result<String, Error>);
        let cases: Vec<SlugCase> = vec![
            ("plain", "svc", "Event Router", &dash, ok("svc-event-router")),
            ("punctuation runs", "svc", "  Hello,   World!! ", &dash, ok("svc-hello-world")),
            ("digits kept", "svc", "v2 API", &dash, ok("svc-v2-api")),
            ("unicode becomes separators", "svc", "Café Über", &dash, ok("svc-caf-ber")),
            ("underscore rules", "svc", "a-b c", &underscore, ok("svc_a_b_c")),
            ("empty name", "svc", "", &dash, Err(Error::EmptySlug(String::new()))),
            ("only symbols", "svc", "***", &dash, Err(Error::EmptySlug("***".to_owned()))),
            ("only unicode", "svc", "日本語", &dash, Err(Error::EmptySlug("日本語".to_owned()))),
            ("bad separator", "svc", "x", &bad_rules, Err(Error::InvalidSeparator('.'))),
            ("empty prefix", "", "x", &dash, Err(Error::InvalidId("-x".to_owned()))),
            ("uppercase prefix", "Svc", "x", &dash, Err(Error::InvalidId("Svc".to_owned()))),
            ("prefix containing the separator", "a-b", "c d", &dash, ok("a-b-c-d")),
            ("slug exactly at the budget", "svc", &x60, &dash, ok(&format!("svc-{}", x(60)))),
            ("one over the budget, one word", "svc", &x61, &dash, ok(&format!("svc-{}-47b63f13", x(51)))),
            ("separator right after the kept part", "svc", &at_boundary, &dash, ok(&format!("svc-{}-acb3a9c2", x(51)))),
            ("cut at the last separator that fits", "svc", &cut_back, &dash, ok(&format!("svc-{}-2aef710b", x(49)))),
            ("underscore cut", "svc", &cut_back_underscore, &underscore, ok(&format!("svc_{}_3c0ef2c5", x(50)))),
        ];
        for (name, prefix, input, rules, expected) in cases {
            assert_eq!(slug_id(prefix, input, rules).map(|id| id.as_str().to_owned()), expected, "{name}");
        }

        let long = slug_id("svc", &long_words, &dash).expect("long");
        assert!(long.as_str().len() <= MAX_ID_LEN, "{long}");
        assert!(long.as_str().contains("-word-word-"), "cut at a word boundary: {long}");
        assert_eq!(slug_id("svc", &long_words, &dash), slug_id("svc", &long_words, &dash));
    }

    #[test]
    fn test_slug_id_long_names_sharing_their_start_get_distinct_ids() {
        let dash = IdRules::default();
        let stem = "word ".repeat(20);
        let (a, b) = (slug_id("svc", &format!("{stem}alpha"), &dash), slug_id("svc", &format!("{stem}beta"), &dash));
        let (a, b) = (a.expect("a"), b.expect("b"));
        assert_ne!(a, b);
        assert!(a.as_str().len() <= MAX_ID_LEN && b.as_str().len() <= MAX_ID_LEN, "{a} {b}");
    }

    #[test]
    fn test_from_json_accepts_slashed_dotted_branch_names() {
        let text = with(|v| v["project"]["default_branch"] = "release/v1.2_x-y".into());
        assert!(Manifest::from_json(&text).is_ok());
    }

    fn project(name: &str) -> Project {
        Project { name: name.to_owned(), description: String::new(), default_branch: None }
    }

    #[test]
    fn test_new_rejects_bad_input_directly() {
        let build = |project, vocabulary, conventions| {
            Manifest::new(project, vocabulary, conventions, ExtractSettings::default())
        };
        assert_eq!(build(project(""), Vocabulary::default(), Conventions::default()), Err(Error::EmptyProjectName));
        let bounds = Conventions { min_children: 9, max_children: 8, ..Conventions::default() };
        assert_eq!(
            build(project("p"), Vocabulary::default(), bounds),
            Err(Error::InvalidChildBounds { min: 9, max: 8 })
        );
        let bad_area = Vocabulary {
            areas: vec![AreaDef { name: "x".to_owned(), color: "red".to_owned(), description: String::new() }],
            ..Vocabulary::default()
        };
        assert_eq!(build(project("p"), bad_area, Conventions::default()), Err(Error::InvalidColor("red".to_owned())));
        let manifest = build(project("p"), Vocabulary::default(), Conventions::default()).expect("valid");
        assert_eq!(manifest.project().name, "p");
        assert_eq!(*manifest.format_version(), FORMAT_VERSION_V1);
    }

    #[test]
    fn test_slug_id_overlong_prefix_is_invalid() {
        assert!(matches!(slug_id(&"p".repeat(64), "x", &IdRules::default()), Err(Error::InvalidId(_))));
    }

    #[test]
    fn test_manifest_serializes_back_to_what_it_parsed() {
        let manifest = Manifest::from_json(MINIMAL).expect("valid");
        let again = Manifest::from_json(&serde_json::to_string(&manifest).expect("json")).expect("valid");
        assert_eq!(manifest, again);
    }
}
