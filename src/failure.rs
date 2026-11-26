//! Turns raw test output into a structured failure. Nothing here needs
//! cooperation from the tests: it reads what Rust's panic handler prints.

use serde::{Deserialize, Serialize};

use crate::proto::Status;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Failure {
    /// `panic`, `error` (the test returned one), `timeout`, `killed` or `exit`.
    pub kind: String,
    /// One line, suitable for a list.
    pub summary: String,
    /// The full panic message.
    pub message: String,
    /// `file:line:col` of the panic.
    pub location: Option<String>,
    pub left: Option<String>,
    pub right: Option<String>,
    /// Tests sharing a signature failed the same way at the same place.
    pub signature: String,
}

/// Removes escape sequences and turns bare carriage returns into newlines.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// A message with every run of digits replaced by `#`, so "case 17 is broken" and
/// "case 42 is broken" count as the same kind of failure.
pub fn shape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_digits = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('#');
            }
            in_digits = true;
        } else {
            in_digits = false;
            out.push(c);
        }
    }
    out
}

pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// Lines libtest prints around a test that say nothing about the failure.
fn is_trailer(l: &str) -> bool {
    let l = l.trim();
    l == "failures:"
        || l.starts_with("running ") && l.ends_with(" test")
        || l.starts_with("test result:")
        || l.starts_with("test ") && (l.ends_with("FAILED") || l.ends_with("ok"))
}

/// What a harness says about a failed test after its verdict: the lines between
/// `---- name ----` and the closing list of failures. libtest-mimic reports a test that
/// returned an error there, and libtest prints captured output there, so for a test that did
/// not panic it is the only place the reason appears.
fn failure_section<'a>(after: &[&'a str]) -> Vec<&'a str> {
    let is_header = |l: &&str| l.trim().starts_with("---- ") && l.trim().ends_with(" ----");
    let Some(start) = after.iter().position(is_header) else { return Vec::new() };
    let body = &after[start + 1..];
    let end = body.iter().position(|l| l.trim() == "failures:" || l.trim().starts_with("test result:")).unwrap_or(body.len());
    let mut body = &body[..end];
    while body.first().is_some_and(|l| l.trim().is_empty()) {
        body = &body[1..];
    }
    while body.last().is_some_and(|l| l.trim().is_empty()) {
        body = &body[..body.len() - 1];
    }
    body.to_vec()
}

