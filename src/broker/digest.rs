//! Text for agents: bounded, grouped, and free of terminal escapes.
//! Every function also returns the same information as JSON.

use serde_json::{json, Value};

use super::state::{Counts, Inventory, Run, RunState, Test};
use crate::failure::strip_ansi;
use crate::paths::now;
use crate::proto::Status;

pub struct Digest {
    pub text: String,
    pub data: Value,
    /// Tests whose details this digest put in front of the reader.
    pub shown: Vec<usize>,
}

pub fn dur(s: f64) -> String {
    let s = s.max(0.0);
    if s < 1.0 {
        format!("{:.0}ms", s * 1000.0)
    } else if s < 60.0 {
        format!("{s:.1}s")
    } else {
        format!("{}m{:02}s", (s / 60.0) as u64, (s % 60.0) as u64)
    }
}

fn ago(at: f64) -> String {
    let d = (now() - at).max(0.0);
    if d < 90.0 {
        format!("{d:.0}s ago")
    } else if d < 5400.0 {
        format!("{:.0}m ago", d / 60.0)
    } else {
        format!("{:.0}h ago", d / 3600.0)
    }
}

pub fn head(run: &Run) -> String {
    let t = now();
    let end = run.ended_at.unwrap_or(t);
    // A long build is most of a short run: say how the time was split.
    let split = match run.tests_at.map(|at| at - run.started_at) {
        Some(build) if build >= 5.0 && run.state == RunState::Running => format!(" (build {})", dur(build)),
        Some(build) if build >= 5.0 => format!(" (build {}, tests {})", dur(build), dur(end - run.started_at - build)),
        _ => String::new(),
    };
    let state = match run.state {
        RunState::Running => format!("{} {}{split}", run.label(), dur(t - run.started_at)),
        _ => format!("{} in {}{split}", run.label(), dur(end - run.started_at)),
    };
    let mut place = run.ws_name();
    if let Some(tree) = run.meta.tree_label() {
        place.push_str(&format!(" {tree}"));
    }
    // A rerun of many failures has a command line pages long; the full one is in `--json`.
    let cmd = match &run.meta.parent {
        Some(parent) => format!("rerun of {parent}: {}", crate::failure::clip(&run.meta.cmd_line(), 110)),
        None => crate::failure::clip(&run.meta.cmd_line(), 110),
    };
    format!("{} · {} · {} · {} · by {}", run.id, state, cmd, place, run.meta.actor)
}

pub fn counts_line(run: &Run) -> String {
    let c = &run.counts();
    if c.total == 0 {
        return match (run.state, run.doing()) {
            (RunState::Running, Some(line)) => format!("no test has started yet · {line}"),
            (RunState::Running, None) => "no test has started yet".into(),
            _ => "no test ran".into(),
        };
    }
    let mut parts = vec![format!("{}/{} done", c.done, c.total)];
    if c.passed > 0 {
        let flaky = if c.flaky > 0 { format!(" ({} flaky)", c.flaky) } else { String::new() };
        parts.push(format!("{} passed{flaky}", c.passed));
    }
    if c.failed > 0 {
        let timeout = if c.timeout > 0 { format!(" ({} timed out)", c.timeout) } else { String::new() };
        parts.push(format!("{} failed{timeout}", c.failed));
    }
    if c.ignored > 0 {
        parts.push(format!("{} skipped", c.ignored));
    }
    if c.running > 0 {
        parts.push(format!("{} running", c.running));
    }
    if c.interrupted > 0 {
        parts.push(format!("{} not finished", c.interrupted));
    }
    if c.not_run > 0 {
        parts.push(format!("{} not run", c.not_run));
    }
    parts.join(" · ")
}

/// Which slice of the suite the run covers and how it was built, when not the default.
fn scope_line(run: &Run) -> Option<String> {
    let sel = &run.meta.selection;
    let mut parts: Vec<String> = sel.describe().map(|d| crate::failure::clip(&d, 200)).into_iter().collect();
    if sel.config() != "default" {
        parts.push(format!("configuration {}", sel.config()));
    }
    (!parts.is_empty()).then(|| format!("scope: {}", parts.join(" · ")))
}

fn fail_line(t: &Test) -> String {
    let f = t.failure.as_ref();
    let mut s = format!("  {} {} — {}", t.handle(), t.key.label(), f.map(|f| f.summary.as_str()).unwrap_or("failed"));
    if let Some(loc) = f.and_then(|f| f.location.as_deref()) {
        s.push_str(&format!(" @ {loc}"));
    }
    s.push_str(&change_note(t));
    if let Some(c) = &t.claim {
        s.push_str(&format!(" [claimed by {c}]"));
    }
    s
}

/// How a failure relates to the test's last known result.
fn change_note(t: &Test) -> String {
    let Some(c) = &t.change else { return String::new() };
    let since = c.since.as_deref().unwrap_or("an earlier run");
    match c.kind {
        "regressed" if c.same_code => format!(" [regressed: passed in {since} on identical code, so it is unstable]"),
        "regressed" => format!(" [regressed: passed in {since}]"),
        "still_failing" if c.differs => format!(" [also failed in {since}, in a different way]"),
        "still_failing" => format!(" [also failed in {since}]"),
        "new_failure" => " [new: no earlier result]".into(),
        _ => String::new(),
    }
}

