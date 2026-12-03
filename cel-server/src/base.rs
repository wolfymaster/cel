//! Where a project's pages live in the server's URL space.
//!
//! A server hosting several projects puts each under `/p/<name>`; a server with one project also
//! answers at the root, where the base is empty. Every absolute URL a page emits goes through
//! [`Base::url`], so the same renderers serve both.

/// The path prefix of one project's pages: empty at the root, `/p/<name>` otherwise.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Base(String);

/// The path segment projects are mounted under.
pub const PROJECTS_MOUNT: &str = "/p";

impl Base {
    /// The root: pages answer at `/`, `/plans`, ...
    pub fn root() -> Self {
        Self::default()
    }

    /// The pages of the project `name`. `name` is a validated project name (letters, digits, `.`,
    /// `_`, `-`), so it needs no percent-encoding.
    pub fn project(name: &str) -> Self {
        debug_assert!(
            cel_core::validate_plan_name(name).is_ok(),
            "a project base is built from a validated project name"
        );
        Self(format!("{PROJECTS_MOUNT}/{name}"))
    }

    /// `route`, an absolute path of a project page (`/plans`), under this base.
    pub fn url(&self, route: &str) -> String {
        debug_assert!(route.starts_with('/'), "routes are absolute paths");
        format!("{}{route}", self.0)
    }

    /// The prefix itself, empty at the root.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The project's name, `None` at the root.
    pub fn name(&self) -> Option<&str> {
        self.0.strip_prefix(PROJECTS_MOUNT).and_then(|rest| rest.strip_prefix('/'))
    }

    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_urls_carry_the_base() {
        assert_eq!(Base::root().url("/plans"), "/plans");
        assert_eq!(Base::project("api").url("/plans"), "/p/api/plans");
        assert_eq!(Base::project("api").url("/"), "/p/api/");
        assert!(Base::root().is_root() && !Base::project("api").is_root());
    }
}
