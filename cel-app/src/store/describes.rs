//! The commits a stored model describes: one for each repository its code is in, sorted by project.

use std::collections::BTreeMap;

use cel_core::{Codebase, MANIFEST_PATH, Manifest};
use serde::{Deserialize, Serialize};

use super::types::{CelFiles, Describes, ProjectIdentity};
use crate::error::Error;

fn codebases_of(files: &CelFiles) -> Result<Vec<Codebase>, Error> {
    let manifest = files.get(MANIFEST_PATH).map(|text| Manifest::from_json(text)).transpose()?;
    Ok(manifest.map(|manifest| manifest.codebases().to_vec()).unwrap_or_default())
}

/// What `files` describe when they are saved in the repository whose code stands at `here`. In a
/// project that lists codebases the save says nothing about the other repositories, which keep the
/// commit they had in `previous`; one that is no codebase any more is left out.
pub fn describes_after(
    files: &CelFiles,
    previous: &[Describes],
    here: Option<Describes>,
) -> Result<Vec<Describes>, Error> {
    let codebases = codebases_of(files)?;
    if codebases.is_empty() {
        return Ok(here.into_iter().collect());
    }
    let listed: Vec<ProjectIdentity> =
        codebases.iter().filter_map(|codebase| ProjectIdentity::from_remote_url(&codebase.repo).ok()).collect();
    let commits: BTreeMap<&ProjectIdentity, &Describes> = previous
        .iter()
        .chain(&here)
        .filter(|describes| listed.contains(&describes.project))
        .map(|describes| (&describes.project, describes))
        .collect();
    Ok(commits.into_values().cloned().collect())
}

/// The commit of `project` among those `files` describe. A project that lists no codebases has one
/// commit, returned whatever project it is of, so that a model of another project is noticed.
pub fn described_in<'a>(
    files: &CelFiles,
    describes: &'a [Describes],
    project: &ProjectIdentity,
) -> Result<Option<&'a Describes>, Error> {
    match describes.iter().find(|describes| describes.project == *project) {
        None if codebases_of(files)?.is_empty() => Ok(describes.first()),
        found => Ok(found),
    }
}

/// What a merge of two models describes: for each repository the commit of the side that changed it
/// since `base`, and ours when both did.
pub(super) fn merge_describes(base: &[Describes], ours: &[Describes], theirs: &[Describes]) -> Vec<Describes> {
    fn by_project(side: &[Describes]) -> BTreeMap<&ProjectIdentity, &Describes> {
        side.iter().map(|describes| (&describes.project, describes)).collect()
    }
    let (base, ours, theirs) = (by_project(base), by_project(ours), by_project(theirs));
    let projects: BTreeMap<&ProjectIdentity, ()> = ours.keys().chain(theirs.keys()).map(|p| (*p, ())).collect();
    projects
        .into_keys()
        .filter_map(|project| {
            let mine = ours.get(project);
            if mine == base.get(project) { theirs.get(project) } else { mine }
        })
        .map(|describes| (*describes).clone())
        .collect()
}