/// One line comparing the run with earlier ones, plus the tests that now pass.
fn change_lines(run: &Run, since: u64, out: &mut Vec<String>) {
    let c = run.changes();
    if since == 0 && c.fixed + c.regressed + c.still_failing + c.new_failure > 0 {
        let mut parts = Vec::new();
        for (n, word) in [(c.fixed, "fixed"), (c.regressed, "regressed"), (c.still_failing, "still failing"), (c.new_failure, "new")] {
            if n > 0 {
                parts.push(format!("{n} {word}"));
            }
        }
        let unstable = if c.unstable > 0 { format!(" ({} flipped on identical code)", c.unstable) } else { String::new() };
        out.push(format!("vs earlier runs: {}{unstable}", parts.join(" · ")));
    }
    let fixed: Vec<&Test> =
        run.tests.iter().filter(|t| t.finished_ver > since && t.change.as_ref().is_some_and(|c| c.kind == "fixed")).collect();
    if !fixed.is_empty() {
        out.push(format!("now passing ({}):", fixed.len()));
        for t in fixed.iter().take(10) {
            let c = t.change.as_ref().unwrap();
            let since = c.since.as_deref().unwrap_or("an earlier run");
            let code = if c.same_code { ", identical code: unstable?" } else { "" };
            out.push(format!("  {} {} (failed in {since}{code})", t.handle(), t.key.label()));
        }
        if fixed.len() > 10 {
            out.push(format!("  … {} more: duet diff", fixed.len() - 10));
        }
    }
}

fn note_lines(run: &Run, since: u64, not_by: Option<&str>, cap: usize) -> Vec<String> {
    let picked: Vec<String> = run
        .notes
        .iter()
        .filter(|n| n.ver > since && not_by != Some(n.actor.as_str()))
        .map(|n| match n.test {
            Some(_) => format!("  {} on {}: {} ({})", n.actor, n.handle.as_deref().unwrap_or("a test"), n.text, ago(n.at)),
            None => format!("  {}: {} ({})", n.actor, n.text, ago(n.at)),
        })
        .collect();
    let skip = picked.len().saturating_sub(cap);
    picked.into_iter().skip(skip).collect()
}

fn problem_lines(run: &Run, out: &mut Vec<String>) {
    let Some(p) = run.problem() else { return };
    out.push(format!("problem: {p}"));
    if run.state == RunState::Lost {
        out.push("  for a run that outlasts your command timeout: duet run --detach …, then duet wait".into());
    }
    if let Some(x) = run.console_excerpt(60) {
        out.push("--- nextest output ---".into());
        out.push(x);
        out.push("---".into());
    }
}

fn next_hint(run: &Run, first_failure: Option<&Test>) -> Option<String> {
    let mut hints: Vec<String> = Vec::new();
    if let Some(t) = first_failure {
        hints.push(format!("duet show {}", t.handle()));
        hints.push("duet failures".into());
    }
    if run.state == RunState::Running {
        hints.push("duet wait".into());
    } else if first_failure.is_some() {
        hints.push("duet rerun --failed".into());
    }
    (!hints.is_empty()).then(|| format!("next: {}", hints.join(" · ")))
}

fn summary_data(run: &Run, c: &Counts, failed: &[&Test]) -> Value {
    json!({
        "run": run.id, "state": run.state, "exit_code": run.exit_code, "counts": c,
        "problem": run.problem(),
        "failed": failed.iter().map(|t| t.view(run)).collect::<Vec<_>>(),
    })
}

/// A full snapshot of the run.
pub fn status(run: &Run) -> Digest {
    let c = run.counts();
    let mut out = vec![head(run)];
    out.extend(scope_line(run));
    out.push(counts_line(run));
    let mut shown = Vec::new();
    problem_lines(run, &mut out);
    change_lines(run, 0, &mut out);

    let failed: Vec<&Test> = run.tests.iter().filter(|t| t.is_failure()).collect();
    if !failed.is_empty() {
        out.push(format!("failed ({}):", failed.len()));
        for t in failed.iter().take(25) {
            out.push(fail_line(t));
            shown.push(t.i);
        }
        if failed.len() > 25 {
            out.push(format!("  … {} more: duet failures", failed.len() - 25));
        }
    }

    let running: Vec<&Test> = run.tests.iter().filter(|t| t.status == Status::Running).collect();
    if !running.is_empty() {
        let t0 = now();
        let names: Vec<String> = running
            .iter()
            .take(6)
            .map(|t| {
                let took = t.started_at.map(|s| format!(" ({})", dur(t0 - s))).unwrap_or_default();
                format!("{} {}{took}", t.handle(), t.key.label())
            })
            .collect();
        let more = if running.len() > 6 { ", …" } else { "" };
        out.push(format!("running ({}): {}{more}", running.len(), names.join(", ")));
    }

    let notes = note_lines(run, 0, None, 10);
    if !notes.is_empty() {
        out.push("notes:".into());
        out.extend(notes);
    }
    // Files the tests left behind are easy to miss: say that there are some, and how to get to them.
    let (tests, files, bytes) = run.artifact_totals();
    if files > 0 {
        let from = if tests == 1 { "1 test".to_string() } else { format!("{} tests", thousands(tests as usize)) };
        out.push(format!("artifacts: {} from {from} · duet artifacts", files_and_size(files as usize, bytes)));
    }
    out.extend(next_hint(run, failed.first().copied()));
    Digest { text: out.join("\n"), data: summary_data(run, &c, &failed), shown }
}

/// Whether a blocked `wait` should return now.
pub fn should_wake(run: &Run, cursor: u64, me: &str, until_done: bool) -> bool {
    if run.state != RunState::Running {
        return true;
    }
    if until_done {
        return false;
    }
    run.tests.iter().any(|t| t.is_failure() && t.finished_ver > cursor) || run.notes.iter().any(|n| n.ver > cursor && n.actor != me)
}

