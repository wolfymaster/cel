use std::fs;
use std::path::Path;

use crate::error::Error;
use crate::extraction::Snapshot;
use crate::language::{GIT_DIR, LanguageSpec};

const BOM: &str = "\u{feff}";

/// A file left out of the snapshot, with the reason, so one bad file never loses the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotRead {
    pub snapshot: Snapshot,
    pub skipped: Vec<SkippedFile>,
}

/// The ingestion step for source text: drops a UTF-8 BOM and turns CRLF and lone CR line endings
/// into LF, so the same code hashes the same on every platform.
pub fn normalize_source(text: &str) -> String {
    text.strip_prefix(BOM).unwrap_or(text).replace("\r\n", "\n").replace('\r', "\n")
}

/// Reads the source files and manifests of `languages` under `root` into a snapshot keyed by
/// repo-relative path. Manifests match at any depth the spec allows. Skipped directories apply per
/// language: a file is read when some requested language wants it and does not skip a directory on
/// its path, so one language's skipped directory never hides another language's files. The walk
/// prunes a directory only when every requested language skips it, and always when it is `.git`.
/// Symlinks are skipped so a link cannot pull in files from outside the repo. A file that cannot be
/// read or is not UTF-8 is reported in `skipped`; only an unreadable directory fails the call.
pub fn read_snapshot(root: &Path, languages: &[&LanguageSpec]) -> Result<SnapshotRead, Error> {
    let mut read = SnapshotRead::default();
    walk(root, "", languages, &mut read)?;
    Ok(read)
}

fn walk(dir: &Path, prefix: &str, languages: &[&LanguageSpec], out: &mut SnapshotRead) -> Result<(), Error> {
    let io_err = |path: &Path| {
        let path = path.to_path_buf();
        move |source| Error::Io { path, source }
    };
    for entry in fs::read_dir(dir).map_err(io_err(dir))? {
        let entry = entry.map_err(io_err(dir))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
        let kind = entry.file_type().map_err(io_err(&entry.path()))?;
        if kind.is_dir() {
            let skipped = name == GIT_DIR || languages.iter().all(|l| l.skipped_dirs.contains(&name.as_str()));
            if !skipped {
                walk(&entry.path(), &rel, languages, out)?;
            }
        } else if kind.is_file() && languages.iter().any(|l| wants(l, &rel)) {
            let decoded = fs::read(entry.path()).map_err(|e| e.to_string()).and_then(|bytes| {
                String::from_utf8(bytes).map_err(|e| format!("not valid UTF-8 (byte {})", e.utf8_error().valid_up_to()))
            });
            match decoded {
                Ok(text) => {
                    out.snapshot.insert(rel, normalize_source(&text));
                }
                Err(reason) => out.skipped.push(SkippedFile { path: rel, reason }),
            }
        }
    }
    Ok(())
}

