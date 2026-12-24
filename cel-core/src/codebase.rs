//! The codebases a project is made of: the repositories its model points into.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::check::{INVARIANT_KIND, PROP_SOURCE_CODEBASE};
use crate::error::Error;
use crate::manifest::{is_safe_branch, is_slug};
use crate::schema::{CodeRef, Element};
use crate::serialize::Cel;

/// One repository, or one folder of it. Where it is checked out and which credentials reach it
/// differ per machine, so neither is written here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Codebase {
    /// How references name it: lowercase letters, digits and `-`.
    pub name: String,
    /// See `validate_repo_url`.
    pub repo: String,
    /// The branch the model describes; absent means the repository's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    /// The folder of the repository that holds the codebase, `/`-separated. References are
    /// relative to it. Absent means the whole repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// Fails with the first codebase whose name is not a slug or is taken, whose repository, branch
/// or folder is not usable, or which is the same place as an earlier one.
pub fn validate_codebases(codebases: &[Codebase]) -> Result<(), Error> {
    for (index, codebase) in codebases.iter().enumerate() {
        let invalid = |reason| Err(Error::InvalidCodebase { name: codebase.name.clone(), reason });
        let earlier = &codebases[..index];
        if !is_slug(&codebase.name) {
            return invalid("its name must be lowercase letters, digits and '-'");
        }
        if earlier.iter().any(|other| other.name == codebase.name) {
            return invalid("the name is used twice");
        }
        if let Err(reason) = validate_repo_url(&codebase.repo) {
            return invalid(reason);
        }
        if codebase.default_branch.as_deref().is_some_and(|branch| !is_safe_branch(branch)) {
            return invalid("default_branch is not a safe branch name");
        }
        if codebase.folder.as_deref().is_some_and(|folder| !is_folder(folder)) {
            return invalid("folder must be a path inside the repository, such as \"apps/web\"");
        }
        if earlier.iter().any(|other| (&other.repo, &other.folder) == (&codebase.repo, &codebase.folder)) {
            return invalid("another codebase has the same repo and folder");
        }
    }
    Ok(())
}

/// Which code references mean the files of one repository, and where in it: turns references of
/// the model into paths of the repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodeScope {
    /// The codebase read; `None` for a project that lists none, whose references name none.
    codebase: Option<String>,
    folder: Option<String>,
    /// A reference that names no codebase means this one: the project lists no other.
    only: bool,
}

impl CodeScope {
    /// The one repository of a project that lists no codebases.
    pub fn whole_project() -> Self {
        Self { codebase: None, folder: None, only: true }
    }

    /// The codebase `name` of `listed`; `None` when it is not listed.
    pub fn of(listed: &[Codebase], name: &str) -> Option<Self> {
        let codebase = listed.iter().find(|codebase| codebase.name == name)?;
        Some(Self { codebase: Some(name.to_owned()), folder: codebase.folder.clone(), only: listed.len() == 1 })
    }

    pub fn codebase(&self) -> Option<&str> {
        self.codebase.as_deref()
    }

    /// Whether the codebase is all of its repository, so that references have the repository's paths.
    pub fn is_whole_repository(&self) -> bool {
        self.folder.is_none()
    }

    /// Whether the file at `path` of the repository belongs to the codebase.
    pub fn holds(&self, path: &str) -> bool {
        self.path_of(path).is_some()
    }

    /// How a reference spells the file at `path` of the repository; `None` for one of another codebase.
    pub fn path_of<'a>(&self, path: &'a str) -> Option<&'a str> {
        match &self.folder {
            Some(folder) => path.strip_prefix(folder.as_str())?.strip_prefix('/'),
            None => Some(path),
        }
    }

    /// `code_ref` with its path as the repository has it; `None` when it means another codebase.
    pub fn in_repository(&self, code_ref: &CodeRef) -> Option<CodeRef> {
        let meant = match &code_ref.codebase {
            Some(name) => self.codebase.as_ref() == Some(name),
            None => self.only,
        };
        let path = match &self.folder {
            Some(folder) => format!("{folder}/{}", code_ref.path),
            None => code_ref.path.clone(),
        };
        meant.then(|| CodeRef { codebase: None, path, symbol: code_ref.symbol.clone() })
    }
}