/// What changed since `cursor`. `waited` is set when the wait timed out.
pub fn delta(run: &Run, cursor: u64, me: &str, waited: Option<u64>) -> Digest {
    let c = run.counts();
    let mut out = vec![head(run), counts_line(run)];
    let mut shown = Vec::new();

    let new_failed: Vec<&Test> = run.tests.iter().filter(|t| t.is_failure() && t.finished_ver > cursor).collect();
    let finished = run.tests.iter().filter(|t| t.finished_ver > cursor).count();
    if cursor > 0 && finished > 0 {
        out.push(format!("since your last check: {finished} finished, {} failed", new_failed.len()));
    }
    if !new_failed.is_empty() {
        out.push(if cursor > 0 { "new failures:".into() } else { format!("failed ({}):", new_failed.len()) });
        for t in new_failed.iter().take(25) {
            out.push(fail_line(t));
            shown.push(t.i);
        }
        if new_failed.len() > 25 {
            out.push(format!("  … {} more: duet failures", new_failed.len() - 25));
        }
    }
    change_lines(run, cursor, &mut out);
    let notes = note_lines(run, cursor, Some(me), 20);
    if !notes.is_empty() {
        out.push("new notes:".into());
        out.extend(notes.iter().cloned());
    }

    if run.state == RunState::Running {
        if let Some(secs) = waited {
            if new_failed.is_empty() && notes.is_empty() {
                out.push(format!("no new failures or notes in {secs}s; still running"));
            }
        }
    } else {
        problem_lines(run, &mut out);
    }
    let any_failure = run.tests.iter().find(|t| t.is_failure());
    out.extend(next_hint(run, new_failed.first().copied().or(any_failure)));
    Digest { text: out.join("\n"), data: summary_data(run, &c, &new_failed), shown }
}

