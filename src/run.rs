//! `duet run`: wraps `cargo nextest run`, leaves its terminal output alone,
//! and streams what happens to the broker.
//!
//! Two feeds are combined. nextest's JSON on stdout gives the status of every
//! test; the shim (installed as the Cargo target runner) gives live output.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::ops::Not;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::client;
use crate::paths::{self, BrokerInfo};
use crate::proto::{Hello, RunAck, RunMeta, RunMsg, Selection, Status, TestKey, FRAME_HDR};

pub struct RunOpts {
    pub args: Vec<String>,
    pub detach: bool,
    pub no_stream: bool,
    pub actor: String,
    pub parent: Option<String>,
    pub json: bool,
    /// Ask cargo, nextest and the tests for colour. `None` decides from where the run's output goes.
    pub color: Option<bool>,
}

static CHILD: AtomicI32 = AtomicI32::new(0);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
    // Ctrl-C already reaches nextest through the terminal; other signals are passed on.
    let pid = CHILD.load(Ordering::Relaxed);
    if pid > 0 && sig != libc::SIGINT {
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}

struct Conn {
    ack: RunAck,
    info: BrokerInfo,
    writer: UnixStream,
    reader: BufReader<UnixStream>,
}

fn connect(meta: &RunMeta) -> Result<Conn, String> {
    let info = client::ensure_broker()?;
    let writer = UnixStream::connect(paths::sock()).map_err(|e| format!("cannot reach the broker: {e}"))?;
    let mut line = serde_json::to_string(&Hello::Run { meta: meta.clone() }).map_err(|e| e.to_string())?;
    line.push('\n');
    (&writer).write_all(line.as_bytes()).map_err(|e| format!("cannot reach the broker: {e}"))?;
    let mut reader = BufReader::new(writer.try_clone().map_err(|e| e.to_string())?);
    let mut resp = String::new();
    reader.read_line(&mut resp).map_err(|e| format!("the broker did not answer: {e}"))?;
    let ack: RunAck = serde_json::from_str(&resp).map_err(|_| "the broker gave an unexpected answer".to_string())?;
    Ok(Conn { ack, info, writer, reader })
}

fn send(w: &Mutex<UnixStream>, msg: &RunMsg) {
    if let Ok(mut line) = serde_json::to_string(msg) {
        line.push('\n');
        // The run must carry on if the broker goes away, so errors are dropped.
        let _ = w.lock().unwrap_or_else(|e| e.into_inner()).write_all(line.as_bytes());
    }
}

