//! Compiled against each executable's real parser. Never execute examples.
use super::Cli;
use clap::{Command, CommandFactory, Parser, error::ErrorKind};

#[test]
fn help_at_every_level() {
    fn visit(cmd: &Command, path: &mut Vec<String>) {
        if cmd.is_hide_set() || cmd.get_name() == "help" {
            return;
        }
        path.push(cmd.get_name().to_owned());
        assert!(cmd.get_about().is_some(), "Missing summary for {path:?}");
        for arg in cmd.get_arguments().filter(|a| !a.is_hide_set()) {
            assert!(
                arg.get_help().is_some(),
                "Missing help for {path:?} {}",
                arg.get_id()
            );
        }
        for flag in ["-h", "--help"] {
            let result = Cli::try_parse_from(path.iter().map(String::as_str).chain([flag]));
            let err = result.err().expect("Should display help");
            assert_eq!(err.kind(), ErrorKind::DisplayHelp, "{path:?}");
            assert!(
                err.to_string()
                    .contains(&format!("Usage: {}", path.join(" "))),
                "{err}"
            );
        }
        for child in cmd.get_subcommands() {
            visit(child, path);
        }
        path.pop();
    }

    let mut root = Cli::command();
    root.clone().debug_assert();
    root.build();
    visit(&root, &mut Vec::new());
}

#[test]
fn documented_examples_parse() {
    let binary = env!("CARGO_PKG_NAME");
    let guides = ting_skills::TOPICS
        .iter()
        .map(|topic| (topic.name(), topic.markdown()));
    for (name, markdown) in guides.chain([("design/ting.md", include_str!("../design/ting.md"))]) {
        let mut shell = false;
        for line in markdown.lines() {
            if line.starts_with("```") {
                shell = line == "```sh";
            } else if shell && line.split_whitespace().next() == Some(binary) {
                let mut argv = shlex::split(line).expect("Unbalanced shell quoting");
                if let Some(i) = argv.iter().position(|s| s == "<" || s == "<<" || s == "|") {
                    argv.truncate(i);
                }
                let args = argv.into_iter().map(std::ffi::OsString::from);
                let argv = if binary == "ting" {
                    ting_skills::structure::arguments(args)
                } else {
                    args.collect()
                };
                if let Err(error) = Cli::try_parse_from(argv) {
                    panic!("{name} example {line}\n{error}");
                }
            }
        }
        assert!(!shell, "Unclosed shell block in {name}");
    }
}
