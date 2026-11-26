//! The broker's model, sized for large suites and many runs.
//!
//! Three things keep memory flat while the broker stays up:
//! - Test output lives in each run's `output.bin`; memory holds only where each chunk is.
//! - Finished runs are unloaded down to a summary and replayed from `events.jsonl` on demand.
//! - Comparisons use one inventory per workspace (the last result of every test),
//!   not a copy of history per run.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::failure::{self, Failure};
use crate::paths::now;
use crate::proto::{quote, RunMeta, Status, TestKey};

/// Bumped when the files of a run change shape; older runs are discarded.
const FORMAT: u32 = 3;
/// Output kept per test; anything past it is dropped.
const MAX_TEST_BYTES: u64 = 16 << 20;
/// Finished runs held in full in memory. The rest are summaries.
const MAX_LOADED: usize = 2;
/// Tests worth showing without opening a run (failures first), kept in its summary.
const BRIEF_CAP: usize = 300;

/// Version of what a summary derives from a run's log, such as the reason a test failed.
/// When duet learns to read more out of the same log, this goes up and every summary is
/// rebuilt from its log at the next start. The logs themselves stay as they are.
const DERIVED: u32 = 2;

/// nextest's exit codes for "some tests failed" and "the build failed".
const EXIT_TESTS_FAILED: i32 = 100;
const EXIT_BUILD_FAILED: i32 = 101;

fn keep_runs() -> usize {
    std::env::var("DUET_KEEP_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(500).max(2)
}

/// One line of a run's `events.jsonl`.
// `Run` is the large variant and occurs once per run, so boxing it would buy nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Rec {
    Run {
        id: String,
        meta: RunMeta,
        at: f64,
        #[serde(default)]
        format: u32,
    },
    Total {
        count: u32,
    },
    Started {
        test: TestKey,
        at: f64,
    },
    /// A test process (one attempt) started.
    Proc {
        test: TestKey,
        pid: u32,
        at: f64,
    },
    /// Where one chunk of a test's output sits in `output.bin`.
    Out {
        i: usize,
        a: u32,
        s: u8,
        at: f64,
        off: u64,
        len: u32,
    },
    ProcEnd {
        i: usize,
        at: f64,
    },
    Finished {
        test: TestKey,
        status: Status,
        duration: f64,
        attempt: u32,
        at: f64,
        /// The test's last known result before this run, recorded so that a
        /// replay shows the same comparison whatever happened since.
        #[serde(default)]
        prev: Option<Last>,
        /// Whether the workspace had any earlier results at all.
        #[serde(default)]
        history: bool,
    },
    Console {
        x: String,
    },
    /// `exit_code` is absent when the runner vanished without finishing.
    End {
        exit_code: Option<i32>,
        at: f64,
    },
    Note {
        test: Option<usize>,
        actor: String,
        text: String,
        at: f64,
    },
    Claim {
        i: usize,
        actor: Option<String>,
        at: f64,
    },
    Killed {
        i: usize,
        actor: String,
        at: f64,
    },
    Cancel {
        actor: String,
        at: f64,
    },
    /// Put away (hidden from the page's default view) or brought back. The run stays on disk.
    Archive {
        on: bool,
        actor: String,
        at: f64,
    },
    /// The workspace-wide number of a test, which makes its handle the same in every run.
    Id {
        i: usize,
        id: u32,
    },
    /// What a test left in its artifact folder when it finished: how many files, and their size.
    Artifacts {
        i: usize,
        files: u32,
        bytes: u64,
    },
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    Passed,
    Failed,
    Cancelled,
    Lost,
}

impl RunState {
    pub fn name(self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Passed => "passed",
            RunState::Failed => "failed",
            RunState::Cancelled => "cancelled",
            RunState::Lost => "lost",
        }
    }
}

/// The last known result of a test: an inventory entry, and what a later run is compared with.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Last {
    pub run: String,
    pub status: Status,
    /// Tree id of that run, to tell a code change from a flip on identical code.
    pub tree: Option<String>,
    pub summary: Option<String>,
    #[serde(default)]
    pub at: f64,
}

/// How a test's result compares with its last known one.
#[derive(Serialize, Clone, Debug)]
pub struct Change {
    /// `fixed`, `regressed`, `still_failing` or `new_failure`.
    pub kind: &'static str,
    /// The earlier run it is compared with.
    pub since: Option<String>,
    /// The result flipped although the code is identical: the test is unstable.
    pub same_code: bool,
    /// Still failing, but not in the same way as before.
    pub differs: bool,
    /// The earlier failure, in one line.
    pub was: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone, Copy)]
pub struct ChangeCounts {
    pub fixed: u32,
    pub regressed: u32,
    pub still_failing: u32,
    pub new_failure: u32,
    /// Flipped with no code change (a subset of fixed and regressed).
    pub unstable: u32,
}

fn compare(prev: Option<&Last>, tree: Option<&str>, t: &Test) -> Option<Change> {
    let failing = t.is_failure();
    // A test someone killed says nothing about the code.
    if (!failing && t.status != Status::Passed) || t.killed_by.is_some() {
        return None;
    }
    let Some(p) = prev else {
        return (failing && t.history).then_some(Change { kind: "new_failure", since: None, same_code: false, differs: false, was: None });
    };
    let kind = match (matches!(p.status, Status::Failed | Status::Timeout), failing) {
        (true, false) => "fixed",
        (false, true) => "regressed",
        (true, true) => "still_failing",
        (false, false) => return None,
    };
    // Line numbers shift with every edit, so failures are compared by message.
    let now = t.failure.as_ref().map(|f| f.summary.as_str());
    Some(Change {
        kind,
        since: Some(p.run.clone()),
        same_code: kind != "still_failing" && tree.is_some() && p.tree.as_deref() == tree,
        differs: kind == "still_failing" && p.summary.as_deref() != now,
        was: p.summary.clone(),
    })
}

/// Where one chunk of output sits in the run's `output.bin`.
#[derive(Clone, Copy)]
pub struct ChunkRef {
    /// Attempt number, starting at 1.
    pub a: u32,
    /// 1 = stdout, 2 = stderr.
    pub s: u8,
    pub at: f64,
    pub off: u64,
    pub len: u32,
}

/// What one participant has been shown of a test.
#[derive(Default, Clone)]
pub struct Seen {
    pub opened: bool,
}

pub struct Test {
    pub i: usize,
    pub key: TestKey,
    pub status: Status,
    pub attempt: u32,
    pub procs: u32,
    pub started_at: Option<f64>,
    pub duration: Option<f64>,
    /// Set while the test process is alive.
    pub pid: Option<u32>,
    /// The most recent process, alive or not.
    last_pid: Option<u32>,
    pub chunks: Vec<ChunkRef>,
    bytes: u64,
    pub truncated: bool,
    pub last_line: String,
    pub failure: Option<Failure>,
    prev: Option<Last>,
    history: bool,
    pub change: Option<Change>,
    pub claim: Option<String>,
    pub killed_by: Option<String>,
    pub seen: BTreeMap<String, Seen>,
    pub ver: u64,
    pub finished_ver: u64,
    /// Last change a page must hear about even if the test is a plain pass.
    pub attn_ver: u64,
    /// Number of the test in its workspace; 0 until assigned.
    pub id: u32,
    /// Files the test left in its artifact folder, and their size together.
    pub artifacts: Option<(u32, u64)>,
}

impl Test {
    fn new(i: usize, key: TestKey, ver: u64) -> Self {
        Test {
            i,
            key,
            status: Status::Running,
            attempt: 1,
            procs: 0,
            started_at: None,
            duration: None,
            pid: None,
            last_pid: None,
            chunks: Vec::new(),
            bytes: 0,
            truncated: false,
            last_line: String::new(),
            failure: None,
            prev: None,
            history: false,
            change: None,
            claim: None,
            killed_by: None,
            seen: BTreeMap::new(),
            ver,
            finished_ver: 0,
            attn_ver: 0,
            id: 0,
            artifacts: None,
        }
    }

    /// `t<number>`, where the number belongs to the test across all runs of its workspace.
    pub fn handle(&self) -> String {
        format!("t{}", self.id)
    }

    pub fn is_failure(&self) -> bool {
        matches!(self.status, Status::Failed | Status::Timeout)
    }

    pub fn flaky(&self) -> bool {
        self.status == Status::Passed && self.attempt > 1
    }