/// `crate::binary$test`, with `#N` appended on the Nth attempt.
fn parse_name(name: &str) -> Option<(TestKey, u32)> {
    let (left, test) = name.split_once('$')?;
    let (pkg, bin) = left.split_once("::").unwrap_or((left, left));
    let (test, attempt) = match test.rsplit_once('#') {
        Some((t, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => (t, n.parse().unwrap_or(1)),
        _ => (test, 1),
    };
    Some((TestKey::new(pkg, bin, test), attempt))
}

/// Maps one line of nextest's libtest-style JSON to a message for the broker.
fn translate(v: &Value, totals: &mut HashMap<String, u32>) -> Option<RunMsg> {
    match (v["type"].as_str()?, v["event"].as_str()?) {
        ("suite", "started") => {
            // nextest can announce a binary twice; count each once.
            let nx = &v["nextest"];
            let key = format!("{}::{}", nx["crate"].as_str().unwrap_or(""), nx["test_binary"].as_str().unwrap_or(""));
            totals.entry(key).or_insert(v["test_count"].as_u64().unwrap_or(0) as u32);
            Some(RunMsg::Total { count: totals.values().sum() })
        }
        ("test", "started") => Some(RunMsg::Started { test: parse_name(v["name"].as_str()?)?.0 }),
        ("test", ev @ ("ok" | "failed" | "ignored")) => {
            let (test, attempt) = parse_name(v["name"].as_str()?)?;
            let status = match ev {
                "ok" => Status::Passed,
                "ignored" => Status::Ignored,
                _ if v["reason"].as_str() == Some("time limit exceeded") => Status::Timeout,
                _ => Status::Failed,
            };
            Some(RunMsg::Finished {
                test,
                status,
                duration: v["exec_time"].as_f64().unwrap_or(0.0),
                attempt,
                output: v["stdout"].as_str().map(str::to_string),
            })
        }
        _ => None,
    }
}

enum Item {
    Event(Value),
    Text(String),
}

/// Splits nextest's stdout into its JSON events and anything else.
///
/// nextest 0.9.115 writes a raw newline inside one field when capture is off,
/// which breaks an event over two lines, so a line that starts like an event
/// but does not parse is joined with the lines after it until it does.
#[derive(Default)]
struct Events {
    pending: Option<String>,
    joined: usize,
}

impl Events {
    fn push(&mut self, line: &str) -> Vec<Item> {
        let parse = |s: &str| serde_json::from_str::<Value>(s).ok().filter(|v| v["type"].is_string());
        let Some(mut buf) = self.pending.take() else {
            return match parse(line) {
                Some(v) => vec![Item::Event(v)],
                None if line.starts_with("{\"type\":\"") => {
                    self.pending = Some(line.to_string());
                    self.joined = 0;
                    Vec::new()
                }
                None => vec![Item::Text(line.to_string())],
            };
        };
        let before = buf.len();
        buf.push_str("\\n");
        buf.push_str(line);
        if let Some(v) = parse(&buf) {
            return vec![Item::Event(v)];
        }
        if let Some(v) = parse(line) {
            // The earlier line was not an event after all.
            buf.truncate(before);
            return vec![Item::Text(buf), Item::Event(v)];
        }
        self.joined += 1;
        if self.joined < 64 && buf.len() < (4 << 20) {
            self.pending = Some(buf);
            return Vec::new();
        }
        vec![Item::Text(buf)]
    }
}

/// One pipe of one test: where it is read from and where nextest expects the bytes.
struct Piped {
    fd: RawFd,
    dest: RawFd,
    stream: u8,
    test: usize,
}

/// One test being copied: its connection to the broker and nextest's own descriptors.
struct Sink {
    broker: Option<UnixStream>,
    open: u8,
    nextest: [RawFd; 2],
}

/// Receives the greeting line and four descriptors a test process hands over:
/// the read ends of its stdout and stderr pipes, then nextest's stdout and stderr.
fn receive(conn: &UnixStream) -> Option<(String, [RawFd; 4])> {
    conn.set_nonblocking(false).ok()?;
    conn.set_read_timeout(Some(Duration::from_millis(300))).ok()?;
    let mut data = [0u8; 4096];
    let mut control = [0u8; 128];
    // SAFETY: the buffers outlive the call and the lengths passed are theirs.
    let (n, fds) = unsafe {
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr() as *mut libc::c_void, iov_len: data.len() };
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = control.len() as _;
        let n = libc::recvmsg(conn.as_raw_fd(), &mut msg, 0);
        let mut fds = Vec::new();
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let count = ((*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<RawFd>();
                let first = libc::CMSG_DATA(cmsg) as *const RawFd;
                for k in 0..count {
                    let fd = std::ptr::read_unaligned(first.add(k));
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    fds.push(fd);
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
        (n, fds)
    };
    let hello = (n > 0).then(|| String::from_utf8_lossy(&data[..n as usize]).into_owned()).filter(|h| h.ends_with('\n'));
    match (hello, <[RawFd; 4]>::try_from(fds.as_slice())) {
        (Some(hello), Ok(four)) => Some((hello, four)),
        _ => {
            for fd in fds {
                unsafe { libc::close(fd) };
            }
            None
        }
    }
}

fn write_all_fd(fd: RawFd, mut data: &[u8]) {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        data = &data[n as usize..];
    }
}

/// Copies the output of every test of this run: to nextest, exactly as the test
/// wrote it, and to the broker. Tests hand their pipes over on `listener`, so no
/// helper process is needed per test, and the copying does not depend on the broker.
fn tee_loop(listener: UnixListener, broker: std::path::PathBuf, stdout_to_stderr: bool, done: Arc<AtomicBool>) {
    let mut pipes: Vec<Piped> = Vec::new();
    let mut sinks: Vec<Option<Sink>> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut frame = Vec::with_capacity(FRAME_HDR + buf.len());
    let mut done_at: Option<Instant> = None;
    loop {
        let mut fds = Vec::with_capacity(pipes.len() + 1);
        fds.push(libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        fds.extend(pipes.iter().map(|p| libc::pollfd { fd: p.fd, events: libc::POLLIN, revents: 0 }));
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, 100) };
        if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
        if done.load(Ordering::Relaxed) {
            // nextest has exited. A process a test left behind may still hold a pipe: do not wait for it long.
            let since = *done_at.get_or_insert_with(Instant::now);
            if pipes.is_empty() || since.elapsed() > Duration::from_secs(2) {
                break;
            }
        }
        if ready <= 0 {
            continue;
        }

        let mut closed = Vec::new();
        for (k, pfd) in fds[1..].iter().enumerate() {
            if pfd.revents == 0 {
                continue;
            }
            let p = &pipes[k];
            let n = unsafe { libc::read(p.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n < 0 && matches!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock) {
                continue;
            }
            if n <= 0 {
                closed.push(k);
                continue;
            }
            let data = &buf[..n as usize];
            // nextest first: its view of the test must never depend on the broker.
            write_all_fd(p.dest, data);
            if let Some(sink) = sinks[p.test].as_mut() {
                if let Some(b) = sink.broker.as_mut() {
                    let micros = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
                    frame.clear();
                    frame.push(p.stream);
                    frame.extend_from_slice(&micros.to_le_bytes());
                    frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
                    frame.extend_from_slice(data);
                    if b.write_all(&frame).is_err() {
                        sink.broker = None;
                    }
                }
            }
        }
        for k in closed.into_iter().rev() {
            let p = pipes.swap_remove(k);
            unsafe { libc::close(p.fd) };
            if let Some(sink) = sinks[p.test].as_mut() {
                sink.open -= 1;
                if sink.open == 0 {
                    // Both streams ended: release nextest's descriptors so it sees the test's output end.
                    unsafe {
                        libc::close(sink.nextest[0]);
                        libc::close(sink.nextest[1]);
                    }
                    sinks[p.test] = None;
                }
            }
        }

        if fds[0].revents != 0 {
            while let Ok((conn, _)) = listener.accept() {
                let Some((hello, [out, err, nx_out, nx_err])) = receive(&conn) else { continue };
                // Tell the test it can go ahead: its pipes are held here now.
                let _ = (&conn).write_all(b"k");
                let stream = UnixStream::connect(&broker)
                    .ok()
                    .filter(|b| b.set_write_timeout(Some(Duration::from_millis(500))).is_ok() && (&*b).write_all(hello.as_bytes()).is_ok());
                let slot = sinks.iter().position(Option::is_none).unwrap_or_else(|| {
                    sinks.push(None);
                    sinks.len() - 1
                });
                sinks[slot] = Some(Sink { broker: stream, open: 2, nextest: [nx_out, nx_err] });
                // A listing is read by nextest from stdout, so it is never diverted.
                let divert = stdout_to_stderr && !hello.starts_with("{\"kind\":\"list\"");
                pipes.push(Piped { fd: out, dest: if divert { nx_err } else { nx_out }, stream: 1, test: slot });
                pipes.push(Piped { fd: err, dest: nx_err, stream: 2, test: slot });
            }
        }
    }
}

/// The last thing a terminal run prints: how it compares with earlier runs.
/// nextest has already listed the results, so a run with nothing to compare stays silent.
fn print_footer(data: &Value, id: &str, url: &str, color: bool) {
    let paint = |code: &str, text: &str| if color { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() };
    let c = &data["changes"];
    let n = |key: &str| c[key].as_u64().unwrap_or(0);
    let flips = n("unstable");
    let mut parts = Vec::new();
    for (key, word, code) in [("regressed", "regressed", "1;31"), ("fixed", "fixed", "1;32"), ("new_failure", "new", "1;33")] {
        if n(key) > 0 {
            parts.push(paint(code, &format!("{} {word}", n(key))));
        }
    }
    if flips > 0 {
        parts.push(paint("1;33", &format!("{flips} unstable")));
    }
    if n("still_failing") > 0 {
        parts.push(format!("{} still failing", n("still_failing")));
    }
    if parts.is_empty() {
        return;
    }
    eprintln!("{} {} · {}", paint("1;35", &format!("{:>12}", "duet")), id, parts.join(" · "));
    let rows = [("regressed", "regressed", "31"), ("new", "new", "33"), ("unstable", "unstable", "33"), ("fixed", "fixed", "32")];
    for (key, word, code) in rows {
        for t in data[key].as_array().into_iter().flatten() {
            let why = t["summary"].as_str().map(|s| format!(" — {s}")).unwrap_or_default();
            eprintln!(
                "{} {} {}{why}",
                paint(code, &format!("{word:>12}")),
                t["handle"].as_str().unwrap_or(""),
                t["label"].as_str().unwrap_or("")
            );
        }
    }
    eprintln!("{} {}", paint("2", &format!("{:>12}", "page")), paint("2", url));
}

/// Whether a run asks cargo, nextest and the tests for colour.
///
/// Always, unless the user said otherwise for this run. What a run records does not depend on
/// how or where it was started: presentation belongs to whoever reads it. The page shows the
/// colours, `duet show` follows its own terminal, and a terminal that wants plain text gets a
/// copy without them (see `Plain`). `NO_COLOR` in the launching shell describes that shell's
/// screen, not the record.
pub fn wants_color(explicit: Option<bool>) -> bool {
    explicit.unwrap_or(true)
}

/// Takes colour and style out of a terminal stream and leaves the rest, cursor movement
/// included, as it was. For a terminal that asked for no colour: the run still records
/// colour, and only this reader's copy goes without.
#[derive(Default)]
struct Plain {
    held: Vec<u8>,
}

impl Plain {
    fn filter(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for &b in data {
            match self.held.len() {
                0 if b == 0x1b => self.held.push(b),
                0 => out.push(b),
                1 if b == b'[' => self.held.push(b),
                1 if b == 0x1b => out.push(0x1b),
                1 => {
                    out.append(&mut self.held);
                    out.push(b);
                }
                _ => {
                    self.held.push(b);
                    if (0x40..=0x7e).contains(&b) {
                        // `m` ends a colour or style sequence; anything else is passed on.
                        if b == b'm' {
                            self.held.clear();
                        } else {
                            out.append(&mut self.held);
                        }
                    }
                }
            }
        }
        out
    }
}

/// Decodes a chunk of UTF-8 whose last character may continue in the next chunk.
fn utf8_chunk(pending: &mut Vec<u8>, data: &[u8]) -> String {
    pending.extend_from_slice(data);
    let good = match std::str::from_utf8(pending) {
        Ok(_) => pending.len(),
        // An incomplete character at the end waits; anything else invalid is replaced.
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        Err(_) => pending.len(),
    };
    let text = String::from_utf8_lossy(&pending[..good]).into_owned();
    pending.drain(..good);
    text
}

static PTY_MASTER: AtomicI32 = AtomicI32::new(-1);

/// The window was resized: give nextest's pseudo-terminal the new size.
extern "C" fn on_resize(_: libc::c_int) {
    let master = PTY_MASTER.load(Ordering::Relaxed);
    if master >= 0 {
        unsafe {
            let mut size: libc::winsize = std::mem::zeroed();
            if libc::ioctl(2, libc::TIOCGWINSZ, &mut size) == 0 {
                libc::ioctl(master, libc::TIOCSWINSZ, &size);
            }
        }
    }
}

/// A pseudo-terminal of the same size as the real one: (our end, nextest's end).
///
/// nextest draws on it exactly as it would on the terminal, and everything it draws is both
/// passed on to the terminal and recorded. That is how a run started from a terminal is
/// captured as fully as one started without.
fn open_pty() -> Option<(OwnedFd, OwnedFd)> {
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(2, libc::TIOCGWINSZ, &mut size) != 0 {
            return None;
        }
        let (mut master, mut slave) = (0, 0);
        if libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &mut size) != 0 {
            return None;
        }
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        Some((OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)))
    }
}