/// Drops what the harness prints around a single test (`running 1 test`, `test x ... FAILED`,
/// the list of failures), leaving the test's own output followed by what the harness reported
/// about its failure. Returns where that report starts, if there is one.
pub fn trim_harness<'a>(lines: &mut Vec<&'a str>, test_name: &str) -> Option<usize> {
    let marker = format!("test {test_name} ... ");
    let mut section = Vec::new();
    if let Some(i) = lines.iter().rposition(|l| l.contains(&marker)) {
        let line: &'a str = lines[i];
        // The verdict can share a line with output that had no trailing newline.
        let prefix = &line[..line.rfind(&marker).unwrap_or(0)];
        section = failure_section(&lines[i + 1..]);
        lines.truncate(i);
        if !prefix.is_empty() {
            lines.push(prefix);
        }
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    let lead = lines
        .iter()
        .take_while(|l| l.trim().is_empty() || (l.starts_with("running ") && (l.ends_with(" test") || l.ends_with(" tests"))))
        .count();
    lines.drain(..lead);
    if section.is_empty() {
        return None;
    }
    if !lines.is_empty() {
        lines.push("");
    }
    let at = lines.len();
    lines.extend(section);
    Some(at)
}

fn is_panic_line(l: &str) -> bool {
    l.starts_with("thread '") && l.contains(" panicked at ")
}

/// `out` is everything the test `name` wrote, already stripped of escape sequences.
pub fn parse(out: &str, name: &str, status: Status, killed_by: Option<&str>) -> Failure {
    let mut lines: Vec<&str> = out.lines().collect();
    let report = trim_harness(&mut lines, name);
    let last = lines.iter().rev().map(|l| l.trim()).find(|l| !l.is_empty() && !is_trailer(l)).unwrap_or("");
    let mut f = Failure::default();

    if let Some(who) = killed_by {
        f.kind = "killed".into();
        f.message = format!("killed from duet by {who}");
    } else if status == Status::Timeout {
        f.kind = "timeout".into();
        f.message = if last.is_empty() { "timed out".into() } else { format!("timed out; last output: {last}") };
    } else if let Some(idx) = lines.iter().position(|l| is_panic_line(l)) {
        f.kind = "panic".into();
        let line = lines[idx];
        let rest = &line[line.find(" panicked at ").unwrap() + " panicked at ".len()..];
        let mut msg: Vec<&str> = Vec::new();
        if let Some(quoted) = rest.strip_prefix('\'') {
            // Before Rust 1.73: panicked at 'message', file:line:col
            match quoted.rfind("', ") {
                Some(p) => {
                    f.location = Some(quoted[p + 3..].to_string());
                    msg.push(&quoted[..p]);
                }
                None => msg.push(rest),
            }
        } else {
            f.location = Some(rest.trim_end_matches(':').to_string());
        }
        // The harness's report repeats the panic; the message ends where it starts.
        let end = report.filter(|&at| at > idx).unwrap_or(lines.len());
        for l in &lines[idx + 1..end] {
            if l.starts_with("note: run with") || l.starts_with("stack backtrace:") || is_panic_line(l) || is_trailer(l) {
                break;
            }
            msg.push(l);
            if msg.len() >= 40 {
                break;
            }
        }
        while msg.last().is_some_and(|l| l.trim().is_empty()) {
            msg.pop();
        }
        for l in &msg {
            let t = l.trim_start();
            if let Some(v) = t.strip_prefix("left: ") {
                f.left = Some(v.to_string());
            } else if let Some(v) = t.strip_prefix("right: ") {
                f.right = Some(v.to_string());
            }
        }
        f.message = msg.join("\n");
    } else if let Some(at) = report {
        // No panic: the test returned an error, which the harness printed. Its first paragraph
        // is the reason; what follows (traces, dumps) stays in the output.
        f.kind = "error".into();
        f.message = lines[at..].iter().take_while(|l| !l.trim().is_empty()).take(40).copied().collect::<Vec<_>>().join("\n");
    } else {
        f.kind = "exit".into();
        f.message = if last.is_empty() {
            "failed without any output".into()
        } else {
            format!("failed without a panic message; last output: {last}")
        };
    }

    let first = f.message.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("failed");
    f.summary = clip(first, 160);
    f.signature = format!("{}|{}", f.location.as_deref().unwrap_or(""), shape(&f.summary));
    f
}

/// What a terminal would be showing after everything written to it so far.
///
/// cargo and nextest redraw progress lines with carriage returns and cursor movement. A run
/// keeps this instead of the raw bytes, so the console read later holds the lines that stayed,
/// colours included, and not thousands of redraws. Only what those two programs use is
/// understood: carriage return, line feed, cursor up and down, column, and erasing.
#[derive(Default)]
pub struct Screen {
    lines: Vec<String>,
    row: usize,
    /// The cursor is at the start of the line: what is written next replaces the line.
    home: bool,
    /// An escape sequence cut in two by a chunk boundary.
    pending: String,
    /// Bytes fed in total; lets readers tell whether anything changed.
    pub fed: usize,
}

const SCREEN_LINES: usize = 5000;

impl Screen {
    fn line(&mut self) -> &mut String {
        while self.lines.len() <= self.row {
            self.lines.push(String::new());
        }
        &mut self.lines[self.row]
    }

    fn write(&mut self, s: &str) {
        if self.home {
            self.line().clear();
            self.home = false;
        }
        self.line().push_str(s);
    }

    pub fn feed(&mut self, text: &str) {
        self.fed += text.len();
        let input = std::mem::take(&mut self.pending) + text;
        let mut chars = input.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            match c {
                '\n' => {
                    self.row += 1;
                    self.line();
                    // Too long a scrollback: forget the oldest lines.
                    if self.lines.len() > SCREEN_LINES {
                        let cut = self.lines.len() - SCREEN_LINES;
                        self.lines.drain(..cut);
                        self.row -= cut;
                    }
                }
                '\r' => self.home = true,
                '\x1b' => {
                    // Collect the whole sequence; if the chunk ends inside it, keep it for the next one.
                    let rest = &input[at..];
                    let Some(len) = sequence_len(rest) else {
                        self.pending = rest.to_string();
                        return;
                    };
                    let seq = &rest[..len];
                    for _ in 1..seq.chars().count() {
                        chars.next();
                    }
                    if let Some(body) = seq.strip_prefix("\x1b[") {
                        let (params, kind) = body.split_at(body.len() - 1);
                        let n = params.parse::<usize>().unwrap_or(1).max(1);
                        match kind {
                            // Colour and style travel with the text they apply to.
                            "m" => self.write(seq),
                            "A" => self.row = self.row.saturating_sub(n),
                            "B" => self.row += n,
                            "G" if n == 1 => self.home = true,
                            "K" if self.home || params == "2" => self.line().clear(),
                            "J" => {
                                let keep = self.row + 1;
                                self.lines.truncate(keep);
                                if self.home {
                                    self.line().clear();
                                }
                            }
                            _ => {}
                        }
                    }
                }
                c => {
                    let mut buf = [0u8; 4];
                    self.write(c.encode_utf8(&mut buf));
                }
            }
        }
    }

    /// The last line with anything on it, without its escapes: what is going on right now.
    pub fn last_line(&self) -> Option<String> {
        self.lines.iter().rev().map(|l| strip_ansi(l).trim().to_string()).find(|l| !l.is_empty())
    }

    pub fn is_empty(&self) -> bool {
        self.lines.iter().all(|l| l.is_empty())
    }

    /// The lines on screen, with their colour sequences.
    pub fn text(&self) -> String {
        let end = self.lines.iter().rposition(|l| !l.is_empty()).map_or(0, |i| i + 1);
        self.lines[..end].join("\n")
    }
}

