use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use canvas_core::{Canvas, Model, deserialize_canvas};
use canvas_extract::{GitConfig, run_git};

use crate::config::{AppConfig, ModelLimits};
use crate::error::Error;
use crate::store::validate_layer_name;

/// Directory holding the model, relative to a repository root. Must match the prefix
/// `canvas_core::serialize` writes.
const CANVAS_DIR: &str = ".canvas";

/// Anything a whole `Model` can be loaded from.
pub trait ModelSource {
    /// Reads and validates the whole canvas: model, manifest and rules. Fails with `MissingCanvas`
    /// when the source has no `.canvas/` content, and with the core's error when the content is
    /// malformed or inconsistent.
    fn load_canvas(&self) -> Result<Canvas, Error>;

    /// The model of `load_canvas`.
    fn load(&self) -> Result<Model, Error> {
        Ok(self.load_canvas()?.model)
    }
}

/// Reads `<root>/.canvas/` from the working tree. Symlinks and special files inside it are
/// refused, so a checked-out repository cannot make the loader read files outside `.canvas/`.
#[derive(Clone, Debug)]
pub struct DirSource {
    root: PathBuf,
}

impl DirSource {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl ModelSource for DirSource {
    fn load_canvas(&self) -> Result<Canvas, Error> {
        Ok(deserialize_canvas(&read_canvas_dir(&self.root, &ModelLimits::default())?)?.canvas)
    }
}

/// Every file of `<root>/.canvas/`, keyed by its repo-relative path with `/` separators. Refuses
/// symlinks and special files; fails with `MissingCanvas` when `.canvas` is not a directory and
/// with `ModelTooLarge` as soon as a read would pass `limits`.
pub(crate) fn read_canvas_dir(root: &Path, limits: &ModelLimits) -> Result<BTreeMap<String, String>, Error> {
    let canvas = root.join(CANVAS_DIR);
    match fs::symlink_metadata(&canvas) {
        Ok(meta) if meta.is_dir() => {}
        Ok(meta) if meta.is_symlink() => return Err(Error::UnsupportedEntry(canvas.display().to_string())),
        _ => return Err(Error::MissingCanvas(root.display().to_string())),
    }
    let mut files = BTreeMap::new();
    let mut spent = 0;
    read_tree(&canvas, CANVAS_DIR, 1, limits, &mut spent, &mut files)?;
    Ok(files)
}

/// Maps the runner's error to this crate's, naming the git command that failed.
pub(crate) fn git_error(args: &[&str], timeout: std::time::Duration, e: canvas_extract::Error) -> Error {
    match e {
        canvas_extract::Error::GitFailed { code, stderr } => Error::GitFailed { command: args.join(" "), code, stderr },
        canvas_extract::Error::GitTimeout { .. } => Error::GitTimeout { command: args.join(" "), timeout },
        canvas_extract::Error::GitSpawn(source) => Error::GitSpawn(source),
        other => Error::Extract(other),
    }
}

/// Collects every file under `dir` keyed by its repo-relative path with `/` separators, which is
/// the form `deserialize` expects whatever the host OS. `depth` is the level of `dir` below the
/// root and `spent` the bytes read so far.
fn read_tree(
    dir: &Path,
    prefix: &str,
    depth: usize,
    limits: &ModelLimits,
    spent: &mut u64,
    files: &mut BTreeMap<String, String>,
) -> Result<(), Error> {
    let io = |path: &Path| {
        let path = path.display().to_string();
        move |source| Error::Io { path, source }
    };
    for entry in fs::read_dir(dir).map_err(io(dir))? {
        let entry = entry.map_err(io(dir))?;
        let name = entry.file_name().into_string().map_err(|_| Error::NotUtf8(entry.path().display().to_string()))?;
        let relative = format!("{prefix}/{name}");
        let path = entry.path();
        let file_type = entry.file_type().map_err(io(&path))?;
        if file_type.is_dir() {
            if depth >= limits.max_depth {
                return Err(Error::ModelTooLarge { what: "directory levels", limit: limits.max_depth as u64 });
            }
            read_tree(&path, &relative, depth + 1, limits, spent, files)?;
        } else if file_type.is_file() {
            limits.check_count(files.len() + 1)?;
            let too_large = || Error::ModelTooLarge { what: "bytes", limit: limits.max_bytes };
            let allowed = limits.max_bytes.checked_sub(*spent).ok_or_else(too_large)?;
            let mut text = String::new();
            fs::File::open(&path).and_then(|file| file.take(allowed + 1).read_to_string(&mut text)).map_err(
                |e| match e.kind() {
                    std::io::ErrorKind::InvalidData => Error::NotUtf8(relative.clone()),
                    _ => Error::Io { path: path.display().to_string(), source: e },
                },
            )?;
            *spent += text.len() as u64;
            if *spent > limits.max_bytes {
                return Err(too_large());
            }
            files.insert(relative, text);
        } else {
            return Err(Error::UnsupportedEntry(relative));
        }
    }
    Ok(())
}

/// Reads `.canvas/` as committed at `rev`, through the git CLI. `repo` may be the repository root
/// or any directory inside it: the `.canvas/` read is the one at that directory's own path in the
/// tree, matching what `DirSource` reads there, so a root-level `.canvas/` is never picked up for
/// a subdirectory. The rev is resolved to a commit once per load and every read uses that commit,
/// so a branch moving mid-load cannot mix two snapshots. Costs a few subprocesses to resolve plus
/// one per file; fine for hundreds of elements.
#[derive(Clone, Debug)]
pub struct GitRefSource {
    repo: PathBuf,
    rev: String,
    git: GitConfig,
}

impl GitRefSource {
    /// Fails with `InvalidConfig` when `config` does not validate, and with `InvalidSource` when
    /// `rev` is empty or starts with `-`, which git would read as an option. The git timeout comes
    /// from `config`.
    pub fn new(repo: impl Into<PathBuf>, rev: impl Into<String>, config: &AppConfig) -> Result<Self, Error> {
        config.validate()?;
        let rev = rev.into();
        validate_rev(&rev)?;
        let git = GitConfig { timeout: config.git_timeout, ..GitConfig::default() };
        Ok(Self { repo: repo.into(), rev, git })
    }