    /// Which list the test belongs to on the page.
    pub fn section(&self) -> &'static str {
        match self.status {
            Status::Failed | Status::Timeout => "failed",
            Status::Running => "running",
            Status::Passed if self.change.as_ref().is_some_and(|c| c.kind == "fixed") => "fixed",
            Status::Passed => "passed",
            Status::Ignored | Status::Interrupted => "other",
        }
    }

    /// The command that runs only this test, built and configured as its run was.
    pub fn repro(&self, meta: &RunMeta) -> String {
        let mut cmd = vec!["cargo".to_string(), "nextest".into(), "run".into()];
        cmd.extend(meta.selection.build_args.iter().cloned());
        if meta.selection.run_ignored.as_deref().is_some_and(|r| r != "default") {
            cmd.extend(["--run-ignored".to_string(), "all".into()]);
        }
        if !self.key.pkg.is_empty() {
            cmd.extend(["-p".to_string(), self.key.pkg.clone()]);
        }
        cmd.extend(["-E".to_string(), format!("test(={})", self.key.name)]);
        cmd.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
    }

    pub fn view(&self, run: &Run) -> Value {
        // Where the page's file explorer starts for this test: only worth saying while there
        // can be something in it.
        let folder = (self.artifacts.is_some() || self.status == Status::Running).then(|| self.key.artifact_path());
        json!({
            "run": run.id,
            "i": self.i,
            "handle": self.handle(),
            "pkg": self.key.pkg,
            "bin": self.key.bin,
            "name": self.key.name,
            "binary_id": self.key.binary_id(),
            "module": self.key.module(),
            "status": self.status,
            "section": self.section(),
            "flaky": self.flaky(),
            "attempt": self.attempt,
            "started_at": self.started_at,
            "duration": self.duration,
            "live": self.pid.is_some(),
            "failure": self.failure,
            "change": self.change,
            "repro": self.repro(&run.meta),
            "claim": self.claim,
            "killed_by": self.killed_by,
            "last_line": self.last_line,
            "bytes": self.bytes,
            "truncated": self.truncated,
            "artifacts": self.artifacts.map(|(files, bytes)| json!({"files": files, "bytes": bytes})),
            "artifacts_dir": folder,
            "seen": self.seen.iter().map(|(a, s)| json!({"actor": a, "opened": s.opened})).collect::<Vec<_>>(),
            "ver": self.ver,
        })
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Note {
    pub test: Option<usize>,
    /// Handle of that test, kept here so it can be shown while the run is not loaded.
    #[serde(default)]
    pub handle: Option<String>,
    pub actor: String,
    pub text: String,
    pub at: f64,
    #[serde(default)]
    pub ver: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Copy)]
pub struct Counts {
    pub total: u32,
    pub done: u32,
    pub passed: u32,
    /// Includes timeouts.
    pub failed: u32,
    pub timeout: u32,
    pub ignored: u32,
    pub flaky: u32,
    pub running: u32,
    pub interrupted: u32,
    /// Selected but never started, as after fail-fast stops a run.
    #[serde(default)]
    pub not_run: u32,
}

/// Everything shown about a run without loading its tests. Saved as `summary.json`.
#[derive(Serialize, Deserialize, Clone, Default)]
struct Summary {
    format: u32,
    #[serde(default)]
    derived: u32,
    counts: Counts,
    changes: ChangeCounts,
    problem: Option<String>,
    console_excerpt: Option<String>,
    console_len: usize,
    /// When the first test started: what came before was building and listing.
    #[serde(default)]
    tests_at: Option<f64>,
    /// The tests that took longest, for the overview.
    #[serde(default)]
    slowest: Vec<Value>,
    /// Views of the tests worth showing on a tile.
    brief: Vec<Value>,
    /// Tests that left artifacts, the files they left, and the size of those files.
    #[serde(default)]
    artifacts: (u32, u32, u64),
}

/// The part of a run that is always in memory, as stored in `summary.json`.
#[derive(Serialize, Deserialize)]
struct Header {
    #[serde(default)]
    archived: bool,
    id: String,
    meta: RunMeta,
    started_at: f64,
    ended_at: Option<f64>,
    state: RunState,
    exit_code: Option<i32>,
    total: u32,
    cancel_by: Option<String>,
    notes: Vec<Note>,
    #[serde(flatten)]
    summary: Summary,
}

pub struct Run {
    pub n: u32,
    pub id: String,
    pub meta: RunMeta,
    pub started_at: f64,
    pub ended_at: Option<f64>,
    /// When the first test started. Until then cargo is building and nextest is listing.
    pub tests_at: Option<f64>,
    last_at: f64,
    pub state: RunState,
    pub exit_code: Option<i32>,
    pub total: u32,
    pub notes: Vec<Note>,
    pub cancel_by: Option<String>,
    /// Put away by someone: kept on disk and in the history, out of the default view.
    pub archived: bool,
    /// Version of the run's own fields.
    pub ver: u64,
    /// Version of the newest change anywhere in the run, tests included.
    pub touched: u64,
    /// Control line to the `duet run` process, while it is connected.
    pub ctl: Option<mpsc::UnboundedSender<String>>,

    /// Whether `tests`, `index` and `console` are in memory.
    pub loaded: bool,
    pub tests: Vec<Test>,
    pub index: HashMap<TestKey, usize>,
    /// Test numbers (the digits of a handle) to positions in `tests`.
    by_id: HashMap<u32, usize>,
    /// What cargo and nextest printed, as a terminal would be showing it.
    pub console: failure::Screen,
    /// Stands in for the tests while the run is unloaded.
    saved: Summary,
    used_at: f64,
    /// Whether the workspace had earlier results when this run started.
    history: bool,

    dir: PathBuf,
    log: Option<BufWriter<File>>,
    out_w: Option<BufWriter<File>>,
    out_r: Option<File>,
    out_len: u64,
    dirty: bool,
}

impl Run {
    fn new(n: u32, id: String, meta: RunMeta, at: f64, ver: u64, dir: PathBuf) -> Self {
        Run {
            n,
            id,
            meta,
            started_at: at,
            ended_at: None,
            tests_at: None,
            last_at: at,
            state: RunState::Running,
            exit_code: None,
            total: 0,
            notes: Vec::new(),
            cancel_by: None,
            archived: false,
            ver,
            touched: ver,
            ctl: None,
            loaded: true,
            tests: Vec::new(),
            index: HashMap::new(),
            by_id: HashMap::new(),
            console: failure::Screen::default(),
            saved: Summary::default(),
            used_at: at,
            history: false,
            dir,
            log: None,
            out_w: None,
            out_r: None,
            out_len: 0,
            dirty: false,
        }
    }

    /// Rebuilds a run in full from its event log. Nothing outside the run is touched.
    fn replay(n: u32, dir: &Path, ver: &mut u64) -> Option<Run> {
        let f = File::open(dir.join("events.jsonl")).ok()?;
        let mut lines = BufReader::new(f).lines().map_while(Result::ok);
        let first = lines.next().and_then(|l| serde_json::from_str::<Rec>(&l).ok());
        let Some(Rec::Run { id, meta, at, format: FORMAT }) = first else { return None };
        *ver += 1;
        let mut run = Run::new(n, id, meta, at, *ver, dir.to_path_buf());
        run.out_len = std::fs::metadata(dir.join("output.bin")).map(|m| m.len()).unwrap_or(0);
        for l in lines {
            if let Ok(rec) = serde_json::from_str::<Rec>(&l) {
                run.apply(&rec, ver);
            }
        }
        if run.state == RunState::Running {
            // Its runner is gone: the broker that recorded it stopped mid-run.
            let at = run.last_at;
            run.apply(&Rec::End { exit_code: None, at }, ver);
        }
        Some(run)
    }

    fn from_header(n: u32, dir: &Path, ver: &mut u64) -> Option<Run> {
        let h: Header = serde_json::from_slice(&std::fs::read(dir.join("summary.json")).ok()?).ok()?;
        if h.summary.format != FORMAT || h.summary.derived != DERIVED {
            return None;
        }
        *ver += 1;
        let mut run = Run::new(n, h.id, h.meta, h.started_at, *ver, dir.to_path_buf());
        run.ended_at = h.ended_at;
        run.state = h.state;
        run.exit_code = h.exit_code;
        run.total = h.total;
        run.cancel_by = h.cancel_by;
        run.archived = h.archived;
        run.notes = h.notes;
        run.tests_at = h.summary.tests_at;
        run.saved = h.summary;
        run.saved.brief = Vec::new();
        run.loaded = false;
        Some(run)
    }

    /// The eight tests that took longest.
    fn slowest(&self) -> Vec<Value> {
        if !self.loaded {
            return self.saved.slowest.clone();
        }
        let mut timed: Vec<&Test> = self.tests.iter().filter(|t| t.duration.is_some_and(|d| d > 0.0)).collect();
        timed.sort_by(|a, b| b.duration.unwrap_or(0.0).total_cmp(&a.duration.unwrap_or(0.0)));
        timed
            .iter()
            .take(8)
            .map(|t| {
                json!({"i": t.i, "handle": t.handle(), "label": t.key.label(), "name": t.key.name, "binary_id": t.key.binary_id(),
                       "module": t.key.module(), "duration": t.duration, "status": t.status})
            })
            .collect()
    }

    /// How the run's tests spread over test programs and their modules: for each module that
    /// holds tests, how many are in each section of the page, and how long they took together.
    pub fn groups(&self) -> Vec<Value> {
        let mut by: BTreeMap<(&str, &str, &str), ([u32; 5], f64)> = BTreeMap::new();
        for t in &self.tests {
            let (n, time) = by.entry((t.key.pkg.as_str(), t.key.bin.as_str(), t.key.module())).or_default();
            let section = match t.section() {
                "failed" => 0,
                "running" => 1,
                "fixed" => 2,
                "passed" => 3,
                _ => 4,
            };
            n[section] += 1;
            *time += t.duration.unwrap_or(0.0);
        }
        by.into_iter()
            .map(|((pkg, bin, module), (n, time))| {
                json!({"bin": crate::proto::binary_id(pkg, bin), "module": module,
                       "failed": n[0], "running": n[1], "fixed": n[2], "passed": n[3], "other": n[4], "time": time})
            })
            .collect()
    }

    fn summarize(&self) -> Summary {
        if !self.loaded {
            return self.saved.clone();
        }
        Summary {
            format: FORMAT,
            derived: DERIVED,
            counts: self.counts(),
            changes: self.changes(),
            problem: self.problem(),
            console_excerpt: self.console_excerpt(80),
            console_len: self.console.fed,
            tests_at: self.tests_at,
            slowest: self.slowest(),
            brief: self.brief_views(),
            artifacts: self.artifact_totals(),
        }
    }

