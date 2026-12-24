# The `.cel/` format, versions 1 and 2

A repository describes its architecture in a `.cel/` directory: a model of nodes, edges and
statecharts, plus a manifest that fixes the project's vocabulary and conventions, and a guide for
whoever curates the model. Everything is text, one element per file, so diffs and merges stay
small. `cel-core` reads and writes it (`deserialize_cel`, `serialize_cel`).

## Layout

```
.cel/
  cel.json              the manifest
  guide.md              the curation guide, plain Markdown
  nodes/<id>.json       one node per file
  edges/<id>.json       one edge per file
  machines/<node-id>.json   the statechart of a node of kind "statechart"
  rules/<name>.json     one architecture rule per file (optional)
```

Those are the only paths. Anything else under `.cel/` (a stray file, a symlink, a plan or
scratch notes) is rejected with `UnexpectedPath`, so keep plans and scratch files elsewhere. The
loader works on a map of repo-relative path to text and never touches the file system; callers
that read a directory must refuse symlinks before building that map.

## Where the files live

The `.cel/` file set is the stored model wherever it is kept. The project's own `.cel/`, a
hidden ref of its repository, a sidecar repository and a local directory all hold exactly these
files, with these names, in canonical form, and the same loader reads every one of them: the format
does not change with the store. A stored model is read as untrusted input, so the loader's rules
above (only these paths, no symlinks) apply to every store, together with limits on the number of
files, their total size and their depth.

A store other than the project's own `.cel/` adds a little metadata beside the files, never
inside them: a lineage, a serial and the project commit the model describes. In a git-held store it
is written as trailers in the commit message of each version of the model:

```
Cel-Lineage: <32 lowercase hex digits>
Cel-Serial: <n>
Cel-Describes: <project commit id>
Cel-Project: <project identity>
```

Where stores live, how they are chosen and how a shared model is pulled and pushed is in
[stores.md](stores.md).

## Canonical JSON

Every JSON file is written with keys sorted, 2-space indent and one trailing newline
(`canonical`). Loading a canonical file and writing it back is byte-identical. `guide.md` is
stored and written back verbatim.

## The manifest: `cel.json`

Unknown fields are rejected everywhere. A manifest that fails any rule below never becomes a
`Manifest` value (its fields are private; read them through `project()`, `vocabulary()`, `conventions()`, `extract()` and `format_version()`); `Manifest::from_json` returns the specific error.

| Field | Type | Default | Rule |
| --- | --- | --- | --- |
| `format_version` | integer | required | `2` when the manifest lists `codebases`, else `1` |
| `project.name` | string | required | not empty |
| `project.description` | string | `""` | |
| `project.default_branch` | string | absent | when present: only `A-Z a-z 0-9 . _ / -`, no `..`, no leading `-` or `/`, no trailing `/`, no `.lock` suffix |
| `vocabulary.node_kinds[]` | `{name, shape, description}` | `[]` | names non-empty and unique |
| `vocabulary.node_kinds[].shape` | `box`, `rounded`, `pill`, `cylinder`, `pipe`, `hexagon` | `box` | renderer outline |
| `vocabulary.edge_kinds[]` | `{name, description}` | `[]` | names non-empty and unique (after trimming) |
| `vocabulary.areas[]` | `{name, color, description}` | `[]` | names non-empty, unique (after trimming), only lowercase letters, digits and `-`; color is `#rrggbb` |
| `vocabulary.levels[]` | `{depth, name}` | `[]` | depths unique, names not empty |
| `conventions.min_children` | integer | `3` | `1 <= min <= max` |
| `conventions.max_children` | integer | `8` | |
| `conventions.ids.separator` | one character | `-` | `-` or `_` |
| `extract.languages` | strings | `[]` | |
| `extract.include`, `extract.exclude` | glob strings | `[]` | syntax is checked by the extractor, not here |
| `codebases[]` | `{name, repo, default_branch, folder, description}` | `[]` | the repositories the model points into; see Codebases |
| `rule_packs[]` | `{name, version}` | `[]` | each pins one rule pack (see Rule packs); names unique; versions are `MAJOR.MINOR.PATCH` and match exactly |

A node tagged `area:<name>` belongs to a declared area, and to at most one. A node tagged `level:<depth>` sits at a
declared level; the depth is written in plain decimal (`level:3`, not `level:03`).

## Codebases

A project can span several repositories. The manifest lists each as a codebase, and references say
which one they mean:

```json
"format_version": 2,
"codebases": [
  { "name": "backend", "repo": "https://github.com/acme/shop-api" },
  { "name": "frontend", "repo": "https://github.com/acme/shop", "folder": "web" }
]
```

