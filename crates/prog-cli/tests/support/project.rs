//! A temporary project directory with its own store.

use std::{fs, path::Path};

use serde_json::Value;

use super::{prog, stdout};

pub struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn write(&self, name: &str, content: &str) -> String {
        let path = self.path().join(name);
        fs::write(&path, content).unwrap();
        path.to_str().unwrap().to_string()
    }

    pub fn output(&self, args: &[&str]) -> Value {
        let mut full = vec!["--dir", self.path().to_str().unwrap()];
        full.extend_from_slice(args);
        let output = prog(&full);
        assert!(output.status.success(), "{args:?}: {}", stdout(&output));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// Observe `content` as a file and return the full envelope.
    pub fn observe(&self, name: &str, content: &str, extra: &[&str]) -> Value {
        let file = self.write(name, content);
        let mut args = vec!["observe", "--file", &file];
        args.extend_from_slice(extra);
        self.output(&args)
    }

    /// Run a Python program that prints `content` to stdout.
    pub fn run_printing(&self, content: &str) -> Value {
        let data = self.write("stdout.txt", content);
        let script = self.write(
            "print.py",
            "import sys\nsys.stdout.write(open(sys.argv[1]).read())\n",
        );
        self.output(&["run", "--", "python3", &script, &data])
    }
}

pub fn cursor(envelope: &Value) -> &str {
    envelope["cursor"].as_str().expect("envelope has a cursor")
}

pub fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or_default()
}

pub fn kinds(response: &Value) -> Vec<&str> {
    list(response, "findings")
        .iter()
        .filter_map(|finding| finding["kind"].as_str())
        .collect()
}

pub fn warnings(response: &Value) -> String {
    response["warnings"].to_string()
}