    /// The folder this run's tests leave files in.
    pub fn artifacts_dir(&self) -> PathBuf {
        self.dir.join("artifacts")
    }

    /// Tests that left artifacts, the files they left, and the size of those files.
    pub fn artifact_totals(&self) -> (u32, u32, u64) {
        if !self.loaded {
            return self.saved.artifacts;
        }
        self.tests.iter().filter_map(|t| t.artifacts).fold((0, 0, 0), |(tests, files, bytes), (f, b)| (tests + 1, files + f, bytes + b))
    }

    /// The test of this run whose artifact folder `rel` is, if it is one.
    pub fn test_at(&self, rel: &Path) -> Option<usize> {
        TestKey::at_artifact_path(rel).iter().find_map(|key| self.index.get(key).copied())
    }

    /// The files in a test's artifact folder, as paths inside it with their sizes, in order.
    /// Another test's folder nested in it (a test and a module can share a name) belongs to
    /// that test. Links are left alone: they may point anywhere.
    pub fn artifacts_of(&self, i: usize) -> Vec<(PathBuf, u64)> {
        let Some(t) = self.tests.get(i) else { return Vec::new() };
        let (root, home) = (self.artifacts_dir(), t.key.artifact_path());
        let mut files = Vec::new();
        let mut folders = vec![PathBuf::new()];
        while let Some(inner) = folders.pop() {
            let Ok(entries) = std::fs::read_dir(root.join(&home).join(&inner)) else { continue };
            for e in entries.flatten() {
                let Ok(kind) = e.file_type() else { continue };
                let path = inner.join(e.file_name());
                if kind.is_dir() {
                    if self.test_at(&home.join(&path)).is_none() {
                        folders.push(path);
                    }
                } else if kind.is_file() {
                    files.push((path, e.metadata().map(|m| m.len()).unwrap_or(0)));
                }
            }
        }
        files.sort();
        files
    }

    /// The tests a tile shows without anyone asking: failures first, then the rest of the notable ones.
    fn brief_views(&self) -> Vec<Value> {
        let mut brief: Vec<&Test> = self.tests.iter().filter(|t| self.interesting(t)).collect();
        brief.sort_by_key(|t| (!t.is_failure(), t.i));
        brief.iter().take(BRIEF_CAP).map(|t| t.view(self)).collect()
    }

    fn save_summary(&mut self) {
        // Only a loaded run knows its tests; an unloaded one already has its summary on disk.
        if !self.loaded {
            return;
        }
        self.saved = self.summarize();
        let header = Header {
            id: self.id.clone(),
            meta: self.meta.clone(),
            started_at: self.started_at,
            ended_at: self.ended_at,
            state: self.state,
            exit_code: self.exit_code,
            total: self.total,
            cancel_by: self.cancel_by.clone(),
            archived: self.archived,
            notes: self.notes.clone(),
            summary: self.saved.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec(&header) {
            let tmp = self.dir.join("summary.json.tmp");
            if std::fs::write(&tmp, bytes).is_ok() {
                let _ = std::fs::rename(tmp, self.dir.join("summary.json"));
            }
        }
        // The brief is read back from that file when a page asks; it is not kept in memory.
        self.saved.brief = Vec::new();
    }

    /// Drops the tests from memory, leaving the summary.
    fn unload(&mut self) {
        self.save_summary();
        self.tests = Vec::new();
        self.index = HashMap::new();
        self.by_id = HashMap::new();
        self.console = failure::Screen::default();
        self.out_r = None;
        self.loaded = false;
    }

    /// A test the page shows without being asked: anything but a plain pass or skip.
    pub fn interesting(&self, t: &Test) -> bool {
        t.is_failure()
            || t.status == Status::Running
            || t.change.as_ref().is_some_and(|c| c.kind == "fixed")
            || t.claim.is_some()
            || self.notes.iter().any(|n| n.test == Some(t.i))
    }

    /// Reads back output of one test, optionally one attempt or one stream of it.
    pub fn read(&mut self, i: usize, attempt: Option<u32>, stream: Option<u8>) -> String {
        let Some(t) = self.tests.get(i) else { return String::new() };
        let refs: Vec<ChunkRef> =
            t.chunks.iter().filter(|c| attempt.is_none_or(|a| c.a == a) && stream.is_none_or(|s| c.s == s)).copied().collect();
        self.read_chunks(&refs).concat()
    }

    /// Reads chunks from `output.bin`, one string per chunk.
    pub fn read_chunks(&mut self, refs: &[ChunkRef]) -> Vec<String> {
        if refs.is_empty() {
            return Vec::new();
        }
        if let Some(w) = self.out_w.as_mut() {
            let _ = w.flush();
        }
        if self.out_r.is_none() {
            self.out_r = File::open(self.dir.join("output.bin")).ok();
        }
        let Some(f) = self.out_r.as_ref() else { return vec![String::new(); refs.len()] };
        refs.iter()
            .map(|c| {
                let mut buf = vec![0u8; c.len as usize];
                match f.read_exact_at(&mut buf, c.off) {
                    Ok(()) => String::from_utf8_lossy(&buf).into_owned(),
                    Err(_) => String::new(),
                }
            })
            .collect()
    }

    /// Appends output to `output.bin` and returns the record that indexes it.
    fn store_output(&mut self, i: usize, a: u32, s: u8, at: f64, text: &str) -> Option<Rec> {
        let t = self.tests.get_mut(i)?;
        if t.truncated || text.is_empty() {
            return None;
        }
        if t.bytes + text.len() as u64 > MAX_TEST_BYTES {
            t.truncated = true;
            return None;
        }
        self.out_w.as_mut()?.write_all(text.as_bytes()).ok()?;
        let clean = failure::strip_ansi(text);
        if let Some(line) = clean.lines().rev().map(str::trim).find(|l| !l.is_empty()) {
            t.last_line = failure::clip(line, 180);
        }
        let off = self.out_len;
        self.out_len += text.len() as u64;
        Some(Rec::Out { i, a, s, at, off, len: text.len() as u32 })
    }

    /// Recomputes what is derived from a test's output and status.
    fn refresh(&mut self, i: usize) {
        let Some(t) = self.tests.get(i) else { return };
        let (failing, attempt, status, killed, name) = (t.is_failure(), t.attempt, t.status, t.killed_by.clone(), t.key.name.clone());
        let failure = failing.then(|| {
            let mut out = self.read(i, Some(attempt), None);
            if out.is_empty() {
                out = self.read(i, None, None);
            }
            failure::parse(&failure::strip_ansi(&out), &name, status, killed.as_deref())
        });
        let tree = self.meta.tree.as_ref().map(|t| t.id.clone());
        let t = &mut self.tests[i];
        t.failure = failure;
        // A pass keeps the verdict it got when it finished; only a failure's can still be refined.
        if failing || t.change.is_none() {
            let change = compare(t.prev.as_ref(), tree.as_deref(), t);
            t.change = change;
        }
        if t.status != Status::Running && !failing {
            // Nothing more is derived for a test that did not fail: free what was kept for it.
            t.prev = None;
            t.last_line = String::new();
        }
    }

    fn upsert(&mut self, key: &TestKey, v: u64) -> usize {
        if let Some(&i) = self.index.get(key) {
            return i;
        }
        let i = self.tests.len();
        self.tests.push(Test::new(i, key.clone(), v));
        self.index.insert(key.clone(), i);
        self.ver = v;
        i
    }

    fn apply(&mut self, rec: &Rec, ver: &mut u64) {
        *ver += 1;
        let v = *ver;
        self.touched = v;
        match rec {
            Rec::Run { .. } => {}
            Rec::Total { count } => {
                self.total = *count;
                self.ver = v;
            }
            Rec::Started { test, at } => {
                self.last_at = *at;
                self.tests_at.get_or_insert(*at);
                let i = self.upsert(test, v);
                let t = &mut self.tests[i];
                t.started_at.get_or_insert(*at);
                t.ver = v;
                self.ver = v;
            }
            Rec::Proc { test, pid, at } => {
                self.last_at = *at;
                self.tests_at.get_or_insert(*at);
                let i = self.upsert(test, v);
                let t = &mut self.tests[i];
                // A process can announce itself twice (once per way of handing over its
                // output): the same pid is the same attempt.
                if t.last_pid != Some(*pid) {
                    t.procs += 1;
                }
                t.last_pid = Some(*pid);
                t.attempt = t.attempt.max(t.procs);
                t.pid = Some(*pid);
                t.started_at.get_or_insert(*at);
                t.ver = v;
                self.ver = v;
            }
            Rec::Out { i, a, s, at, off, len } => {
                self.last_at = *at;
                if let Some(t) = self.tests.get_mut(*i) {
                    t.chunks.push(ChunkRef { a: *a, s: *s, at: *at, off: *off, len: *len });
                    t.bytes += *len as u64;
                    t.ver = v;
                }
            }
            Rec::ProcEnd { i, at } => {
                self.last_at = *at;
                if let Some(t) = self.tests.get_mut(*i) {
                    t.pid = None;
                    t.ver = v;
                }
                // The status can arrive before the last output does.
                self.refresh(*i);
            }
            Rec::Finished { test, status, duration, attempt, at, prev, history } => {
                self.last_at = *at;
                self.tests_at.get_or_insert(*at - *duration);
                let i = self.upsert(test, v);
                // nextest reports tests it cut short on cancel as failed; they did not really fail.
                let cut_short = self.cancel_by.is_some() && matches!(status, Status::Failed | Status::Timeout);
                let t = &mut self.tests[i];
                t.status = if cut_short { Status::Interrupted } else { *status };
                t.duration = Some(*duration);
                t.attempt = t.attempt.max(*attempt).max(1);
                t.started_at.get_or_insert(*at - *duration);
                t.prev = prev.clone();
                t.history = *history;
                t.finished_ver = v;
                t.ver = v;
                self.ver = v;
                self.refresh(i);
            }
            Rec::Console { x } => {
                self.console.feed(x);
                self.ver = v;
            }
            Rec::End { exit_code, at } => {
                self.exit_code = *exit_code;
                self.ended_at = Some(*at);
                self.state = match exit_code {
                    None => RunState::Lost,
                    Some(_) if self.cancel_by.is_some() => RunState::Cancelled,
                    Some(0) => RunState::Passed,
                    Some(_) => RunState::Failed,
                };
                let streaming = self.meta.streaming;
                for t in &mut self.tests {
                    if t.status == Status::Running {
                        // nextest can announce a skipped test as started and never mention it
                        // again. With the shim in place, a test that never had a process did not run.
                        t.status = if streaming && t.procs == 0 { Status::Ignored } else { Status::Interrupted };
                        t.ver = v;
                        t.attn_ver = v;
                    }
                    if t.pid.take().is_some() {
                        t.ver = v;
                    }
                }
                self.ctl = None;
                self.ver = v;
            }
            Rec::Note { test, actor, text, at } => {
                let handle = test.and_then(|i| self.tests.get(i)).map(Test::handle);
                self.notes.push(Note { test: *test, handle, actor: actor.clone(), text: text.clone(), at: *at, ver: v });
                if let Some(t) = test.and_then(|i| self.tests.get_mut(i)) {
                    t.ver = v;
                    t.attn_ver = v;
                }
                self.ver = v;
            }
            Rec::Claim { i, actor, .. } => {
                if let Some(t) = self.tests.get_mut(*i) {
                    t.claim = actor.clone();
                    t.ver = v;
                    t.attn_ver = v;
                }
            }
            Rec::Killed { i, actor, .. } => {
                if let Some(t) = self.tests.get_mut(*i) {
                    t.killed_by = Some(actor.clone());
                    t.ver = v;
                    t.attn_ver = v;
                }
            }
            Rec::Archive { on, .. } => {
                self.archived = *on;
                self.ver = v;
            }
            Rec::Id { i, id } => {
                if let Some(t) = self.tests.get_mut(*i) {
                    t.id = *id;
                    t.ver = v;
                    self.by_id.insert(*id, *i);
                }
            }
            Rec::Cancel { actor, .. } => {
                self.cancel_by = Some(actor.clone());
                self.ver = v;
            }
            Rec::Artifacts { i, files, bytes } => {
                if let Some(t) = self.tests.get_mut(*i) {
                    t.artifacts = Some((*files, *bytes));
                    t.ver = v;
                }
                self.ver = v;
            }
        }
    }

    pub fn counts(&self) -> Counts {
        if !self.loaded {
            return self.saved.counts;
        }
        let mut c = Counts::default();
        for t in &self.tests {
            match t.status {
                Status::Running => c.running += 1,
                Status::Passed => {
                    c.passed += 1;
                    if t.flaky() {
                        c.flaky += 1;
                    }
                }
                Status::Failed => c.failed += 1,
                Status::Timeout => {
                    c.failed += 1;
                    c.timeout += 1;
                }
                Status::Ignored => c.ignored += 1,
                Status::Interrupted => c.interrupted += 1,
            }
        }
        c.done = c.passed + c.failed + c.ignored;
        c.total = self.total.max(self.tests.len() as u32);
        if self.state != RunState::Running {
            c.not_run = c.total - self.tests.len() as u32;
        }
        c
    }

    pub fn changes(&self) -> ChangeCounts {
        if !self.loaded {
            return self.saved.changes;
        }
        let mut c = ChangeCounts::default();
        for ch in self.tests.iter().filter_map(|t| t.change.as_ref()) {
            match ch.kind {
                "fixed" => c.fixed += 1,
                "regressed" => c.regressed += 1,
                "still_failing" => c.still_failing += 1,
                _ => c.new_failure += 1,
            }
            if ch.same_code {
                c.unstable += 1;
            }
        }
        c
    }

    /// The run's state in a word or two, telling a build that failed from tests that failed.
    pub fn label(&self) -> String {
        match (self.state, self.exit_code) {
            (RunState::Running, _) if self.tests_at.is_none() => "building".into(),
            (RunState::Failed, Some(EXIT_BUILD_FAILED)) if self.counts().total == 0 => "build failed".into(),
            (RunState::Failed, Some(code)) if code != EXIT_TESTS_FAILED => format!("failed (exit {code})"),
            (state, _) => state.name().into(),
        }
    }

    /// While nothing has started yet: the line cargo or nextest printed last, such as the crate
    /// being compiled.
    pub fn doing(&self) -> Option<String> {
        if self.state != RunState::Running || self.tests_at.is_some() {
            return None;
        }
        // cargo follows a workspace crate's name with its full path, which says nothing new.
        self.console.last_line().map(|l| failure::clip(l.split(" (/").next().unwrap_or(&l), 160))
    }

    pub fn ws_name(&self) -> String {
        Path::new(&self.meta.workspace).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.meta.workspace.clone())
    }