    fn git(&self, repo: &Path, args: &[&str]) -> Result<Vec<u8>, Error> {
        run_git(repo, args, &self.git).map_err(|e| git_error(args, self.git.timeout, e))
    }

    fn git_text(&self, repo: &Path, args: &[&str]) -> Result<String, Error> {
        let bytes = self.git(repo, args)?;
        String::from_utf8(bytes).map_err(|_| Error::NotUtf8(format!("output of git {}", args.join(" "))))
    }
}

impl ModelSource for GitRefSource {
    fn load_canvas(&self) -> Result<Canvas, Error> {
        let rev_expr = format!("{}^{{commit}}", self.rev);
        let commit = self.git_text(&self.repo, &["rev-parse", "--verify", "--end-of-options", &rev_expr])?;
        let commit = commit.trim();

        // `--show-prefix` is the directory's path inside the repository ("" at the root, else
        // "sub/dir/"); `--show-toplevel` is the root, from which tree paths are spelled in full.
        let layout = self.git_text(&self.repo, &["rev-parse", "--show-prefix", "--show-toplevel"])?;
        let (prefix, toplevel) = layout.split_once('\n').ok_or_else(|| Error::GitFailed {
            command: "rev-parse --show-prefix --show-toplevel".to_owned(),
            code: None,
            stderr: format!("unexpected output {layout:?}"),
        })?;
        let toplevel = Path::new(toplevel.trim_end());
        let canvas_path = format!("{prefix}{CANVAS_DIR}");

        let listing = self.git(toplevel, &["ls-tree", "-r", "-z", "--name-only", commit, "--", &canvas_path])?;
        let paths: Vec<&[u8]> = listing.split(|b| *b == 0).filter(|p| !p.is_empty()).collect();
        if paths.is_empty() {
            return Err(Error::MissingCanvas(format!("{}@{}", self.repo.display(), self.rev)));
        }
        let mut files = BTreeMap::new();
        for raw in paths {
            let path =
                String::from_utf8(raw.to_vec()).map_err(|_| Error::NotUtf8(String::from_utf8_lossy(raw).into()))?;
            let blob = self.git(toplevel, &["show", &format!("{commit}:{path}")])?;
            let text = String::from_utf8(blob).map_err(|_| Error::NotUtf8(path.clone()))?;
            let relative = path.strip_prefix(prefix).ok_or_else(|| Error::GitFailed {
                command: "ls-tree".to_owned(),
                code: None,
                stderr: format!("listed {path:?} outside {canvas_path:?}"),
            })?;
            files.insert(relative.to_owned(), text);
        }
        Ok(deserialize_canvas(&files)?.canvas)
    }
}

fn rev_problem(rev: &str) -> Option<&'static str> {
    if rev.is_empty() {
        Some("revision must not be empty")
    } else if rev.starts_with('-') {
        Some("revision must not start with '-'")
    } else {
        None
    }
}

