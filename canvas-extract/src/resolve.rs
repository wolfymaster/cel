use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::Error;

/// Import resolution settings from `tsconfig.json`. `extends` is not followed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolveConfig {
    /// Repo-relative directory bare specifiers are tried against.
    pub base_url: Option<String>,
    /// Repo-relative directory `paths` targets are relative to: `base_url`, else the tsconfig's
    /// own directory.
    pub paths_base: String,
    /// Alias pattern (at most one `*`) to targets tried in order.
    pub paths: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedReason {
    /// A relative specifier named no file.
    NotFound,
    /// A relative specifier climbed above the repository root.
    OutsideRepo,
    /// A `paths` alias matched but none of its targets exist.
    AliasTargetMissing,
    /// The specifier names a `.d.ts` file, which is not a module of the model.
    DeclarationOnly,
    /// A Go import lies under a module path of the repository but names no package: no such
    /// directory, or one that a different nested `go.mod` owns.
    PackageNotFound,
    /// A Go import names a directory of the repository whose files were all left out of the
    /// extraction (generated, test-only, or without a package clause), so it is not a module.
    PackageSkipped,
    /// A Rust `mod x;` names no file (`x.rs`, `x/mod.rs` or its `#[path]`).
    ModuleFileMissing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    Module(String),
    /// A package outside the repo; deliberately not an error.
    External,
    Unresolved(UnresolvedReason),
}

#[derive(Deserialize)]
struct TsConfig {
    #[serde(rename = "compilerOptions")]
    compiler_options: Option<CompilerOptions>,
}

#[derive(Deserialize)]
struct CompilerOptions {
    #[serde(rename = "baseUrl")]
    base_url: Option<String>,
    paths: Option<BTreeMap<String, Vec<String>>>,
}

impl ResolveConfig {
    /// Parses tsconfig text (comments, trailing commas and a BOM are allowed, as TypeScript does).
    /// `config_dir` is the repo-relative directory holding the file, "" for the root.
    pub fn from_tsconfig(path: &str, text: &str, config_dir: &str) -> Result<Self, Error> {
        let bad = |reason: String| Error::BadTsconfig { path: path.to_string(), reason };
        let json = strip_trailing_commas(&strip_comments(text.trim_start_matches('\u{feff}')));
        let parsed: TsConfig = serde_json::from_str(&json).map_err(|e| bad(e.to_string()))?;
        let Some(options) = parsed.compiler_options else {
            return Ok(Self::default());
        };
        let base_url = options
            .base_url
            .map(|raw| {
                normalize(&join(config_dir, &raw)).ok_or_else(|| bad(format!("baseUrl {raw:?} leaves the repository")))
            })
            .transpose()?;
        let paths = options.paths.unwrap_or_default();
        for (pattern, targets) in &paths {
            if pattern.matches('*').count() > 1 || targets.iter().any(|t| t.matches('*').count() > 1) {
                return Err(bad(format!("paths entry {pattern:?} has more than one '*'")));
            }
        }
        let paths_base = base_url.clone().unwrap_or_else(|| config_dir.to_string());
        Ok(Self { base_url, paths_base, paths })
    }

    /// Resolves `specifier` as written in `from` against every known file, `.d.ts` included.
    pub fn resolve(&self, files: &BTreeSet<String>, from: &str, specifier: &str) -> Resolution {
        if specifier == "." || specifier == ".." || specifier.starts_with("./") || specifier.starts_with("../") {
            let dir = from.rsplit_once('/').map_or("", |(dir, _)| dir);
            return match normalize(&join(dir, specifier)) {
                None => Resolution::Unresolved(UnresolvedReason::OutsideRepo),
                Some(base) => probe(files, &base).map_or(Resolution::Unresolved(UnresolvedReason::NotFound), found),
            };
        }
        if let Some((pattern, captured)) = self.best_alias(specifier) {
            for target in &self.paths[pattern] {
                let substituted = target.replacen('*', captured, 1);
                if let Some(base) = normalize(&join(&self.paths_base, &substituted))
                    && let Some(hit) = probe(files, &base)
                {
                    return found(hit);
                }
            }
            if pattern != "*" {
                return Resolution::Unresolved(UnresolvedReason::AliasTargetMissing);
            }
        }
        if let Some(base_url) = &self.base_url
            && let Some(base) = normalize(&join(base_url, specifier))
            && let Some(hit) = probe(files, &base)
        {
            return found(hit);
        }
        Resolution::External
    }