    /// Set when the run ended badly for a reason no test explains, such as a build error.
    pub fn problem(&self) -> Option<String> {
        if !self.loaded {
            return self.saved.problem.clone();
        }
        let code = match (self.state, self.exit_code) {
            (RunState::Failed, Some(code)) => code,
            (RunState::Lost, _) => {
                return Some(
                    "its `duet run` process went away before nextest finished: it was killed (a command timeout?) or the broker was \
                     restarted mid-run. Results from then on are missing"
                        .into(),
                )
            }
            _ => return None,
        };
        if self.tests.iter().any(|t| t.is_failure()) {
            return None;
        }
        Some(if self.tests.is_empty() && code == EXIT_BUILD_FAILED {
            "the build failed, so no test ran".into()
        } else if self.tests.is_empty() {
            format!("nextest exited with code {code} before any test started (configuration or setup error)")
        } else {
            format!("nextest exited with code {code} although no test failed")
        })
    }

    /// The part of the captured console worth showing for `problem()`:
    /// from the first error to the end, or else the tail.
    pub fn console_excerpt(&self, max_lines: usize) -> Option<String> {
        if !self.loaded {
            return self.saved.console_excerpt.clone();
        }
        // A lost run has nothing to explain: its console simply stops.
        if self.console.is_empty() || self.problem().is_none() || self.state == RunState::Lost {
            return None;
        }
        let clean = failure::strip_ansi(&self.console.text());
        let lines: Vec<&str> = clean.lines().collect();
        let start = lines.iter().position(|l| l.starts_with("error")).unwrap_or(lines.len().saturating_sub(max_lines));
        let mut picked: Vec<&str> = lines[start..].iter().copied().take(max_lines).collect();
        if lines.len() - start > max_lines {
            picked.push("…");
        }
        Some(picked.join("\n"))
    }

    pub fn view(&self, actors: &HashMap<String, Actor>, human: &str) -> Value {
        let mut present: Vec<(&String, &Actor)> = actors.iter().filter(|(_, a)| a.run == Some(self.n)).collect();
        present.sort_by(|a, b| a.0.cmp(b.0));
        let sel = &self.meta.selection;
        let artifacts = self.artifact_totals();
        let mut view = json!({
            "id": self.id,
            "n": self.n,
            "cmd": self.meta.cmd,
            "cmd_line": self.meta.cmd_line(),
            "cwd": self.meta.cwd,
            "workspace": self.meta.workspace,
            "ws_name": self.ws_name(),
            "branch": self.meta.branch,
            "sha": self.meta.sha,
            "tree": self.meta.tree_label(),
            "tree_id": self.meta.tree.as_ref().map(|t| t.id.clone()),
            "dirty": self.meta.tree.as_ref().map(|t| t.dirty.iter().map(|c| c.path.clone()).collect::<Vec<_>>()),
            "selection": sel,
            "scope": sel.describe(),
            "config": sel.config(),
            "partial": sel.is_partial(),
            "changes": self.changes(),
            "actor": self.meta.actor,
            "tty": self.meta.tty,
            "parent": self.meta.parent,
            "streaming": self.meta.streaming,
            "state": self.state,
            "label": self.label(),
            "doing": self.doing(),
            "exit_code": self.exit_code,
            "started_at": self.started_at,
            "tests_at": self.tests_at,
            "ended_at": self.ended_at,
            "counts": self.counts(),
            // The page drops a running test once it is no longer listed here.
            "running": self.tests.iter().filter(|t| t.status == Status::Running).map(|t| t.i).collect::<Vec<_>>(),
            "notes": self.notes.iter().map(|n| json!({
                "test": n.test, "handle": n.handle,
                "actor": n.actor, "text": n.text, "at": n.at,
            })).collect::<Vec<_>>(),
            "actors": present.iter().map(|(name, a)| json!({
                "name": name, "last_at": a.last_at, "cmd": a.cmd, "waiting": a.waiting > 0,
                "viewing": a.viewing.filter(|(n, _)| *n == self.n).and_then(|(_, i)| self.tests.get(i)).map(Test::handle),
                "human": name.as_str() == human,
            })).collect::<Vec<_>>(),
            "slowest": self.slowest(),
            "console_excerpt": self.console_excerpt(80),
            "problem": self.problem(),
            "console_len": if self.loaded { self.console.fed } else { self.saved.console_len },
            "cancel_by": self.cancel_by,
            "archived": self.archived,
            "ver": self.ver,
        });
        // (Set apart: one more entry and the macro above no longer expands.)
        view["artifacts"] = json!({"tests": artifacts.0, "files": artifacts.1, "bytes": artifacts.2});
        view["artifacts_dir"] = json!(self.artifacts_dir());
        view
    }

