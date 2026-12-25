//! The metadata of a model commit, as git trailers in its message:
//!
//! ```text
//! cel model <branch>: serial <n>
//!
//! Cel-Lineage: <32 hex>
//! Cel-Serial: <n>
//! Cel-Describes: <project commit>
//! Cel-Project: <project identity>
//! ```
//!
//! The last two are repeated, in pairs sorted by project, for a model of several repositories.
//!
//! The described project commit is text, never a parent: a parent would pin the project's
//! history in the model's, and rewriting the project's history (a rebase) would then rewrite the
//! model's.
//!
//! A commit message is untrusted input (anyone who can write the ref wrote it). Parsing accepts
//! each other key at most once, validates every value, and refuses a `Cel-` key it does not know.

use super::describes::check_several;
use super::types::{Describes, Lineage, ProjectIdentity, Serial, StateMeta};
use crate::error::Error;

const LINEAGE: &str = "Cel-Lineage";
const SERIAL: &str = "Cel-Serial";
const DESCRIBES: &str = "Cel-Describes";
const PROJECT: &str = "Cel-Project";
const KEY_PREFIX: &str = "Cel-";

/// The commit message of a model version: a subject, then the trailers when `meta` is given.
/// Fails when a value would not read back as written (leading or trailing whitespace).
pub(crate) fn render(branch: &str, meta: Option<&StateMeta>) -> Result<String, Error> {
    let Some(meta) = meta else {
        return Ok(format!("cel model {branch}"));
    };
    let mut message =
        format!("cel model {branch}: serial {}\n\n{LINEAGE}: {}\n{SERIAL}: {}", meta.serial, meta.lineage, meta.serial);
    for describes in &meta.describes {
        let project = describes.project.as_str();
        if project != project.trim() {
            return Err(Error::InvalidStoreValue {
                kind: "project identity",
                value: project.to_owned(),
                reason: "must not start or end with whitespace",
            });
        }
        message.push_str(&format!("\n{DESCRIBES}: {}\n{PROJECT}: {project}", describes.commit()));
    }
    Ok(message)
}