/// Says `codebase` in every reference of `element` that names none.
pub fn name_codebase(element: &mut Element, codebase: &str) {
    let Element::Node(node) = element else { return };
    for code_ref in &mut node.code_refs {
        code_ref.codebase.get_or_insert_with(|| codebase.to_owned());
    }
    if node.kind.as_str() == INVARIANT_KIND {
        node.props.entry(PROP_SOURCE_CODEBASE.to_owned()).or_insert_with(|| codebase.to_owned());
    }
}

/// Lists `added` in `cel` as one more codebase. A project that lists none is `current` until now;
/// one that has a single codebase gets its name written into every reference that names none, since
/// a second one makes them ambiguous. Rules stay as they are: one that names no codebase holds in each.
/// Adding the same codebase again changes nothing. Fails with `MissingManifest` for a model of
/// format v0, and like `Manifest::with_codebases`.
pub fn add_codebase(cel: &mut Cel, current: &Codebase, added: &Codebase) -> Result<(), Error> {
    let manifest = cel.manifest.as_ref().ok_or(Error::MissingManifest)?;
    let mut listed = manifest.codebases().to_vec();
    if listed.is_empty() {
        listed.push(current.clone());
    }
    let only = (listed.len() == 1).then(|| listed[0].name.clone());
    if !listed.contains(added) {
        listed.push(added.clone());
    }
    cel.manifest = Some(manifest.clone().with_codebases(listed)?);
    if let Some(only) = only {
        for node in cel.model.nodes.values_mut() {
            let mut element = Element::Node(node.clone());
            name_codebase(&mut element, &only);
            if let Element::Node(named) = element {
                *node = named;
            }
        }
    }
    Ok(())
}

fn is_folder(folder: &str) -> bool {
    folder.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && !folder.starts_with(':')
        // `*?[{` would turn every reference into the folder into a pattern.
        && !folder.contains(|c: char| matches!(c, '\\' | '*' | '?' | '[' | '{') || c.is_control())
}

/// Longest repository URL a registration may carry.
const MAX_REPO_URL_LEN: usize = 2048;

/// Whether `url` is a remote a server may clone: `https://` and `git://` URLs without credentials,
/// `ssh://` URLs and scp-style `user@host:path`. Local paths, `file:` and helper-backed schemes
/// (`ext::`) are refused, so a caller cannot make the server read its own filesystem. Credentials
/// in an https or git URL are refused: the URL is written to the registry in clear text, so a
/// private repository is reached with a key or credential helper configured on the server.
pub fn validate_repo_url(url: &str) -> Result<(), &'static str> {
    if url.is_empty() || url.len() > MAX_REPO_URL_LEN {
        return Err("the repository URL must be 1 to 2048 characters");
    }
    if url.starts_with('-') || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("the repository URL must not start with '-' or contain whitespace");
    }
    if has_url_password(url) {
        return Err("the repository URL must not carry a password");
    }
    let carries_userinfo =
        |rest: &str| rest.split(['/', '?', '#']).next().is_some_and(|authority| authority.contains('@'));
    let has_remote_scheme = url.strip_prefix("ssh://").is_some()
        || ["https://", "git://"]
            .iter()
            .any(|scheme| url.strip_prefix(scheme).is_some_and(|rest| !carries_userinfo(rest)));
    let is_scp_style = !url.contains("://")
        && url
            .split_once(':')
            .is_some_and(|(host, path)| host.contains('@') && !host.contains('/') && !path.is_empty());
    if has_remote_scheme || is_scp_style {
        Ok(())
    } else {
        Err("the repository URL must be https:// or git:// without credentials, ssh://, or user@host:path")
    }
}

