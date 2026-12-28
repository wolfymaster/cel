//! Architecture rule definitions: the data held in `.cel/rules/<name>.json` and the typed form
//! of an invariant's `check` prop. Nothing here evaluates a rule; engines in other crates do.
//! Every value is valid by construction.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::schema::Id;

/// The only rule file format this build reads and writes.
pub const RULE_FORMAT: u32 = 1;
/// The prefix that makes an invariant's `check` prop name a rule: `rule:<name>`.
pub const CHECK_RULE_PREFIX: &str = "rule:";
/// The `check` text that says nobody verifies the invariant mechanically.
pub const CHECK_MANUAL: &str = "manual";
/// The rule name of the violation reported for an invariant whose `check` names a rule that has
/// no file, or is not a valid reference. Synthetic: no rule file may carry this name.
pub const UNKNOWN_RULE_VIOLATION: &str = "invariant-unknown-rule";
/// The rule name of the violation reported when a clause names a node the checked model lacks, or
/// an owner that is not a service. Synthetic: no rule file may carry this name.
pub const UNKNOWN_NODE_VIOLATION: &str = "rule-unknown-node";
/// Names the rule runner uses for violations it raises itself.
const RESERVED_RULE_NAMES: [&str; 2] = [UNKNOWN_RULE_VIOLATION, UNKNOWN_NODE_VIOLATION];
/// Longest rule name or engine id; a rule name becomes a file name.
const MAX_NAME_LEN: usize = 64;
const NAME_PATTERN: &str = "^[a-z0-9]+(-[a-z0-9]+)*$";

fn is_kebab(raw: &str) -> bool {
    raw.len() <= MAX_NAME_LEN
        && raw
            .split('-')
            .all(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

/// Declares a kebab-case name newtype (lowercase letters and digits joined by single `-`, at most
/// 64 characters) with its parsing, display and schema.
macro_rules! kebab_name {
    ($(#[$doc:meta])* $name:ident, $schema_name:literal, $error:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Fails with the type's `Invalid...` error unless `raw` is kebab-case.
            pub fn new(raw: impl Into<String>) -> Result<Self, Error> {
                let raw = raw.into();
                if is_kebab(&raw) { Ok(Self(raw)) } else { Err(Error::$error(raw)) }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = Error;

            fn try_from(raw: String) -> Result<Self, Error> {
                Self::new(raw)
            }
        }

        impl FromStr for $name {
            type Err = Error;

            fn from_str(raw: &str) -> Result<Self, Error> {
                Self::new(raw)
            }
        }

        impl From<$name> for String {
            fn from(name: $name) -> Self {
                name.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                Cow::Borrowed($schema_name)
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({ "type": "string", "pattern": NAME_PATTERN, "maxLength": MAX_NAME_LEN })
            }
        }
    };
}

kebab_name!(
    /// The name of a rule, which is also the stem of its file under `.cel/rules/`.
    RuleName,
    "RuleName",
    InvalidRuleName
);
kebab_name!(
    /// The name of a rule pack, which is also its directory name.
    PackName,
    "PackName",
    InvalidPackName
);
kebab_name!(
    /// The stable id of the engine that evaluates a rule, such as `predicate`.
    EngineId,
    "EngineId",
    InvalidEngineId
);

/// How strictly a rule binds when no invariant says otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RuleSeverity {
    Must,
    Should,
}

impl fmt::Display for RuleSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RuleSeverity::Must => "must",
            RuleSeverity::Should => "should",
        })
    }
}

impl FromStr for RuleSeverity {
    type Err = Error;

    fn from_str(raw: &str) -> Result<Self, Error> {
        match raw {
            "must" => Ok(RuleSeverity::Must),
            "should" => Ok(RuleSeverity::Should),
            _ => Err(Error::UnknownRuleSeverity(raw.to_owned())),
        }
    }
}

/// One condition on an edge. It holds when every field it sets holds; a clause that sets nothing
/// would hold for every edge, so a rule cannot contain one. An "owner" is the topmost `service`
/// node containing an element (the element itself included); "under" means contained in, or equal
/// to, the named node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Clause {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_owner: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_owner: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_area: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src_under: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_under: Option<Id>,
    /// `true`: both endpoints have an owner and the owners differ. `false`: the negation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_service: Option<bool>,
}