/// Whether `language` reads the file at `rel`: a source file or manifest of its own, not below a
/// directory it skips.
fn wants(language: &LanguageSpec, rel: &str) -> bool {
    (language.reads_source(rel) || language.is_manifest(rel))
        && !rel.split('/').rev().skip(1).any(|dir| language.skipped_dirs.contains(&dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::{Configured, Language, ManifestName, ManifestScope, Registry};

    fn never(_: &Snapshot) -> Result<Configured, Error> {
        Err(Error::LanguageNotRegistered(Language::Go))
    }

    const GO: LanguageSpec = LanguageSpec {
        language: Language::Go,
        source_extensions: &[".go"],
        non_module_suffixes: &[],
        manifests: &[ManifestName { file_name: "go.mod", scope: ManifestScope::Anywhere }],
        skipped_dirs: &["vendor"],
        configure: never,
    };

    const RUST: LanguageSpec = LanguageSpec {
        language: Language::Rust,
        source_extensions: &[".rs"],
        non_module_suffixes: &[],
        manifests: &[ManifestName { file_name: "Cargo.toml", scope: ManifestScope::Anywhere }],
        skipped_dirs: &["target"],
        configure: never,
    };

    fn all(dir: &Path) -> SnapshotRead {
        read_snapshot(dir, &Registry::standard().specs()).unwrap()
    }

    fn write(dir: &Path, path: &str, body: &[u8]) {
        let full = dir.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, body).unwrap();
    }

    #[test]
    fn test_read_snapshot_filters_files() {
        let dir = tempfile::tempdir().unwrap();
        for path in ["src/a.ts", "src/b.tsx", "src/c.js", "node_modules/x/i.ts", ".git/h.ts"] {
            write(dir.path(), path, b"x");
        }
        let got: Vec<_> = all(dir.path()).snapshot.into_keys().collect();
        assert_eq!(got, ["src/a.ts", "src/b.tsx"]);
    }

    #[test]
    fn test_read_snapshot_normalizes_text() {
        let cases: [(&str, &[u8], &str); 6] = [
            ("plain", b"a\nb\n", "a\nb\n"),
            ("bom", b"\xef\xbb\xbfexport const x = 1;", "export const x = 1;"),
            ("crlf", b"a\r\nb\r\n", "a\nb\n"),
            ("lone cr", b"a\rb", "a\nb"),
            ("bom and crlf", b"\xef\xbb\xbfa\r\nb", "a\nb"),
            ("bom only inside text is kept", "a\u{feff}b".as_bytes(), "a\u{feff}b"),
        ];
        for (name, bytes, want) in cases {
            let dir = tempfile::tempdir().unwrap();
            write(dir.path(), "a.ts", bytes);
            let read = all(dir.path());
            assert_eq!(read.snapshot["a.ts"], want, "{name}");
            assert!(read.skipped.is_empty(), "{name}");
        }
    }

    #[test]
    fn test_read_snapshot_skips_non_utf8_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "good.ts", b"export const x = 1;");
        write(dir.path(), "bad.ts", b"export const s = \"\xff\xfe\";");
        let read = all(dir.path());
        assert_eq!(read.snapshot.keys().collect::<Vec<_>>(), ["good.ts"]);
        assert_eq!(read.skipped.len(), 1);
        assert_eq!(read.skipped[0].path, "bad.ts");
        assert!(read.skipped[0].reason.contains("UTF-8"), "{}", read.skipped[0].reason);
    }

    #[test]
    fn test_read_snapshot_missing_root_is_an_error() {
        assert!(matches!(read_snapshot(Path::new("/definitely/not/here"), &[]), Err(Error::Io { .. })));
    }

    #[test]
    fn test_read_snapshot_filters_per_language() {
        let files = [
            "a.ts",
            "tsconfig.json",
            "pkg/tsconfig.json",
            "node_modules/x/i.ts",
            "go.mod",
            "svc/go.mod",
            "svc/main.go",
            "vendor/dep/dep.go",
            "vendor/modules.txt",
            "Cargo.toml",
            "crates/c/Cargo.toml",
            "crates/c/src/lib.rs",
            "target/debug/build.rs",
            ".git/config.go",
        ];
        let ts = Registry::standard().spec(Language::Typescript).copied().unwrap();
        let cases: [(&str, Vec<&LanguageSpec>, Vec<&str>); 5] = [
            ("typescript", vec![&ts], vec!["a.ts", "tsconfig.json"]),
            ("go", vec![&GO], vec!["go.mod", "svc/go.mod", "svc/main.go"]),
            ("rust", vec![&RUST], vec!["Cargo.toml", "crates/c/Cargo.toml", "crates/c/src/lib.rs"]),
            (
                "go and rust skip each other's dirs",
                vec![&GO, &RUST],
                vec!["Cargo.toml", "crates/c/Cargo.toml", "crates/c/src/lib.rs", "go.mod", "svc/go.mod", "svc/main.go"],
            ),
            ("none", vec![], vec![]),
        ];
        let dir = tempfile::tempdir().unwrap();
        for path in files {
            write(dir.path(), path, b"x");
        }
        for (name, specs, want) in cases {
            let mut got: Vec<_> = read_snapshot(dir.path(), &specs).unwrap().snapshot.into_keys().collect();
            got.sort();
            let mut want = want;
            want.sort();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn test_read_snapshot_skipped_dirs_apply_per_language() {
        let files = ["vendor/lib.rs", "vendor/dep.go", "target/gen.go", "target/gen.rs", "testdata/t.rs"];
        let dir = tempfile::tempdir().unwrap();
        for path in files {
            write(dir.path(), path, b"x");
        }
        let cases: [(&str, Vec<&LanguageSpec>, Vec<&str>); 3] = [
            ("rust only", vec![&RUST], vec!["testdata/t.rs", "vendor/lib.rs"]),
            ("go only", vec![&GO], vec!["target/gen.go"]),
            (
                "a language's skipped dir keeps the other language's files",
                vec![&GO, &RUST],
                vec!["target/gen.go", "testdata/t.rs", "vendor/lib.rs"],
            ),
        ];
        for (name, specs, want) in cases {
            let got: Vec<_> = read_snapshot(dir.path(), &specs).unwrap().snapshot.into_keys().collect();
            assert_eq!(got, want, "{name}");
        }
    }

    #[test]
    fn test_read_snapshot_hands_go_vendor_and_testdata_to_the_extractor() {
        let dir = tempfile::tempdir().unwrap();
        for path in ["vendor/dep/dep.go", "testdata/t.go", "a.go"] {
            write(dir.path(), path, b"package p\n");
        }
        let go = Registry::standard().spec(Language::Go).copied().unwrap();
        let got: Vec<_> = read_snapshot(dir.path(), &[&go]).unwrap().snapshot.into_keys().collect();
        assert_eq!(got, ["a.go", "testdata/t.go", "vendor/dep/dep.go"]);
    }
}
