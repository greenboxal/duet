//! Types shared by the runner wrapper, the per-test shim and the broker.
//! These structs are the wire contract: there is no separate schema.

use serde::{Deserialize, Serialize};

/// Identity of a test, stable across runs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct TestKey {
    /// Cargo package name, as written in Cargo.toml.
    pub pkg: String,
    /// Test binary name with `-` normalised to `_`.
    pub bin: String,
    /// Test name inside the binary, e.g. `tests::it_works`.
    pub name: String,
}

impl TestKey {
    pub fn new(pkg: &str, bin: &str, name: &str) -> Self {
        TestKey { pkg: pkg.to_string(), bin: bin.replace('-', "_"), name: name.to_string() }
    }

    /// Same shape nextest prints: `pkg` for the lib target, `pkg::bin` otherwise.
    pub fn binary_id(&self) -> String {
        binary_id(&self.pkg, &self.bin)
    }

    pub fn label(&self) -> String {
        format!("{} {}", self.binary_id(), self.name)
    }

    /// The module path the test sits in, `""` at the root of its binary. Tests are grouped by it.
    pub fn module(&self) -> &str {
        split_name(&self.name).0
    }

    /// The test's folder inside its run's artifact folder: program, modules, then its own name.
    pub fn artifact_path(&self) -> std::path::PathBuf {
        artifact_path(&self.pkg, &self.bin, &self.name)
    }

    /// The test an artifact folder stands for, from its path inside a run's artifact folder:
    /// the reverse of `artifact_path`. Whether such a test exists is for the caller to check.
    /// A program named by one word may be a package's own tests or a bare binary, hence two keys.
    pub fn at_artifact_path(rel: &std::path::Path) -> Vec<TestKey> {
        let mut parts = Vec::new();
        for c in rel.components() {
            match c {
                std::path::Component::Normal(part) => match part.to_str() {
                    Some(part) => parts.push(part.replace("%2F", "/").replace("%2E", ".").replace("%25", "%")),
                    None => return Vec::new(),
                },
                _ => return Vec::new(),
            }
        }
        if parts.len() < 2 {
            return Vec::new();
        }
        let name = parts[1..].join("::");
        match parts[0].split_once("::") {
            Some((pkg, bin)) => vec![TestKey::new(pkg, bin, &name)],
            None => vec![TestKey::new(&parts[0], &parts[0], &name), TestKey::new("", &parts[0], &name)],
        }
    }
}

// How tests are named and where their artifacts go is decided in one place, the shim, which
// has to stand alone.
pub use crate::shim::{artifact_path, binary_id, split_name};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Passed,
    Failed,
    Timeout,
    Ignored,
    /// The run ended while the test was still going (cancelled or lost).
    Interrupted,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RunMeta {
    pub cmd: Vec<String>,
    pub cwd: String,
    pub workspace: String,
    pub branch: Option<String>,
    pub sha: Option<String>,
    pub actor: String,
    pub tty: bool,
    pub parent: Option<String>,
    pub pid: u32,
    /// Whether per-test output is streamed live through the shim.
    pub streaming: bool,
    /// The code this run was started on.
    #[serde(default)]
    pub tree: Option<Tree>,
    /// What the nextest arguments select and configure.
    #[serde(default)]
    pub selection: Selection,
}

/// The nextest arguments of a run, sorted into what they mean. duet passes the
/// arguments on untouched; this is how it knows which slice of the suite a run
/// covered and which runs are comparable.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Selection {
    pub packages: Vec<String>,
    pub exclude: Vec<String>,
    /// `--lib`, `--test name`, `--bins` and the like.
    pub targets: Vec<String>,
    pub features: Vec<String>,
    pub all_features: bool,
    pub no_default_features: bool,
    /// The Cargo profile: `release`, or the value of `--cargo-profile`.
    pub cargo_profile: Option<String>,
    pub target: Option<String>,
    /// The nextest profile (`-P`, or `NEXTEST_PROFILE`).
    pub profile: Option<String>,
    /// Filter expressions (`-E`); nextest runs the union of them.
    pub filtersets: Vec<String>,
    /// Plain name filters given as positional arguments.
    pub filters: Vec<String>,
    pub run_ignored: Option<String>,
    pub partition: Option<String>,
    pub archive: Option<String>,
    /// The arguments that decide what is built and how tests are configured,
    /// verbatim, so a single test can be reproduced under the same conditions.
    pub build_args: Vec<String>,
    /// Arguments after `--`, which go to the test binaries.
    pub test_args: Vec<String>,
}