/// True when the location is a URL whose userinfo carries a password (`scheme://user:pass@host`).
pub fn has_url_password(location: &str) -> bool {
    let Some((_, rest)) = location.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit_once('@').is_some_and(|(userinfo, _)| userinfo.contains(':'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Manifest, Project};
    use crate::schema::Id;
    use crate::serialize::deserialize_cel;

    #[test]
    fn test_repo_urls_name_only_remotes_without_passwords() {
        for good in [
            "https://github.com/acme/api.git",
            "ssh://git@host/acme/api",
            "git://host/acme/api",
            "git@github.com:acme/api.git",
        ] {
            assert!(validate_repo_url(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "/srv/repos/api",
            "file:///srv/repos/api",
            "ext::sh -c id",
            "-oProxyCommand=id",
            "https://u:secret@host/x",
            "https://token@github.com/acme/api",
            "host:path",
            "https://host/a b",
            "http://host/x",
        ] {
            assert!(validate_repo_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_folders_stay_inside_the_repository() {
        for (folder, ok) in [
            ("web", true),
            ("apps/web", true),
            ("", false),
            ("/web", false),
            ("web/", false),
            ("a//b", false),
            (".", false),
            ("../web", false),
            ("a/../b", false),
            ("a\\b", false),
            (":(top)a", false),
            ("apps/(shop)", true),
            ("apps/[id]", false),
            ("apps/*", false),
        ] {
            assert_eq!(is_folder(folder), ok, "{folder:?}");
        }
    }
    #[test]
    fn test_scope_reads_the_references_that_mean_its_codebase() {
        let codebase = |name: &str, folder: Option<&str>| Codebase {
            name: name.to_owned(),
            repo: "https://h/shop".to_owned(),
            default_branch: None,
            folder: folder.map(str::to_owned),
            description: String::new(),
        };
        let code_ref = |codebase: Option<&str>| CodeRef {
            codebase: codebase.map(str::to_owned),
            path: "src/a.ts".to_owned(),
            symbol: "run".to_owned(),
        };
        let path = |scope: &CodeScope, codebase| scope.in_repository(&code_ref(codebase)).map(|r| r.path);
        let listed = [codebase("web", Some("apps/web")), codebase("api", None)];
        let web = CodeScope::of(&listed, "web").expect("listed");
        assert_eq!(path(&web, Some("web")).as_deref(), Some("apps/web/src/a.ts"));
        assert_eq!((path(&web, Some("api")), path(&web, None)), (None, None));
        let alone = CodeScope::of(&listed[1..], "api").expect("listed");
        assert_eq!(path(&alone, None).as_deref(), Some("src/a.ts"));
        assert_eq!(CodeScope::of(&listed, "ghost"), None);
        let whole = CodeScope::whole_project();
        assert_eq!(whole.in_repository(&code_ref(None)), Some(code_ref(None)));
        assert_eq!(path(&whole, Some("web")), None);

        assert!(web.holds("apps/web/x") && whole.holds("x"));
        assert!(!web.holds("apps/website/x") && !web.holds("apps/web") && !web.holds("x"));
    }

    #[test]
    fn test_add_codebase_names_the_first_one_everywhere_and_only_once() {
        let codebase = |name: &str| Codebase {
            name: name.to_owned(),
            repo: format!("https://h/{name}"),
            default_branch: None,
            folder: None,
            description: String::new(),
        };
        let json = |id: &str, kind: &str, refs: &str| {
            let text = format!(
                r#"{{"id":"{id}","kind":"{kind}","name":"n","parent_id":null,"tags":[],"contract":"","code_refs":[{refs}]}}"#
            );
            (format!(".cel/nodes/{id}.json"), text)
        };
        let project = Project { name: "shop".to_owned(), description: String::new(), default_branch: None };
        let manifest = Manifest::new(project, Default::default(), Default::default(), Default::default());
        let files = [json("a", "module", r#"{"path":"x","symbol":""}"#), json("inv", INVARIANT_KIND, "")];
        let mut cel = deserialize_cel(&files.into_iter().collect()).expect("model").cel;
        assert!(matches!(add_codebase(&mut cel, &codebase("api"), &codebase("web")), Err(Error::MissingManifest)));
        cel.manifest = Some(manifest.expect("manifest"));
        assert!(add_codebase(&mut cel, &codebase("api"), &codebase("api")).is_ok(), "the first one alone");

        add_codebase(&mut cel, &codebase("other"), &codebase("web")).expect("add");
        let names = |cel: &Cel| -> Vec<String> {
            cel.manifest.as_ref().expect("manifest").codebases().iter().map(|c| c.name.clone()).collect()
        };
        assert_eq!(names(&cel), ["api", "web"]);
        let node = |id: &str| cel.model.nodes[&Id::new(id).expect("id")].clone();
        assert_eq!(node("a").code_refs[0].codebase.as_deref(), Some("api"));
        assert_eq!(node("inv").props[PROP_SOURCE_CODEBASE], "api");

        let once = cel.clone();
        add_codebase(&mut cel, &codebase("other"), &codebase("web")).expect("again");
        assert_eq!(cel, once);
        let clash = Codebase { repo: "https://h/x".to_owned(), ..codebase("web") };
        assert!(add_codebase(&mut cel, &codebase("other"), &clash).is_err(), "a name in use");
    }
}