/// The environment that makes colour-aware programs emit full colour into a pipe: a capable
/// terminal type, 24-bit colour, the two "force" conventions, and no `NO_COLOR`.
/// `None` means the variable is removed.
pub fn color_env(env: &dyn Fn(&str) -> Option<String>) -> Vec<(&'static str, Option<String>)> {
    let mut out = vec![("NO_COLOR", None), ("CLICOLOR", None)];
    // "xterm or better": a terminal type that already promises more is kept.
    let capable = env("TERM").is_some_and(|t| !t.is_empty() && t != "dumb" && t != "unknown");
    if !capable {
        out.push(("TERM", Some("xterm-256color".into())));
    }
    if env("COLORTERM").is_none_or(|v| v.is_empty()) {
        out.push(("COLORTERM", Some("truecolor".into())));
    }
    for name in ["CLICOLOR_FORCE", "FORCE_COLOR"] {
        if env(name).is_none_or(|v| v.is_empty() || v == "0") {
            out.push((name, Some("1".into())));
        }
    }
    out
}

fn runner_var(triple: &str) -> String {
    format!("CARGO_TARGET_{}_RUNNER", triple.to_uppercase().replace(['-', '.'], "_"))
}

/// Drops a `cargo nextest run` written out after `duet run`. Left in, the three words are
/// test-name filters, and the run quietly covers the few tests whose names contain them.
fn drop_spelled_out(args: &mut Vec<String>) -> bool {
    let spelled = args.len() >= 3 && args[..3].iter().map(String::as_str).eq(["cargo", "nextest", "run"]);
    if spelled {
        args.drain(..3);
    }
    spelled
}

