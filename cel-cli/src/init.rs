//! `cel init`: scaffolds `.cel/` for a repository from its scanned facts.

use std::collections::{BTreeMap, BTreeSet};

use cel_app::CEL_FETCH_REFSPECS;
use cel_core::{
    Cel, Conventions, EdgeKindDef, ExtractSettings, LevelDef, Manifest, Model, NodeKindDef, Project, Shape, Vocabulary,
    serialize_cel,
};

use crate::error::Error;
use crate::facts::{EXTENSIONS, Language, RepoFacts};
use crate::repo::Repo;
use crate::report::Reporter;

/// The guide's section headings, in order. The text under each is for the project's curators.
const GUIDE_TEMPLATE: &str = "\
# Curation guide

How this repository's architecture is described in `.cel/`. Fill in each section; agents and
humans curating the model read it before they draw anything.

## Terminology

Words this project uses with a specific meaning, and what they mean here.

## What counts as a component

What earns a node: the size, the boundary, the kind of thing worth drawing.

## What to leave out

What stays out of the model: generated code, tests, scripts, glue.

## Naming

How nodes are named, and what their ids look like.

## Invariants

Rules the code must keep, and where each one is written down.

## Decisions

Which decisions deserve a record. Architecture decision records say how the system works and why:
how services communicate, what owns which data, which process a change follows. Before designing,
look up the records that apply (list_adrs, or `cel adr list`) and follow them. Record a decision
when it is made (record_adr, or `cel adr add`) with its reasoning, assumptions and constraints. To
change one, record a new decision that supersedes it; never edit or delete the old one.

## Working with an agent

For non-trivial work, an agent starts a release for the feature, creates its plans, then a
layer, and keeps both current as it goes (plan_start, plan_done, apply_ops), so you can watch the
work take shape live. It links each plan step to the layer node it builds and runs check_rules
before finishing. When it needs an answer from you it blocks that step with a question and waits
for your reply in the plan's chat. A release ships only when all of its plans are complete and
nothing is blocked, and you sign it off.

The project is registered with the cel server: agents connect to the project's own MCP URL,
which `cel projects show` prints.
";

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

fn extension_globs(language: Language) -> Vec<String> {
    EXTENSIONS.iter().filter(|(_, l)| *l == language).map(|(ext, _)| format!("**/*.{ext}")).collect()
}

/// The manifest `init` writes for a repository with these facts.
pub fn default_manifest(facts: &RepoFacts) -> Result<Manifest, Error> {
    let name = facts.package_name.clone().unwrap_or_else(|| facts.name.clone());
    let languages: BTreeSet<Language> = facts.files.languages.keys().copied().collect();
    let extract = ExtractSettings {
        languages: languages.iter().map(|l| l.as_str().to_string()).collect(),
        include: languages.iter().flat_map(|l| extension_globs(*l)).collect(),
        exclude: Vec::new(),
    };
    let vocabulary = Vocabulary {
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
    };
    let project = Project { name, description: String::new(), default_branch: None };
    Ok(Manifest::new(project, vocabulary, Conventions::default(), extract)?)
}

/// Writes `.cel/cel.json` and `.cel/guide.md` to the model store, refusing to touch
/// either when it exists. Returns the repo-relative paths written, sorted. An empty model has no element files,
/// and git does not track empty directories, so no `nodes/` or `edges/` is created.
pub fn init(repo: &Repo, facts: &RepoFacts) -> Result<Vec<String>, Error> {
    let cel = Cel {
        manifest: Some(default_manifest(facts)?),
        guide: Some(GUIDE_TEMPLATE.to_string()),
        model: Model::new(),
        rules: BTreeMap::new(),
    };
    let files = serialize_cel(&cel)?;
    repo.create_cel(&files)?;
    Ok(files.into_keys().collect())
}

const ORIGIN: &str = "origin";
const ORIGIN_FETCH_KEY: &str = "remote.origin.fetch";
/// Exit status of `git config --get-all` for a key that is not set.
const GIT_CONFIG_UNSET_CODE: i32 = 1;

/// Adds each of `cel_app::CEL_FETCH_REFSPECS` to `remote.origin.fetch` unless it is already
/// there, so running it again changes nothing. A repository without an `origin` remote is left alone with a
/// note. Only writes the repository's own config; it never contacts the remote or pushes.
pub fn add_cel_refspecs(repo: &Repo, reporter: &Reporter) -> Result<(), Error> {
    if !repo.git_text(&["remote"])?.lines().any(|name| name == ORIGIN) {
        reporter.note("no origin remote; skipped the fetch refspecs for hidden cel refs");
        return Ok(());
    }
    let present = match repo.git_text(&["config", "--get-all", ORIGIN_FETCH_KEY]) {
        Ok(text) => text,
        Err(Error::Extract(cel_extract::Error::GitFailed { code: Some(GIT_CONFIG_UNSET_CODE), .. })) => String::new(),
        Err(e) => return Err(e),
    };
    for refspec in CEL_FETCH_REFSPECS {
        if present.lines().any(|line| line == refspec) {
            continue;
        }
        repo.git_text(&["config", "--add", ORIGIN_FETCH_KEY, refspec])?;
        reporter.note(&format!("added fetch refspec {refspec} to {ORIGIN}"));
    }
    Ok(())
}