    /// Views of the tests a tile shows, from memory or from the run's summary on disk.
    pub fn brief(&self) -> Vec<Value> {
        if self.loaded {
            return self.brief_views();
        }
        std::fs::read(self.dir.join("summary.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Header>(&bytes).ok())
            .map(|h| h.summary.brief)
            .unwrap_or_default()
    }
}

/// Removes the folders nothing was left in, and says whether `dir` itself went. Every test is
/// given an artifact folder and most leave it empty, so a finished run is swept once.
pub fn sweep_empty(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return false };
    let mut empty = true;
    for e in entries.flatten() {
        let is_folder = e.file_type().is_ok_and(|t| t.is_dir());
        if !(is_folder && sweep_empty(&e.path())) {
            empty = false;
        }
    }
    empty && std::fs::remove_dir(dir).is_ok()
}

/// Presence: what one participant last did, and how far they have read.
#[derive(Default)]
pub struct Actor {
    pub last_at: f64,
    pub run: Option<u32>,
    pub cmd: String,
    pub viewing: Option<(u32, usize)>,
    /// Number of `wait`/`tail` calls currently blocked.
    pub waiting: u32,
    /// Per run: everything up to this version has been reported to them.
    pub cursors: HashMap<u32, u64>,
    /// Per test: next output chunk `tail` should return.
    pub tails: HashMap<(u32, usize), usize>,
}

/// The last result of every test of one workspace, per build configuration.
/// This is what partial runs add up to.
#[derive(Default)]
pub struct Inventory {
    pub configs: BTreeMap<String, HashMap<TestKey, Last>>,
    /// The number given to each test the first time any run sees or lists it.
    pub ids: HashMap<TestKey, u32>,
    /// Tests nextest listed, whether or not they ever ran.
    pub known: HashMap<TestKey, Known>,
    /// When each binary was last listed. A test listed before that is gone from the code.
    pub listed: HashMap<(String, String), f64>,
    /// Build configurations in the order first seen; history records name them by position.
    pub config_names: Vec<String>,
    /// Append handle on the workspace's history file.
    hist: Option<BufWriter<File>>,
    dirty: bool,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Known {
    pub ignored: bool,
    pub listed_at: f64,
}

#[derive(Serialize, Deserialize)]
struct KnownEntry {
    #[serde(flatten)]
    key: TestKey,
    #[serde(flatten)]
    known: Known,
}

/// One result of one test in one run: a fixed-size record of the workspace's history file.
#[derive(Clone, Copy)]
pub struct Hist {
    pub id: u32,
    pub run: u32,
    /// Unix seconds.
    pub at: u32,
    pub ms: u32,
    /// 1 passed, 2 failed, 3 timed out.
    pub status: u8,
    pub attempt: u8,
    /// Position in `Inventory::config_names`.
    pub cfg: u16,
    /// First 32 bits of the run's tree id; 0 when unknown.
    pub tree: u32,
}

const HIST_LEN: usize = 24;

impl Hist {
    fn encode(&self) -> [u8; HIST_LEN] {
        let mut b = [0u8; HIST_LEN];
        b[0..4].copy_from_slice(&self.id.to_le_bytes());
        b[4..8].copy_from_slice(&self.run.to_le_bytes());
        b[8..12].copy_from_slice(&self.at.to_le_bytes());
        b[12..16].copy_from_slice(&self.ms.to_le_bytes());
        b[16] = self.status;
        b[17] = self.attempt;
        b[18..20].copy_from_slice(&self.cfg.to_le_bytes());
        b[20..24].copy_from_slice(&self.tree.to_le_bytes());
        b
    }

    fn decode(b: &[u8; HIST_LEN]) -> Hist {
        let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        Hist {
            id: u32_at(0),
            run: u32_at(4),
            at: u32_at(8),
            ms: u32_at(12),
            status: b[16],
            attempt: b[17],
            cfg: u16::from_le_bytes([b[18], b[19]]),
            tree: u32_at(20),
        }
    }

    pub fn failed(&self) -> bool {
        self.status != 1
    }
}

/// What the history says about one test under one configuration.
#[derive(Default, Clone)]
pub struct Agg {
    pub runs: u32,
    pub fails: u32,
    /// Times the verdict changed from one run to the next.
    pub flips: u32,
    /// Flips where the code was identical: the test is unstable.
    pub unstable: u32,
    /// The latest verdicts, oldest first, as `P`, `F` or `T`.
    pub recent: String,
    pub last_ms: u32,
    pub total_ms: u64,
    pub last_at: u32,
    pub last_run: u32,
    last_failed: Option<bool>,
    last_tree: u32,
}

/// One line of the catalog.
pub struct CatRow {
    pub id: u32,
    pub key: TestKey,
    pub last: Option<Last>,
    pub known: Option<Known>,
    /// Listed once, but missing from the latest listing of its binary.
    pub gone: bool,
    pub agg: Agg,
}

impl CatRow {
    pub fn state(&self) -> &'static str {
        match &self.last {
            _ if self.gone => "gone",
            Some(l) if matches!(l.status, Status::Failed | Status::Timeout) => "failing",
            Some(_) => "passing",
            None if self.known.as_ref().is_some_and(|k| k.ignored) => "ignored",
            None => "never run",
        }
    }