fn validate_rev(rev: &str) -> Result<(), Error> {
    match rev_problem(rev) {
        Some(reason) => Err(Error::InvalidSource { input: rev.to_owned(), reason }),
        None => Ok(()),
    }
}

/// Where the server CLI gets a model from, parsed from one string:
///
/// - `<path>`: an existing directory; its `.canvas/` is read from the working tree.
/// - `<repo-dir>@<rev>`: `.canvas/` as committed at `rev` (branch, tag, sha, `HEAD~1`) in the git
///   repository at `repo-dir`, which must be an existing directory.
///
/// A string naming an existing directory is always a `Dir`, even if it contains `@`. Otherwise
/// every `@` is tried from the left, and the first one whose left side is an existing directory
/// splits the string, so revisions like `main@{1}` work. Empty input, an empty repo or revision, a
/// revision starting with `-`, and anything matching neither form are rejected. The check for an
/// existing directory happens at parse time, not at load time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceSpec {
    Dir(PathBuf),
    GitRef { repo: PathBuf, rev: String },
}

impl FromStr for SourceSpec {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        let invalid = |reason: &'static str| Error::InvalidSource { input: input.to_owned(), reason };
        if input.is_empty() {
            return Err(invalid("empty"));
        }
        if Path::new(input).is_dir() {
            return Ok(SourceSpec::Dir(PathBuf::from(input)));
        }
        let mut saw_at = false;
        for (at, _) in input.match_indices('@') {
            saw_at = true;
            let (repo, rev) = (&input[..at], &input[at + 1..]);
            if repo.is_empty() {
                return Err(invalid("repository is empty before '@'"));
            }
            if !Path::new(repo).is_dir() {
                continue;
            }
            if let Some(reason) = rev_problem(rev) {
                return Err(invalid(reason));
            }
            return Ok(SourceSpec::GitRef { repo: PathBuf::from(repo), rev: rev.to_owned() });
        }
        Err(invalid(if saw_at { "no existing directory before '@'" } else { "not an existing directory" }))
    }
}

impl SourceSpec {
    /// The loader for this spec; fails with `InvalidConfig` when `config` does not validate. Git
    /// timeouts come from `config`.
    pub fn into_source(self, config: &AppConfig) -> Result<Box<dyn ModelSource>, Error> {
        config.validate()?;
        match self {
            SourceSpec::Dir(path) => Ok(Box::new(DirSource::new(path))),
            SourceSpec::GitRef { repo, rev } => Ok(Box::new(GitRefSource::new(repo, rev, config)?)),
        }
    }
}

/// A layer name bound to where its model comes from, parsed from `NAME=SOURCE` as the server
/// binaries accept it on `--layer`. The name is split off at the first `=` (names cannot contain
/// one, sources may); see `SourceSpec` for the source syntax.
///
/// Fails with `MissingSeparator` when there is no `=`, with `InvalidLayerName` when the name is
/// not a valid layer name (including empty), and with `InvalidSource` when the source does not
/// parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedSource {
    pub name: String,
    pub spec: SourceSpec,
}

impl FromStr for NamedSource {
    type Err = Error;

    fn from_str(input: &str) -> Result<Self, Error> {
        let (name, source) = input.split_once('=').ok_or_else(|| Error::MissingSeparator(input.to_owned()))?;
        validate_layer_name(name)?;
        Ok(Self { name: name.to_owned(), spec: source.parse()? })
    }
}

/// Fails with `DuplicateLayer` naming the first name that appears twice in `sources`.
pub fn check_unique(sources: &[NamedSource]) -> Result<(), Error> {
    let mut seen = std::collections::BTreeSet::new();
    match sources.iter().find(|s| !seen.insert(s.name.as_str())) {
        Some(duplicate) => Err(Error::DuplicateLayer(duplicate.name.clone())),
        None => Ok(()),
    }
}
