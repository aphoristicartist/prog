//! Which argv differences leave a test command the same invocation.
//!
//! prog tells an agent to rerun `pytest` as `pytest -v` when quiet output
//! cannot show that a test passed. That rerun selects the same tests, so it
//! has to be comparable with the run it follows.

use super::{ProviderKind, go_test, provider_kind};

/// pytest options that take the next argument, so `-k -v` is not a flag.
const PYTEST_VALUES: &[&str] = &["-k", "-m", "-p", "-o", "-c", "-W", "-n", "-r"];
const UNITTEST_VALUES: &[&str] = &[
    "-k",
    "-s",
    "-p",
    "-t",
    "--start-directory",
    "--pattern",
    "--top-level-directory",
    "--durations",
];

struct Flags {
    is_verbosity: fn(&str) -> bool,
    takes_value: fn(&str) -> bool,
    /// Everything after this argument belongs to someone else.
    end: &'static str,
}

/// The argv that identifies a run for comparison: without the flags that
/// only change how much pytest, unittest, or `go test` prints about each
/// test. Any other command, and every flag that can select, order, retry, or
/// stop tests, is kept as given.
pub fn comparison_argv(argv: &[String]) -> Vec<String> {
    let Some(kind) = provider_kind(argv) else {
        return argv.to_vec();
    };
    let (args, flags) = match &kind {
        ProviderKind::Pytest { args } => (
            args,
            Flags {
                is_verbosity: is_pytest_verbosity,
                takes_value: |arg| PYTEST_VALUES.contains(&arg),
                end: "--",
            },
        ),
        ProviderKind::Unittest { args } => (
            args,
            Flags {
                is_verbosity: |arg| matches!(arg, "-v" | "--verbose" | "-q" | "--quiet"),
                takes_value: |arg| UNITTEST_VALUES.contains(&arg),
                end: "--",
            },
        ),
        ProviderKind::GoTest { args } => (
            args,
            Flags {
                is_verbosity: go_test::is_verbosity,
                takes_value: go_test::takes_value,
                end: "-args",
            },
        ),
        _ => return argv.to_vec(),
    };
    let mut kept = argv[..argv.len() - args.len()].to_vec();
    let mut value_next = false;
    for (index, arg) in args.iter().enumerate() {
        if arg == flags.end || flags.end == "-args" && arg == "--args" {
            kept.extend_from_slice(&args[index..]);
            break;
        }
        if value_next || !(flags.is_verbosity)(arg) {
            kept.push(arg.clone());
        }
        value_next = !value_next && (flags.takes_value)(arg);
    }
    kept
}

/// `-v`, `-vv`, `-q`, `--verbose`, `--quiet`, `--verbosity=2`. A cluster with
/// any other letter (`-xv`) is kept.
fn is_pytest_verbosity(arg: &str) -> bool {
    let cluster = |letter: char| {
        arg.strip_prefix('-')
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|ch| ch == letter))
    };
    cluster('v')
        || cluster('q')
        || matches!(arg, "--verbose" | "--quiet")
        || arg.starts_with("--verbosity=")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_verbosity_flags_are_dropped() {
        let words = |text: &str| {
            text.split_whitespace()
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        };
        for (argv, expected) in [
            ("pytest -v tests", "pytest tests"),
            ("pytest -q --verbose --verbosity=2 -vv", "pytest"),
            ("python3 -m pytest -v -x", "python3 -m pytest -x"),
            ("uv run pytest -v", "uv run pytest"),
            ("/venv/bin/pytest -v", "/venv/bin/pytest"),
            ("pytest -xv", "pytest -xv"),
            ("pytest -k -v", "pytest -k -v"),
            ("pytest -- -v", "pytest -- -v"),
            ("pytest -s -rA --lf", "pytest -s -rA --lf"),
            ("python -m unittest -v t", "python -m unittest t"),
            ("python -m unittest -k -v", "python -m unittest -k -v"),
            ("go test -v ./...", "go test ./..."),
            ("go test -test.v=true --v .", "go test ."),
            ("go test -run -v .", "go test -run -v ."),
            ("go test -json -v .", "go test -json ."),
            ("go test -v=test2json .", "go test -v=test2json ."),
            ("go test . -args -v", "go test . -args -v"),
            ("go vet -v", "go vet -v"),
            ("cargo test -v", "cargo test -v"),
            ("python -v script.py", "python -v script.py"),
            ("ls -v", "ls -v"),
        ] {
            assert_eq!(comparison_argv(&words(argv)), words(expected), "{argv}");
        }
        assert!(comparison_argv(&[]).is_empty());
    }
}