/// The metadata in the message of `commit`. `None` when there are no `Cel-` lines. Fails with
/// `InvalidTrailer` for an unknown key, a repeated key, a bad value, a lineage without a serial
/// (or the reverse) and a describes without a project (or the reverse).
pub(crate) fn parse(commit: &str, message: &str) -> Result<Option<StateMeta>, Error> {
    let bad = |reason: String| Error::InvalidTrailer { commit: commit.to_owned(), reason };
    let (mut lineage, mut serial) = (None, None);
    let (mut commits, mut projects) = (Vec::new(), Vec::new());
    // Trailers are the last paragraph, after a subject paragraph, as git reads them.
    let mut lines: Vec<&str> = message.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let trailers: &[&str] = match lines.iter().rposition(|line| line.trim().is_empty()) {
        Some(blank) => &lines[blank + 1..],
        None => &[],
    };
    for line in trailers.iter().filter(|line| line.starts_with(KEY_PREFIX)) {
        let (key, value) = line.split_once(": ").ok_or_else(|| bad(format!("{line:?} is not <key>: <value>")))?;
        if value.trim() != value {
            return Err(bad(format!("{key}: the value has leading or trailing whitespace")));
        }
        let slot = match key {
            LINEAGE => &mut lineage,
            SERIAL => &mut serial,
            DESCRIBES | PROJECT => {
                let pairs = if key == DESCRIBES { &mut commits } else { &mut projects };
                pairs.push(value.to_owned());
                continue;
            }
            other => return Err(bad(format!("unknown trailer {other}"))),
        };
        if slot.replace(value.to_owned()).is_some() {
            return Err(bad(format!("{key} appears more than once")));
        }
    }
    let invalid = |key: &str, e: Error| bad(format!("{key}: {e}"));
    let meta = match (lineage, serial) {
        (None, None) => {
            return if commits.is_empty() && projects.is_empty() {
                Ok(None)
            } else {
                Err(bad(format!("{DESCRIBES} and {PROJECT} without {LINEAGE} and {SERIAL}")))
            };
        }
        (Some(lineage), Some(serial)) => {
            let number = serial
                .parse::<u64>()
                .ok()
                .filter(|number| number.to_string() == serial)
                .ok_or_else(|| bad(format!("{SERIAL}: {serial:?} is not a plain decimal number")))?;
            StateMeta {
                lineage: lineage.parse::<Lineage>().map_err(|e| invalid(LINEAGE, e))?,
                serial: Serial::new(number).map_err(|e| invalid(SERIAL, e))?,
                describes: Vec::new(),
            }
        }
        _ => return Err(bad(format!("{LINEAGE} and {SERIAL} must come together"))),
    };
    if commits.len() != projects.len() {
        return Err(bad(format!("{DESCRIBES} and {PROJECT} must come together")));
    }
    let mut describes = Vec::new();
    for (commit_id, project) in commits.iter().zip(&projects) {
        let project = project.parse::<ProjectIdentity>().map_err(|e| invalid(PROJECT, e))?;
        describes.push(Describes::new(project, commit_id).map_err(|e| invalid(DESCRIBES, e))?);
    }
    if describes.len() > 1 {
        check_several(&describes).map_err(|e| invalid(PROJECT, e))?;
    }
    Ok(Some(StateMeta { describes, ..meta }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINEAGE_HEX: &str = "0123456789abcdef0123456789abcdef";

    fn sha() -> String {
        "a".repeat(40)
    }

    fn meta(serial: u64, describes: bool) -> StateMeta {
        StateMeta {
            lineage: LINEAGE_HEX.parse().unwrap(),
            serial: Serial::new(serial).unwrap(),
            describes: describes
                .then(|| Describes::new("example.com/o/r".parse().unwrap(), &sha()).unwrap())
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn test_render_then_parse_round_trips() {
        for (given, name) in [(Some(meta(3, true)), "full"), (Some(meta(1, false)), "no describes"), (None, "none")] {
            let message = render("feature/x", given.as_ref()).unwrap();
            assert!(message.starts_with("cel model feature/x"), "{name}: {message}");
            assert_eq!(parse("c1", &message).unwrap(), given, "{name}");
        }
    }

    #[test]
    fn test_render_is_deterministic_text() {
        let message = render("main", Some(&meta(2, true))).unwrap();
        let want = format!(
            "cel model main: serial 2\n\nCel-Lineage: {LINEAGE_HEX}\nCel-Serial: 2\nCel-Describes: {}\n\
             Cel-Project: example.com/o/r",
            sha()
        );
        assert_eq!(message, want);
    }

    #[test]
    fn test_render_refuses_an_identity_that_would_not_read_back() {
        let mut state = meta(1, true);
        state.describes = vec![Describes::new(" padded".parse().unwrap_or_else(|_| unreachable!()), &sha()).unwrap()];
        assert!(matches!(render("main", Some(&state)), Err(Error::InvalidStoreValue { .. })));
    }

    #[test]
    fn test_parse_accepts_crlf_and_foreign_trailers() {
        let message =
            format!("subject\r\n\r\nSigned-off-by: someone\r\nCel-Lineage: {LINEAGE_HEX}\r\nCel-Serial: 7\r\n");
        assert_eq!(parse("c", &message).unwrap(), Some(meta(7, false)));
    }

    #[test]
    fn test_parse_without_cel_lines_is_none() {
        for message in ["", "just a subject", "subject\n\nbody: text\n", "Cel-Serial: 1"] {
            assert_eq!(parse("c", message).unwrap(), None, "{message:?}");
        }
    }

    #[test]
    fn test_parse_refuses_untrusted_values() {
        let l = format!("Cel-Lineage: {LINEAGE_HEX}");
        let s = "Cel-Serial: 1".to_owned();
        let d = format!("Cel-Describes: {}", sha());
        let p = "Cel-Project: example.com/o/r".to_owned();
        let table = [
            ("duplicate key", vec![l.clone(), s.clone(), s.clone()]),
            ("unknown key", vec![l.clone(), s.clone(), "Cel-Extra: 1".to_owned()]),
            ("lowercase key is unknown", vec![l.clone(), s.clone(), "Cel-serial: 1".to_owned()]),
            ("bad lineage", vec!["Cel-Lineage: XYZ".to_owned(), s.clone()]),
            ("uppercase lineage", vec![l.to_uppercase().replace("CEL-LINEAGE", "Cel-Lineage"), s.clone()]),
            ("serial not a number", vec![l.clone(), "Cel-Serial: one".to_owned()]),
            ("serial zero", vec![l.clone(), "Cel-Serial: 0".to_owned()]),
            ("serial negative", vec![l.clone(), "Cel-Serial: -1".to_owned()]),
            ("serial with a leading zero", vec![l.clone(), "Cel-Serial: 01".to_owned()]),
            ("serial with a plus sign", vec![l.clone(), "Cel-Serial: +1".to_owned()]),
            ("serial with trailing space", vec![l.clone(), "Cel-Serial: 1 ".to_owned()]),
            ("separator without a space", vec![l.clone(), "Cel-Serial:1".to_owned()]),
            ("project with trailing space", vec![l.clone(), s.clone(), d.clone(), "Cel-Project: x ".to_owned()]),
            ("lineage alone", vec![l.clone()]),
            ("serial alone", vec![s.clone()]),
            ("describes without project", vec![l.clone(), s.clone(), d.clone()]),
            ("project without describes", vec![l.clone(), s.clone(), p.clone()]),
            (
                "projects out of order",
                vec![l.clone(), s.clone(), d.clone(), p.clone(), d.clone(), "Cel-Project: example.com/o/a".to_owned()],
            ),
            ("one project twice", vec![l.clone(), s.clone(), d.clone(), p.clone(), d.clone(), p.clone()]),
            ("short describes", vec![l.clone(), s.clone(), "Cel-Describes: abc".to_owned(), p.clone()]),
            (
                "uppercase describes",
                vec![l.clone(), s.clone(), d.to_uppercase().replace("CEL-DESCRIBES", "Cel-Describes"), p.clone()],
            ),
            ("describes alone", vec![d.clone(), p.clone()]),
        ];
        for (why, lines) in table {
            let message = format!("subject\n\n{}\n", lines.join("\n"));
            let result = parse("c9", &message);
            assert!(
                matches!(&result, Err(Error::InvalidTrailer { commit, .. }) if commit == "c9"),
                "{why}: {result:?}"
            );
        }
    }

    #[test]
    fn test_parse_reads_only_the_last_paragraph() {
        let middle = format!("subject\n\nCel-Lineage: {LINEAGE_HEX}\nCel-Serial: 7\n\nfree text\n");
        assert_eq!(parse("c", &middle).unwrap(), None, "a Cel- line in a middle paragraph is just text");
        let lone = format!("Cel-Lineage: {LINEAGE_HEX}\nCel-Serial: 7\n");
        assert_eq!(parse("c", &lone).unwrap(), None, "a message of one paragraph has no trailers");
    }

    #[test]
    fn test_parse_ignores_the_subject_paragraph() {
        let message = format!("Cel-Extra: in the subject\n\nCel-Lineage: {LINEAGE_HEX}\nCel-Serial: 2\n");
        assert_eq!(parse("c", &message).unwrap(), Some(meta(2, false)));
    }
}