impl Clause {
    fn is_empty(&self) -> bool {
        *self == Clause::default()
    }
}

/// What a rule checks, tagged by `kind` in the file. The parameterless kinds are empty struct
/// variants because serde only rejects unknown fields on those.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RuleSpec {
    /// Flags an edge when some `when` clause holds and no `unless` clause does.
    EdgeFilter {
        when: Vec<Clause>,
        #[serde(default)]
        unless: Vec<Clause>,
    },
    /// Flags a `service` node without an `area:` tag.
    ServiceHasArea {},
    /// Flags `writes` edges into a store that services other than the writer's also write.
    SingleWriter {},
    /// Flags a node with more children than `conventions.max_children`.
    MaxChildren {},
    /// Flags a node that is its own ancestor.
    ContainmentAcyclic {},
    /// Flags a service that depends on itself through `depends` edges lifted to services.
    ServiceDependsAcyclic {},
    /// Flags an import in a source file matching a `paths` glob whose specifier, as written,
    /// matches a `specifiers` glob. Engine: `imports`.
    ForbidImports { paths: Vec<String>, specifiers: Vec<String> },
    /// Flags an import of a project file matching an `into` glob from a file matching a `from`
    /// glob. Engine: `imports`.
    ForbidCrossImports { from: Vec<String>, into: Vec<String> },
    /// Flags a string literal matching a `patterns` glob in a file that matches no `allowed_in`
    /// glob. Engine: `imports`.
    ForbidStringLiterals { patterns: Vec<String>, allowed_in: Vec<String> },
}

impl RuleSpec {
    /// Whether the spec is about source files, not only the model.
    pub fn reads_source(&self) -> bool {
        !self.required_globs().is_empty()
    }

    /// The glob lists the spec requires to be non-empty; empty for a spec without globs.
    fn required_globs(&self) -> Vec<&Vec<String>> {
        match self {
            RuleSpec::ForbidImports { paths, specifiers } => vec![paths, specifiers],
            RuleSpec::ForbidCrossImports { from, into } => vec![from, into],
            RuleSpec::ForbidStringLiterals { patterns, .. } => vec![patterns],
            _ => Vec::new(),
        }
    }
}

/// The file shape of a rule; the published schema is this shape under the name `RuleDef`.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "RuleDef")]
struct RuleDefFields {
    format: u32,
    name: RuleName,
    engine: EngineId,
    severity: RuleSeverity,
    message: String,
    spec: RuleSpec,
    /// The one codebase whose files the rule reads; absent means each codebase on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codebase: Option<String>,
}

/// A rule to add, or to put in the place of the one with its name.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewRule {
    /// Lowercase words joined by hyphens, e.g. `only-api-reads-orders`.
    pub name: RuleName,
    /// `must` for what may never happen, `should` for what needs a good reason. A decision or
    /// invariant that names the rule in its `check` decides instead, when it has a severity.
    pub severity: RuleSeverity,
    /// What is wrong when the rule flags something, e.g. `orders are read past the API`.
    pub message: String,
    pub spec: RuleSpec,
    /// Only for the kinds that read source files: the one codebase to read. Leave it out to check
    /// each codebase.
    #[serde(default)]
    pub codebase: Option<String>,
}

/// A validated rule definition. The fields are private so no value exists without passing
/// `RuleDef::new`; read them through the accessors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RuleDefFields", into = "RuleDefFields")]
#[schemars(with = "RuleDefFields")]
pub struct RuleDef {
    name: RuleName,
    engine: EngineId,
    severity: RuleSeverity,
    message: String,
    spec: RuleSpec,
    codebase: Option<String>,
}

impl TryFrom<RuleDefFields> for RuleDef {
    type Error = Error;

    fn try_from(raw: RuleDefFields) -> Result<Self, Error> {
        if raw.format != RULE_FORMAT {
            return Err(Error::UnsupportedRuleFormat(raw.format));
        }
        RuleDef::new(raw.name, raw.engine, raw.severity, raw.message, raw.spec)?.with_codebase(raw.codebase)
    }
}