/// Options of `cargo nextest run` that take a value (from its `--help`, 0.9.115).
const VALUE_OPTS: &[&str] = &[
    "--color",
    "-p",
    "--package",
    "--exclude",
    "--bin",
    "--example",
    "--test",
    "--bench",
    "-F",
    "--features",
    "--build-jobs",
    "--cargo-profile",
    "--target",
    "--target-dir",
    "--manifest-path",
    "--config",
    "--run-ignored",
    "--partition",
    "--platform-filter",
    "-E",
    "--filterset",
    "--filter-expr",
    "-j",
    "--test-threads",
    "--retries",
    "--max-fail",
    "--debugger",
    "--tracer",
    "--no-tests",
    "--stress-count",
    "--stress-duration",
    "--failure-output",
    "--success-output",
    "--status-level",
    "--final-status-level",
    "--show-progress",
    "--max-progress-running",
    "--message-format",
    "--message-format-version",
    "--archive-file",
    "--archive-format",
    "--extract-to",
    "--cargo-metadata",
    "--workspace-remap",
    "--binaries-metadata",
    "--target-dir-remap",
    "--config-file",
    "--tool-config-file",
    "-P",
    "--profile",
    "-Z",
];

/// Options (with or without a value) that change what is built or how tests are configured.
const BUILD_OPTS: &[&str] = &[
    "-F",
    "--features",
    "--all-features",
    "--no-default-features",
    "--cargo-profile",
    "-r",
    "--release",
    "--target",
    "--target-dir",
    "--manifest-path",
    "--config",
    "-Z",
    "--frozen",
    "--locked",
    "--offline",
    "--ignore-rust-version",
    "--archive-file",
    "--archive-format",
    "--extract-to",
    "--extract-overwrite",
    "--persist-extract-tempdir",
    "--cargo-metadata",
    "--binaries-metadata",
    "--workspace-remap",
    "--target-dir-remap",
    "--config-file",
    "--tool-config-file",
    "-P",
    "--profile",
    "--build-jobs",
];