/// Failures grouped by cause, so one broken helper is one entry.
pub fn failures(run: &Run) -> Digest {
    let failed: Vec<&Test> = run.tests.iter().filter(|t| t.is_failure()).collect();
    let mut groups: Vec<(String, Vec<&Test>)> = Vec::new();
    for t in &failed {
        let sig = t.failure.as_ref().map(|f| f.signature.clone()).unwrap_or_default();
        match groups.iter_mut().find(|(s, _)| *s == sig) {
            Some((_, v)) => v.push(t),
            None => groups.push((sig, vec![t])),
        }
    }

    let mut out = Vec::new();
    if failed.is_empty() {
        out.push(format!("no failed tests in {} ({})", run.id, counts_line(run)));
        problem_lines(run, &mut out);
    } else {
        let causes = if groups.len() == 1 { "1 cause".to_string() } else { format!("{} distinct causes", groups.len()) };
        out.push(format!("{} failed in {} · {causes}", failed.len(), run.id));
    }
    for (n, (_, tests)) in groups.iter().enumerate() {
        let f = tests[0].failure.as_ref();
        let mut title = format!("[{}] ", n + 1);
        if tests.len() > 1 {
            title.push_str(&format!("×{} ", tests.len()));
        }
        // Members of a group can differ in the numbers of their message: show its shape then.
        let same = tests.iter().all(|t| t.failure.as_ref().map(|x| &x.summary) == f.map(|x| &x.summary));
        match f {
            Some(f) if same => title.push_str(&f.summary),
            Some(f) => title.push_str(&crate::failure::shape(&f.summary)),
            None => title.push_str("failed"),
        }
        if let Some(loc) = f.and_then(|f| f.location.as_deref()) {
            title.push_str(&format!(" @ {loc}"));
        }
        out.push(title);
        if let Some(f) = f {
            if let (Some(l), Some(r)) = (&f.left, &f.right) {
                out.push(format!("      left: {l}"));
                out.push(format!("     right: {r}"));
            }
        }
        for t in tests.iter().take(10) {
            let claim = t.claim.as_ref().map(|c| format!(" [claimed by {c}]")).unwrap_or_default();
            out.push(format!("    {} {}{claim}", t.handle(), t.key.label()));
        }
        if tests.len() > 10 {
            out.push(format!("    … {} more", tests.len() - 10));
        }
        out.push(format!("    repro: {}", tests[0].repro(&run.meta)));
    }

    let data = json!({
        "run": run.id,
        "groups": groups.iter().map(|(_, tests)| json!({
            "failure": tests[0].failure,
            "tests": tests.iter().map(|t| json!({"handle": t.handle(), "label": t.key.label(), "repro": t.repro(&run.meta), "claim": t.claim})).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    Digest { text: out.join("\n"), data, shown: failed.iter().map(|t| t.i).collect() }
}

pub struct ShowOpts {
    pub tail: usize,
    pub all: bool,
    pub grep: Option<regex_lite::Regex>,
    pub stream: Option<u8>,
    pub attempt: Option<u32>,
    /// Keep the escape sequences the test wrote instead of stripping them.
    pub ansi: bool,
}

pub fn status_word(t: &Test) -> &'static str {
    match t.status {
        Status::Running => "running",
        Status::Passed if t.flaky() => "passed (flaky)",
        Status::Passed => "passed",
        Status::Failed => "failed",
        Status::Timeout => "timed out",
        Status::Ignored => "skipped",
        Status::Interrupted => "not finished",
    }
}

/// Everything about one test, with its output tail.
pub fn show(run: &Run, i: usize, o: &ShowOpts, raw: String) -> Digest {
    let t = &run.tests[i];
    let mut title = format!("{} {} · {}", t.handle(), t.key.label(), status_word(t));
    match (t.duration, t.started_at) {
        (Some(d), _) => title.push_str(&format!(" · {}", dur(d))),
        (None, Some(s)) if t.status == Status::Running => title.push_str(&format!(" · {} so far", dur(now() - s))),
        _ => {}
    }
    if t.attempt > 1 {
        title.push_str(&format!(" · attempt {}", t.attempt));
    }
    let mut out = vec![title];

    if let Some(f) = &t.failure {
        out.push("failure:".into());
        out.extend(f.message.lines().map(|l| format!("  {l}")));
        if let Some(loc) = &f.location {
            out.push(format!("  at {loc}"));
        }
    }
    out.push(format!("repro: {}", t.repro(&run.meta)));
    if let Some((files, bytes)) = t.artifacts {
        out.push(format!("artifacts: {} · duet artifacts {}", files_and_size(files as usize, bytes), t.handle()));
    }
    if let Some(c) = &t.claim {
        out.push(format!("claimed by {c}"));
    }
    let notes: Vec<String> =
        run.notes.iter().filter(|n| n.test == Some(i)).map(|n| format!("  {}: {} ({})", n.actor, n.text, ago(n.at))).collect();
    if !notes.is_empty() {
        out.push("notes:".into());
        out.extend(notes);
    }

    let attempt = o.attempt.unwrap_or(t.attempt);
    let text = if o.ansi { raw } else { strip_ansi(&raw) };
    let mut lines: Vec<&str> = text.lines().collect();
    crate::failure::trim_harness(&mut lines, &t.key.name);
    if let Some(re) = &o.grep {
        // Patterns are written against what one reads, not against the escapes.
        lines.retain(|l| if o.ansi { re.is_match(&strip_ansi(l)) } else { re.is_match(l) });
    }
    let total = lines.len();
    let skip = if o.all { 0 } else { total.saturating_sub(o.tail) };
    let mut label = format!("{total} line{}", if total == 1 { "" } else { "s" });
    match o.stream {
        Some(1) => label.push_str(" of stdout"),
        Some(2) => label.push_str(" of stderr"),
        _ => {}
    }
    if o.grep.is_some() {
        label.push_str(" matching");
    }
    if t.attempt > 1 {
        label.push_str(&format!(", attempt {attempt} of {}", t.attempt));
    }
    if skip > 0 {
        label.push_str(&format!(", last {} shown (--all for everything)", total - skip));
    }
    out.push(format!("--- output: {label} ---"));
    if total == 0 {
        out.push(if run.meta.streaming { "(none)".into() } else { "(none: this run was started without live streaming)".to_string() });
    }
    out.extend(lines[skip..].iter().map(|l| l.to_string()));
    if o.ansi && total > skip {
        // Whatever style the output ended in must not leak into what follows.
        out.last_mut().unwrap().push_str("\x1b[0m");
    }
    if t.truncated {
        out.push("[the output was cut off: 16 MB are kept per test]".into());
    }
    if t.status == Status::Running {
        out.push(format!("[still running — follow with: duet tail {}]", t.handle()));
    }

    let mut data = t.view(run);
    data["output"] = json!(lines[skip..].join("\n"));
    Digest { text: out.join("\n"), data, shown: vec![i] }
}

/// A size as people write it: `412 B`, `41.3 KB`, `4.1 MB`.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 999.95 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn files_and_size(files: usize, bytes: u64) -> String {
    format!("{} file{}, {}", thousands(files), if files == 1 { "" } else { "s" }, size(bytes))
}

/// What the tests of a run left in their artifact folders, and where those folders are on
/// disk: for one test its files, otherwise the tests that left any. `path_only` prints just
/// the folder, for use in a script.
pub fn artifacts(run: &Run, test: Option<usize>, top: usize, path_only: bool) -> Digest {
    let root = run.artifacts_dir();
    let Some(i) = test else {
        // Failures first: their files are the ones someone is about to read.
        let mut with: Vec<&Test> = run.tests.iter().filter(|t| t.artifacts.is_some()).collect();
        with.sort_by_key(|t| (!t.is_failure(), t.i));
        let folder = |t: &Test| root.join(t.key.artifact_path());
        let (tests, files, bytes) = run.artifact_totals();
        let mut out = Vec::new();
        if with.is_empty() {
            out.push(format!("no test of {} left files", run.id));
            out.push("a test finds its own folder in DUET_ARTIFACTS; what it leaves there is kept with the run".into());
            out.push(format!("the run's artifact folder: {}", root.display()));
        } else {
            out.push(format!(
                "{} · {} test{} left {} · {}",
                run.id,
                thousands(tests as usize),
                if tests == 1 { "" } else { "s" },
                files_and_size(files as usize, bytes),
                root.display()
            ));
            for t in with.iter().take(top) {
                let (files, bytes) = t.artifacts.unwrap_or_default();
                out.push(format!("  {} {} · {} · {}", t.handle(), t.key.label(), status_word(t), files_and_size(files as usize, bytes)));
                out.push(format!("      {}", folder(t).display()));
            }
            if with.len() > top {
                out.push(format!("  … {} more: duet artifacts --top {}", with.len() - top, with.len()));
            }
        }
        let data = json!({
            "run": run.id, "dir": root, "tests": tests, "files": files, "bytes": bytes,
            "with_artifacts": with.iter().take(top.max(500)).map(|t| json!({
                "handle": t.handle(), "label": t.key.label(), "status": t.status, "dir": folder(t),
                "files": t.artifacts.map(|a| a.0), "bytes": t.artifacts.map(|a| a.1),
            })).collect::<Vec<_>>(),
        });
        let text = if path_only { root.display().to_string() } else { out.join("\n") };
        return Digest { text, data, shown: Vec::new() };
    };

    let t = &run.tests[i];
    let dir = root.join(t.key.artifact_path());
    let files = run.artifacts_of(i);
    let bytes: u64 = files.iter().map(|(_, size)| size).sum();
    let mut out = vec![format!(
        "{} {} · {}",
        t.handle(),
        t.key.label(),
        if files.is_empty() { "no files".to_string() } else { files_and_size(files.len(), bytes) }
    )];
    out.push(dir.display().to_string());
    if files.is_empty() {
        out.push(match t.status {
            Status::Running => "  nothing yet: it is still running, and files show up as it writes them".to_string(),
            _ => "  the test left nothing in its folder (DUET_ARTIFACTS)".to_string(),
        });
    }
    out.extend(files.iter().take(top).map(|(path, bytes)| format!("  {:>9}  {}", size(*bytes), path.display())));
    if files.len() > top {
        out.push(format!("  … {} more: duet artifacts {} --top {}", files.len() - top, t.handle(), files.len()));
    }
    let data = json!({
        "run": run.id, "test": t.handle(), "label": t.key.label(), "dir": dir, "bytes": bytes,
        "files": files.iter().map(|(path, bytes)| json!({"path": path, "file": dir.join(path), "bytes": bytes})).collect::<Vec<_>>(),
    });
    let text = if path_only { dir.display().to_string() } else { out.join("\n") };
    Digest { text, data, shown: Vec::new() }
}

pub fn runs<'a>(runs: impl Iterator<Item = &'a Run>) -> Digest {
    let mut out = Vec::new();
    let mut data = Vec::new();
    for run in runs {
        let c = run.counts();
        let put_away = if run.archived { " · archived" } else { "" };
        out.push(format!("{}\n    {} · started {}{put_away}", head(run), counts_line(run), ago(run.started_at)));
        data.push(json!({"run": run.id, "state": run.state, "counts": c, "workspace": run.meta.workspace, "cmd": run.meta.cmd, "started_at": run.started_at}));
    }
    if out.is_empty() {
        out.push("no runs".into());
    }
    Digest { text: out.join("\n"), data: Value::Array(data), shown: Vec::new() }
}

/// The tail of nextest's own output (build progress, warnings, summaries).
pub fn console(run: &Run, tail: usize, ansi: bool) -> Digest {
    let clean = if ansi { run.console.text() } else { strip_ansi(&run.console.text()) };
    let lines: Vec<&str> = clean.lines().collect();
    let skip = lines.len().saturating_sub(tail);
    let text = if lines.is_empty() { format!("{} has no captured nextest output yet", run.id) } else { lines[skip..].join("\n") };
    Digest { data: json!({"run": run.id, "text": text}), text, shown: Vec::new() }
}

/// What differs in the code two runs were started on.
#[derive(Default)]
pub struct CodeDiff {
    /// Both runs recorded their working tree.
    pub known: bool,
    pub same: bool,
    pub files: Vec<String>,
    pub note: Option<String>,
}

fn final_result(t: &Test) -> bool {
    matches!(t.status, Status::Passed | Status::Failed | Status::Timeout)
}

/// Compares the results (and the code) of any two runs: `a` is the earlier one.
pub fn diff(a: &Run, b: &Run, code: &CodeDiff) -> Digest {
    let find = |run: &Run, t: &Test| run.index.get(&t.key).copied();
    let (mut fixed, mut regressed, mut still, mut only_b) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut both_pass, mut only_b_pass, mut only_a_pass) = (0, 0, 0);
    for tb in b.tests.iter().filter(|t| final_result(t)) {
        match find(a, tb).map(|i| &a.tests[i]).filter(|t| final_result(t)) {
            Some(ta) => match (ta.is_failure(), tb.is_failure()) {
                (true, false) => fixed.push((ta, tb)),
                (false, true) => regressed.push((ta, tb)),
                (true, true) => still.push((ta, tb)),
                (false, false) => both_pass += 1,
            },
            None if tb.is_failure() => only_b.push(tb),
            None => only_b_pass += 1,
        }
    }
    let mut only_a = Vec::new();
    for ta in a.tests.iter().filter(|t| final_result(t)) {
        if !find(b, ta).is_some_and(|i| final_result(&b.tests[i])) {
            if ta.is_failure() {
                only_a.push(ta);
            } else {
                only_a_pass += 1;
            }
        }
    }

    let summary = |t: &Test| t.failure.as_ref().map(|f| f.summary.clone()).unwrap_or_else(|| "failed".into());
    let place = |t: &Test| t.failure.as_ref().and_then(|f| f.location.clone()).map(|l| format!(" @ {l}")).unwrap_or_default();
    let mut out = vec![format!("{} → {} · {}", a.id, b.id, b.ws_name())];

    let label = |r: &Run| r.meta.tree_label().unwrap_or_else(|| "not a git checkout".into());
    if !code.known {
        out.push(format!("code: {} → {} (not recorded for both runs)", label(a), label(b)));
    } else if code.same {
        out.push(format!("code: identical ({})", label(b)));
    } else {
        out.push(format!("code: {} → {}", label(a), label(b)));
        if !code.files.is_empty() {
            let shown: Vec<&str> = code.files.iter().take(30).map(String::as_str).collect();
            let more = if code.files.len() > 30 { format!(", … {} more", code.files.len() - 30) } else { String::new() };
            let verb = if code.files.len() == 1 { "file differs" } else { "files differ" };
            out.push(format!("  {} {verb}: {}{more}", code.files.len(), shown.join(", ")));
        }
    }
    out.extend(code.note.iter().map(|n| format!("  {n}")));

    let mut parts = vec![
        format!("{} fixed", fixed.len()),
        format!("{} regressed", regressed.len()),
        format!("{} still failing", still.len()),
        format!("{both_pass} pass in both"),
    ];
    if !only_a.is_empty() || only_a_pass > 0 {
        parts.push(format!("{} only in {}", only_a.len() + only_a_pass, a.id));
    }
    if !only_b.is_empty() || only_b_pass > 0 {
        parts.push(format!("{} only in {}", only_b.len() + only_b_pass, b.id));
    }
    out.push(format!("results: {}", parts.join(" · ")));
    if code.known && code.same && !(fixed.is_empty() && regressed.is_empty()) {
        let flipped = match fixed.len() + regressed.len() {
            1 => "the test that flipped is unstable".to_string(),
            n => format!("the {n} tests that flipped are unstable"),
        };
        out.push(format!("  the code is identical, so {flipped}"));
    }

    if !fixed.is_empty() {
        out.push(format!("fixed ({}):", fixed.len()));
        out.extend(fixed.iter().take(25).map(|(ta, tb)| format!("  {} {} — was: {}", tb.handle(), tb.key.label(), summary(ta))));
    }
    if !regressed.is_empty() {
        out.push(format!("regressed ({}):", regressed.len()));
        out.extend(regressed.iter().take(25).map(|(_, tb)| format!("  {} {} — {}{}", tb.handle(), tb.key.label(), summary(tb), place(tb))));
    }
    if !still.is_empty() {
        out.push(format!("still failing ({}):", still.len()));
        for (ta, tb) in still.iter().take(25) {
            let same = ta.failure.as_ref().map(|f| &f.summary) == tb.failure.as_ref().map(|f| &f.summary);
            let was = if same { String::new() } else { format!(" [differently; was: {}]", summary(ta)) };
            out.push(format!("  {} {} — {}{}{was}", tb.handle(), tb.key.label(), summary(tb), place(tb)));
        }
    }
    if !only_b.is_empty() {
        out.push(format!("failing in {}, not run in {} ({}):", b.id, a.id, only_b.len()));
        out.extend(only_b.iter().take(25).map(|t| format!("  {} {} — {}{}", t.handle(), t.key.label(), summary(t), place(t))));
    }
    if !only_a.is_empty() {
        out.push(format!("failed in {}, not run in {} ({}):", a.id, b.id, only_a.len()));
        out.extend(only_a.iter().take(25).map(|t| format!("  {}:{} {} — {}", a.id, t.handle(), t.key.label(), summary(t))));
    }

    // Each entry names its test program and module too, so the page can group the lists.
    let entry = |t: &Test, cause: &Test| {
        json!({"i": t.i, "handle": t.handle(), "label": t.key.label(), "name": t.key.name, "binary_id": t.key.binary_id(),
               "module": t.key.module(), "summary": t.failure.as_ref().map(|f| f.summary.clone()),
               "signature": cause.failure.as_ref().map(|f| f.signature.clone())})
    };
    let pair = |(ta, tb): &(&Test, &Test)| {
        let mut e = entry(tb, if tb.is_failure() { tb } else { ta });
        e["was"] = json!(ta.failure.as_ref().map(|f| f.summary.clone()));
        e["differs"] = json!(ta.failure.as_ref().map(|f| &f.summary) != tb.failure.as_ref().map(|f| &f.summary));
        e
    };
    let single = |t: &&Test| {
        let mut e = entry(t, t);
        e["summary"] = json!(summary(t));
        e
    };
    let data = json!({
        "a": a.id, "b": b.id,
        "code": {"known": code.known, "same": code.same, "files": code.files, "note": code.note, "a": a.meta.tree_label(), "b": b.meta.tree_label()},
        "fixed": fixed.iter().map(pair).collect::<Vec<_>>(),
        "regressed": regressed.iter().map(pair).collect::<Vec<_>>(),
        "still_failing": still.iter().map(pair).collect::<Vec<_>>(),
        "only_b_failing": only_b.iter().map(single).collect::<Vec<_>>(),
        "only_a_failing": only_a.iter().map(single).collect::<Vec<_>>(),
        "pass_in_both": both_pass, "only_a_passing": only_a_pass, "only_b_passing": only_b_pass,
    });
    let shown = regressed.iter().chain(still.iter()).map(|(_, tb)| tb.i).chain(only_b.iter().map(|t| t.i)).collect();
    Digest { text: out.join("\n"), data, shown }
}

fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (k, c) in digits.chars().enumerate() {
        if k > 0 && (digits.len() - k).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Failing tests a suite overview lists in full; past this it gives the count.
const SUITE_CAP: usize = 2000;

/// The state of a whole suite as its runs, however partial, add up: the last
/// result of every test under one build configuration. `tree` is the code now.
pub fn suite(ws: &str, inv: Option<&Inventory>, config: &str, tree: Option<&str>) -> Digest {
    let name = std::path::Path::new(ws).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| ws.to_string());
    let tests = inv.and_then(|i| i.configs.get(config));
    let others: Vec<String> = inv
        .map(|i| {
            i.configs.iter().filter(|(c, _)| c.as_str() != config).map(|(c, t)| format!("{c} ({} tests)", thousands(t.len()))).collect()
        })
        .unwrap_or_default();
    let mut out = vec![format!("suite · {name} · configuration {config}")];
    let Some(tests) = tests.filter(|t| !t.is_empty()) else {
        out.push("no results yet for this configuration".into());
        if !others.is_empty() {
            out.push(format!("other configurations: {} (duet suite --config ...)", others.join(", ")));
        }
        return Digest { text: out.join("\n"), data: json!({"workspace": ws, "config": config, "known": 0}), shown: Vec::new() };
    };

    // A result is stale when the code has changed since the run that produced it.
    let stale = |tree_of: &Option<String>| tree.is_some() && tree_of.as_deref() != tree;
    let failing: Vec<_> = tests.iter().filter(|(_, l)| matches!(l.status, Status::Failed | Status::Timeout)).collect();
    let n_stale = tests.values().filter(|l| stale(&l.tree)).count();
    let mut line = format!(
        "{} tests known · {} passing · {} failing",
        thousands(tests.len()),
        thousands(tests.len() - failing.len()),
        thousands(failing.len())
    );
    // Said once when it holds for everything, as it does while someone is editing between runs.
    let all_stale = n_stale == tests.len();
    match tree {
        Some(_) if n_stale == 0 => line.push_str(" · every result is for the current code"),
        Some(_) if all_stale => line.push_str(" · every result predates the current code"),
        Some(_) => line.push_str(&format!(" · {} results predate the current code", thousands(n_stale))),
        None => {}
    }
    out.push(line);

    // Per package, largest trouble first.
    let mut pkgs: std::collections::BTreeMap<&str, (usize, usize, usize)> = std::collections::BTreeMap::new();
    for (k, l) in tests {
        let e = pkgs.entry(k.pkg.as_str()).or_default();
        e.0 += 1;
        e.1 += matches!(l.status, Status::Failed | Status::Timeout) as usize;
        e.2 += stale(&l.tree) as usize;
    }
    let mut rows: Vec<(&str, (usize, usize, usize))> = pkgs.into_iter().collect();
    rows.sort_by_key(|(p, (_, f, s))| (std::cmp::Reverse(*f), std::cmp::Reverse(*s), *p));
    if rows.len() > 1 {
        out.push("packages:".into());
        for (pkg, (n, f, s)) in rows.iter().take(15) {
            let mut row = format!("  {pkg}: {} tests", thousands(*n));
            if *f > 0 {
                row.push_str(&format!(", {f} failing"));
            }
            if *s > 0 && !all_stale {
                row.push_str(&format!(", {} stale", thousands(*s)));
            }
            out.push(row);
        }
        if rows.len() > 15 {
            out.push(format!("  … {} more packages", rows.len() - 15));
        }
    }

    // Newest results first: those are the ones being worked on.
    let mut listed: Vec<_> = failing.clone();
    listed.sort_by(|a, b| b.1.at.total_cmp(&a.1.at).then_with(|| a.0.label().cmp(&b.0.label())));
    if !listed.is_empty() {
        out.push(format!("failing ({}), newest result first:", listed.len()));
        for (k, l) in listed.iter().take(30) {
            let old = if stale(&l.tree) && !all_stale { ", before the current code" } else { "" };
            let handle = inv.and_then(|i| i.ids.get(*k)).map(|id| format!("t{id} ")).unwrap_or_default();
            out.push(format!("  {handle}{} — {} (in {}{old})", k.label(), l.summary.as_deref().unwrap_or("failed"), l.run));
        }
        if listed.len() > 30 {
            out.push(format!("  … {} more", listed.len() - 30));
        }
    }
    if !others.is_empty() {
        out.push(format!("other configurations: {}", others.join(", ")));
    }

    // The same per test program, which is what the page groups by.
    let mut programs: std::collections::BTreeMap<String, (usize, usize, usize)> = std::collections::BTreeMap::new();
    for (k, l) in tests {
        let e = programs.entry(k.binary_id()).or_default();
        e.0 += 1;
        e.1 += matches!(l.status, Status::Failed | Status::Timeout) as usize;
        e.2 += stale(&l.tree) as usize;
    }
    let data = json!({
        "workspace": ws, "name": name, "config": config, "tree": tree,
        "known": tests.len(), "failing": failing.len(), "stale": n_stale,
        "packages": rows.iter().map(|(p, (n, f, s))| json!({"package": p, "tests": n, "failing": f, "stale": s})).collect::<Vec<_>>(),
        "programs": programs.iter().map(|(p, (n, f, s))| json!({"binary_id": p, "tests": n, "failing": f, "stale": s})).collect::<Vec<_>>(),
        "failing_tests": listed.iter().take(SUITE_CAP).map(|(k, l)| json!({
            "handle": inv.and_then(|i| i.ids.get(*k)).map(|id| format!("t{id}")),
            "label": k.label(), "name": k.name, "binary_id": k.binary_id(), "module": k.module(),
            "summary": l.summary, "run": l.run, "at": l.at, "stale": stale(&l.tree),
        })).collect::<Vec<_>>(),
        "other_configs": others,
    });
    Digest { text: out.join("\n"), data, shown: Vec::new() }
}

/// What a run changed, for the person who started it from a terminal: nextest
/// has already printed the results, so only the comparison with earlier runs is added.
pub fn footer(run: &Run) -> Digest {
    let brief = |t: &Test| json!({"handle": t.handle(), "label": t.key.label(), "summary": t.failure.as_ref().map(|f| f.summary.clone())});
    let of = |kind: &str, flipped: bool| -> Vec<Value> {
        run.tests
            .iter()
            .filter(|t| t.change.as_ref().is_some_and(|c| c.kind == kind && c.same_code == flipped))
            .take(6)
            .map(brief)
            .collect()
    };
    let unstable: Vec<Value> = run.tests.iter().filter(|t| t.change.as_ref().is_some_and(|c| c.same_code)).take(6).map(brief).collect();
    let data = json!({
        "run": run.id, "changes": run.changes(), "counts": run.counts(),
        "regressed": of("regressed", false), "fixed": of("fixed", false), "new": of("new_failure", false), "unstable": unstable,
    });
    Digest { text: String::new(), data, shown: Vec::new() }
}

/// The tests that took longest, and how much of the run's test time they account for.
pub fn slowest(run: &Run, top: usize) -> Digest {
    let mut timed: Vec<&Test> = run.tests.iter().filter(|t| t.duration.is_some()).collect();
    timed.sort_by(|a, b| b.duration.unwrap_or(0.0).total_cmp(&a.duration.unwrap_or(0.0)));
    let total: f64 = timed.iter().filter_map(|t| t.duration).sum();
    let shown: f64 = timed.iter().take(top).filter_map(|t| t.duration).sum();
    let mut out = vec![head(run)];
    if timed.is_empty() {
        out.push("no test has finished yet".into());
    } else {
        let share = if total > 0.0 { shown / total * 100.0 } else { 0.0 };
        out.push(format!(
            "slowest {} of {} tests: {} of {} test time ({share:.0}%)",
            top.min(timed.len()),
            timed.len(),
            dur(shown),
            dur(total)
        ));
        for t in timed.iter().take(top) {
            let state = if t.is_failure() { format!(" [{}]", status_word(t)) } else { String::new() };
            out.push(format!("  {:>8}  {} {}{state}", dur(t.duration.unwrap_or(0.0)), t.handle(), t.key.label()));
        }
    }
    let data = json!({
        "run": run.id, "test_time": total,
        "slowest": timed.iter().take(top).map(|t| json!({"handle": t.handle(), "label": t.key.label(), "duration": t.duration, "status": t.status})).collect::<Vec<_>>(),
    });
    Digest { text: out.join("\n"), data, shown: Vec::new() }
}

/// The catalog: tests known in a workspace, with what their history says.
pub fn tests(ws: &str, config: &str, rows: &[super::state::CatRow], counts: &Value, filter: &str, top: usize) -> String {
    let name = std::path::Path::new(ws).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| ws.to_string());
    let n = |key: &str| counts[key].as_u64().unwrap_or(0) as usize;
    let mut out = vec![format!(
        "catalog · {name} · configuration {config} · {} tests: {} passing · {} failing · {} never run{}{}",
        thousands(n("all")),
        thousands(n("passing")),
        thousands(n("failing")),
        thousands(n("never")),
        if n("unstable") > 0 { format!(" · {} unstable", n("unstable")) } else { String::new() },
        if n("gone") > 0 { format!(" · {} no longer in the code", n("gone")) } else { String::new() },
    )];
    if rows.is_empty() {
        out.push(if n("all") == 0 {
            "nothing is known yet: tests appear after the first `duet run`".into()
        } else {
            "no test matches".to_string()
        });
        return out.join("\n");
    }
    if filter != "all" || rows.len() != n("all") {
        out.push(format!("{} match{}:", thousands(rows.len()), if rows.len() > top { format!(", first {top}") } else { String::new() }));
    }
    for r in rows.iter().take(top) {
        let mut line = format!("  t{} {} · {}", r.id, r.key.label(), r.state());
        if r.agg.runs > 0 {
            line.push_str(&format!(
                " · {} · {} · {} run{}",
                r.agg.recent,
                dur(r.agg.last_ms as f64 / 1000.0),
                r.agg.runs,
                if r.agg.runs == 1 { "" } else { "s" }
            ));
            if r.agg.fails > 0 {
                line.push_str(&format!(", {} failed", r.agg.fails));
            }
            if r.agg.unstable > 0 {
                line.push_str(&format!(", flipped {}× on identical code", r.agg.unstable));
            }
        }
        out.push(line);
    }
    if rows.len() > top {
        out.push(format!("  … {} more: narrow with a name, or raise --top", thousands(rows.len() - top)));
    }
    out.push(format!("next: duet history t{}", rows[0].id));
    out.join("\n")
}

