//! duet: share one cargo-nextest run between your terminal, a live web page
//! and your coding agents.

mod broker;
mod client;
mod failure;
mod paths;
mod proto;
mod run;
mod shim;

use std::io::IsTerminal;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;

use client::Ctx;

#[derive(Parser)]
#[command(name = "duet", version, about = "Share one cargo-nextest run between your terminal, a live web page and your agents")]
struct Cli {
    /// Name shown to the other participants [default: your user name on a terminal, otherwise "agent"]
    #[arg(long = "as", global = true, env = "DUET_ACTOR", value_name = "NAME")]
    actor: Option<String>,

    /// Print JSON instead of text
    #[arg(long, global = true)]
    json: bool,

    /// ANSI colour codes. For `run`: whether tests are asked to emit them. For `show`, `tail` and
    /// `console`: whether they are kept in the output [auto: kept on a terminal, stripped otherwise]
    #[arg(long, global = true, env = "DUET_ANSI", value_enum, default_value = "auto", value_name = "WHEN")]
    ansi: Ansi,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
enum Ansi {
    Auto,
    Always,
    Never,
}

#[derive(Args)]
struct Scope {
    /// Run to act on [default: the newest run of this workspace]
    #[arg(long, short, value_name = "ID")]
    run: Option<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run `cargo nextest run` with these arguments and share it
    Run {
        /// Start in the background and return at once; follow with `duet wait`
        #[arg(long)]
        detach: bool,
        /// Do not wrap test processes: no live output, statuses only
        #[arg(long)]
        no_stream: bool,
        #[arg(long, hide = true)]
        parent: Option<String>,
        /// Passed to `cargo nextest run` unchanged
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "NEXTEST_ARGS")]
        args: Vec<String>,
    },
    /// Snapshot of a run: counts, failures, what is running, notes
    Status {
        #[command(flatten)]
        scope: Scope,
    },
    /// Block until something needs attention, then print only what is new
    Wait {
        #[command(flatten)]
        scope: Scope,
        /// `failure`: a new failure, a note from someone else, or the end of the run. `done`: only the end
        #[arg(long, default_value = "failure", value_parser = ["failure", "done"])]
        until: String,
        /// Give up after this many seconds and report what is known
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Failed tests grouped by cause, with a command to reproduce each
    Failures {
        #[command(flatten)]
        scope: Scope,
    },
    /// Compare two runs: what was fixed, what regressed, and which files changed
    Diff {
        /// The earlier run [default: the one before B in the same workspace]
        a: Option<String>,
        /// The later run [default: the newest run of this workspace]
        b: Option<String>,
    },
    /// What all runs of this workspace add up to: the last result of every test
    Suite {
        /// Build configuration to report on [default: that of the newest run]
        #[arg(long)]
        config: Option<String>,
        #[command(flatten)]
        scope: Scope,
    },
    /// The tests that took longest
    Slowest {
        /// How many to list
        #[arg(long, default_value_t = 15)]
        top: usize,
        #[command(flatten)]
        scope: Scope,
    },
    /// The catalog: every test known in this workspace, with its state and recent results
    Tests {
        /// Part of a test name
        find: Option<String>,
        #[arg(long, conflicts_with_all = ["unstable", "never_run", "gone"])]
        failing: bool,
        /// Tests whose result flipped although the code was identical
        #[arg(long)]
        unstable: bool,
        /// Tests nextest lists that have not run yet
        #[arg(long)]
        never_run: bool,
        /// Tests that ran once but are no longer in the code
        #[arg(long)]
        gone: bool,
        /// Longest first
        #[arg(long)]
        slowest: bool,
        #[arg(long, default_value_t = 30)]
        top: usize,
        /// Build configuration [default: that of the newest run]
        #[arg(long)]
        config: Option<String>,
    },
    /// One test across runs: every recorded result, newest first
    History {
        /// A handle such as t42, or part of the test name
        test: String,
        #[arg(long, default_value_t = 20)]
        top: usize,
    },
    /// Put a finished run away: out of the default view, still on disk
    Archive {
        #[command(flatten)]
        scope: Scope,
    },
    /// Bring an archived run back into view
    Restore { run: String },
    /// Delete a run and its recorded output for good (its results stay in the test history)
    Delete { run: String },
    /// One test in full: failure, notes and the tail of its output
    Show {
        /// A handle such as t3, or part of the test name
        test: String,
        #[command(flatten)]
        scope: Scope,
        /// Number of output lines to show
        #[arg(long, default_value_t = 60)]
        tail: usize,
        /// Show all output
        #[arg(long)]
        all: bool,
        /// Only output lines matching this regular expression
        #[arg(long, value_name = "REGEX")]
        grep: Option<String>,
        /// Only one stream
        #[arg(long, value_parser = ["out", "err"])]
        stream: Option<String>,
        /// Output of an earlier attempt of a retried test
        #[arg(long)]
        attempt: Option<u32>,
    },
    /// Files tests left in their artifact folders (`DUET_ARTIFACTS`), and where they are on disk
    Artifacts {
        /// A handle such as t3, or part of the test name [default: every test that left files]
        test: Option<String>,
        #[command(flatten)]
        scope: Scope,
        /// Print only the folder, for use in a script: `ls "$(duet artifacts t3 --path)"`
        #[arg(long)]
        path: bool,
        /// How many tests, or files of one test, to list
        #[arg(long, default_value_t = 30)]
        top: usize,
    },
    /// Output of a test since you last looked; blocks while there is none
    Tail {
        /// A handle such as t3, or part of the test name
        test: String,
        #[command(flatten)]
        scope: Scope,
        /// Keep waiting until a line matches this regular expression
        #[arg(long, value_name = "REGEX")]
        until: Option<String>,
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
    /// nextest's own output (build errors, warnings), when the run had no terminal
    Console {
        #[command(flatten)]
        scope: Scope,
        #[arg(long, default_value_t = 80)]
        tail: usize,
    },
    /// Leave a note on a test (`duet note t3 "text"`) or on the run (`duet note "text"`)
    Note {
        first: String,
        second: Option<String>,
        #[command(flatten)]
        scope: Scope,
    },
    /// Say you are working on a test, so others do not pick it up
    Claim {
        test: String,
        /// Give the claim up
        #[arg(long)]
        release: bool,
        #[command(flatten)]
        scope: Scope,
    },
    /// Terminate one running test; nextest reports it as failed
    Kill {
        test: String,
        #[command(flatten)]
        scope: Scope,
    },
    /// Stop a run, as Ctrl-C would
    Cancel {
        #[command(flatten)]
        scope: Scope,
    },
    /// Run a past run again, as a new run linked to it
    Rerun {
        /// Only the tests that failed
        #[arg(long)]
        failed: bool,
        #[arg(long)]
        detach: bool,
        #[command(flatten)]
        scope: Scope,
    },
    /// List recent runs
    Runs {
        /// Include archived runs
        #[arg(long)]
        archived: bool,
        /// Across every workspace, not just this one
        #[arg(long)]
        all: bool,
    },
    /// Print the link to the live page, and open it when on a terminal
    Open {
        #[command(flatten)]
        scope: Scope,
    },
    /// Manage the background broker
    Broker {
        #[arg(value_parser = ["status", "start", "stop", "restart", "run"], default_value = "status")]
        action: String,
    },
}

/// The usual terminal conventions, in order: `NO_COLOR` turns colour off,
/// `CLICOLOR_FORCE` or `FORCE_COLOR` turn it on even into a pipe, and otherwise
/// colour is for terminals that are not `TERM=dumb` and not `CLICOLOR=0`.
/// Decides whether output read back (`show`, `tail`, `console`) keeps its escapes.
fn auto_color(env: &dyn Fn(&str) -> Option<String>, stdout_is_terminal: bool) -> bool {
    let set = |name: &str| env(name).is_some_and(|v| !v.is_empty());
    let on = |name: &str| env(name).is_some_and(|v| !v.is_empty() && v != "0");
    if set("NO_COLOR") {
        return false;
    }
    let forced = on("CLICOLOR_FORCE") || on("FORCE_COLOR");
    let plain_terminal = env("TERM").is_some_and(|t| t == "dumb") || env("CLICOLOR").is_some_and(|v| v == "0");
    forced || (stdout_is_terminal && !plain_terminal)
}

fn main() {
    // Fast path: nextest launches every test through `duet __shim <binary> <args>`.
    let mut raw = std::env::args_os().skip(1);
    if raw.next().is_some_and(|a| a == "__shim") {
        shim::main(raw.collect());
    }

    let cli = Cli::parse();
    let actor = paths::actor(cli.actor);
    // Reading: keep escapes when a person is looking at a terminal. Running: ask tests for
    // colour unless the user opted out, here or through the NO_COLOR convention.
    // `keep`: whether output read back keeps its escapes. `color`: whether a run asks cargo,
    // nextest and the tests for colour; left open here because it depends on where the run's
    // own output goes (see `run::wants_color`).
    let (keep, color) = match cli.ansi {
        Ansi::Always => (true, Some(true)),
        Ansi::Never => (false, Some(false)),
        Ansi::Auto => {
            let env = |name: &str| std::env::var(name).ok();
            (auto_color(&env, std::io::stdout().is_terminal()), None)
        }
    };
    let ctx = |scope: Scope| Ctx { actor: actor.clone(), json: cli.json, run: scope.run, ansi: keep, color };
    let s = |v: &str| v.to_string();

    let code = match cli.cmd {
        Cmd::Run { detach, no_stream, parent, args } => {
            run::run(run::RunOpts { args, detach, no_stream, actor: actor.clone(), parent, json: cli.json, color })
        }
        Cmd::Status { scope } => ctx(scope).query("/api/agent/status", &[], 30),
        Cmd::Wait { scope, until, timeout } => {
            ctx(scope).query("/api/agent/wait", &[("until", until), ("timeout", timeout.to_string())], timeout + 15)
        }
        Cmd::Failures { scope } => ctx(scope).query("/api/agent/failures", &[], 30),
        Cmd::Suite { config, scope } => {
            let p: Vec<(&str, String)> = config.map(|c| ("config", c)).into_iter().collect();
            ctx(scope).query("/api/agent/suite", &p, 60)
        }
        Cmd::Slowest { top, scope } => ctx(scope).query("/api/agent/slowest", &[("tail", top.to_string())], 30),
        Cmd::Diff { a, b } => {
            let p: Vec<(&str, String)> = a.map(|a| ("a", a)).into_iter().collect();
            ctx(Scope { run: b }).query("/api/agent/diff", &p, 30)
        }
        Cmd::Show { test, scope, tail, all, grep, stream, attempt } => {
            let mut p = vec![("test", test), ("tail", tail.to_string()), ("all", all.to_string())];
            p.extend(grep.map(|g| ("grep", g)));
            p.extend(stream.map(|v| ("stream", v)));
            p.extend(attempt.map(|a| ("attempt", a.to_string())));
            ctx(scope).query("/api/agent/show", &p, 30)
        }
        Cmd::Artifacts { test, scope, path, top } => {
            let mut p = vec![("tail", top.to_string()), ("path_only", path.to_string())];
            p.extend(test.map(|t| ("test", t)));
            ctx(scope).query("/api/agent/artifacts", &p, 30)
        }
        Cmd::Tail { test, scope, until, timeout } => {
            let mut p = vec![("test", test), ("timeout", timeout.to_string())];
            p.extend(until.map(|u| ("until", u)));
            ctx(scope).query("/api/agent/tail", &p, timeout + 15)
        }
        Cmd::Console { scope, tail } => ctx(scope).query("/api/agent/console", &[("tail", tail.to_string())], 30),
        Cmd::Note { first, second, scope } => match second {
            Some(text) => ctx(scope).action("/api/note", json!({"test": first, "text": text})),
            None => ctx(scope).action("/api/note", json!({"text": first})),
        },
        Cmd::Claim { test, release, scope } => ctx(scope).action("/api/claim", json!({"test": test, "release": release})),
        Cmd::Kill { test, scope } => ctx(scope).action("/api/kill", json!({"test": test})),
        Cmd::Cancel { scope } => ctx(scope).action("/api/cancel", json!({})),
        Cmd::Rerun { failed, detach, scope } => ctx(scope).rerun(failed, detach),
        Cmd::Runs { all, archived } => {
            ctx(Scope { run: None }).query("/api/agent/runs", &[("all", all.to_string()), ("archived", archived.to_string())], 30)
        }
        Cmd::Tests { find, failing, unstable, never_run, gone, slowest, top, config } => {
            let filter = if failing {
                "failing"
            } else if unstable {
                "unstable"
            } else if never_run {
                "never"
            } else if gone {
                "gone"
            } else {
                "all"
            };
            let mut p = vec![("sec", s(filter)), ("tail", top.to_string())];
            p.extend(find.map(|f| ("find", f)));
            p.extend(config.map(|c| ("config", c)));
            if slowest {
                p.push(("sort", s("duration")));
            }
            ctx(Scope { run: None }).query("/api/agent/tests", &p, 60)
        }
        Cmd::History { test, top } => {
            ctx(Scope { run: None }).query("/api/agent/history", &[("test", test), ("tail", top.to_string())], 60)
        }
        Cmd::Archive { scope } => ctx(scope).action("/api/archive", json!({})),
        Cmd::Restore { run } => ctx(Scope { run: Some(run) }).action("/api/archive", json!({"release": true})),
        Cmd::Delete { run } => ctx(Scope { run: Some(run) }).action("/api/delete", json!({})),
        Cmd::Open { scope } => ctx(scope).open(),
        Cmd::Broker { action } => client::broker(&s(&action)),
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::auto_color;

    fn with(vars: &[(&str, &str)], tty: bool) -> bool {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        auto_color(&|name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()), tty)
    }

    #[test]
    fn colour_follows_the_terminal_conventions() {
        // A person at a terminal gets colour; a pipe (an agent, a file) gets plain text.
        assert!(with(&[("TERM", "xterm-256color")], true));
        assert!(!with(&[("TERM", "xterm-256color")], false));
        // NO_COLOR wins over everything.
        assert!(!with(&[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")], true));
        assert!(with(&[("NO_COLOR", "")], true), "an empty NO_COLOR does not count");
        // Forcing reaches into pipes.
        assert!(with(&[("CLICOLOR_FORCE", "1")], false));
        assert!(with(&[("FORCE_COLOR", "3")], false));
        assert!(!with(&[("FORCE_COLOR", "0")], false));
        // Terminals that cannot or should not show it.
        assert!(!with(&[("TERM", "dumb")], true));
        assert!(!with(&[("CLICOLOR", "0")], true));
    }
}