/// Length in bytes of the escape sequence at the start of `s`, or `None` if it is not complete yet.
fn sequence_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    match b.get(1)? {
        b'[' => b[2..].iter().position(|c| (0x40..=0x7e).contains(c)).map(|i| i + 3),
        b']' => {
            // Operating system command: ends with BEL or ESC \.
            let mut i = 2;
            while i < b.len() {
                if b[i] == 0x07 {
                    return Some(i + 1);
                }
                if b[i] == 0x1b {
                    return b.get(i + 1).map(|_| i + 2);
                }
                i += 1;
            }
            None
        }
        _ => Some(2),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASSERT: &str = "stdout before fail
stderr before fail

thread 'tests::fails' (41840111) panicked at src/lib.rs:6:83:
assertion `left == right` failed: boom
  left: 1
 right: 2
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
test tests::fails ... FAILED

failures:

failures:
    tests::fails

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s
";

    #[test]
    fn parses_an_assertion_panic() {
        let f = parse(ASSERT, "tests::fails", Status::Failed, None);
        assert_eq!(f.kind, "panic");
        assert_eq!(f.summary, "assertion `left == right` failed: boom");
        assert_eq!(f.location.as_deref(), Some("src/lib.rs:6:83"));
        assert_eq!((f.left.as_deref(), f.right.as_deref()), (Some("1"), Some("2")));
        assert_eq!(f.message.lines().count(), 3);
    }

    #[test]
    fn parses_the_panic_format_before_rust_1_73() {
        let f = parse("thread 'main' panicked at 'it's gone, sorry', src/main.rs:3:5\n", "t", Status::Failed, None);
        assert_eq!(f.summary, "it's gone, sorry");
        assert_eq!(f.location.as_deref(), Some("src/main.rs:3:5"));
    }

    #[test]
    fn takes_the_first_panic_as_the_cause() {
        let out = "thread 'worker' (1) panicked at a.rs:1:1:\nroot cause\nthread 'main' (2) panicked at b.rs:2:2:\nfallout\n";
        let f = parse(out, "t", Status::Failed, None);
        assert_eq!((f.summary.as_str(), f.location.as_deref()), ("root cause", Some("a.rs:1:1")));
    }

    #[test]
    fn explains_failures_without_a_panic() {
        assert_eq!(parse("going to hang\n", "t", Status::Timeout, None).summary, "timed out; last output: going to hang");
        assert_eq!(parse("about to abort\n", "t", Status::Failed, None).kind, "exit");
        assert_eq!(parse("", "t", Status::Failed, None).summary, "failed without any output");
        assert_eq!(parse(ASSERT, "tests::fails", Status::Failed, Some("sam")).summary, "killed from duet by sam");
    }

    /// What libtest-mimic prints for a test that returned an error instead of panicking.
    const RETURNED: &str = "
running 1 test
test links_the_caller ... FAILED

failures:

---- links_the_caller ----
compile the matcher: the root requires a bound interface

Last trace operations:
T1: ReplaceNode 284#1 Ref
T1: CompleteTask T1


failures:
    links_the_caller

test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 29 filtered out; finished in 0.08s

";

    #[test]
    fn reads_the_error_a_harness_reports_for_a_test_that_did_not_panic() {
        let f = parse(RETURNED, "links_the_caller", Status::Failed, None);
        assert_eq!(f.kind, "error");
        assert_eq!(f.summary, "compile the matcher: the root requires a bound interface");
        assert_eq!(f.message, f.summary, "the trace that follows is output, not the reason");

        // The report is kept as the test's output, without the harness's own lines.
        let mut lines: Vec<&str> = RETURNED.lines().collect();
        assert_eq!(trim_harness(&mut lines, "links_the_caller"), Some(0));
        assert_eq!(lines.len(), 5);
        assert_eq!((lines[0], lines[4]), ("compile the matcher: the root requires a bound interface", "T1: CompleteTask T1"));

        // After a panic the harness repeats the message: the panic stays the reason, and the
        // report follows the test's own output.
        let out = "thread 't' (1) panicked at a.rs:1:1:\nboom\ntest t ... FAILED\n\nfailures:\n\n---- t ----\ntest panicked: boom\n\ntrace\n\nfailures:\n    t\n";
        let f = parse(out, "t", Status::Failed, None);
        assert_eq!((f.kind.as_str(), f.summary.as_str()), ("panic", "boom"));
        let mut lines: Vec<&str> = out.lines().collect();
        assert_eq!(trim_harness(&mut lines, "t"), Some(3));
        assert_eq!(lines, ["thread 't' (1) panicked at a.rs:1:1:", "boom", "", "test panicked: boom", "", "trace"]);

        // A failure with neither is described by its last own line, never by the harness's list.
        let f = parse("about to abort\ntest t ... FAILED\n\nfailures:\n\nfailures:\n    t\n", "t", Status::Failed, None);
        assert_eq!(f.summary, "failed without a panic message; last output: about to abort");
    }

    #[test]
    fn failures_that_differ_only_in_numbers_share_a_signature() {
        let a = parse("thread 't' (1) panicked at src/lib.rs:4:23:\ncase 30007 is broken\n", "t", Status::Failed, None);
        let b = parse("thread 't' (2) panicked at src/lib.rs:4:23:\ncase 257 is broken\n", "t", Status::Failed, None);
        assert_eq!(a.signature, b.signature);
        assert_eq!(shape("took 1500ms, limit 1000"), "took #ms, limit #");
        let elsewhere = parse("thread 't' (3) panicked at src/other.rs:9:1:\ncase 1 is broken\n", "t", Status::Failed, None);
        assert_ne!(a.signature, elsewhere.signature);
    }

    #[test]
    fn a_screen_keeps_what_stayed_not_every_redraw() {
        let mut s = Screen::default();
        s.feed("   Compiling a v0.1\r\n");
        // A progress line redrawn in place three times, then cleared, as cargo does.
        s.feed("    Building [=>   ] 1/3\r");
        s.feed("    Building [==>  ] 2/3\r");
        s.feed("    Building [===> ] 3/3\r");
        s.feed("\x1b[K    Finished in 1s\r\n");
        // A status line above a two-line progress bar, redrawn by moving the cursor up, as nextest does.
        s.feed("\x1b[32;1m        PASS\x1b[0m a::t1\r\n bar 1/2\r\n running: t2\r\n");
        s.feed("\x1b[2A\r\x1b[J\x1b[31;1m        FAIL\x1b[0m a::t2\r\n bar 2/2\r\n");
        // The bar is erased at the end.
        s.feed("\x1b[1A\r\x1b[J     Summary 2 tests\r\n");
        assert_eq!(
            strip_ansi(&s.text()).lines().collect::<Vec<_>>(),
            ["   Compiling a v0.1", "    Finished in 1s", "        PASS a::t1", "        FAIL a::t2", "     Summary 2 tests"]
        );
        // Colours are kept for whoever shows this later.
        assert!(s.text().contains("\x1b[31;1m        FAIL\x1b[0m"));
    }

    #[test]
    fn a_screen_waits_for_the_rest_of_a_split_sequence() {
        let mut s = Screen::default();
        s.feed("ok \x1b[3");
        s.feed("2mgreen\x1b[0m\x1b]0;title");
        s.feed("\x07 done");
        assert_eq!(s.text(), "ok \x1b[32mgreen\x1b[0m done");
    }

    #[test]
    fn strips_escapes_and_carriage_returns() {
        assert_eq!(strip_ansi("\x1b[33mwarn\x1b[0m: tick\r\n"), "warn: tick\n");
        assert_eq!(strip_ansi("10%\r20%"), "10%\n20%");
        assert_eq!(strip_ansi("\x1b]0;title\x07text"), "text");
    }

    #[test]
    fn trims_what_the_harness_prints() {
        let mut lines: Vec<&str> = "\nrunning 1 test\nhello\n\nworld".lines().chain(ASSERT.lines().skip(8)).collect();
        trim_harness(&mut lines, "tests::fails");
        assert_eq!(lines, ["hello", "", "world"]);

        // Output without a trailing newline shares a line with the verdict.
        let mut lines = vec!["waiting...test tests::fails ... ok", "", "test result: ok."];
        trim_harness(&mut lines, "tests::fails");
        assert_eq!(lines, ["waiting..."]);
    }
}
