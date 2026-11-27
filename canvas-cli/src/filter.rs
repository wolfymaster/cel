//! The manifest's `extract.include` / `extract.exclude` globs, applied to repo-relative paths.

use globset::{GlobMatcher, GlobSet, GlobSetBuilder};

use crate::error::Error;

/// A path is kept when it matches an include glob (or no include globs are set) and no exclude
/// glob. `*` does not cross `/`; `**` does.
#[derive(Clone, Debug)]
pub struct PathFilter {
    include: Option<GlobSet>,
    exclude: GlobSet,
}

impl PathFilter {
    /// Fails with `BadGlob` naming the first pattern that does not compile.
    pub fn new(include: &[String], exclude: &[String]) -> Result<Self, Error> {
        let include = if include.is_empty() { None } else { Some(compile(include)?) };
        Ok(Self { include, exclude: compile(exclude)? })
    }

    /// Keeps everything.
    pub fn allow_all() -> Self {
        Self { include: None, exclude: GlobSet::empty() }
    }

    pub fn allows(&self, path: &str) -> bool {
        self.includes(path) && !self.excludes(path)
    }

    pub fn includes(&self, path: &str) -> bool {
        self.include.as_ref().is_none_or(|set| set.is_match(path))
    }

    pub fn excludes(&self, path: &str) -> bool {
        self.exclude.is_match(path)
    }
}

/// Characters that make a path a glob pattern rather than a file name.
pub const GLOB_CHARS: [char; 4] = ['*', '?', '[', '{'];

pub fn has_glob_chars(path: &str) -> bool {
    path.contains(GLOB_CHARS)
}

/// The one glob dialect of this crate, matching canvas-extract's code ref globs: `*` and `?`
/// stay inside one path segment, `**` crosses segments.
pub fn compile_glob(pattern: &str) -> Result<GlobMatcher, Error> {
    globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|e| Error::BadGlob { pattern: pattern.to_string(), reason: e.kind().to_string() })
}

fn compile(patterns: &[String]) -> Result<GlobSet, Error> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| Error::BadGlob { pattern: pattern.clone(), reason: e.kind().to_string() })?;
        builder.add(glob);
    }
    builder.build().map_err(|e| Error::BadGlob { pattern: patterns.join(","), reason: e.kind().to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_filter_allows_table() {
        let cases = [
            ("no globs keeps all", &[][..], &[][..], "src/a.ts", true),
            ("include match", &["src/**"][..], &[][..], "src/a/b.ts", true),
            ("include miss", &["src/**"][..], &[][..], "lib/a.ts", false),
            ("exclude wins", &["src/**"][..], &["**/*.test.ts"][..], "src/a.test.ts", false),
            ("star stays in a directory", &["*.ts"][..], &[][..], "src/a.ts", false),
            ("exclude only", &[][..], &["vendor/**"][..], "vendor/x.go", false),
        ];
        for (name, include, exclude, path, want) in cases {
            let filter = PathFilter::new(&strings(include), &strings(exclude)).unwrap();
            assert_eq!(filter.allows(path), want, "{name}");
        }
    }

    #[test]
    fn test_compile_glob_star_stays_in_one_segment() {
        let star = compile_glob("src/*.ts").unwrap();
        let deep = compile_glob("src/**/*.ts").unwrap();
        for (path, star_matches, deep_matches) in [
            ("src/a.ts", true, true),
            ("src/nested/a.ts", false, true),
            ("src/nested/deeper/a.ts", false, true),
            ("other/a.ts", false, false),
        ] {
            assert_eq!(star.is_match(path), star_matches, "{path}");
            assert_eq!(deep.is_match(path), deep_matches, "{path}");
        }
        assert!(matches!(compile_glob("src/[a"), Err(Error::BadGlob { .. })));
    }

    #[test]
    fn test_filter_rejects_bad_glob() {
        assert!(matches!(PathFilter::new(&strings(&["src/[a"]), &[]), Err(Error::BadGlob { .. })));
    }
}
