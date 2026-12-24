//! A stand-in for a test runner: one project, one store, and a program that
//! prints what a real run printed.

use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

use serde_json::Value;

use super::{prog_in_dir, stdout};

/// Prints what the test asked for, whatever its arguments are, and writes the
/// report to the file an option or Playwright's variable names.
const REPLAY: &str = r#"#!/bin/sh
here=$(dirname "$0")
for arg; do
  case "$arg" in
    --outputFile=*|--reporter-outfile=*|--junit-path=*|--output-file=*)
      cat "$here/report" > "${arg#*=}" ;;
  esac
done
if [ -n "$PLAYWRIGHT_JUNIT_OUTPUT_FILE" ]; then
  cat "$here/report" > "$PLAYWRIGHT_JUNIT_OUTPUT_FILE"
fi
cat "$here/stdout"
cat "$here/stderr" >&2
exit "$(cat "$here/code")"
"#;

/// One runner in one project, with its own store.
pub struct Runner {
    root: tempfile::TempDir,
    program: String,
}

impl Runner {
    pub fn new(program: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        for dir in ["bin", "store", "project"] {
            fs::create_dir(root.path().join(dir)).unwrap();
        }
        let path = root.path().join("bin").join(program);
        fs::write(&path, REPLAY).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            program: path.to_str().unwrap().to_string(),
            root,
        }
    }

    pub fn program(&self) -> &str {
        &self.program
    }

    pub fn project(&self) -> PathBuf {
        self.root.path().join("project")
    }

    pub fn prog(&self, args: &[&str]) -> Value {
        let store = self.root.path().join("store");
        let mut full = vec!["--dir", store.to_str().unwrap()];
        full.extend_from_slice(args);
        let output = prog_in_dir(&self.project(), &full);
        assert!(output.status.success(), "{}", stdout(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// Capture one run; its envelope.
    pub fn capture(&self, args: &[&str], out: &str, err: &str, code: i32) -> Value {
        for (name, text) in [
            ("stdout", out),
            ("stderr", err),
            ("code", &code.to_string()),
        ] {
            fs::write(self.root.path().join("bin").join(name), text).unwrap();
        }
        let mut argv = vec!["run", "--", self.program.as_str()];
        argv.extend_from_slice(args);
        self.prog(&argv)
    }

    /// Run `recipe` with the tool writing `report`, and read its receipt.
    pub fn recipe(
        &self,
        recipe: &[&str],
        args: &[&str],
        report: &str,
        out: &str,
        code: i32,
    ) -> Receipt {
        for (name, text) in [
            ("report", report),
            ("stdout", out),
            ("stderr", ""),
            ("code", &code.to_string()),
        ] {
            fs::write(self.root.path().join("bin").join(name), text).unwrap();
        }
        let lenses = super::first_party_lens_dir();
        let mut argv = vec!["--lens-dir", lenses.to_str().unwrap(), "recipe"];
        argv.extend_from_slice(recipe);
        argv.extend_from_slice(&["--", self.program.as_str()]);
        argv.extend_from_slice(args);
        self.prog(&argv);
        self.receipt()
    }

    /// Capture one run and read its receipt.
    pub fn run(&self, args: &[&str], out: &str, err: &str, code: i32) -> Receipt {
        self.capture(args, out, err, code);
        self.receipt()
    }

    pub fn receipt(&self) -> Receipt {
        let list = self.prog(&["receipt"]);
        Receipt {
            verdict: list["receipts"][0]["verdict"].as_str().unwrap().to_string(),
            text: list["receipts"][0]["text"].as_str().unwrap().to_string(),
        }
    }
}

#[derive(Debug)]
pub struct Receipt {
    pub verdict: String,
    pub text: String,
}

impl Receipt {
    #[track_caller]
    pub fn is(&self, verdict: &str, text: &str) -> &Self {
        assert_eq!(self.verdict, verdict, "{}", self.text);
        assert!(self.text.contains(text), "missing {text:?}: {}", self.text);
        self
    }
}

/// `running N tests` … `test result:` for the given results.
pub fn libtest(tests: &[(&str, &str)]) -> String {
    let count = |wanted: &str| tests.iter().filter(|(_, status)| *status == wanted).count();
    let mut out = format!(
        "\nrunning {} test{}\n",
        tests.len(),
        if tests.len() == 1 { "" } else { "s" }
    );
    for (name, status) in tests {
        out.push_str(&format!("test {name} ... {status}\n"));
    }
    if count("FAILED") > 0 {
        out.push_str("\nfailures:\n");
        for (name, _) in tests.iter().filter(|(_, status)| *status == "FAILED") {
            out.push_str(&format!(
                "\n---- {name} stdout ----\n\nthread '{name}' (1) panicked at src/lib.rs:6:25:\nboom\n"
            ));
        }
        out.push_str("\n\nfailures:\n");
        for (name, _) in tests.iter().filter(|(_, status)| *status == "FAILED") {
            out.push_str(&format!("    {}\n", name.split(" - ").next().unwrap()));
        }
    }
    out.push_str(&format!(
        "\ntest result: {}. {} passed; {} failed; {} ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n",
        if count("FAILED") > 0 { "FAILED" } else { "ok" },
        count("ok"),
        count("FAILED"),
        count("ignored"),
    ));
    out
}

/// Cargo 1.100's start line for a test binary of `package`.
pub fn starts(package: &str, target: &str, hash: &str) -> String {
    let stem = if target.starts_with("unittests") {
        package.to_string()
    } else {
        target.rsplit('/').next().unwrap().replace(".rs", "")
    };
    format!("     Running {target} (target/debug/build/{package}/{hash}/out/{stem}-{hash})\n")
}

/// What `pytest -v` prints for these result lines (`id STATUS`), with the
/// short summary its failures get.
pub fn pytest_v(results: &[&str], summary: &str) -> String {
    let mut out = String::from(
        "============================= test session starts ==============================\nplatform darwin -- Python 3.15.2, pytest-9.2.0, pluggy-1.7.0\ncollecting ... collected 2 items\n\n",
    );
    for line in results {
        out.push_str(&format!("{line:<73}[ 50%]\n"));
    }
    let failed = results
        .iter()
        .filter_map(|line| line.strip_suffix(" FAILED"))
        .collect::<Vec<_>>();
    if !failed.is_empty() {
        out.push_str("\n=================================== FAILURES ===================================\n>       assert 0\nE       assert 0\n\ntests/test_a.py:4: AssertionError\n=========================== short test summary info ============================\n");
        for id in failed {
            out.push_str(&format!("FAILED {id} - assert 0\n"));
        }
    }
    out.push_str(&format!(
        "========================= {summary} in 0.05s =========================\n"
    ));
    out
}
