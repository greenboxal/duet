//! The broker: one per user. Runs stream in over a Unix socket; the web page
//! and the CLI read and act over HTTP on localhost. It never owns a test run.

pub mod digest;
pub mod http;
pub mod state;

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::{mpsc, watch, Notify};

use crate::paths::{self, now, BrokerInfo};
use crate::proto::{Hello, RunAck, RunMeta, RunMsg, TestKey, FRAME_HDR};
use state::{Rec, RunState, State};

const DEFAULT_PORT: u16 = 7399;

pub struct Shared {
    state: Mutex<State>,
    /// Carries the state version; every blocked reader watches it.
    pub tx: watch::Sender<u64>,
    pub port: u16,
    pub token: String,
    pub shutdown: Notify,
    pub exe: PathBuf,
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` on the state and wakes every waiter if anything changed.
    pub fn mutate<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut st = self.lock();
        let before = st.ver;
        let r = f(&mut st);
        let after = st.ver;
        drop(st);
        if after != before {
            self.tx.send_replace(after);
        }
        r
    }
}

pub fn main() -> i32 {
    let home = paths::home();
    if let Err(e) = std::fs::create_dir_all(paths::runs_dir()) {
        eprintln!("duet: cannot create {}: {e}", home.display());
        return 1;
    }
    let _ = std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700));

    // One broker per home. The lock is released when this process exits.
    let lock = match std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(home.join("broker.lock")) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("duet: cannot open the broker lock: {e}");
            return 1;
        }
    };
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        eprintln!("duet: a broker is already running for {}", home.display());
        return 0;
    }

    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("duet: cannot start the runtime: {e}");
            return 1;
        }
    };
    let code = rt.block_on(serve(home));
    drop(lock);
    code
}

fn new_token() -> String {
    let mut bytes = [0u8; 8];
    let filled = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_ok();
    if !filled {
        let seed = (now() * 1e6) as u64 ^ ((std::process::id() as u64) << 32);
        bytes = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn serve(home: PathBuf) -> i32 {
    // Keeping the token across restarts keeps open pages and bookmarks working.
    let token = paths::read_info().map(|i| i.token).filter(|t| t.len() >= 16).unwrap_or_else(new_token);
    let want = std::env::var("DUET_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
    let tl = match TcpListener::bind(("127.0.0.1", want)).await {
        Ok(l) => l,
        Err(_) => match TcpListener::bind(("127.0.0.1", 0)).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("duet: cannot listen on localhost: {e}");
                return 1;
            }
        },
    };
    let port = tl.local_addr().map(|a| a.port()).unwrap_or(want);

    let info = BrokerInfo { pid: std::process::id(), port, token: token.clone(), version: paths::VERSION.into() };
    let written = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(paths::info_file())
        .and_then(|mut f| f.write_all(serde_json::to_string(&info).unwrap_or_default().as_bytes()));
    if let Err(e) = written {
        eprintln!("duet: cannot write {}: {e}", paths::info_file().display());
        return 1;
    }

    // The socket is bound last: clients treat it as the sign that the broker is ready.
    let sock = paths::sock();
    let _ = std::fs::remove_file(&sock);
    let ul = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("duet: cannot listen on {}: {e}", sock.display());
            return 1;
        }
    };
    let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));

    let mut st = State::new(home, paths::user());
    st.startup();
    let (tx, _) = watch::channel(st.ver);
    let shared = Arc::new(Shared {
        state: Mutex::new(st),
        tx,
        port,
        token,
        shutdown: Notify::new(),
        exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("duet")),
    });
    eprintln!("duet broker {} on http://127.0.0.1:{port} (pid {})", paths::VERSION, std::process::id());

    let s = shared.clone();
    tokio::spawn(async move {
        loop {
            match ul.accept().await {
                Ok((conn, _)) => {
                    let s = s.clone();
                    tokio::spawn(async move { ingest(s, conn).await });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });

    let s = shared.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            s.lock().flush();
        }
    });

    let app = http::router(shared.clone());
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        r = async { axum::serve(tl, app).await } => {
            if let Err(e) = r {
                eprintln!("duet: http server stopped: {e}");
            }
        }
        _ = shared.shutdown.notified() => {}
        _ = async { match term.as_mut() { Some(t) => { t.recv().await; } None => std::future::pending().await } } => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    shared.lock().shutdown();
    let _ = std::fs::remove_file(&sock);
    0
}

async fn ingest(s: Arc<Shared>, conn: UnixStream) {
    let (r, w) = conn.into_split();
    let mut r = BufReader::new(r);
    let mut line = String::new();
    if r.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
    }
    match serde_json::from_str::<Hello>(&line) {
        Ok(Hello::Run { meta }) => ingest_run(s, r, w, meta).await,
        Ok(Hello::Stream { run, test, pid }) => ingest_stream(s, r, run, test, pid).await,
        Ok(Hello::List { run, pkg, bin, ignored }) => ingest_list(s, r, run, pkg, bin, ignored).await,
        Err(_) => {}
    }
}

/// A `duet run` process: registers the run, then relays its events.
async fn ingest_run(s: Arc<Shared>, mut r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf, meta: RunMeta) {
    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<String>();
    let (n, id) = s.mutate(|st| {
        let (n, id) = st.new_run(meta);
        if let Some(run) = st.runs.get_mut(&n) {
            run.ctl = Some(ctl_tx);
        }
        (n, id)
    });
    let ack = RunAck { url: format!("http://127.0.0.1:{}/?t={}#{}", s.port, s.token, id), run: id };
    let mut out = serde_json::to_string(&ack).unwrap_or_default();
    out.push('\n');
    if w.write_all(out.as_bytes()).await.is_ok() {
        // Control messages (such as cancel) flow back on the same connection.
        tokio::spawn(async move {
            while let Some(msg) = ctl_rx.recv().await {
                if w.write_all(format!("{msg}\n").as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(msg) = serde_json::from_str::<RunMsg>(&line) else { continue };
            let at = now();
            let rec = match msg {
                RunMsg::Interrupted => {
                    s.mutate(|st| {
                        // A cancel from the page already says who stopped it.
                        if let Some(actor) = st.runs.get(&n).filter(|r| r.cancel_by.is_none()).map(|r| r.meta.actor.clone()) {
                            st.record(n, Rec::Cancel { actor, at });
                        }
                    });
                    continue;
                }
                RunMsg::Total { count } => Rec::Total { count },
                RunMsg::Started { test } => Rec::Started { test, at },
                RunMsg::Finished { test, status, duration, attempt, output } => {
                    s.mutate(|st| st.finished(n, test, status, duration, attempt, output, at));
                    continue;
                }
                RunMsg::Console { text } => Rec::Console { x: text },
                RunMsg::End { exit_code } => Rec::End { exit_code: Some(exit_code), at },
            };
            let ended = matches!(rec, Rec::End { .. });
            s.mutate(|st| st.record(n, rec));
            if ended {
                // nextest is gone and its tests with it: the artifact folders nobody used can go.
                // (A run whose runner vanished is left alone; its tests may still be writing.)
                if let Some(dir) = s.lock().runs.get(&n).map(|r| r.artifacts_dir()) {
                    tokio::task::spawn_blocking(move || state::sweep_empty(&dir));
                }
            }
        }
    }
    // The runner is gone. If it never reported an end, the run is lost.
    s.mutate(|st| {
        if st.runs.get(&n).is_some_and(|r| r.state == RunState::Running) {
            st.record(n, Rec::End { exit_code: None, at: now() });
        }
    });
}

/// Incremental UTF-8 decoding: a chunk may end in the middle of a character.
fn decode(pending: &mut Vec<u8>, data: &[u8]) -> String {
    pending.extend_from_slice(data);
    let mut out = String::new();
    let mut pos = 0;
    loop {
        match std::str::from_utf8(&pending[pos..]) {
            Ok(s) => {
                out.push_str(s);
                pos = pending.len();
                break;
            }
            Err(e) => {
                let good = e.valid_up_to();
                out.push_str(&String::from_utf8_lossy(&pending[pos..pos + good]));
                pos += good;
                match e.error_len() {
                    Some(bad) => {
                        out.push('\u{FFFD}');
                        pos += bad;
                    }
                    None => break,
                }
            }
        }
    }
    pending.drain(..pos);
    out
}

/// nextest listing a binary's tests (`name: test` per line on stdout): every name goes into the catalog.
async fn ingest_list(s: Arc<Shared>, mut r: BufReader<OwnedReadHalf>, run: String, pkg: String, bin: String, ignored: bool) {
    let Ok(n) = run.trim_start_matches('r').parse::<u32>() else { return };
    let mut hdr = [0u8; FRAME_HDR];
    let mut listing = Vec::new();
    let mut buf = Vec::new();
    while r.read_exact(&mut hdr).await.is_ok() {
        let len = u32::from_le_bytes(hdr[9..13].try_into().unwrap_or_default()) as usize;
        if len > (1 << 20) || listing.len() > (64 << 20) {
            return;
        }
        buf.resize(len, 0);
        if r.read_exact(&mut buf).await.is_err() {
            return;
        }
        if hdr[0] == 1 {
            listing.extend_from_slice(&buf);
        }
    }
    let text = String::from_utf8_lossy(&listing);
    let names: Vec<&str> = text.lines().filter_map(|l| l.strip_suffix(": test")).collect();
    s.mutate(|st| st.listed(n, &pkg, &bin, ignored, &names));
}

/// One test process: a stream of output frames from the shim's forwarder.
async fn ingest_stream(s: Arc<Shared>, mut r: BufReader<OwnedReadHalf>, run: String, test: TestKey, pid: u32) {
    let Ok(n) = run.trim_start_matches('r').parse::<u32>() else { return };
    let registered = s.mutate(|st| {
        st.record(n, Rec::Proc { test: test.clone(), pid, at: now() });
        let run = st.runs.get(&n)?;
        let i = *run.index.get(&test)?;
        Some((i, run.tests[i].attempt))
    });
    let Some((i, attempt)) = registered else { return };

    let mut hdr = [0u8; FRAME_HDR];
    let mut pending: [Vec<u8>; 2] = [Vec::new(), Vec::new()];
    let mut buf = Vec::new();
    loop {
        if r.read_exact(&mut hdr).await.is_err() {
            break;
        }
        let stream = hdr[0];
        let micros = u64::from_le_bytes(hdr[1..9].try_into().unwrap_or_default());
        let len = u32::from_le_bytes(hdr[9..13].try_into().unwrap_or_default()) as usize;
        if !(1..=2).contains(&stream) || len > (1 << 20) {
            break;
        }
        buf.resize(len, 0);
        if r.read_exact(&mut buf).await.is_err() {
            break;
        }
        let text = decode(&mut pending[stream as usize - 1], &buf);
        if !text.is_empty() {
            s.mutate(|st| st.output(n, i, attempt, stream, micros as f64 / 1e6, &text));
        }
    }
    for (k, rest) in pending.iter().enumerate() {
        if !rest.is_empty() {
            let text = String::from_utf8_lossy(rest).into_owned();
            s.mutate(|st| st.output(n, i, attempt, k as u8 + 1, now(), &text));
        }
    }
    s.mutate(|st| st.proc_end(n, i, now()));
}

/// A filter expression longer than this risks the system's limit on a single argument.
const MAX_EXPR: usize = 60_000;

/// Arguments for running a past run again, optionally narrowed to some tests.
/// The original filter expressions are kept and intersected with the selection,
/// and everything else (packages, features, profile) is passed on as it was.
pub fn rerun_args(orig: &[String], only: Option<&[&TestKey]>) -> Vec<String> {
    let Some(only) = only else { return orig.to_vec() };
    let mut rest = Vec::new();
    let mut exprs: Vec<String> = Vec::new();
    let mut passthrough = false;
    let mut it = orig.iter();
    while let Some(a) = it.next() {
        if passthrough {
            rest.push(a.clone());
        } else if a == "--" {
            passthrough = true;
            rest.push(a.clone());
        } else if a == "-E" || a == "--filterset" || a == "--filter-expr" {
            exprs.extend(it.next().cloned());
        } else if let Some(e) = ["--filterset=", "--filter-expr=", "-E="].iter().find_map(|p| a.strip_prefix(p)) {
            exprs.push(e.to_string());
        } else if a == "--partition" {
            // A partition would slice the selection a second time and drop some of it.
            it.next();
        } else if !a.starts_with("--partition=") {
            rest.push(a.clone());
        }
    }

    let mut by_pkg: std::collections::BTreeMap<&str, Vec<&str>> = std::collections::BTreeMap::new();
    for k in only {
        by_pkg.entry(k.pkg.as_str()).or_default().push(k.name.as_str());
    }
    let exact = by_pkg
        .iter()
        .map(|(pkg, names)| {
            let tests = names.iter().map(|n| format!("test(={n})")).collect::<Vec<_>>().join(" | ");
            if pkg.is_empty() {
                format!("({tests})")
            } else {
                format!("(package(={pkg}) & ({tests}))")
            }
        })
        .collect::<Vec<_>>()
        .join(" | ");
    // Thousands of tests do not fit in one argument: rerun the packages they are in instead.
    let selection = if exact.len() <= MAX_EXPR {
        exact
    } else {
        by_pkg.keys().filter(|p| !p.is_empty()).map(|p| format!("package(={p})")).collect::<Vec<_>>().join(" | ")
    };
    let expr = if exprs.is_empty() {
        selection
    } else {
        let original = exprs.iter().map(|e| format!("({e})")).collect::<Vec<_>>().join(" | ");
        format!("({original}) & ({selection})")
    };
    let mut out = vec!["-E".to_string(), expr];
    out.extend(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn decodes_characters_split_across_chunks() {
        let bytes = "héllo ✓".as_bytes();
        let mut pending = Vec::new();
        let mut out = String::new();
        for chunk in bytes.chunks(1) {
            out.push_str(&decode(&mut pending, chunk));
        }
        assert_eq!(out, "héllo ✓");
        assert!(pending.is_empty());
        assert_eq!(decode(&mut pending, b"a\xffb"), "a\u{FFFD}b");
    }

    #[test]
    fn rerun_keeps_everything_or_narrows_to_the_selection() {
        let orig = args(&["-p", "db", "--no-fail-fast"]);
        assert_eq!(rerun_args(&orig, None), orig);

        let (a, b) = (TestKey::new("db", "db", "tests::up"), TestKey::new("", "x", "lonely"));
        let narrowed = rerun_args(&orig, Some(&[&a, &b]));
        assert_eq!(narrowed, args(&["-E", "(test(=lonely)) | (package(=db) & (test(=tests::up)))", "-p", "db", "--no-fail-fast"]));
    }

    #[test]
    fn rerun_intersects_with_the_original_filters() {
        let orig = args(&["-E", "test(/migr/)", "--partition", "count:1/4", "--filterset=package(db)", "--", "--nocapture", "-E"]);
        let a = TestKey::new("db", "db", "t");
        let narrowed = rerun_args(&orig, Some(&[&a]));
        assert_eq!(narrowed[0], "-E");
        assert_eq!(narrowed[1], "((test(/migr/)) | (package(db))) & ((package(=db) & (test(=t))))");
        // The partition is gone; arguments after `--` belong to the test binaries and are left alone.
        assert_eq!(&narrowed[2..], args(&["--", "--nocapture", "-E"]));
    }

    #[test]
    fn rerun_of_thousands_of_tests_falls_back_to_their_packages() {
        let keys: Vec<TestKey> = (0..5000)
            .map(|i| TestKey::new(if i % 2 == 0 { "db" } else { "api" }, "x", &format!("module::a_rather_long_test_name_{i}")))
            .collect();
        let refs: Vec<&TestKey> = keys.iter().collect();
        assert_eq!(rerun_args(&[], Some(&refs)), args(&["-E", "package(=api) | package(=db)"]));
    }
}