/// How a state file spells the commits: an object for one, as before there were codebases, a list for
/// several.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum DescribesWire {
    One(CommitWire),
    Several(Vec<CommitWire>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CommitWire {
    commit: String,
    project: String,
}

impl DescribesWire {
    pub(super) fn of(describes: &[Describes]) -> Option<Self> {
        let wire = |d: &Describes| CommitWire { commit: d.commit().to_owned(), project: d.project.to_string() };
        match describes {
            [] => None,
            [only] => Some(Self::One(wire(only))),
            several => Some(Self::Several(several.iter().map(wire).collect())),
        }
    }

    pub(super) fn is_several(&self) -> bool {
        matches!(self, Self::Several(_))
    }

    /// Fails with `InvalidStoreValue` for a bad commit or project, and for a list that is not two or
    /// more projects in order.
    pub(super) fn read(self) -> Result<Vec<Describes>, Error> {
        let read = |wire: CommitWire| Describes::new(wire.project.parse::<ProjectIdentity>()?, &wire.commit);
        match self {
            Self::One(only) => Ok(vec![read(only)?]),
            Self::Several(several) => {
                let several: Vec<Describes> = several.into_iter().map(read).collect::<Result<_, _>>()?;
                check_several(&several)?;
                Ok(several)
            }
        }
    }
}

/// Fails with `InvalidStoreValue` unless `several` are two or more commits, sorted by project and one
/// of each.
pub(super) fn check_several(several: &[Describes]) -> Result<(), Error> {
    if several.len() > 1 && several.is_sorted_by(|a, b| a.project < b.project) {
        return Ok(());
    }
    let projects: Vec<&str> = several.iter().map(|describes| describes.project.as_str()).collect();
    Err(Error::InvalidStoreValue {
        kind: "described projects",
        value: projects.join(", "),
        reason: "must be two or more, sorted and each once",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(project: &str, commit: char) -> Describes {
        Describes::new(project.parse().expect("identity"), &commit.to_string().repeat(40)).expect("describes")
    }

    fn files(codebases: &[&str]) -> CelFiles {
        let listed: Vec<_> = codebases
            .iter()
            .map(|name| serde_json::json!({"name": name, "repo": format!("https://h/o/{name}.git")}))
            .collect();
        let mut manifest = serde_json::json!({"format_version": 1, "project": {"name": "shop"}});
        if !listed.is_empty() {
            manifest["format_version"] = 2.into();
            manifest["codebases"] = listed.into();
        }
        [(MANIFEST_PATH.to_owned(), manifest.to_string())].into()
    }

    #[test]
    fn test_a_save_moves_the_commit_of_the_repository_it_ran_in() {
        let (api, web, gone) = (at("h/o/api", 'a'), at("h/o/web", 'b'), at("h/o/gone", 'c'));
        let previous = [api.clone(), gone, web.clone()];
        let after = |codebases: &[&str], here: Option<&Describes>| {
            describes_after(&files(codebases), &previous, here.cloned()).expect("describes")
        };
        let moved = at("h/o/web", 'd');
        assert_eq!(after(&["api", "web"], Some(&moved)), [api.clone(), moved.clone()]);
        assert_eq!(after(&["api", "web"], Some(&at("h/o/model", 'e'))), [api, web], "not the code of a codebase");
        assert_eq!(after(&[], Some(&moved)), [moved]);
        assert_eq!(after(&[], None), []);
    }

    #[test]
    fn test_a_commit_of_another_project_is_noticed_only_without_codebases() {
        let (api, web) = (at("h/o/api", 'a'), at("h/o/web", 'b'));
        let of = |codebases: &[&str], describes: &[Describes]| {
            described_in(&files(codebases), describes, &web.project).expect("read").cloned()
        };
        assert_eq!(of(&["api", "web"], &[api.clone(), web.clone()]), Some(web.clone()));
        assert_eq!(of(&["api", "web"], std::slice::from_ref(&api)), None);
        assert_eq!(of(&[], std::slice::from_ref(&api)), Some(api));
    }

    #[test]
    fn test_a_merge_keeps_what_each_side_saved() {
        let (api, web) = (at("h/o/api", 'a'), at("h/o/web", 'a'));
        let (api_new, web_new, web_other) = (at("h/o/api", 'b'), at("h/o/web", 'b'), at("h/o/web", 'c'));
        let base = [api.clone(), web.clone()];
        let merged = |ours: &[Describes], theirs: &[Describes]| merge_describes(&base, ours, theirs);
        assert_eq!(
            merged(&[api_new.clone(), web.clone()], &[api.clone(), web_new.clone()]),
            [api_new, web_new.clone()]
        );
        assert_eq!(merged(&[api.clone(), web_new.clone()], &[api.clone(), web_other]), [api.clone(), web_new.clone()]);
        assert_eq!(merged(&base, &base[..1]), base[..1], "theirs dropped web");
        assert_eq!(merge_describes(&[], &base[..1], std::slice::from_ref(&web_new)), [api, web_new], "first saves");
    }

    #[test]
    fn test_the_wire_form_of_one_commit_is_what_it_always_was() {
        let (api, web) = (at("h/o/api", 'a'), at("h/o/web", 'b'));
        let json = |describes: &[Describes]| serde_json::to_value(DescribesWire::of(describes)).expect("json");
        let both = [api.clone(), web.clone()];
        assert_eq!(json(&[]), serde_json::Value::Null);
        assert_eq!(json(&both[..1])["project"], "h/o/api");
        let read = |value: serde_json::Value| serde_json::from_value::<DescribesWire>(value).expect("wire").read();
        assert_eq!(read(json(&both[..1])).expect("one"), both[..1]);
        assert_eq!(read(json(&both)).expect("several"), both);
        for bad in [[web, api.clone()], [api.clone(), api]] {
            assert!(read(json(&bad)).is_err(), "{bad:?}");
        }
        assert!(read(serde_json::json!([])).is_err());
    }
}