impl Selection {
    /// Reads the arguments given to `cargo nextest run`.
    pub fn parse(args: &[String], env_profile: Option<String>) -> Selection {
        let mut sel = Selection { profile: env_profile.filter(|p| !p.is_empty()), ..Selection::default() };
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            if arg == "--" {
                sel.test_args = it.cloned().collect();
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                sel.filters.push(arg.clone());
                continue;
            }
            // `--opt=value`, `-Xvalue` and `--opt value` all name one option and one value.
            let (opt, attached) = match arg.split_once('=') {
                Some((o, v)) if arg.starts_with("--") => (o.to_string(), Some(v.to_string())),
                _ if !arg.starts_with("--") && arg.len() > 2 && VALUE_OPTS.contains(&&arg[..2]) => {
                    (arg[..2].to_string(), Some(arg[2..].trim_start_matches('=').to_string()))
                }
                _ => (arg.clone(), None),
            };
            let takes_value = VALUE_OPTS.contains(&opt.as_str());
            let mut tokens = vec![arg.clone()];
            let value = match attached {
                Some(v) => Some(v),
                None if takes_value => it.next().inspect(|v| tokens.push((*v).clone())).cloned(),
                None => None,
            };
            if BUILD_OPTS.contains(&opt.as_str()) {
                sel.build_args.extend(tokens);
            }
            let v = value.unwrap_or_default();
            match opt.as_str() {
                "-p" | "--package" => sel.packages.push(v),
                "--exclude" => sel.exclude.push(v),
                "--lib" | "--bins" | "--examples" | "--tests" | "--benches" | "--all-targets" => sel.targets.push(opt.clone()),
                "--bin" | "--example" | "--test" | "--bench" => sel.targets.push(format!("{opt} {v}")),
                "-F" | "--features" => sel.features.extend(v.split([',', ' ']).filter(|f| !f.is_empty()).map(str::to_string)),
                "--all-features" => sel.all_features = true,
                "--no-default-features" => sel.no_default_features = true,
                "-r" | "--release" => sel.cargo_profile = Some("release".into()),
                "--cargo-profile" => sel.cargo_profile = Some(v),
                "--target" => sel.target = Some(v),
                "-P" | "--profile" => sel.profile = Some(v),
                "-E" | "--filterset" | "--filter-expr" => sel.filtersets.push(v),
                "--run-ignored" => sel.run_ignored = Some(v),
                "--partition" => sel.partition = Some(v),
                "--archive-file" => sel.archive = Some(v),
                _ => {}
            }
        }
        sel.features.sort();
        sel.features.dedup();
        sel
    }

    /// Runs with the same configuration build the same tests the same way, so
    /// their results can be compared. Which tests were selected is not part of it.
    pub fn config(&self) -> String {
        let mut parts = Vec::new();
        if self.all_features {
            parts.push("all-features".to_string());
        }
        if self.no_default_features {
            parts.push("no-default-features".to_string());
        }
        if !self.features.is_empty() {
            parts.push(format!("features={}", self.features.join(",")));
        }
        parts.extend(self.cargo_profile.iter().filter(|p| *p != "dev" && *p != "test").cloned());
        parts.extend(self.target.iter().map(|t| format!("target={t}")));
        parts.extend(self.profile.iter().filter(|p| *p != "default").map(|p| format!("profile={p}")));
        if parts.is_empty() {
            "default".into()
        } else {
            parts.join(" ")
        }
    }

    /// Whether the run covers only part of the suite.
    pub fn is_partial(&self) -> bool {
        !(self.packages.is_empty()
            && self.exclude.is_empty()
            && self.targets.is_empty()
            && self.filtersets.is_empty()
            && self.filters.is_empty()
            && self.partition.is_none())
    }

    /// One line saying which slice of the suite was asked for, or `None` for all of it.
    pub fn describe(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.packages.is_empty() {
            parts.push(format!("packages {}", self.packages.join(", ")));
        }
        if !self.exclude.is_empty() {
            parts.push(format!("excluding {}", self.exclude.join(", ")));
        }
        if !self.targets.is_empty() {
            parts.push(self.targets.join(" "));
        }
        if !self.filtersets.is_empty() {
            parts.push(format!("filter {}", self.filtersets.join(" | ")));
        }
        if !self.filters.is_empty() {
            parts.push(format!("names matching {}", self.filters.join(", ")));
        }
        parts.extend(self.partition.iter().map(|p| format!("partition {p}")));
        parts.extend(self.run_ignored.iter().filter(|r| *r != "default").map(|r| format!("ignored tests: {r}")));
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// A fingerprint of the working tree when a run started.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Tree {
    /// Full HEAD commit; empty before the first commit.
    pub head: String,
    /// Short hash of HEAD plus every uncommitted change. Equal ids mean the same code.
    pub id: String,
    /// Uncommitted files (modified, staged, deleted or untracked) with a hash of their contents.
    pub dirty: Vec<Changed>,
    /// There were more uncommitted files than `dirty` lists.
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Changed {
    pub path: String,
    /// Git blob hash of the file, or `gone` when it was deleted.
    pub blob: String,
}

/// Quotes an argument for display, so a command line can be pasted back into a shell.
pub fn quote(a: &str) -> String {
    if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@,+%".contains(c)) {
        a.to_string()
    } else {
        format!("'{}'", a.replace('\'', "'\\''"))
    }
}

impl RunMeta {
    pub fn cmd_line(&self) -> String {
        self.cmd.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
    }