pub fn run(mut o: RunOpts) -> i32 {
    if drop_spelled_out(&mut o.args) {
        eprintln!("duet: `duet run` already stands for `cargo nextest run`; ignoring the one written after it");
    }
    // duet reads nextest's JSON events from stdout, so that option is spoken for.
    if o.args.iter().take_while(|a| *a != "--").any(|a| a == "--message-format" || a.starts_with("--message-format=")) {
        eprintln!("duet: --message-format is set by duet itself; remove it (the page and `duet status --json` give structured results)");
        return 2;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    // A terminal that cannot move its cursor is treated like no terminal: it gets the digest.
    let usable = std::env::var("TERM").is_ok_and(|t| !t.is_empty() && t != "dumb");
    let tty = std::io::stderr().is_terminal() && !o.detach && usable;
    let exe = std::env::current_exe().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    // The runner variable is split on whitespace, so a path with spaces cannot be used.
    let can_stream = !exe.is_empty() && !exe.contains(char::is_whitespace);
    if !o.no_stream && !can_stream {
        eprintln!("duet: live output is off because duet's own path contains spaces ({exe})");
    }
    let streaming = !o.no_stream && can_stream;
    let color = wants_color(o.color);
    // nextest starts the shim once per test, so the small dedicated binary is preferred
    // when it sits next to this one; `duet __shim` does the same job without it.
    let sibling = std::path::Path::new(&exe).with_file_name("duet-shim");
    let shim = if sibling.is_file() && !sibling.to_string_lossy().contains(char::is_whitespace) {
        sibling.to_string_lossy().into_owned()
    } else {
        format!("{exe} __shim")
    };

    let mut cmd = vec!["cargo".to_string(), "nextest".into(), "run".into()];
    cmd.extend(o.args.iter().cloned());
    let meta = RunMeta {
        cmd,
        cwd: cwd.to_string_lossy().into_owned(),
        workspace: paths::workspace(&cwd),
        branch: paths::branch(&cwd),
        sha: paths::sha(&cwd),
        actor: o.actor.clone(),
        tty,
        parent: o.parent.clone(),
        pid: std::process::id(),
        streaming,
        tree: paths::tree(&cwd),
        selection: Selection::parse(&o.args, std::env::var("NEXTEST_PROFILE").ok()),
    };

    let conn = match connect(&meta) {
        Ok(c) => c,
        Err(e) => {
            // Never let the shared view stand between the user and their tests.
            eprintln!("duet: {e}; running nextest without the shared view");
            return match Command::new("cargo").args(["nextest", "run"]).args(&o.args).status() {
                Ok(s) => s.code().unwrap_or(1),
                Err(e) => {
                    eprintln!("duet: cannot start cargo nextest: {e}");
                    127
                }
            };
        }
    };
    let Conn { ack, info, writer, reader } = conn;
    let id = ack.run.clone();

    if o.detach {
        // SAFETY: no threads have been started yet.
        match unsafe { libc::fork() } {
            -1 => {
                eprintln!("duet: cannot detach");
                return 1;
            }
            0 => unsafe {
                libc::setsid();
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                if null >= 0 {
                    libc::dup2(null, 0);
                    libc::dup2(null, 1);
                    libc::dup2(null, 2);
                    if null > 2 {
                        libc::close(null);
                    }
                }
            },
            _ => {
                if o.json {
                    println!("{}", json!({"run": id, "url": ack.url}));
                } else {
                    println!("{id} started in the background · {}", ack.url);
                    println!("follow it with: duet wait --run {id}");
                }
                return 0;
            }
        }
    } else if tty {
        // This line is for this terminal, so it follows this terminal's wishes about colour.
        let dim = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()) && std::env::var("CLICOLOR").is_ok_and(|v| v == "0").not();
        if dim {
            eprintln!("\x1b[2m        duet {id} · {}\x1b[0m", ack.url);
        } else {
            eprintln!("        duet {id} · {}", ack.url);
        }
    } else {
        eprintln!("duet {id} · {}", ack.url);
    }

    // Without capture, tests write straight to nextest's stdout, which here carries
    // its JSON events, so that output is sent to stderr instead.
    let no_capture = o.args.iter().take_while(|a| *a != "--").any(|a| a == "--no-capture" || a == "--nocapture");

    // The socket on which test processes hand over their pipes (see `tee_loop`).
    let tee_done = Arc::new(AtomicBool::new(false));
    let mut tee_path = None;
    let mut tee_thread = None;
    if streaming {
        let path = std::env::temp_dir().join(format!("duet-tee-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        if let Ok(listener) = UnixListener::bind(&path) {
            if listener.set_nonblocking(true).is_ok() {
                let (broker, done) = (paths::sock(), tee_done.clone());
                tee_thread = Some(std::thread::spawn(move || tee_loop(listener, broker, no_capture, done)));
                tee_path = Some(path);
            }
        }
    }

    let mut c = Command::new("cargo");
    c.args(["nextest", "run", "--message-format", "libtest-json-plus"]).args(&o.args);
    c.env("NEXTEST_EXPERIMENTAL_LIBTEST_JSON", "1");
    // Where this run's tests leave files. The shim gives each test its own folder in there;
    // without the shim, a test can still follow the same layout by itself.
    c.env("DUET_ARTIFACTS_ROOT", paths::artifacts_dir(&id));
    if streaming {
        c.env("DUET_RUN", &id).env("DUET_SOCK", paths::sock());
        if let Some(path) = &tee_path {
            c.env("DUET_TEE", path);
        }
        if no_capture {
            c.env("DUET_STDOUT_TO_STDERR", "1");
        }
        if color {
            c.env("DUET_FORCE_COLOR", "1");
        }
        let mut triples = vec![env!("DUET_TARGET").to_string()];
        let mut it = o.args.iter();
        while let Some(a) = it.next() {
            if a == "--" {
                break;
            } else if a == "--target" {
                triples.extend(it.next().cloned());
            } else if let Some(t) = a.strip_prefix("--target=") {
                triples.push(t.to_string());
            }
        }
        for t in triples {
            let var = runner_var(&t);
            // A runner that was already configured is chained, not replaced.
            if let Ok(orig) = std::env::var(&var) {
                if !orig.contains("__shim") {
                    c.env("DUET_ORIG_RUNNER", orig);
                }
            }
            c.env(&var, &shim);
        }
    }
    c.stdout(Stdio::piped());
    if color {
        // The record is always in full colour; each reader decides how to show it. So cargo,
        // nextest and the tests are told the reader is a full-colour terminal, whatever the
        // launching shell says. Only an explicit `--color` on the command line is left alone.
        for (name, value) in color_env(&|name| std::env::var(name).ok()) {
            match value {
                Some(v) => c.env(name, v),
                None => c.env_remove(name),
            };
        }
        if !o.args.iter().take_while(|a| *a != "--").any(|a| a == "--color" || a.starts_with("--color=")) {
            c.env("CARGO_TERM_COLOR", "always");
        }
    }
    // Where nextest's own output goes. In a terminal it draws on a pseudo-terminal whose content
    // is passed on to the real one and recorded; without one it is simply piped.
    let mut pty_master = None;
    if tty {
        if let Some((master, slave)) = open_pty() {
            c.stderr(Stdio::from(slave));
            pty_master = Some(master);
        }
    } else {
        c.stdin(Stdio::null()).stderr(Stdio::piped());
    }

    let writer = Arc::new(Mutex::new(writer));
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            eprintln!("duet: cannot start cargo nextest: {e}");
            send(&writer, &RunMsg::Console { text: format!("error: cannot start cargo nextest: {e}\n") });
            send(&writer, &RunMsg::End { exit_code: 127 });
            return 127;
        }
    };
    // The command still holds nextest's end of the pseudo-terminal; let go of it so that
    // reading our end finishes when nextest does.
    drop(c);
    let pid = child.id() as i32;
    CHILD.store(pid, Ordering::Relaxed);
    unsafe {
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(sig, handler);
        }
        if let Some(master) = &pty_master {
            PTY_MASTER.store(master.as_raw_fd(), Ordering::Relaxed);
            libc::signal(libc::SIGWINCH, on_resize as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }

    // Tests cut short by an interrupt are reported as failed by nextest; telling
    // the broker lets it show them as not finished instead.
    let w = writer.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(40));
        if INTERRUPTED.swap(false, Ordering::Relaxed) {
            send(&w, &RunMsg::Interrupted);
        }
    });

    // Control messages from the broker, such as a cancel pressed on the page.
    let mut reader = reader;
    std::thread::spawn(move || {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if line.contains("\"cancel\"") {
                        // The same signal as Ctrl-C: nextest stops gracefully and reports.
                        unsafe {
                            libc::kill(pid, libc::SIGINT);
                        }
                    }
                }
            }
        }
    });

    let stdout = child.stdout.take();
    let w = writer.clone();
    let t_out = std::thread::spawn(move || {
        let Some(stdout) = stdout else { return };
        let mut totals = HashMap::new();
        let mut events = Events::default();
        let mut r = BufReader::new(stdout);
        let mut raw = Vec::new();
        loop {
            raw.clear();
            match r.read_until(b'\n', &mut raw) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&raw);
            for item in events.push(line.trim_end_matches(['\n', '\r'])) {
                match item {
                    Item::Event(v) => {
                        if let Some(msg) = translate(&v, &mut totals) {
                            send(&w, &msg);
                        }
                    }
                    // Not a nextest event (for example test output under --no-capture): pass it on.
                    Item::Text(text) => println!("{text}"),
                }
            }
        }
    });

    let stderr = child.stderr.take();
    let w = writer.clone();
    let t_err = std::thread::spawn(move || {
        let Some(mut stderr) = stderr else { return };
        let mut buf = [0u8; 8192];
        loop {
            match stderr.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => send(&w, &RunMsg::Console { text: String::from_utf8_lossy(&buf[..n]).into_owned() }),
            }
        }
    });

    // In a terminal: pass on what nextest draws, and record it. The terminal's copy loses its
    // colours if this terminal asked for none; the record keeps them.
    let (shown_tx, shown_rx) = std::sync::mpsc::channel::<()>();
    let drawing = pty_master.is_some();
    if let Some(master) = pty_master {
        let w = writer.clone();
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) || std::env::var("CLICOLOR").is_ok_and(|v| v == "0");
        std::thread::spawn(move || {
            let mut file = std::fs::File::from(master);
            let (mut buf, mut plain, mut pending) = ([0u8; 16384], Plain::default(), Vec::new());
            loop {
                let n = match file.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    // The other end closed: nextest is done.
                    Err(_) => break,
                };
                if no_color {
                    write_all_fd(2, &plain.filter(&buf[..n]));
                } else {
                    write_all_fd(2, &buf[..n]);
                }
                send(&w, &RunMsg::Console { text: utf8_chunk(&mut pending, &buf[..n]) });
            }
            PTY_MASTER.store(-1, Ordering::Relaxed);
            let _ = shown_tx.send(());
        });
    }

    let status = child.wait();
    if drawing {
        // Everything nextest drew must be on the terminal before anything is printed after it.
        let _ = shown_rx.recv_timeout(Duration::from_millis(800));
    }
    // Let the copying finish what the last tests wrote before the run is declared over.
    tee_done.store(true, Ordering::Relaxed);
    if let Some(t) = tee_thread {
        let _ = t.join();
    }
    if let Some(path) = &tee_path {
        let _ = std::fs::remove_file(path);
    }
    let _ = t_out.join();
    let _ = t_err.join();
    let code = match status {
        Ok(s) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(0)),
        Err(_) => 1,
    };
    send(&writer, &RunMsg::End { exit_code: code });

    if tty {
        let params = [("run", id.as_str()), ("actor", o.actor.as_str()), ("until", "done"), ("timeout", "10"), ("footer", "true")];
        if let Ok(v) = client::fetch(&info, "/api/agent/wait", &params, 25) {
            print_footer(&v["data"], &id, &ack.url, std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()));
        }
    }
    if !tty && !o.detach {
        // Whoever started this has no terminal UI to read: give them the digest.
        let params = [("run", id.as_str()), ("actor", o.actor.as_str()), ("until", "done"), ("timeout", "10"), ("full", "true")];
        match client::fetch(&info, "/api/agent/wait", &params, 25) {
            Ok(v) if o.json => println!("{}", serde_json::to_string_pretty(&v["data"]).unwrap_or_default()),
            Ok(v) => println!("{}", v["text"].as_str().unwrap_or("")),
            Err(e) => eprintln!("duet: {e}"),
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_nextest_names() {
        let (key, attempt) = parse_name("beta-crate::beta_crate$tests::beta_ok").unwrap();
        assert_eq!((key.pkg.as_str(), key.bin.as_str(), key.name.as_str(), attempt), ("beta-crate", "beta_crate", "tests::beta_ok", 1));
        let (key, attempt) = parse_name("alpha::it$it_fails#3").unwrap();
        assert_eq!((key.binary_id().as_str(), key.name.as_str(), attempt), ("alpha::it", "it_fails", 3));
        assert!(parse_name("no separator").is_none());
    }

    #[test]
    fn translates_the_json_feed() {
        let mut totals = HashMap::new();
        let suite = |n: u32| json!({"type": "suite", "event": "started", "test_count": n, "nextest": {"crate": "a", "test_binary": "a"}});
        assert!(matches!(translate(&suite(9), &mut totals), Some(RunMsg::Total { count: 9 })));
        // nextest announces a binary again when a late test finishes: it must not count twice.
        assert!(matches!(translate(&suite(9), &mut totals), Some(RunMsg::Total { count: 9 })));

        let done = |ev: &str, extra: Value| {
            let mut v = json!({"type": "test", "event": ev, "name": "a::a$t", "exec_time": 0.5});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            translate(&v, &mut HashMap::new())
        };
        assert!(matches!(done("ok", json!({})), Some(RunMsg::Finished { status: Status::Passed, .. })));
        assert!(matches!(done("failed", json!({"stdout": "x"})), Some(RunMsg::Finished { status: Status::Failed, output: Some(_), .. })));
        assert!(matches!(done("failed", json!({"reason": "time limit exceeded"})), Some(RunMsg::Finished { status: Status::Timeout, .. })));
        assert!(matches!(done("ignored", json!({})), Some(RunMsg::Finished { status: Status::Ignored, .. })));
        assert!(translate(&json!({"type": "suite", "event": "ok"}), &mut totals).is_none());
    }

    #[test]
    fn rejoins_an_event_that_nextest_split_over_two_lines() {
        let mut ev = Events::default();
        let kinds = |items: Vec<Item>| items.iter().map(|i| if matches!(i, Item::Event(_)) { "event" } else { "text" }).collect::<Vec<_>>();
        assert_eq!(kinds(ev.push(r#"{"type":"test","event":"started","name":"a::a$t"}"#)), ["event"]);
        assert_eq!(kinds(ev.push("plain test output")), ["text"]);

        // As emitted with --no-capture: the newline inside "stdout" is not escaped.
        assert!(ev
            .push(
                r#"{"type":"test","event":"failed","name":"a::a$t","exec_time":0.1,"stdout":"(stdout not captured)\n(stderr not captured)"#
            )
            .is_empty());
        let items = ev.push(r#""}"#);
        let Some(Item::Event(v)) = items.first() else { panic!("expected the rejoined event") };
        assert_eq!(v["event"], "failed");
        assert_eq!(v["stdout"], "(stdout not captured)\n(stderr not captured)\n");

        // Text that merely looks like the start of an event must not swallow the real one after it.
        assert!(ev.push(r#"{"type":"not json"#).is_empty());
        assert_eq!(kinds(ev.push(r#"{"type":"test","event":"ok","name":"a::a$t","exec_time":0.1}"#)), ["text", "event"]);
    }

    #[test]
    fn a_run_records_colour_however_it_was_started() {
        // Not a matter of terminal or shell: only an explicit choice for the run turns it off.
        assert!(wants_color(None));
        assert!(wants_color(Some(true)));
        assert!(!wants_color(Some(false)));

        // A terminal that wants plain text gets a copy without colour, cursor movement intact.
        let mut plain = Plain::default();
        let shown = plain.filter(b"\x1b[32;1m    PASS\x1b[0m a\r\x1b[2A\x1b[K");
        assert_eq!(shown, b"    PASS a\r\x1b[2A\x1b[K");
        // A sequence split across two reads is still taken out.
        let mut plain = Plain::default();
        let mut shown = plain.filter(b"x\x1b[3");
        shown.extend(plain.filter(b"1mred\x1b[0m"));
        assert_eq!(shown, b"xred");

        let mut pending = Vec::new();
        let bytes = "é✓".as_bytes();
        assert_eq!(utf8_chunk(&mut pending, &bytes[..1]), "");
        assert_eq!(utf8_chunk(&mut pending, &bytes[1..]), "é✓");

        let hostile = |name: &str| match name {
            "TERM" => Some("dumb".to_string()),
            "NO_COLOR" => Some("1".to_string()),
            "FORCE_COLOR" => Some("0".to_string()),
            _ => None,
        };
        let env = color_env(&hostile);
        let get = |name: &str| env.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone());
        assert_eq!(get("NO_COLOR"), Some(None), "NO_COLOR is removed");
        assert_eq!(get("TERM"), Some(Some("xterm-256color".into())));
        assert_eq!(get("COLORTERM"), Some(Some("truecolor".into())));
        assert_eq!(get("CLICOLOR_FORCE"), Some(Some("1".into())));
        assert_eq!(get("FORCE_COLOR"), Some(Some("1".into())));

        // A terminal type that is already capable, and choices already made, are kept.
        let good = |name: &str| match name {
            "TERM" => Some("xterm-kitty".to_string()),
            "COLORTERM" => Some("24bit".to_string()),
            "FORCE_COLOR" => Some("3".to_string()),
            _ => None,
        };
        let env = color_env(&good);
        assert!(!env.iter().any(|(n, _)| ["TERM", "COLORTERM", "FORCE_COLOR"].contains(n)));
    }

    #[test]
    fn a_spelled_out_cargo_nextest_run_is_not_three_name_filters() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let mut spelled = args(&["cargo", "nextest", "run", "-p", "alpha", "run"]);
        assert!(drop_spelled_out(&mut spelled));
        assert_eq!(spelled, args(&["-p", "alpha", "run"]));
        // A name filter that merely is one of those words is left alone.
        let mut filter = args(&["run", "-p", "alpha"]);
        assert!(!drop_spelled_out(&mut filter));
        assert_eq!(filter.len(), 3);
    }

    #[test]
    fn names_the_runner_variable() {
        assert_eq!(runner_var("aarch64-apple-darwin"), "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER");
        assert_eq!(runner_var("thumbv7em-none-eabi"), "CARGO_TARGET_THUMBV7EM_NONE_EABI_RUNNER");
    }
}