- `name`: lowercase letters, digits and `-`; unique.
- `repo`: an `https://`, `git://` or `ssh://` URL or `user@host:path`, without credentials.
- `default_branch`: the branch the model describes. Absent means the repository's own default.
- `folder`: the folder that holds the codebase. Paths in references start there, so they stay the
  same when the folder moves to a repository of its own. Two codebases may share a repository when
  their folders differ. It may not contain `*`, `?`, `[` or `{`, which references use for patterns.

Where each one is checked out and which credentials reach it differ per machine and are not part of
the format.

A code reference and a plan reference name their codebase in `codebase`; an invariant names the one
its `source` is in with the prop `source_codebase`; a rule that reads source files can be limited to
one with `codebase`. The name is required once there are several, and may be left out when there is
one. `check` reports a name that is not listed and one that is missing.

Codebases in several repositories need a model kept outside all of them; see
[stores.md](stores.md).

A project that does not list codebases stays on version 1 and its files do not change. A build that
knows only version 1 refuses version 2 with `UnsupportedFormatVersion`.

`cel codebases add NAME --url URL` turns a project of one repository into one of several. It lists the
project's own repository as the first codebase (`--current` names it), writes that name into every
reference that names none, in the models of all branches, the layers and the plans, and backs all of
them up first under the git directory in `cel/backups/`. A run that was cut short is finished by
running it again. `cel codebases list` shows the list. It changes the plans of the repository it runs
in only; plans kept by a server elsewhere are not reached. With the model in the project's own `.cel/`
only the checked-out branch changes, so other branches differ in every reference until they merge it.