/// One test across runs. `data` is what the history endpoint returns.
pub fn history(data: &Value, top: usize) -> String {
    let n = |key: &str| data[key].as_u64().unwrap_or(0);
    let mut title = format!(
        "{} {} · {} run{}",
        data["handle"].as_str().unwrap_or(""),
        data["label"].as_str().unwrap_or(""),
        n("runs"),
        if n("runs") == 1 { "" } else { "s" }
    );
    if n("runs") > 0 {
        title.push_str(&format!(" · {} failed · {} flip{}", n("fails"), n("flips"), if n("flips") == 1 { "" } else { "s" }));
        if n("unstable") > 0 {
            title.push_str(&format!(" ({} on identical code: unstable)", n("unstable")));
        }
    }
    let mut out = vec![title];
    for l in data["last"].as_array().into_iter().flatten() {
        let status = match l["status"].as_str() {
            Some("passed") => "passing",
            _ => "failing",
        };
        let why = l["summary"].as_str().map(|s| format!(" — {s}")).unwrap_or_default();
        out.push(format!("now {status} under {} (as of {}){why}", l["config"].as_str().unwrap_or(""), l["run"].as_str().unwrap_or("")));
    }
    let entries: Vec<&Value> = data["entries"].as_array().into_iter().flatten().collect();
    if entries.is_empty() {
        out.push(if data["ignored"].as_bool() == Some(true) { "ignored: it has never run".into() } else { "it has never run".to_string() });
    }
    for e in entries.iter().take(top) {
        let status = match e["status"].as_str().unwrap_or("") {
            "timeout" => "timed out",
            s => s,
        };
        let mut line = format!(
            "  {:<5} {:>8}  {:<9} {:>7}  {}",
            e["run"].as_str().unwrap_or(""),
            ago(e["at"].as_f64().unwrap_or(0.0)),
            status,
            dur(e["ms"].as_f64().unwrap_or(0.0) / 1000.0),
            e["config"].as_str().unwrap_or("")
        );
        if let Some(code) = e["code"].as_str().filter(|c| !c.is_empty()) {
            line.push_str(&format!("  {code}"));
        }
        if e["attempt"].as_u64().unwrap_or(1) > 1 {
            line.push_str(&format!("  (attempt {})", e["attempt"]));
        }
        if e["same_code"].as_bool() == Some(true) {
            line.push_str("  ← flipped on identical code");
        } else if e["flipped"].as_bool() == Some(true) {
            line.push_str("  ← changed");
        }
        if e["exists"].as_bool() != Some(true) {
            line.push_str("  [run deleted]");
        }
        out.push(line);
    }
    if entries.len() > top {
        out.push(format!("  … {} older", entries.len() - top));
    }
    out.join("\n")
}