    /// The longest-prefix matching alias, as TypeScript picks it, and what its `*` captured.
    fn best_alias<'a>(&'a self, specifier: &'a str) -> Option<(&'a str, &'a str)> {
        let mut best: Option<(&str, &str, usize)> = None;
        for pattern in self.paths.keys() {
            let hit = match pattern.split_once('*') {
                None => (pattern == specifier).then_some(("", pattern.len())),
                Some((prefix, suffix)) => {
                    let fits = specifier.len() >= prefix.len() + suffix.len()
                        && specifier.starts_with(prefix)
                        && specifier.ends_with(suffix);
                    fits.then(|| (&specifier[prefix.len()..specifier.len() - suffix.len()], prefix.len()))
                }
            };
            if let Some((captured, weight)) = hit
                && best.is_none_or(|(_, _, w)| weight > w)
            {
                best = Some((pattern, captured, weight));
            }
        }
        best.map(|(pattern, captured, _)| (pattern, captured))
    }
}

fn found(path: String) -> Resolution {
    if path.ends_with(".d.ts") {
        Resolution::Unresolved(UnresolvedReason::DeclarationOnly)
    } else {
        Resolution::Module(path)
    }
}

fn join(dir: &str, rel: &str) -> String {
    if dir.is_empty() { rel.to_string() } else { format!("{dir}/{rel}") }
}

/// Collapses `.` and `..`; `None` when the path climbs above the root.
fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Tries TypeScript's file probing order for `base`: a `.js`-style specifier maps to its source
/// file, then the exact name, then extensions, then a directory index.
fn probe(files: &BTreeSet<String>, base: &str) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(stem) = base.strip_suffix(".js") {
        candidates.push(format!("{stem}.ts"));
        candidates.push(format!("{stem}.tsx"));
    } else if let Some(stem) = base.strip_suffix(".jsx") {
        candidates.push(format!("{stem}.tsx"));
    }
    candidates.push(base.to_string());
    for ext in [".ts", ".tsx", ".d.ts"] {
        candidates.push(format!("{base}{ext}"));
    }
    for index in ["index.ts", "index.tsx"] {
        candidates.push(join(base, index));
    }
    candidates.into_iter().find(|c| files.contains(c))
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                out.extend(chars.next());
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => while chars.next_if(|&n| n != '\n').is_some() {},
            ('/', Some('*')) => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }
    out
}