impl From<RuleDef> for RuleDefFields {
    fn from(rule: RuleDef) -> Self {
        Self {
            format: RULE_FORMAT,
            name: rule.name,
            engine: rule.engine,
            severity: rule.severity,
            message: rule.message,
            spec: rule.spec,
            codebase: rule.codebase,
        }
    }
}

impl RuleDef {
    /// Fails with `ReservedRuleName` for a name the rule runner uses for its own violations,
    /// `EmptyRuleMessage` for a blank message, `EmptyRuleWhen` for an edge filter with
    /// no `when` clause (it would flag nothing), `EmptyRuleClause` for a clause that sets no
    /// field (it would match every edge), and `EmptyRuleGlobs` for a file-graph rule with a
    /// required glob list that is empty or holds a blank glob.
    pub fn new(
        name: RuleName,
        engine: EngineId,
        severity: RuleSeverity,
        message: String,
        spec: RuleSpec,
    ) -> Result<Self, Error> {
        if RESERVED_RULE_NAMES.contains(&name.as_str()) {
            return Err(Error::ReservedRuleName(name));
        }
        if message.trim().is_empty() {
            return Err(Error::EmptyRuleMessage(name));
        }
        if spec.required_globs().iter().any(|globs| globs.is_empty() || globs.iter().any(|g| g.trim().is_empty())) {
            return Err(Error::EmptyRuleGlobs(name));
        }
        if let RuleSpec::EdgeFilter { when, unless } = &spec {
            if when.is_empty() {
                return Err(Error::EmptyRuleWhen(name));
            }
            if when.iter().chain(unless).any(Clause::is_empty) {
                return Err(Error::EmptyRuleClause(name));
            }
        }
        Ok(Self { name, engine, severity, message, spec, codebase: None })
    }

    /// Limits a rule that reads source files to one codebase. Fails with `RuleCodebaseUnused` for a
    /// rule about the model, which has no files to limit.
    pub fn with_codebase(mut self, codebase: Option<String>) -> Result<Self, Error> {
        if codebase.is_some() && !self.spec.reads_source() {
            return Err(Error::RuleCodebaseUnused(self.name));
        }
        self.codebase = codebase;
        Ok(self)
    }

    /// Parses and validates a rule file. `path` only labels errors.
    pub fn from_json(path: &str, text: &str) -> Result<Self, Error> {
        let fields: RuleDefFields =
            serde_json::from_str(text).map_err(|e| Error::BadJson { path: path.to_owned(), reason: e.to_string() })?;
        RuleDef::try_from(fields)
    }

    pub fn name(&self) -> &RuleName {
        &self.name
    }

    pub fn engine(&self) -> &EngineId {
        &self.engine
    }

    /// The severity used when no invariant references the rule.
    pub fn severity(&self) -> RuleSeverity {
        self.severity
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// Whether the rule looks at source files, not only at the model.
    pub fn reads_source(&self) -> bool {
        self.spec.reads_source()
    }

    pub fn codebase(&self) -> Option<&str> {
        self.codebase.as_deref()
    }

    pub fn spec(&self) -> &RuleSpec {
        &self.spec
    }
}

/// An invariant's `check` prop, parsed once at the edge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    /// Nobody verifies the invariant mechanically.
    Manual,
    /// Free text saying how it is verified; not checked.
    Described(String),
    /// A rule under `.cel/rules/` verifies it.
    Rule(RuleName),
}

impl FromStr for Check {
    type Err = Error;

    /// `rule:<name>` is a rule reference and fails with `InvalidRuleName` when `<name>` is not a
    /// rule name; `manual` (after trimming) is `Manual`; any other text is `Described`.
    fn from_str(raw: &str) -> Result<Self, Error> {
        if let Some(name) = raw.trim().strip_prefix(CHECK_RULE_PREFIX) {
            return RuleName::new(name).map(Check::Rule);
        }
        if raw.trim() == CHECK_MANUAL {
            return Ok(Check::Manual);
        }
        Ok(Check::Described(raw.to_owned()))
    }
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Check::Manual => f.write_str(CHECK_MANUAL),
            Check::Described(text) => f.write_str(text),
            Check::Rule(name) => write!(f, "{CHECK_RULE_PREFIX}{name}"),
        }
    }
}