    /// For example `main@1a2b3c4`, or `main@1a2b3c4 +3 files ~9f2e41` with uncommitted changes.
    pub fn tree_label(&self) -> Option<String> {
        let mut s = match (&self.branch, &self.sha) {
            (Some(b), Some(sha)) => format!("{b}@{sha}"),
            (Some(b), None) => b.clone(),
            (None, Some(sha)) => sha.clone(),
            (None, None) => return None,
        };
        if let Some(t) = self.tree.as_ref().filter(|t| !t.dirty.is_empty()) {
            let n = t.dirty.len();
            let more = if t.truncated { "+" } else { "" };
            let id: String = t.id.chars().take(6).collect();
            s.push_str(&format!(" +{n}{more} file{} ~{id}", if n == 1 && !t.truncated { "" } else { "s" }));
        }
        Some(s)
    }
}

/// First line on every connection to the broker socket.
// Parsed once per connection and consumed at once: the size difference does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Hello {
    /// A `duet run` process. Followed by `RunMsg` lines.
    Run { meta: RunMeta },
    /// One test process. Followed by binary output frames (see `FRAME_HDR`).
    Stream { run: String, test: TestKey, pid: u32 },
    /// nextest asking a test binary which tests it contains. Followed by the same frames.
    List { run: String, pkg: String, bin: String, ignored: bool },
}

#[derive(Serialize, Deserialize, Debug)]
pub struct RunAck {
    pub run: String,
    pub url: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum RunMsg {
    Total {
        count: u32,
    },
    Started {
        test: TestKey,
    },
    Finished {
        test: TestKey,
        status: Status,
        duration: f64,
        attempt: u32,
        output: Option<String>,
    },
    Console {
        text: String,
    },
    /// The runner was interrupted (Ctrl-C or a signal); nextest is winding down.
    Interrupted,
    End {
        exit_code: i32,
    },
}

/// Output frame header: stream (1 = stdout, 2 = stderr), unix micros (u64 LE), length (u32 LE).
pub const FRAME_HDR: usize = 13;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_id_matches_nextest() {
        assert_eq!(TestKey::new("alpha", "alpha", "t").binary_id(), "alpha");
        assert_eq!(TestKey::new("beta-crate", "beta_crate", "t").binary_id(), "beta-crate");
        assert_eq!(TestKey::new("alpha", "it", "t").label(), "alpha::it t");
        // The shim sees a file name, the JSON feed a target name: both must give one key.
        assert_eq!(TestKey::new("a", "my-test", "t"), TestKey::new("a", "my_test", "t"));
    }

    #[test]
    fn a_test_name_splits_into_module_path_and_test() {
        assert_eq!(split_name("it_works"), ("", "it_works"));
        assert_eq!(split_name("tests::it_works"), ("tests", "it_works"));
        assert_eq!(split_name("ir::walk::control_tests::after_pe::and_outcomes"), ("ir::walk::control_tests::after_pe", "and_outcomes"));
        // What follows the first character that cannot be in a path is never split.
        assert_eq!(split_name("cases::parse(\"a::b\")"), ("cases", "parse(\"a::b\")"));
        assert_eq!(split_name("reads a::b"), ("", "reads a::b"));
        assert_eq!(split_name("tests::generic::<u8>::max"), ("tests::generic", "<u8>::max"));
        // A separator with nothing on one side is not one.
        assert_eq!(split_name("::odd"), ("", "::odd"));
        assert_eq!(split_name("odd::"), ("", "odd::"));
        assert_eq!(TestKey::new("p", "b", "m::n::t").module(), "m::n");
    }