    pub fn view(&self) -> Value {
        json!({
            "id": self.id, "handle": format!("t{}", self.id), "pkg": self.key.pkg, "bin": self.key.bin, "name": self.key.name,
            "binary_id": self.key.binary_id(), "module": self.key.module(), "state": self.state(), "last": self.last, "ignored": self.known.as_ref().is_some_and(|k| k.ignored),
            "runs": self.agg.runs, "fails": self.agg.fails, "flips": self.agg.flips, "unstable": self.agg.unstable,
            "recent": self.agg.recent, "last_ms": self.agg.last_ms,
            "avg_ms": if self.agg.runs > 0 { self.agg.total_ms / self.agg.runs as u64 } else { 0 },
            "last_run": if self.agg.last_run > 0 { Some(format!("r{}", self.agg.last_run)) } else { None },
            "last_at": self.agg.last_at,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct IdEntry {
    #[serde(flatten)]
    key: TestKey,
    id: u32,
}

#[derive(Serialize, Deserialize)]
struct InventoryEntry {
    #[serde(flatten)]
    key: TestKey,
    #[serde(flatten)]
    last: Last,
}

#[derive(Serialize, Deserialize)]
struct InventoryFile {
    workspace: String,
    configs: BTreeMap<String, Vec<InventoryEntry>>,
    #[serde(default)]
    ids: Vec<IdEntry>,
    #[serde(default)]
    known: Vec<KnownEntry>,
    #[serde(default)]
    listed: Vec<(String, String, f64)>,
    #[serde(default)]
    config_names: Vec<String>,
}

fn path_hash(path: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in path.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    format!("{h:016x}")
}

pub struct State {
    /// Changes whenever the broker restarts, so pages know to resync.
    pub epoch: u64,
    /// Bumped on every change; clients sync by comparing versions.
    pub ver: u64,
    pub runs: BTreeMap<u32, Run>,
    next_run: u32,
    pub inventory: HashMap<String, Inventory>,
    pub actors: HashMap<String, Actor>,
    pub human: String,
    dir: PathBuf,
}

impl State {
    pub fn new(dir: PathBuf, human: String) -> Self {
        State {
            epoch: (now() * 1000.0) as u64,
            ver: 0,
            runs: BTreeMap::new(),
            next_run: 1,
            inventory: HashMap::new(),
            actors: HashMap::new(),
            human,
            dir,
        }
    }

    fn run_dir(&self, n: u32) -> PathBuf {
        self.dir.join("runs").join(format!("r{n}"))
    }

    /// Picks up what a previous broker left: run summaries and the inventories.
    /// Tests are not read until someone asks for them.
    pub fn startup(&mut self) {
        let mut dirs: Vec<(u32, PathBuf)> = std::fs::read_dir(self.dir.join("runs"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                Some((name.strip_prefix('r')?.parse().ok()?, e.path()))
            })
            .collect();
        dirs.sort();
        // Failures read again from the logs: (workspace, configuration, run, test, reason).
        let mut reread: Vec<(String, String, String, TestKey, Option<String>)> = Vec::new();
        for (n, dir) in dirs {
            self.next_run = self.next_run.max(n + 1);
            let run = Run::from_header(n, &dir, &mut self.ver).or_else(|| {
                // No summary, or one from a duet that read less out of the log: the log is replayed.
                let mut run = Run::replay(n, &dir, &mut self.ver)?;
                let (ws, config) = (run.meta.workspace.clone(), run.meta.selection.config());
                for t in run.tests.iter().filter(|t| t.is_failure()) {
                    reread.push((ws.clone(), config.clone(), run.id.clone(), t.key.clone(), t.failure.as_ref().map(|f| f.summary.clone())));
                }
                run.unload();
                Some(run)
            });
            match run {
                Some(run) => {
                    self.runs.insert(n, run);
                }
                // Written by an older duet.
                None => {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }

        self.prune();

        for entry in std::fs::read_dir(self.dir.join("inventory")).into_iter().flatten().flatten() {
            if entry.path().extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(entry.path()) else { continue };
            let Ok(file) = serde_json::from_slice::<InventoryFile>(&bytes) else { continue };
            let inv = self.inventory.entry(file.workspace).or_default();
            for (config, entries) in file.configs {
                inv.configs.insert(config, entries.into_iter().map(|e| (e.key, e.last)).collect());
            }
            inv.ids = file.ids.into_iter().map(|e| (e.key, e.id)).collect();
            inv.known = file.known.into_iter().map(|e| (e.key, e.known)).collect();
            inv.listed = file.listed.into_iter().map(|(p, b, at)| ((p, b), at)).collect();
            inv.config_names = file.config_names;
        }

        // A test's last known result names the reason it failed; keep it in step with its run.
        for (ws, config, id, key, summary) in reread {
            let Some(inv) = self.inventory.get_mut(&ws) else { continue };
            if let Some(last) = inv.configs.get_mut(&config).and_then(|c| c.get_mut(&key)).filter(|l| l.run == id && l.summary != summary) {
                last.summary = summary;
                inv.dirty = true;
            }
        }
    }

    fn save_inventories(&mut self) {
        let dir = self.dir.join("inventory");
        for (ws, inv) in self.inventory.iter_mut().filter(|(_, inv)| inv.dirty) {
            inv.dirty = false;
            let file = InventoryFile {
                workspace: ws.clone(),
                configs: inv
                    .configs
                    .iter()
                    .map(|(c, tests)| (c.clone(), tests.iter().map(|(k, l)| InventoryEntry { key: k.clone(), last: l.clone() }).collect()))
                    .collect(),
                ids: inv.ids.iter().map(|(k, id)| IdEntry { key: k.clone(), id: *id }).collect(),
                known: inv.known.iter().map(|(k, v)| KnownEntry { key: k.clone(), known: v.clone() }).collect(),
                listed: inv.listed.iter().map(|((p, b), at)| (p.clone(), b.clone(), *at)).collect(),
                config_names: inv.config_names.clone(),
            };
            let _ = std::fs::create_dir_all(&dir);
            let tmp = dir.join(format!("{}.tmp", path_hash(ws)));
            if serde_json::to_vec(&file).ok().and_then(|b| std::fs::write(&tmp, b).ok()).is_some() {
                let _ = std::fs::rename(tmp, dir.join(format!("{}.json", path_hash(ws))));
            }
        }
    }

    pub fn new_run(&mut self, meta: RunMeta) -> (u32, String) {
        let n = self.next_run;
        self.next_run += 1;
        let id = format!("r{n}");
        let dir = self.run_dir(n);
        let _ = std::fs::create_dir_all(&dir);
        let at = now();
        self.ver += 1;
        let mut run = Run::new(n, id.clone(), meta.clone(), at, self.ver, dir.clone());
        run.log = File::create(dir.join("events.jsonl")).ok().map(BufWriter::new);
        run.out_w = File::create(dir.join("output.bin")).ok().map(BufWriter::new);
        run.history =
            self.inventory.get(&meta.workspace).and_then(|inv| inv.configs.get(&meta.selection.config())).is_some_and(|c| !c.is_empty());
        self.runs.insert(n, run);
        self.record(n, Rec::Run { id: id.clone(), meta, at, format: FORMAT });

        self.prune();
        self.evict(n);
        (n, id)
    }

    /// Applies a change to a run and appends it to that run's log.
    pub fn record(&mut self, n: u32, rec: Rec) {
        if !self.load(n) {
            return;
        }
        let Some(run) = self.runs.get_mut(&n) else { return };
        if run.log.is_none() {
            // A finished run being annotated after the fact.
            run.log = std::fs::OpenOptions::new().append(true).open(run.dir.join("events.jsonl")).ok().map(BufWriter::new);
        }
        let known = run.tests.len();
        run.apply(&rec, &mut self.ver);
        // A test seen for the first time in this run gets its workspace-wide number,
        // recorded right after the change that introduced it.
        let mut numbered = Vec::new();
        if run.tests.len() > known {
            let inv = self.inventory.entry(run.meta.workspace.clone()).or_default();
            for i in known..run.tests.len() {
                let next = inv.ids.len() as u32 + 1;
                let id = *inv.ids.entry(run.tests[i].key.clone()).or_insert_with(|| {
                    inv.dirty = true;
                    next
                });
                numbered.push(Rec::Id { i, id });
            }
            for r in &numbered {
                run.apply(r, &mut self.ver);
            }
        }
        if let Some(log) = run.log.as_mut() {
            for r in std::iter::once(&rec).chain(numbered.iter()) {
                if serde_json::to_writer(&mut *log, r).is_ok() {
                    let _ = log.write_all(b"\n");
                }
            }
            run.dirty = true;
        }
        let ended = matches!(rec, Rec::End { .. });
        if ended || run.state != RunState::Running {
            // The summary is what a restart shows, so it follows the end and every later change.
            if let Some(w) = run.out_w.as_mut() {
                let _ = w.flush();
            }
            if let Some(log) = run.log.as_mut() {
                let _ = log.flush();
            }
            run.save_summary();
        }
        if ended {
            self.save_inventories();
        }
    }

    /// Stores a chunk of a test's output.
    pub fn output(&mut self, n: u32, i: usize, attempt: u32, stream: u8, at: f64, text: &str) {
        let Some(rec) = self.runs.get_mut(&n).and_then(|r| r.store_output(i, attempt, stream, at, text)) else { return };
        self.record(n, rec);
    }

    /// A test reached its final status: compare it with the inventory, then update the inventory.
    #[allow(clippy::too_many_arguments)]
    pub fn finished(&mut self, n: u32, test: TestKey, status: Status, duration: f64, attempt: u32, output: Option<String>, at: f64) {
        let Some(run) = self.runs.get(&n) else { return };
        let config = run.meta.selection.config();
        let prev = self
            .inventory
            .get(&run.meta.workspace)
            .and_then(|inv| inv.configs.get(&config))
            .and_then(|tests| tests.get(&test))
            .filter(|l| l.run != run.id)
            .cloned();
        let history = run.history;
        // Without the shim, the output nextest captured for the test is all there is.
        let unseen = run.index.get(&test).is_none_or(|i| run.tests[*i].procs == 0);
        if let Some(text) = output.filter(|o| unseen && !o.is_empty()) {
            if !self.runs[&n].index.contains_key(&test) {
                self.record(n, Rec::Started { test: test.clone(), at });
            }
            if let Some(i) = self.runs.get(&n).and_then(|r| r.index.get(&test).copied()) {
                self.output(n, i, attempt.max(1), 1, at, &text);
            }
        }
        self.record(n, Rec::Finished { test: test.clone(), status, duration, attempt, at, prev, history });
        if let Some(i) = self.runs.get(&n).and_then(|r| r.index.get(&test).copied()) {
            self.remember(n, i, true);
            // The test is over, so what is in its artifact folder is what it left.
            let left = self.runs.get(&n).map(|r| r.artifacts_of(i)).unwrap_or_default();
            if !left.is_empty() {
                let bytes = left.iter().map(|(_, size)| size).sum();
                self.record(n, Rec::Artifacts { i, files: left.len() as u32, bytes });
            }
        }
    }

    /// The process of a test ended; its last output may refine the failure.
    pub fn proc_end(&mut self, n: u32, i: usize, at: f64) {
        self.record(n, Rec::ProcEnd { i, at });
        self.remember(n, i, false);
    }

    /// Writes a test's result into its workspace inventory.
    fn remember(&mut self, n: u32, i: usize, finished_now: bool) {
        let Some(run) = self.runs.get(&n) else { return };
        let Some(t) = run.tests.get(i) else { return };
        // Only real verdicts count: not skips, not tests cut short or killed by someone.
        if !matches!(t.status, Status::Passed | Status::Failed | Status::Timeout) || t.killed_by.is_some() {
            return;
        }
        let last = Last {
            run: run.id.clone(),
            status: t.status,
            tree: run.meta.tree.as_ref().map(|t| t.id.clone()),
            summary: t.failure.as_ref().map(|f| f.summary.clone()),
            at: now(),
        };
        let config = run.meta.selection.config();
        let tree = run.meta.tree.as_ref().and_then(|t| u32::from_str_radix(t.id.get(..8)?, 16).ok()).unwrap_or(0);
        let entry = Hist {
            id: t.id,
            run: n,
            at: now() as u32,
            ms: (t.duration.unwrap_or(0.0) * 1000.0).round() as u32,
            status: match t.status {
                Status::Passed => 1,
                Status::Timeout => 3,
                _ => 2,
            },
            attempt: t.attempt.min(255) as u8,
            cfg: 0,
            tree,
        };
        let path = self.dir.join("inventory").join(format!("{}.history", path_hash(&run.meta.workspace)));
        let inv = self.inventory.entry(run.meta.workspace.clone()).or_default();
        inv.configs.entry(config.clone()).or_default().insert(t.key.clone(), last);
        inv.dirty = true;
        if finished_now {
            // One fixed-size record per result, appended to the workspace's history.
            let cfg = match inv.config_names.iter().position(|c| *c == config) {
                Some(p) => p,
                None => {
                    inv.config_names.push(config);
                    inv.config_names.len() - 1
                }
            };
            if inv.hist.is_none() {
                let _ = std::fs::create_dir_all(self.dir.join("inventory"));
                inv.hist = std::fs::OpenOptions::new().create(true).append(true).open(path).ok().map(BufWriter::new);
            }
            if let Some(w) = inv.hist.as_mut() {
                let _ = w.write_all(&Hist { cfg: cfg as u16, ..entry }.encode());
            }
        }
    }

    /// nextest listed the tests of a binary: they exist, whether or not they ever run.
    pub fn listed(&mut self, n: u32, pkg: &str, bin: &str, ignored: bool, names: &[&str]) {
        let Some(ws) = self.runs.get(&n).map(|r| r.meta.workspace.clone()) else { return };
        let inv = self.inventory.entry(ws).or_default();
        let at = now();
        let in_list: std::collections::HashSet<&str> = names.iter().copied().collect();
        if ignored {
            // The second listing names only the ignored tests of the binary.
            for (k, known) in inv.known.iter_mut().filter(|(k, _)| k.pkg == pkg && k.bin == bin) {
                known.ignored = in_list.contains(k.name.as_str());
            }
        } else {
            inv.listed.insert((pkg.to_string(), bin.to_string()), at);
        }
        for name in names {
            let key = TestKey::new(pkg, bin, name);
            let next = inv.ids.len() as u32 + 1;
            inv.ids.entry(key.clone()).or_insert(next);
            let known = inv.known.entry(key).or_insert(Known { ignored, listed_at: at });
            known.listed_at = at;
            known.ignored |= ignored;
        }
        inv.dirty = true;
        self.ver += 1;
    }

    /// Reads every record of a workspace's history, oldest first.
    fn scan_history(&mut self, ws: &str, mut each: impl FnMut(Hist)) {
        if let Some(w) = self.inventory.get_mut(ws).and_then(|inv| inv.hist.as_mut()) {
            let _ = w.flush();
        }
        let path = self.dir.join("inventory").join(format!("{}.history", path_hash(ws)));
        let Ok(file) = File::open(path) else { return };
        let mut r = BufReader::with_capacity(1 << 20, file);
        let mut rec = [0u8; HIST_LEN];
        while r.read_exact(&mut rec).is_ok() {
            each(Hist::decode(&rec));
        }
    }

    /// Every result ever recorded for one test, oldest first.
    pub fn test_history(&mut self, ws: &str, id: u32) -> Vec<Hist> {
        let mut out = Vec::new();
        self.scan_history(ws, |h| {
            if h.id == id {
                out.push(h);
            }
        });
        out
    }

    /// The catalog of a workspace: every test known there, with its last result and
    /// what its history under `config` adds up to.
    pub fn catalog(&mut self, ws: &str, config: &str) -> Vec<CatRow> {
        let cfg = self.inventory.get(ws).and_then(|inv| inv.config_names.iter().position(|c| c == config));
        let mut aggs: HashMap<u32, Agg> = HashMap::new();
        if let Some(cfg) = cfg {
            self.scan_history(ws, |h| {
                if h.cfg as usize != cfg {
                    return;
                }
                let a = aggs.entry(h.id).or_default();
                a.runs += 1;
                a.fails += h.failed() as u32;
                if a.last_failed.is_some_and(|was| was != h.failed()) {
                    a.flips += 1;
                    a.unstable += (h.tree != 0 && h.tree == a.last_tree) as u32;
                }
                a.last_failed = Some(h.failed());
                a.last_tree = h.tree;
                a.recent.push(match h.status {
                    1 => 'P',
                    3 => 'T',
                    _ => 'F',
                });
                if a.recent.len() > 16 {
                    a.recent.remove(0);
                }
                a.last_ms = h.ms;
                a.total_ms += h.ms as u64;
                a.last_at = h.at;
                a.last_run = h.run;
            });
        }
        let Some(inv) = self.inventory.get(ws) else { return Vec::new() };
        let lasts = inv.configs.get(config);
        let mut rows: Vec<CatRow> = inv
            .ids
            .iter()
            .map(|(key, id)| {
                let known = inv.known.get(key).cloned();
                let relisted = inv.listed.get(&(key.pkg.clone(), key.bin.clone())).copied().unwrap_or(0.0);
                CatRow {
                    id: *id,
                    last: lasts.and_then(|l| l.get(key)).cloned(),
                    gone: known.as_ref().is_some_and(|k| k.listed_at + 1.0 < relisted),
                    known,
                    agg: aggs.remove(id).unwrap_or_default(),
                    key: key.clone(),
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            (a.key.pkg.as_str(), a.key.bin.as_str(), a.key.name.as_str()).cmp(&(
                b.key.pkg.as_str(),
                b.key.bin.as_str(),
                b.key.name.as_str(),
            ))
        });
        rows
    }

    /// Finds a test in a workspace's catalog by handle (`t42`) or by a unique part of its name.
    pub fn find_cataloged(&self, ws: &str, spec: &str) -> Result<(u32, TestKey), String> {
        let inv = self.inventory.get(ws).ok_or_else(|| format!("no tests are known for {ws} yet"))?;
        if let Some(id) = spec.strip_prefix('t').and_then(|d| d.parse::<u32>().ok()) {
            return inv
                .ids
                .iter()
                .find(|(_, v)| **v == id)
                .map(|(k, v)| (*v, k.clone()))
                .ok_or_else(|| format!("no test {spec} in this workspace"));
        }
        let hits: Vec<(&TestKey, &u32)> = inv.ids.iter().filter(|(k, _)| k.label().contains(spec)).collect();
        match hits.len() {
            0 => Err(format!("no known test matches `{spec}`")),
            1 => Ok((*hits[0].1, hits[0].0.clone())),
            _ => match hits.iter().find(|(k, _)| k.name == spec) {
                Some((k, id)) => Ok((**id, (*k).clone())),
                None => {
                    let mut some: Vec<String> = hits.iter().map(|(k, id)| format!("t{id} {}", k.label())).collect();
                    some.sort();
                    Err(format!("`{spec}` matches {} tests: {} …", hits.len(), some[..some.len().min(5)].join(", ")))
                }
            },
        }
    }

    /// Keeps the number of runs on disk bounded: archived runs go first, then the oldest.
    fn prune(&mut self) {
        while self.runs.len() > keep_runs() {
            let victim = self.runs.values().filter(|r| r.state != RunState::Running).min_by_key(|r| (!r.archived, r.n)).map(|r| r.n);
            let Some(n) = victim else { break };
            let _ = self.delete(n);
        }
    }

    /// Puts a finished run away, or brings it back. Nothing is removed from disk.
    pub fn archive(&mut self, n: u32, on: bool, actor: &str) -> Result<String, String> {
        match self.runs.get(&n) {
            None => return Err(format!("no run r{n}")),
            Some(r) if r.state == RunState::Running => return Err(format!("{} is still running", r.id)),
            Some(r) if r.archived == on => return Ok(format!("{} was already {}", r.id, if on { "archived" } else { "in view" })),
            Some(_) => {}
        }
        self.record(n, Rec::Archive { on, actor: actor.to_string(), at: now() });
        Ok(format!("r{n} {}", if on { "archived (duet restore brings it back)" } else { "restored" }))
    }

    /// Makes sure a run's tests are in memory, reading its log if needed.
    pub fn load(&mut self, n: u32) -> bool {
        match self.runs.get_mut(&n) {
            None => return false,
            Some(run) if run.loaded => {
                run.used_at = now();
                return true;
            }
            Some(_) => {}
        }
        let Some(mut run) = Run::replay(n, &self.run_dir(n), &mut self.ver) else { return false };
        run.used_at = now();
        self.runs.insert(n, run);
        self.evict(n);
        true
    }

    /// Unloads the finished runs used longest ago, keeping `keep` and a few more.
    fn evict(&mut self, keep: u32) {
        loop {
            let idle: Vec<(f64, u32)> =
                self.runs.values().filter(|r| r.loaded && r.state != RunState::Running && r.n != keep).map(|r| (r.used_at, r.n)).collect();
            if idle.len() < MAX_LOADED {
                return;
            }
            let Some(&(_, victim)) = idle.iter().min_by(|a, b| a.0.total_cmp(&b.0)) else { return };
            if let Some(run) = self.runs.get_mut(&victim) {
                run.unload();
            }
        }
    }

    pub fn flush(&mut self) {
        for run in self.runs.values_mut() {
            if run.dirty {
                if let Some(log) = run.log.as_mut() {
                    let _ = log.flush();
                }
                if let Some(w) = run.out_w.as_mut() {
                    let _ = w.flush();
                }
                run.dirty = false;
            }
        }
        for inv in self.inventory.values_mut() {
            if let Some(w) = inv.hist.as_mut() {
                let _ = w.flush();
            }
        }
    }

    /// Called before the broker exits.
    pub fn shutdown(&mut self) {
        self.flush();
        self.save_inventories();
    }

    /// Removes a run and its output from disk for good. Its results stay in the history.
    pub fn delete(&mut self, n: u32) -> Result<(), String> {
        match self.runs.get(&n) {
            None => return Err(format!("no run r{n}")),
            Some(r) if r.state == RunState::Running => return Err(format!("{} is still running; cancel it first", r.id)),
            Some(_) => {}
        }
        self.runs.remove(&n);
        self.ver += 1;
        let _ = std::fs::remove_dir_all(self.run_dir(n));
        Ok(())
    }

    /// An explicit run id wins; otherwise the newest run of the workspace.
    pub fn find_run(&self, run: Option<&str>, ws: Option<&str>) -> Result<u32, String> {
        if let Some(r) = run.filter(|r| !r.is_empty()) {
            let n: u32 = r.trim_start_matches('r').parse().map_err(|_| format!("`{r}` is not a run id (expected something like r3)"))?;
            return if self.runs.contains_key(&n) { Ok(n) } else { Err(format!("no run r{n}")) };
        }
        if let Some(ws) = ws.filter(|w| !w.is_empty()) {
            return self.runs.values().rev().find(|r| r.meta.workspace == ws).map(|r| r.n).ok_or_else(|| {
                let hint = if self.runs.is_empty() { "" } else { " (other workspaces have runs: `duet runs --all`)" };
                format!("no runs yet for {ws}{hint}")
            });
        }
        self.runs.keys().next_back().copied().ok_or_else(|| "no runs yet".to_string())
    }

    /// Accepts a handle like `t3`, or a fragment of the test name if it is unique.
    pub fn find_test(&mut self, n: u32, spec: &str) -> Result<usize, String> {
        if !self.load(n) {
            return Err(format!("no run r{n}"));
        }
        let run = &self.runs[&n];
        // `#12` is a position in this run, as the page uses; `t12` is the test's own number.
        if let Some(i) = spec.strip_prefix('#').and_then(|d| d.parse::<usize>().ok()) {
            return if i < run.tests.len() { Ok(i) } else { Err(format!("{} has no test at position {i}", run.id)) };
        }
        if let Some(id) = spec.strip_prefix('t').and_then(|d| d.parse::<u32>().ok()) {
            return run.by_id.get(&id).copied().ok_or_else(|| format!("{spec} did not run in {}", run.id));
        }
        let hits: Vec<&Test> = run.tests.iter().filter(|t| t.key.label().contains(spec)).collect();
        match hits.len() {
            0 => Err(format!("no test in {} matches `{spec}`", run.id)),
            1 => Ok(hits[0].i),
            _ => match hits.iter().find(|t| t.key.name == spec) {
                Some(t) => Ok(t.i),
                None => {
                    let some: Vec<String> = hits.iter().take(5).map(|t| format!("{} {}", t.handle(), t.key.label())).collect();
                    Err(format!("`{spec}` matches {} tests in {}: {} …", hits.len(), run.id, some.join(", ")))
                }
            },
        }
    }

    pub fn actor_name(&self, a: Option<&str>) -> String {
        a.map(str::trim).filter(|a| !a.is_empty()).map(str::to_string).unwrap_or_else(|| self.human.clone())
    }

    /// Records that `actor` was just shown these tests of run `n`.
    pub fn mark(&mut self, n: u32, actor: &str, shown: &[usize], opened: bool, advance: bool, cmd: &str) {
        self.ver += 1;
        let v = self.ver;
        let a = self.actors.entry(actor.to_string()).or_default();
        a.last_at = now();
        a.run = Some(n);
        a.cmd = cmd.to_string();
        if advance {
            a.cursors.insert(n, v);
        }
        if opened {
            a.viewing = shown.first().map(|i| (n, *i));
        }
        if let Some(run) = self.runs.get_mut(&n) {
            run.ver = v;
            run.touched = v;
            for &i in shown {
                if let Some(t) = run.tests.get_mut(i) {
                    let fresh = !t.seen.contains_key(actor);
                    let e = t.seen.entry(actor.to_string()).or_default();
                    if fresh || (opened && !e.opened) {
                        e.opened |= opened;
                        t.ver = v;
                        t.attn_ver = v;
                    }
                }
            }
        }
    }

    pub fn set_waiting(&mut self, actor: &str, on: bool) {
        self.ver += 1;
        let v = self.ver;
        let a = self.actors.entry(actor.to_string()).or_default();
        a.waiting = if on { a.waiting + 1 } else { a.waiting.saturating_sub(1) };
        a.last_at = now();
        if let Some(run) = a.run.and_then(|n| self.runs.get_mut(&n)) {
            run.ver = v;
            run.touched = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_records_survive_a_round_trip() {
        let h = Hist { id: 70_123, run: 4_000_000, at: 1_795_560_000, ms: 86_400_000, status: 3, attempt: 7, cfg: 513, tree: 0xb302_f469 };
        let back = Hist::decode(&h.encode());
        assert_eq!(
            (back.id, back.run, back.at, back.ms, back.status, back.attempt, back.cfg, back.tree),
            (h.id, h.run, h.at, h.ms, h.status, h.attempt, h.cfg, h.tree)
        );
        assert!(back.failed());
        assert!(!Hist { status: 1, ..h }.failed());
    }

    #[test]
    fn a_catalog_row_names_its_state() {
        let row = |last: Option<Status>, known: Option<bool>, gone: bool| CatRow {
            id: 1,
            key: TestKey::new("p", "b", "t"),
            last: last.map(|status| Last { run: "r1".into(), status, tree: None, summary: None, at: 0.0 }),
            known: known.map(|ignored| Known { ignored, listed_at: 0.0 }),
            gone,
            agg: Agg::default(),
        };
        assert_eq!(row(Some(Status::Passed), Some(false), false).state(), "passing");
        assert_eq!(row(Some(Status::Timeout), Some(false), false).state(), "failing");
        assert_eq!(row(None, Some(false), false).state(), "never run");
        assert_eq!(row(None, Some(true), false).state(), "ignored");
        // A test that left the code is gone, whatever it last did.
        assert_eq!(row(Some(Status::Failed), Some(false), true).state(), "gone");
    }

    #[test]
    fn a_run_counts_its_tests_per_program_and_module() {
        let meta = RunMeta {
            cmd: Vec::new(),
            cwd: String::new(),
            workspace: String::new(),
            branch: None,
            sha: None,
            actor: "someone".into(),
            tty: false,
            parent: None,
            pid: 0,
            streaming: true,
            tree: None,
            selection: Default::default(),
        };
        let mut run = Run::new(1, "r1".into(), meta, 0.0, 0, std::env::temp_dir().join("duet-no-such-run"));
        let mut ver = 0;
        let was_failing = Last { run: "r0".into(), status: Status::Failed, tree: None, summary: None, at: 0.0 };
        let results = [
            ("pkg", "walk::tests::one", Status::Passed, None),
            ("pkg", "walk::tests::two", Status::Failed, None),
            ("pkg", "walk::tests::three", Status::Passed, Some(was_failing)),
            ("pkg", "walk::four", Status::Timeout, None),
            ("it", "five", Status::Ignored, None),
        ];
        for (bin, name, status, prev) in results {
            let test = TestKey::new("pkg", bin, name);
            run.apply(&Rec::Finished { test, status, duration: 0.5, attempt: 1, at: 1.0, prev, history: true }, &mut ver);
        }

        // One entry per module that holds tests; a module's count leaves out its submodules.
        let groups = run.groups();
        let line = |g: &Value| {
            format!("{} {} {}/{}/{}/{}/{}", g["bin"], g["module"], g["failed"], g["running"], g["fixed"], g["passed"], g["other"])
        };
        assert_eq!(
            groups.iter().map(line).collect::<Vec<_>>(),
            [r#""pkg::it" "" 0/0/0/0/1"#, r#""pkg" "walk" 1/0/0/0/0"#, r#""pkg" "walk::tests" 1/0/1/1/0"#]
        );
        assert_eq!(groups[2]["time"], 1.5);
    }

    #[test]
    fn a_test_owns_the_files_in_its_folder_and_unused_folders_are_swept() {
        let dir = std::env::temp_dir().join(format!("duet-state-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let meta = RunMeta {
            cmd: Vec::new(),
            cwd: String::new(),
            workspace: String::new(),
            branch: None,
            sha: None,
            actor: "someone".into(),
            tty: false,
            parent: None,
            pid: 0,
            streaming: true,
            tree: None,
            selection: Default::default(),
        };
        let mut run = Run::new(1, "r1".into(), meta, 0.0, 0, dir.clone());
        let mut ver = 0;
        // A test and a module of the same name: `walk` is a test, and `walk::deep` is one too.
        for name in ["walk", "walk::deep", "idle"] {
            let test = TestKey::new("pkg", "pkg", name);
            run.apply(&Rec::Started { test, at: 1.0 }, &mut ver);
        }
        let root = run.artifacts_dir();
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("pkg/walk/trace.json", "{}");
        write("pkg/walk/ir/before.txt", "12345");
        write("pkg/walk/deep/dump.bin", "123");
        std::fs::create_dir_all(root.join("pkg/idle")).unwrap();
        std::fs::create_dir_all(root.join("pkg/never/ran")).unwrap();
        // A link may point anywhere, so it is not counted as a file of the test.
        std::os::unix::fs::symlink("/etc/hosts", root.join("pkg/walk/hosts")).unwrap();

        let files = |i| run.artifacts_of(i).into_iter().map(|(path, size)| (path.to_string_lossy().into_owned(), size)).collect::<Vec<_>>();
        assert_eq!(files(0), [("ir/before.txt".to_string(), 5), ("trace.json".to_string(), 2)]);
        assert_eq!(files(1), [("dump.bin".to_string(), 3)]);
        assert!(files(2).is_empty());
        assert_eq!(run.test_at(Path::new("pkg/walk/deep")), Some(1));
        assert_eq!(run.test_at(Path::new("pkg/walk/ir")), None);

        run.apply(&Rec::Artifacts { i: 0, files: 2, bytes: 7 }, &mut ver);
        run.apply(&Rec::Artifacts { i: 1, files: 1, bytes: 3 }, &mut ver);
        assert_eq!(run.artifact_totals(), (2, 3, 10));

        // The folders nobody wrote into go; everything with a file in it stays.
        assert!(!sweep_empty(&root));
        assert!(!root.join("pkg/idle").exists() && !root.join("pkg/never").exists());
        assert!(root.join("pkg/walk/deep/dump.bin").exists() && root.join("pkg/walk/ir/before.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