A server keeps a clone of each (see [live-page.md](live-page.md#codebases)). The command line reads
the codebases in the repository it runs in, found by its `origin`:

- `cel check` resolves code references into those and runs the rules that read source files on them.
  It names the codebases it did not check in a `code-refs-unchecked` warning; run it in each
  repository to cover them all.
- `cel sync` follows moves in those, also from one codebase of the repository to another.
- `cel impact` compares one, chosen with `--codebase` when the repository holds several.
- `cel curate` and `cel invariants import` work in a repository that is, as a whole, one of the
  codebases, and name it in every reference they write. They refuse a repository that holds a
  codebase in a folder. `cel curate` also refuses a unit whose ids are used by another codebase.

The server refuses an edit to a layer or plan whose references name a codebase that is not listed,
or name none when there are several.

The `extract` globs match paths of the repository, not of a codebase's folder.

## Nodes

`nodes/<id>.json` holds `id`, `kind`, `name`, `parent_id`, `tags`, `contract`, `code_refs` and two
optional fields:

- `notes`: Markdown design rationale. Omitted from the file when empty.
- `props`: string-to-string map of kind-specific attributes. Omitted when empty.

Because both are omitted when empty, files written before they existed load unchanged and write
back byte-identical. In ops, `NodePatch` carries `notes` and `props`; a present `props` replaces
the whole map. Edges hold `id`, `from`, `to`, `kind` and `label`. A machine file holds a
`root` state; only a node of kind `statechart` can own one.

A file's id must match its name, edges need both endpoints, parents must exist and must not form a
cycle. Ids that differ only by case are rejected because they would share a file on
case-insensitive file systems.

## Code references

A node's `code_refs` anchor it in the code. Each entry is `{path, symbol}`, with a `codebase` when the project lists several.

- `path` is relative to the repository, or to the folder of its codebase: no absolute paths and no `..`.
- An empty `symbol` means the path alone.
- `cel check` resolves references at `HEAD`:

| `path` is | It resolves when | The symbol, when not empty |
| --- | --- | --- |
| a file | it is a regular blob | for a source file of a registered language (TypeScript, Go or Rust), an extracted exported symbol (when it is defined in another file of the same Go package, or in the only other module with that name, the failure names where; a file the extractor skipped is searched as text); otherwise the symbol text occurs in the file (in a Markdown file, a heading) |
| a directory | it is a tree | an extracted symbol of a source module under it, or text that occurs in a regular file under it |
| a glob | it matches at least one file (`*` does not cross `/`, `**` does) | not checked |

Extraction is per language: TypeScript (`.ts`, `.tsx`), Go and Rust, described below. `cel check` extracts the whole tree at `HEAD`, so Go packages and Rust crates are seen whole. Where a language's
module is a directory rather than a file, a ref to any file in it resolves as that module. `.d.ts` files are not extracted, so a symbol in one resolves only as text. An invariant's
`source` prop uses the same idea in the form `file#heading`.

Go is extracted per package: the module is the directory of the `.go` files, named by its path from the
repository root (`.` for the root package). Exported names (an upper-case first letter) of functions, types,
constants and variables are symbols, and methods are named `Type.Method`. Each symbol keeps the file that
declares it. An import becomes an edge when it names a package of the repository, found through the `module`
line of every `go.mod` (the nearest enclosing `go.mod` owns a directory); an import below a module path that
matches no package, or only files that were left out, is reported as unresolved, and everything else (standard
library, third-party) is external. Test files, generated files (`// Code generated ... DO NOT EDIT.` in the header),
paths the Go tool ignores (`vendor`, `testdata`, and names starting with `_` or `.`), files without a package line
and files whose package name differs from the rest of their directory are left out and listed as skipped. A name
declared twice in one package keeps the first file and is listed under `duplicates`. Build constraints and `replace` directives are not evaluated.

Rust is extracted per file: the module is the `.rs` file, named by its path from the repository root. Each
`Cargo.toml` with a package defines a crate (named as other crates write it: hyphens become underscores, or the
`[lib]` name). Its library root and its binary, test, example and bench roots (the conventional ones, unless the
package turns them off, plus every declared target) start the module tree, which follows every `mod x;` to `x.rs`,
`x/mod.rs` or its `#[path]` file. A `mod x;` that names no file is reported as unresolved. A `.rs` file no root
reaches, a build script (`build.rs`, or the file named by the package's `build` setting), and anything under the
`target` directory beside a `Cargo.toml` are listed as skipped. Public items (`pub`, not `pub(crate)`, `pub(super)`,
`pub(self)` or `pub(in ..)`) are symbols: functions, structs, unions, enums, traits, type aliases, constants,
statics, the functions and statics of `extern` blocks, `pub mod` blocks and `#[macro_export]` macros (named
`name!`). Items inside a `pub mod` block are named `module::item`, and the `pub` functions, constants and types of
a plain `impl Type` block are named `Type::name`. Trait impls, `pub use` re-exports and items inside non-`pub`
modules are not listed as symbols, and a function that shares its name with a type or module of the same file gets
`()` added to its name; a symbol whose name carries `()` or `!` is also found by its plain name. A `mod`, `use` or `extern crate` becomes an edge between files when its path leads to a
module of the repository. A path can start with `crate::`, `self::`, `super::`, a child module, a name the module
imports (so a `pub use` of a module makes it reachable under the new name), or the name of a dependency that is
another crate of the repository: dependencies are read from `[dependencies]` and target-specific tables, plus
`[dev-dependencies]` for tests, examples and benches, including renamed packages and `workspace = true` entries. A
crate that is not a declared dependency counts as external, as do the standard library and third-party crates. The
rest of a path names items of the last module reached. A path through a lowercase name that is no module (and that
no `use` or glob import supplies) is reported as unresolved. `#[cfg]` conditions are not evaluated (of two
alternatives for one name the first is kept), items produced by macros (other than `macro_rules!` definitions) and
files pulled in by `include!` are not seen, and `use` lines inside function bodies are not followed.

## Invariants

A node of kind `invariant` records a rule the code must keep:

| Prop | Meaning |
| --- | --- |
| `severity` | `must` or `should` |
| `source` | where the rule is written down, as `file#heading` |
| `check` | how the rule is verified: `manual`, `rule:<name>` to link a rule file (see Rules), or a short description; only `rule:<name>` is checked |

An invariant has a `constrains` edge from the invariant to each thing it governs.

## Decision records

A node of kind `adr` is an architecture decision record: a long-term decision about how the system
works, when it was made and why. It is a guideline to follow, not a description of the current
state. The kind and its edge kinds are built in, so the vocabulary need not declare them. The
node's `name` is the title, `contract` the decision and `notes` the reasoning.

| Prop | Meaning |
| --- | --- |
| `status` | `proposed`, `accepted` or `rejected` |
| `decided` | the UTC day the record was made, `YYYY-MM-DD` |
| `severity`, `check` | as for an invariant |
| `considerations` | the alternatives that were weighed, and why each lost |
| `assumptions` | what was taken to be true |
| `constraints` | the limits the decision had to respect |

| Edge | Meaning |
| --- | --- |
| `constrains` | from the record to a node it governs, and everything inside that node; a record with none governs the whole system |
| `supersedes` | from the newer record to the one it replaces |
| `relates` | to a record worth reading together with this one |

A record is **superseded** once an accepted record supersedes it. That is derived from the edge and
never written down, and the older record is not edited: it stays as history, and only the latest
accepted record in the chain binds. A proposed record supersedes nothing until it is accepted. A
missing or misspelled `status` counts as `accepted`, so a typo does not switch a decision off;
`cel check` reports it.

## Rules

A rule is an architecture check that a program can run: "only the database service touches a
store", "no two services call each other directly". Each rule is one file, `rules/<name>.json`.
The file name must be the rule's name, which is lowercase letters and digits joined by single
hyphens (at most 64 characters). A model without a `rules/` folder is fine, and older tools that
do not know the folder reject a directory that has one.

| Field | Meaning |
| --- | --- |
| `format` | always `1` |
| `name` | the rule's name; must match the file name |
| `engine` | which engine evaluates it; `predicate` is the built-in one |
| `severity` | `must` or `should`; used when no invariant links to the rule |
| `message` | what a violation says; not empty |
| `spec` | what the rule checks, chosen by its `kind` |
| `codebase` | optional, only for the three kinds that read source files: the one codebase to read. Without it each codebase is checked on its own |

Unknown fields anywhere in the file are rejected.

Spec kinds:

| `kind` | Flags |
| --- | --- |
| `edge-filter` | an edge when some clause in `when` holds and no clause in `unless` does. `when` needs at least one clause; `unless` may be empty |
| `service-has-area` | a `service` node with no `area:` tag |
| `single-writer` | `writes` edges into a store that a different service also writes |
| `max-children` | a node with more children than `conventions.max_children` |
| `containment-acyclic` | a node that is its own ancestor |
| `service-depends-acyclic` | a service that depends on itself through `depends` edges between services |
| `forbid-imports` | an import in a source file matching a `paths` glob whose specifier, as written, matches a `specifiers` glob |
| `forbid-cross-imports` | an import of a project file matching an `into` glob from a file matching a `from` glob |
| `forbid-string-literals` | a string literal matching a `patterns` glob in a file that matches no `allowed_in` glob |

The last three read source files, not the model, so their rules name `imports` as their engine. They
read TypeScript (`.ts`, `.tsx`; `node_modules` skipped) only, and only `cel check --rules` runs them:
a check of stored layers that has no source tree reports nothing for them. Globs use `globset`
syntax, where `*` also crosses `/`, so `@nestjs/*` covers `@nestjs/core/testing`. Every glob list
must hold at least one glob (`allowed_in` may be empty). In a project that lists codebases, globs
match paths as references write them, from the codebase's folder, and a violation starts with the
codebase's name. Imports are followed within one codebase only, so a rule between two of them is an
`edge-filter` over the connections in the model, for example `src_under` and `dst_under`.

A clause in an edge filter holds when every field it sets holds, and it must set at least one:

| Field | Holds when |
| --- | --- |
| `edge_kind` | the edge has this kind |
| `src_owner`, `dst_owner` | the outermost service containing the edge's start (or end) is this one. The value is a node id |
| `dst_kind` | the end node has this kind |
| `dst_area` | the end node has the tag `area:<value>` |
| `src_under`, `dst_under` | the start (or end) is the named node or inside it. The value is a node id |
| `cross_service` | `true`: both ends are inside a service and the services differ; `false`: the opposite |

An element's owner is the outermost `service` node containing it, the element included, so for
nested services the outer one owns everything inside. The node ids a clause names must exist in
the model being checked, and an owner must be a `service`: otherwise the rule reports a
`rule-unknown-node` violation (severity `must`, no element), once per invariant linked to the
rule, instead of silently never matching. A rule cannot itself be named `rule-unknown-node` or
`invariant-unknown-rule`; those names are reserved for violations the rule runner raises.

To link an invariant to a rule, set its `check` prop to `rule:<name>`. Each violation of that rule
is then reported against the invariant, with the invariant's `severity`; if the invariant has no
usable `severity`, the rule's own is used. A rule no invariant links to reports with its own
severity and no invariant. A `check` of `rule:<name>` with no matching rule file, or with a name
that is not a valid rule name, is reported as an `invariant-unknown-rule` violation (severity
`must`) on the invariant. Both kinds of unresolved reference are reported on every run, even when
only some rules are selected.

An accepted decision record links to a rule in the same way, and the violation names it in `adr_id`
instead of `invariant_id`. A proposed or rejected record links to nothing, so its rule runs as if
unlinked. A rule that only superseded records link to does not run at all: the decision it checked
no longer holds.

### Rule packs

A rule pack is a named, versioned set of rule files that several projects share. A pack is a
directory holding `pack.json` and `rules/<name>.json`:

| Field | Meaning |
| --- | --- |
| `format` | always `1` |
| `name` | the pack's name, spelled like a rule name |
| `version` | `MAJOR.MINOR.PATCH` |
| `rules` | the names of the rule files the pack ships; at least one, none twice |

A model uses a pack by pinning it in `cel.json` under `rule_packs` with the pack's name and exact
version. `cel check --rules` looks for each pinned pack in its packs directory (`rule-packs/` by
default, `--packs-dir` picks another) and fails when a pack is missing or its version is not the
pinned one, so changing a pack is always a visible edit to the model. Rules from a pack run like
rules in `rules/`.

When layers are merged, `cel_core::merge` only composes them. Run the rules on the merged model
as well (`cel_rules::merge_checked`): two layers that are each clean can break a rule together,
and the violations that are not already in the base model are the ones the merge introduced. A
violation counts as already there when the base has one for the same rule and the same flagged
elements, whichever invariant reports it and however it is worded. So linking an invariant to a
rule whose violations already exist does not make them new.

## Check rules

`check(&Manifest, &Model)` returns findings sorted by subject, rule and message. It is advice; it
never rejects a model.

| Rule | Severity | Fires when |
| --- | --- | --- |
| `unknown-node-kind` | error | a node's kind is not in `vocabulary.node_kinds` (`statechart` is not special) |
| `unknown-edge-kind` | error | an edge's kind is not in `vocabulary.edge_kinds` |
| `unknown-area` | error | a tag `area:<x>` names an undeclared area |
| `unknown-level` | error | a tag `level:<n>` is not a declared depth in plain decimal |
| `multiple-areas` | error | a node carries two different `area:` tags (repeating one tag is harmless) |
| `container-too-small` | error | a node with children has fewer than `min_children` |
| `container-too-large` | error | a node has more than `max_children` children |
| `orphan` | warning | a node has no parent, no children and no edges |
| `invariant-missing-source` | error | an invariant lacks a non-empty `source` prop |
| `invariant-bad-severity` | error | `severity` is present and not `must` or `should` |
| `invariant-bad-severity` | warning | `severity` is missing; only a warning because severity can be filled in later, while a source cannot be inferred |
| `unknown-codebase` | error | a code reference, an invariant's `source_codebase` or a rule names a codebase the manifest does not list |
| `missing-codebase` | error | the project lists several codebases, and a code reference or an invariant's source names none |
| `invariant-unconstrained` | error | an invariant has no outgoing `constrains` edge |
| `constrains-from-non-invariant` | error | a `constrains` edge starts at a node that is neither an invariant nor a decision record |
| `adr-incomplete` | error | a decision record has no decision, reasoning, `severity` or valid `decided` day |
| `adr-bad-status` | error | a decision record's `status` is missing or not `proposed`, `accepted` or `rejected` |
| `adr-bad-link` | error | a `supersedes` or `relates` edge does not join two decision records (a project that declares the kind may use it between its other nodes) |
| `adr-supersedes-cycle` | error | a decision record supersedes itself through others |

Rule and severity names are kebab-case on every surface: `Rule` and `Severity` implement `Display` and serialize as the same text, `Rule` also implements `FromStr`, and a finding's subject serializes as `node:<id>` or `edge:<id>`.

## Ids

An id names a file, so it is path-safe: ASCII letters, digits, `_` and `-`, starting with a
letter or digit, at most 64 characters, and not a Windows reserved stem (`con`, `nul`, `com1`...).

`slug_id(prefix, name, rules)` builds an id deterministically: it lowercases ASCII letters,
collapses every run of other characters (spaces, punctuation, non-ASCII text) into the
separator, trims the ends and joins `prefix`, the separator and the slug. The prefix must already be lowercase and may contain the separator. A slug that would pass
64 characters is cut at the last separator that fits (or mid-word when the first word alone is
too long) and ends in the separator and 8 hex digits: the top 32 bits of the XXH3-64 of the whole
slug, so two long names that share their first words still get different ids. A slug that fits
is used as is. `slug_id("svc", "Café Über", ..)` is `svc-caf-ber`. A name with no ASCII letters or
digits fails with `EmptySlug`; an uppercase or otherwise invalid prefix fails with `InvalidId`.

## Legacy v0

A directory without `cel.json` is a v0 directory. It loads, with `Warning::LegacyV0`, a
`manifest` of `None`, and writes back byte-identical. `deserialize` (model only) accepts v0 and v1
directories alike and still validates the manifest when there is one.

## Schemas

`format_schemas()` returns JSON Schemas derived from the Rust types under the keys `manifest`,
`node`, `edge`, `machine`, `rule` and `ops` (an array of ops). They describe structure only; the loader
and `check` enforce the rules above.