    #[test]
    fn a_tests_artifact_folder_follows_its_name_and_leads_back_to_it() {
        use std::path::Path;
        let path = |pkg: &str, bin: &str, name: &str| TestKey::new(pkg, bin, name).artifact_path();
        assert_eq!(path("mycrate", "mycrate", "it_works"), Path::new("mycrate/it_works"));
        assert_eq!(path("my-crate", "my_crate", "walk::tests::it_works"), Path::new("my-crate/walk/tests/it_works"));
        assert_eq!(path("mycrate", "integration", "a::b"), Path::new("mycrate::integration/a/b"));
        // What cannot be a file name is spelled out, so two tests never share a folder.
        assert_eq!(path("p", "p", "reads data/a.txt"), Path::new("p/reads data%2Fa.txt"));
        assert_eq!(path("p", "p", "50%_done"), Path::new("p/50%25_done"));
        assert_eq!(path("p", "p", ".."), Path::new("p/%2E%2E"));
        assert_eq!(path("p", "p", "cases::parse(\"a::b\")"), Path::new("p/cases/parse(\"a::b\")"));

        for key in [
            TestKey::new("my-crate", "my_crate", "walk::tests::it_works"),
            TestKey::new("mycrate", "integration", "a::b"),
            TestKey::new("", "bare", "t"),
            TestKey::new("p", "p", "reads data/a.txt"),
            TestKey::new("p", "p", "50%_done"),
            TestKey::new("p", "p", "tests::generic::<u8>::max"),
        ] {
            assert!(TestKey::at_artifact_path(&key.artifact_path()).contains(&key), "{key:?}");
        }
        // The program's own folder, and anything outside the tree, is no test.
        assert!(TestKey::at_artifact_path(Path::new("mycrate")).is_empty());
        assert!(TestKey::at_artifact_path(Path::new("../mycrate/t")).is_empty());
    }

    #[test]
    fn sorts_nextest_arguments_into_selection_and_configuration() {
        let args: Vec<String> = [
            "-p",
            "db",
            "--package=api",
            "-Fserde,tls",
            "--features",
            "extra",
            "--release",
            "-E",
            "test(/migr/)",
            "--filterset=package(db)",
            "-P",
            "ci",
            "--partition",
            "count:1/4",
            "--run-ignored",
            "all",
            "--no-fail-fast",
            "--retries",
            "2",
            "--test",
            "it",
            "up_down",
            "--",
            "--nocapture",
            "-p",
        ]
        .iter()
        .map(|a| a.to_string())
        .collect();
        let s = Selection::parse(&args, Some("env-profile".into()));
        assert_eq!(s.packages, ["db", "api"]);
        assert_eq!(s.features, ["extra", "serde", "tls"]);
        assert_eq!(s.cargo_profile.as_deref(), Some("release"));
        assert_eq!(s.profile.as_deref(), Some("ci"), "the flag wins over the environment");
        assert_eq!(s.filtersets, ["test(/migr/)", "package(db)"]);
        // The value of an option that takes one is never mistaken for a name filter.
        assert_eq!(s.filters, ["up_down"]);
        assert_eq!(s.targets, ["--test it"]);
        assert_eq!(s.partition.as_deref(), Some("count:1/4"));
        assert_eq!(s.test_args, ["--nocapture", "-p"]);
        assert_eq!(s.build_args, ["-Fserde,tls", "--features", "extra", "--release", "-P", "ci"]);
        assert_eq!(s.config(), "features=extra,serde,tls release profile=ci");
        assert!(s.is_partial());

        let all = Selection::parse(&["--no-fail-fast".to_string()], None);
        assert_eq!((all.config().as_str(), all.is_partial(), all.describe()), ("default", false, None));
        assert_eq!(Selection::parse(&[], Some("ci".into())).config(), "profile=ci");
    }

    #[test]
    fn the_shim_speaks_the_same_protocol() {
        // The shim builds its greeting by hand to stay free of dependencies.
        assert_eq!(crate::shim::FRAME_HDR, FRAME_HDR);
        let line = crate::shim::hello_line("r7", "beta-crate", "my-test", "mod::weird \"name\"\t\\", 42);
        let Hello::Stream { run, test, pid } = serde_json::from_str(&line).unwrap() else { panic!("not a stream greeting") };
        assert_eq!((run.as_str(), pid), ("r7", 42));
        assert_eq!(test, TestKey::new("beta-crate", "my-test", "mod::weird \"name\"\t\\"));
        let line = crate::shim::list_line("r7", "beta-crate", "my-test", true);
        assert!(matches!(serde_json::from_str(&line).unwrap(), Hello::List { ignored: true, bin, .. } if bin == "my_test"));
    }

    #[test]
    fn command_line_is_shell_quoted() {
        assert_eq!(quote("--no-fail-fast"), "--no-fail-fast");
        assert_eq!(quote("not test(x)"), "'not test(x)'");
        assert_eq!(quote("it's"), "'it'\\''s'");
    }
}