fn strip_trailing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        if in_string {
            out.push(c);
            if c == '\\' && i < chars.len() {
                out.push(chars[i]);
                i += 1;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == ',' {
            let next = chars[i..].iter().find(|n| !n.is_whitespace());
            if matches!(next, Some('}' | ']')) {
                continue;
            }
        }
        in_string = c == '"';
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modules(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    fn module(path: &str) -> Resolution {
        Resolution::Module(path.to_string())
    }

    #[test]
    fn test_resolve_relative_rules() {
        let files = modules(&[
            "src/app.ts",
            "src/a.ts",
            "src/b.tsx",
            "src/c.d.ts",
            "src/dir/index.ts",
            "src/tsxdir/index.tsx",
            "src/both.ts",
            "src/both/index.ts",
            "src/x.js.ts",
            "lib.ts",
            "index.ts",
        ]);
        let cases = [
            ("./a", module("src/a.ts")),
            ("./a.ts", module("src/a.ts")),
            ("./a.js", module("src/a.ts")),
            ("./b", module("src/b.tsx")),
            ("./b.js", module("src/b.tsx")),
            ("./c", Resolution::Unresolved(UnresolvedReason::DeclarationOnly)),
            ("./c.d.ts", Resolution::Unresolved(UnresolvedReason::DeclarationOnly)),
            ("./dir", module("src/dir/index.ts")),
            ("./dir/", module("src/dir/index.ts")),
            ("./tsxdir", module("src/tsxdir/index.tsx")),
            ("./both", module("src/both.ts")),
            ("../lib", module("lib.ts")),
            ("../../lib", Resolution::Unresolved(UnresolvedReason::OutsideRepo)),
            ("./sub/../a", module("src/a.ts")),
            ("..", module("index.ts")),
            ("./missing", Resolution::Unresolved(UnresolvedReason::NotFound)),
            ("./data.json", Resolution::Unresolved(UnresolvedReason::NotFound)),
            ("react", Resolution::External),
            ("@scope/pkg/deep", Resolution::External),
        ];
        let config = ResolveConfig::default();
        for (specifier, want) in cases {
            assert_eq!(config.resolve(&files, "src/app.ts", specifier), want, "{specifier}");
        }
    }

    #[test]
    fn test_resolve_aliases_and_base_url() {
        let files = modules(&[
            "src/app.ts",
            "src/lib/a.ts",
            "shared/util/b.ts",
            "src/lib/index.ts",
            "src/gen/c.ts",
            "src/utils.ts",
        ]);
        let config = ResolveConfig::from_tsconfig(
            "tsconfig.json",
            r#"{ "compilerOptions": { "baseUrl": "src", "paths": {
                "@lib/*": ["lib/*"],
                "@util/*": ["missing/*", "../shared/util/*"],
                "@exact": ["lib/index"],
                "@gone/*": ["nowhere/*"],
                "@gen/deep/*": ["gen/*"],
                "@gen/*": ["lib/*"]
            } } }"#,
            "",
        )
        .unwrap();
        let cases = [
            ("@lib/a", module("src/lib/a.ts")),
            ("@util/b", module("shared/util/b.ts")),
            ("@exact", module("src/lib/index.ts")),
            ("@gone/x", Resolution::Unresolved(UnresolvedReason::AliasTargetMissing)),
            ("@gen/deep/c", module("src/gen/c.ts")),
            ("@gen/a", module("src/lib/a.ts")),
            ("lib/a", module("src/lib/a.ts")),
            ("utils", module("src/utils.ts")),
            ("react", Resolution::External),
        ];
        for (specifier, want) in cases {
            assert_eq!(config.resolve(&files, "src/app.ts", specifier), want, "{specifier}");
        }
    }

    #[test]
    fn test_resolve_paths_without_base_url_use_config_dir() {
        let files = modules(&["pkg/src/a.ts", "pkg/src/app.ts"]);
        let config = ResolveConfig::from_tsconfig(
            "pkg/tsconfig.json",
            r#"{"compilerOptions":{"paths":{"~/*":["src/*"]}}}"#,
            "pkg",
        )
        .unwrap();
        assert_eq!(config.resolve(&files, "pkg/src/app.ts", "~/a"), module("pkg/src/a.ts"));
        assert_eq!(config.resolve(&files, "pkg/src/app.ts", "a"), Resolution::External);
    }

    #[test]
    fn test_catch_all_alias_falls_through_to_external() {
        let files = modules(&["src/types/react.ts"]);
        let config =
            ResolveConfig::from_tsconfig("tsconfig.json", r#"{"compilerOptions":{"paths":{"*":["src/types/*"]}}}"#, "")
                .unwrap();
        assert_eq!(config.resolve(&files, "src/app.ts", "react"), module("src/types/react.ts"));
        assert_eq!(config.resolve(&files, "src/app.ts", "lodash"), Resolution::External);
    }

    #[test]
    fn test_tsconfig_jsonc_forms() {
        let cases = [
            ("comments", "{\n // line\n \"compilerOptions\": { /* block */ \"baseUrl\": \"src\" }\n}"),
            ("trailing commas", r#"{"compilerOptions":{"baseUrl":"src",},}"#),
            ("bom", "\u{feff}{\"compilerOptions\":{\"baseUrl\":\"src\"}}"),
            (
                "comment markers in strings",
                r#"{"compilerOptions":{"baseUrl":"src","paths":{"a/*":["// not a comment,]"]}}}"#,
            ),
        ];
        for (name, text) in cases {
            let config =
                ResolveConfig::from_tsconfig("tsconfig.json", text, "").unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(config.base_url.as_deref(), Some("src"), "{name}");
        }
        let config =
            ResolveConfig::from_tsconfig("tsconfig.json", r#"{"compilerOptions":{"paths":{"a/*":["// x,]"]}}}"#, "")
                .unwrap();
        assert_eq!(config.paths["a/*"], vec!["// x,]".to_string()]);
    }

    #[test]
    fn test_tsconfig_without_compiler_options_is_empty() {
        assert_eq!(ResolveConfig::from_tsconfig("tsconfig.json", "{}", "").unwrap(), ResolveConfig::default());
    }

    #[test]
    fn test_tsconfig_failures() {
        let cases = [
            ("not json", "nope"),
            ("two stars", r#"{"compilerOptions":{"paths":{"a/*/*":["x"]}}}"#),
            ("two stars in target", r#"{"compilerOptions":{"paths":{"a/*":["*/*"]}}}"#),
            ("base url escapes", r#"{"compilerOptions":{"baseUrl":"../.."}}"#),
            ("wrong type", r#"{"compilerOptions":{"baseUrl":3}}"#),
        ];
        for (name, text) in cases {
            assert!(
                matches!(ResolveConfig::from_tsconfig("tsconfig.json", text, ""), Err(Error::BadTsconfig { .. })),
                "{name}"
            );
        }
    }
}
