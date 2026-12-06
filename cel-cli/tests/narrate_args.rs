use cel_app::{AnnotationKind, AnnotationSeverity, AnnotationStatus};
use cel_cli::Cli;
use cel_cli::cli::{AnnotationCommand, Command, StatusFilter};
use cel_cli::narrate::TextSource;
use cel_mcp::AnchorWire as Anchor;
use clap::Parser;

fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(["cel"].into_iter().chain(args.iter().copied()))
}

#[test]
fn test_text_source_rules() {
    let cases: [(&[&str], Option<TextSource>); 7] = [
        (&["describe", "l", "--text", "hi"], Some(TextSource::Inline("hi".into()))),
        (&["describe", "l", "--file", "n.md"], Some(TextSource::File("n.md".into()))),
        (&["describe", "l", "--file", "-"], Some(TextSource::Stdin)),
        (&["describe", "l"], Some(TextSource::Stdin)),
        (&["describe", "l", "--text", "a", "--file", "b"], None),
        (&["describe"], None),
        (&["describe", "l", "--author"], None),
    ];
    for (args, want) in cases {
        let got = parse(args).ok().and_then(|cli| match cli.command {
            Command::Describe(describe) => Some(describe.text.source()),
            _ => None,
        });
        assert_eq!(got, want, "{args:?}");
    }
}

#[test]
fn test_annotate_anchor_and_words() {
    let cases: [(&[&str], Option<Anchor>); 8] = [
        (&["annotate", "l", "--kind", "gap", "--severity", "must"], Some(Anchor::Layer)),
        (
            &["annotate", "l", "--kind", "risk", "--severity", "info", "--node", "n"],
            Some(Anchor::Node { id: "n".into() }),
        ),
        (
            &["annotate", "l", "--kind", "note", "--severity", "should", "--edge", "e"],
            Some(Anchor::Edge { id: "e".into() }),
        ),
        (&["annotate", "l", "--kind", "gap", "--severity", "must", "--node", "n", "--edge", "e"], None),
        (&["annotate", "l", "--kind", "bug", "--severity", "must"], None),
        (&["annotate", "l", "--kind", "gap", "--severity", "urgent"], None),
        (&["annotate", "l", "--severity", "must"], None),
        (&["annotate", "l", "--kind", "gap", "--severity", "must", "--text", "t", "--file", "f"], None),
    ];
    for (args, want) in cases {
        let got = parse(args).ok().and_then(|cli| match cli.command {
            Command::Annotate(annotate) => Some(annotate.anchor()),
            _ => None,
        });
        assert_eq!(got, want, "{args:?}");
    }
    let Command::Annotate(annotate) =
        parse(&["annotate", "l", "--kind", "decision", "--severity", "should"]).expect("parses").command
    else {
        panic!("not annotate");
    };
    assert_eq!((annotate.kind, annotate.severity), (AnnotationKind::Decision, AnnotationSeverity::Should));
}

#[test]
fn test_annotations_status_filter() {
    let cases: [(&[&str], Option<StatusFilter>); 6] = [
        (&["annotations", "l"], Some(StatusFilter::Only(AnnotationStatus::Open))),
        (&["annotations", "l", "--status", "all"], Some(StatusFilter::All)),
        (&["annotations", "l", "--status", "resolved"], Some(StatusFilter::Only(AnnotationStatus::Resolved))),
        (&["annotations", "l", "--status", "dismissed"], Some(StatusFilter::Only(AnnotationStatus::Dismissed))),
        (&["annotations", "l", "--status", "done"], None),
        (&["annotations"], None),
    ];
    for (args, want) in cases {
        let got = parse(args).ok().and_then(|cli| match cli.command {
            Command::Annotations(annotations) => Some(annotations.status),
            _ => None,
        });
        assert_eq!(got, want, "{args:?}");
    }
}

#[test]
fn test_annotation_status_subcommands() {
    let cases = [
        ("resolve", AnnotationStatus::Resolved),
        ("dismiss", AnnotationStatus::Dismissed),
        ("reopen", AnnotationStatus::Open),
    ];
    for (word, status) in cases {
        let Command::Annotation { command } = parse(&["annotation", word, "l", "id1"]).expect("parses").command else {
            panic!("not annotation");
        };
        let (target, got) = command.target();
        assert_eq!((target.layer.as_str(), target.id.as_str(), got), ("l", "id1", status), "{word}");
        assert_eq!(target.author, None, "{word}");
        assert!(matches!(
            command,
            AnnotationCommand::Resolve(_) | AnnotationCommand::Dismiss(_) | AnnotationCommand::Reopen(_)
        ));
    }
    assert!(parse(&["annotation", "resolve", "l"]).is_err());
}

#[test]
fn test_server_option() {
    // `Some(None)` is a command that parses and leaves the server to the registry's default.
    let cases: [(&[&str], Option<Option<&str>>); 5] = [
        (&["annotations", "l"], Some(None)),
        (&["annotations", "l", "--server", "http://h:1/mcp"], Some(Some("http://h:1/mcp"))),
        (&["annotations", "l", "--server", "https://h/mcp"], Some(Some("https://h/mcp"))),
        (&["annotations", "l", "--server", "h:1"], None),
        (&["annotations", "l", "--server", "ftp://h"], None),
    ];
    for (args, want) in cases {
        let got = parse(args).ok().and_then(|cli| match cli.command {
            Command::Annotations(annotations) => Some(annotations.server.server),
            _ => None,
        });
        assert_eq!(got.as_ref().map(Option::as_deref), want, "{args:?}");
    }
}

#[test]
fn test_annotation_status_subcommands_take_an_author() {
    for word in ["resolve", "dismiss", "reopen"] {
        let Command::Annotation { command } =
            parse(&["annotation", word, "l", "id1", "--author", "ann"]).expect("parses").command
        else {
            panic!("not annotation");
        };
        assert_eq!(command.target().0.author.as_deref(), Some("ann"), "{word}");
    }
}
