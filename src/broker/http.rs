//! HTTP on localhost: the web page (server-sent events plus small POSTs) and
//! the endpoints behind the CLI. Both see and change the same state.

use std::collections::HashSet;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::digest::{self, CodeDiff, ShowOpts};
use super::state::{ChunkRef, Rec, RunState, State as Model};
use super::{rerun_args, Shared};
use crate::failure::strip_ansi;
use crate::paths::now;
use crate::proto::{RunMeta, Status, TestKey};

type S = Arc<Shared>;

const INDEX: &str = include_str!("../../web/index.html");

/// Query string or JSON body; every endpoint takes a subset.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Q {
    run: Option<String>,
    ws: Option<String>,
    actor: Option<String>,
    test: Option<String>,
    /// The earlier run of a comparison.
    a: Option<String>,
    until: Option<String>,
    text: Option<String>,
    grep: Option<String>,
    stream: Option<String>,
    timeout: Option<u64>,
    tail: Option<usize>,
    attempt: Option<u32>,
    after: Option<usize>,
    all: Option<bool>,
    full: Option<bool>,
    /// Ask `wait` for the short comparison a terminal run ends with.
    footer: Option<bool>,
    failed: Option<bool>,
    release: Option<bool>,
    /// Section of a test list: failed, running, fixed, passed, other or all.
    sec: Option<String>,
    /// Text a test's name must contain.
    find: Option<String>,
    /// `duration` lists the longest tests first.
    sort: Option<String>,
    /// Include archived runs in a listing.
    archived: Option<bool>,
    /// Build configuration, for the suite overview.
    config: Option<String>,
    /// Keep ANSI escapes in returned output.
    ansi: Option<bool>,
    /// Only the tests of this test program (`pkg` or `pkg::bin`).
    bin: Option<String>,
    /// Only the tests that sit directly in this module path; empty for the root of the program.
    module: Option<String>,
    /// A folder inside the run's artifacts.
    dir: Option<String>,
    /// A file inside the run's artifacts.
    path: Option<String>,
    /// How much of that file to send.
    bytes: Option<u64>,
    /// Print only where the artifacts are.
    path_only: Option<bool>,
}

impl Q {
    /// Whether a test is in the group a list was asked for.
    fn in_group(&self, key: &TestKey) -> bool {
        self.bin.as_ref().is_none_or(|b| key.binary_id() == *b) && self.module.as_ref().is_none_or(|m| key.module() == m)
    }
}

pub fn router(s: S) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/events", get(sse_events))
        .route("/api/output", get(sse_output))
        .route("/api/console", get(console))
        .route("/api/agent/status", get(agent_status))
        .route("/api/agent/wait", get(agent_wait))
        .route("/api/agent/failures", get(agent_failures))
        .route("/api/agent/show", get(agent_show))
        .route("/api/agent/tail", get(agent_tail))
        .route("/api/agent/console", get(agent_console))
        .route("/api/agent/runs", get(agent_runs))
        .route("/api/agent/rerun-args", get(agent_rerun_args))
        .route("/api/agent/diff", get(agent_diff))
        .route("/api/agent/suite", get(agent_suite))
        .route("/api/agent/slowest", get(agent_slowest))
        .route("/api/tests", get(tests))
        .route("/api/groups", get(groups))
        .route("/api/files", get(files))
        .route("/api/file", get(file))
        .route("/api/agent/artifacts", get(agent_artifacts))
        .route("/api/catalog/groups", get(catalog_groups))
        .route("/api/note", post(note))
        .route("/api/claim", post(claim))
        .route("/api/kill", post(kill))
        .route("/api/cancel", post(cancel))
        .route("/api/rerun", post(rerun))
        .route("/api/archive", post(archive))
        .route("/api/delete", post(delete))
        .route("/api/brief", get(brief))
        .route("/api/catalog", get(catalog))
        .route("/api/history", get(history))
        .route("/api/agent/tests", get(agent_tests))
        .route("/api/agent/history", get(agent_history))
        .route("/api/shutdown", post(shutdown))
        .layer(middleware::from_fn_with_state(s.clone(), auth))
        .with_state(s)
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"ok": false, "text": msg.into()}))).into_response()
}

fn ok(text: impl Into<String>, data: Value) -> Response {
    Json(json!({"ok": true, "text": text.into(), "data": data})).into_response()
}

/// Requests can spawn processes, so each one must come from this machine's
/// user: right Host (blocks DNS rebinding), right Origin (blocks other sites),
/// and the token, as a bearer header (CLI) or a cookie (page).
async fn auth(State(s): State<S>, req: Request, next: Next) -> Response {
    let port = s.port;
    let headers = req.headers();
    let text = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();

    let host = text(header::HOST);
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return (StatusCode::FORBIDDEN, "unexpected host").into_response();
    }
    let origin = text(header::ORIGIN);
    if !origin.is_empty() && origin != format!("http://127.0.0.1:{port}") && origin != format!("http://localhost:{port}") {
        return (StatusCode::FORBIDDEN, "unexpected origin").into_response();
    }

    let bearer = text(header::AUTHORIZATION) == format!("Bearer {}", s.token);
    let cookie = text(header::COOKIE).split(';').any(|c| c.trim() == format!("duet_token={}", s.token));
    if bearer || cookie {
        return next.run(req).await;
    }
    if req.uri().path() == "/" {
        // First visit: trade the token in the link for a cookie, then drop it from the URL.
        let wanted = format!("t={}", s.token);
        if req.uri().query().is_some_and(|q| q.split('&').any(|kv| kv == wanted)) {
            return Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header(header::LOCATION, "/")
                .header(header::SET_COOKIE, format!("duet_token={}; Path=/; HttpOnly; SameSite=Strict", s.token))
                .body(Body::empty())
                .unwrap_or_default();
        }
        let page = "<body style=\"font:15px system-ui;margin:3em\"><h3>duet</h3>\
                    <p>This page needs the access link. Run <code>duet open</code> in a terminal.</p>";
        return (StatusCode::UNAUTHORIZED, Html(page)).into_response();
    }
    (StatusCode::UNAUTHORIZED, "missing or wrong token").into_response()
}

async fn index() -> Html<&'static str> {
    Html(INDEX)
}

// The error is the finished HTTP response, which keeps every handler to one early return.
#[allow(clippy::result_large_err)]
fn scope(st: &mut Model, q: &Q) -> Result<u32, Response> {
    let n = st.find_run(q.run.as_deref(), q.ws.as_deref()).map_err(|e| err(StatusCode::NOT_FOUND, e))?;
    // Finished runs are kept as summaries; whoever asks about one gets its tests read back in.
    st.load(n);
    Ok(n)
}

#[allow(clippy::result_large_err)]
fn target(st: &mut Model, q: &Q) -> Result<(u32, usize), Response> {
    let n = scope(st, q)?;
    let spec =
        q.test.as_deref().filter(|t| !t.is_empty()).ok_or_else(|| err(StatusCode::BAD_REQUEST, "which test? give a handle like t3"))?;
    let i = st.find_test(n, spec).map_err(|e| err(StatusCode::NOT_FOUND, e))?;
    Ok((n, i))
}

fn rx_stream(rx: mpsc::Receiver<Event>) -> impl Stream<Item = Result<Event, Infallible>> {
    futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|e| (Ok(e), rx)) })
}

// ───────────────────────── page: live sync ─────────────────────────

/// Sends every run and test whose version is newer than what this client has.
/// It is level-triggered, so bursts coalesce and a reconnect simply resyncs.
async fn sse_events(State(s): State<S>) -> Response {
    let (tx, rx) = mpsc::channel::<Event>(256);
    tokio::spawn(async move {
        let mut watch = s.tx.subscribe();
        let mut cursor = 0u64;
        let mut known: HashSet<u32> = HashSet::new();
        let mut first = true;
        loop {
            let batch = {
                let st = s.lock();
                let mut out = Vec::new();
                if first {
                    out.push(Event::default().event("hello").data(json!({"epoch": st.epoch, "human": st.human}).to_string()));
                }
                for id in known.iter().filter(|n| !st.runs.contains_key(n)) {
                    out.push(Event::default().event("gone").data(json!({"id": format!("r{id}")}).to_string()));
                }
                known = st.runs.keys().copied().collect();
                for run in st.runs.values() {
                    if run.ver > cursor {
                        out.push(Event::default().event("run").data(run.view(&st.actors, &st.human).to_string()));
                    }
                    // Runs that are not in memory send only their header; the page asks for
                    // the tests of a tile (`/api/brief`) when that tile is opened.
                    if run.loaded && run.touched > cursor {
                        // Plain passes are never pushed: on a large suite they are nearly all of it.
                        // The page asks for them, a page at a time, when someone wants to see them.
                        for t in run.tests.iter().filter(|t| t.ver > cursor && (run.interesting(t) || t.attn_ver > cursor)) {
                            out.push(Event::default().event("test").data(t.view(run).to_string()));
                        }
                    }
                }
                cursor = st.ver;
                if first {
                    out.push(Event::default().event("sync").data("{}"));
                }
                out
            };
            first = false;
            for e in batch {
                if tx.send(e).await.is_err() {
                    return;
                }
            }
            // One frame's worth of coalescing keeps a busy run from flooding the page.
            tokio::time::sleep(Duration::from_millis(30)).await;
            if tx.is_closed() || watch.changed().await.is_err() {
                return;
            }
        }
    });
    Sse::new(rx_stream(rx)).keep_alive(KeepAlive::default()).into_response()
}

/// Live output of one test. Resumes from `Last-Event-ID` after a reconnect.
async fn sse_output(State(s): State<S>, headers: HeaderMap, Query(q): Query<Q>) -> Response {
    let (n, i) = match target(&mut s.lock(), &q) {
        Ok(x) => x,
        Err(e) => return e,
    };
    let mut cursor = headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).or(q.after).unwrap_or(0);
    let (tx, rx) = mpsc::channel::<Event>(64);
    tokio::spawn(async move {
        let mut watch = s.tx.subscribe();
        loop {
            let (batch, over, more) = {
                let mut st = s.lock();
                if !st.load(n) {
                    return;
                }
                let Some(run) = st.runs.get_mut(&n) else { return };
                let Some(t) = run.tests.get(i) else { return };
                // Output is read from the run's file; a long backlog goes out in several batches.
                let refs: Vec<ChunkRef> = t.chunks.iter().skip(cursor).take(2000).copied().collect();
                let more = t.chunks.len() > cursor + refs.len();
                // Output can trail the status, so the stream only ends with the run.
                let over = !more && run.state != RunState::Running && t.pid.is_none();
                let texts = run.read_chunks(&refs);
                let batch: Vec<Value> = refs
                    .iter()
                    .zip(texts)
                    .enumerate()
                    .map(|(k, (c, x))| json!({"n": cursor + k, "a": c.a, "s": c.s, "at": c.at, "x": x}))
                    .collect();
                cursor += refs.len();
                (batch, over, more)
            };
            if !batch.is_empty() {
                let ev = Event::default().event("chunks").id(cursor.to_string()).data(Value::Array(batch).to_string());
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
            if over {
                let _ = tx.send(Event::default().event("end").data("{}")).await;
                return;
            }
            if more {
                continue;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            if tx.is_closed() || watch.changed().await.is_err() {
                return;
            }
        }
    });
    Sse::new(rx_stream(rx)).keep_alive(KeepAlive::default()).into_response()
}

async fn console(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    match scope(&mut st, &q) {
        // Raw, colours included: the page renders them.
        Ok(n) => ok(st.runs[&n].console.text(), Value::Null),
        Err(e) => e,
    }
}

// ───────────────────────── agents: queries ─────────────────────────

async fn agent_status(State(s): State<S>, Query(q): Query<Q>) -> Response {
    s.mutate(|st| {
        let n = match scope(st, &q) {
            Ok(n) => n,
            Err(e) => return e,
        };
        let actor = st.actor_name(q.actor.as_deref());
        let d = digest::status(&st.runs[&n]);
        st.mark(n, &actor, &d.shown, false, true, "status");
        ok(d.text, d.data)
    })
}

async fn agent_failures(State(s): State<S>, Query(q): Query<Q>) -> Response {
    s.mutate(|st| {
        let n = match scope(st, &q) {
            Ok(n) => n,
            Err(e) => return e,
        };
        let actor = st.actor_name(q.actor.as_deref());
        let d = digest::failures(&st.runs[&n]);
        st.mark(n, &actor, &d.shown, false, false, "failures");
        ok(d.text, d.data)
    })
}

async fn agent_show(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let grep = match q.grep.as_deref().filter(|p| !p.is_empty()).map(regex_lite::Regex::new).transpose() {
        Ok(re) => re,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("bad --grep pattern: {e}")),
    };
    let stream = match q.stream.as_deref() {
        Some("out" | "stdout") => Some(1),
        Some("err" | "stderr") => Some(2),
        _ => None,
    };
    s.mutate(|st| {
        let (n, i) = match target(st, &q) {
            Ok(x) => x,
            Err(e) => return e,
        };
        let actor = st.actor_name(q.actor.as_deref());
        let opts = ShowOpts {
            tail: q.tail.unwrap_or(60),
            all: q.all.unwrap_or(false),
            grep,
            stream,
            attempt: q.attempt,
            ansi: q.ansi.unwrap_or(false),
        };
        let attempt = opts.attempt.unwrap_or(st.runs[&n].tests[i].attempt);
        let raw = st.runs.get_mut(&n).map(|r| r.read(i, Some(attempt), opts.stream)).unwrap_or_default();
        let d = digest::show(&st.runs[&n], i, &opts, raw);
        st.mark(n, &actor, &d.shown, true, false, "show");
        ok(d.text, d.data)
    })
}

async fn agent_console(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    match scope(&mut st, &q) {
        Ok(n) => {
            let d = digest::console(&st.runs[&n], q.tail.unwrap_or(80), q.ansi.unwrap_or(false));
            ok(d.text, d.data)
        }
        Err(e) => e,
    }
}

async fn agent_runs(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let st = s.lock();
    let ws = q.ws.as_deref().filter(|_| !q.all.unwrap_or(false));
    // Archived runs are listed only on request; they are still there.
    let archived = q.archived.unwrap_or(false);
    let d = digest::runs(st.runs.values().rev().filter(|r| ws.is_none_or(|w| r.meta.workspace == w) && (archived || !r.archived)));
    ok(d.text, d.data)
}

async fn agent_rerun_args(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    let n = match scope(&mut st, &q) {
        Ok(n) => n,
        Err(e) => return e,
    };
    match plan_rerun(&st, n, q.failed.unwrap_or(false)) {
        Ok(args) => ok("", json!({"args": args, "cwd": st.runs[&n].meta.cwd, "run": st.runs[&n].id})),
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

fn plan_rerun(st: &Model, n: u32, failed_only: bool) -> Result<Vec<String>, String> {
    let run = &st.runs[&n];
    let orig = run.meta.cmd.get(3..).unwrap_or(&[]);
    if !failed_only {
        return Ok(orig.to_vec());
    }
    let failed: Vec<&TestKey> = run.tests.iter().filter(|t| t.is_failure()).map(|t| &t.key).collect();
    if failed.is_empty() {
        return Err(format!("{} has no failed tests to rerun", run.id));
    }
    Ok(rerun_args(orig, Some(&failed)))
}

/// Which files differ between the code of two runs. Uncommitted files are
/// compared by the hashes recorded with each run; commits are compared by git.
fn code_diff(a: &RunMeta, b: &RunMeta) -> CodeDiff {
    let (Some(ta), Some(tb)) = (&a.tree, &b.tree) else { return CodeDiff::default() };
    let mut d = CodeDiff { known: true, same: ta.id == tb.id, files: Vec::new(), note: None };
    if d.same {
        return d;
    }
    let blobs =
        |t: &crate::proto::Tree| t.dirty.iter().map(|c| (c.path.clone(), c.blob.clone())).collect::<std::collections::BTreeMap<_, _>>();
    let (da, db) = (blobs(ta), blobs(tb));
    let mut files: std::collections::BTreeSet<String> = da.keys().chain(db.keys()).filter(|p| da.get(*p) != db.get(*p)).cloned().collect();
    if ta.head != tb.head {
        let listed = Command::new("git")
            .arg("-C")
            .arg(&b.workspace)
            .args(["diff", "--name-only", &ta.head, &tb.head])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success() && !ta.head.is_empty() && !tb.head.is_empty());
        match listed {
            Some(o) => files.extend(String::from_utf8_lossy(&o.stdout).lines().map(str::to_string)),
            None => d.note = Some("the commits differ, but git could not list what changed between them".into()),
        }
    }
    if ta.truncated || tb.truncated {
        d.note = Some("one run had more uncommitted files than duet tracks, so the file list may be incomplete".into());
    }
    d.files = files.into_iter().collect();
    d
}

/// Results and code of two runs side by side. Without `a`, the previous run
/// of the same workspace is the baseline.
async fn agent_diff(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let picked = {
        let mut st = s.lock();
        let nb = match scope(&mut st, &q) {
            Ok(n) => n,
            Err(e) => return e,
        };
        let na = match q.a.as_deref().filter(|a| !a.is_empty()) {
            Some(a) => match st.find_run(Some(a), None) {
                Ok(n) => n,
                Err(e) => return err(StatusCode::NOT_FOUND, e),
            },
            None => {
                let ws = &st.runs[&nb].meta.workspace;
                match st.runs.values().rev().find(|r| r.n < nb && &r.meta.workspace == ws) {
                    Some(r) => r.n,
                    None => return err(StatusCode::NOT_FOUND, format!("r{nb} has no earlier run in its workspace to compare with")),
                }
            }
        };
        if na == nb {
            return err(StatusCode::BAD_REQUEST, "pick two different runs");
        }
        (na, nb, st.runs[&na].meta.clone(), st.runs[&nb].meta.clone())
    };
    let (na, nb, ma, mb) = picked;
    let code = tokio::task::spawn_blocking(move || code_diff(&ma, &mb)).await.unwrap_or_default();
    s.mutate(|st| {
        st.load(na);
        st.load(nb);
        let (Some(a), Some(b)) = (st.runs.get(&na), st.runs.get(&nb)) else {
            return err(StatusCode::NOT_FOUND, "one of the runs is gone");
        };
        let d = digest::diff(a, b, &code);
        let actor = st.actor_name(q.actor.as_deref());
        st.mark(nb, &actor, &d.shown, false, false, "diff");
        ok(d.text, d.data)
    })
}

/// One page of a run's tests, for the lists the page does not keep in memory.
async fn tests(State(s): State<S>, Query(q): Query<Q>) -> Response {
    // Reading a run back in changes what the page should hold of it, so its waiters are woken.
    s.mutate(|st| test_page(st, &q))
}

fn test_page(st: &mut Model, q: &Q) -> Response {
    let n = match scope(st, q) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let run = &st.runs[&n];
    let sec = q.sec.as_deref().unwrap_or("all");
    let needle = q.find.as_deref().map(str::to_lowercase).filter(|f| !f.is_empty());
    let (offset, limit) = (q.after.unwrap_or(0), q.tail.unwrap_or(200).min(1000));
    let mut total = 0;
    let mut page = Vec::new();
    if let Some(spec) = q.test.as_deref().filter(|t| !t.is_empty()) {
        return match st.find_test(n, spec) {
            Ok(i) => Json(json!({"ok": true, "total": 1, "tests": [st.runs[&n].tests[i].view(&st.runs[&n])]})).into_response(),
            Err(e) => err(StatusCode::NOT_FOUND, e),
        };
    }
    let wanted = |t: &&super::state::Test| {
        (sec == "all" || t.section() == sec)
            && q.in_group(&t.key)
            && needle.as_ref().is_none_or(|f| t.key.label().to_lowercase().contains(f))
    };
    if q.sort.as_deref() == Some("duration") {
        // Longest first, for the durations view.
        let mut timed: Vec<_> = run.tests.iter().filter(wanted).filter(|t| t.duration.is_some()).collect();
        timed.sort_by(|a, b| b.duration.unwrap_or(0.0).total_cmp(&a.duration.unwrap_or(0.0)));
        total = timed.len();
        page = timed.iter().skip(offset).take(limit).map(|t| t.view(run)).collect();
    } else if q.bin.is_some() {
        // The members of one group read best by name.
        let mut members: Vec<_> = run.tests.iter().filter(wanted).collect();
        members.sort_by(|a, b| a.key.name.cmp(&b.key.name));
        total = members.len();
        page = members.iter().skip(offset).take(limit).map(|t| t.view(run)).collect();
    } else {
        for t in run.tests.iter().filter(wanted) {
            if total >= offset && page.len() < limit {
                page.push(t.view(run));
            }
            total += 1;
        }
    }
    Json(json!({"ok": true, "total": total, "tests": page})).into_response()
}

/// Where a run's tests sit: one entry per module of each test program, with its count in every
/// section. The page draws its groups from this, since it does not hold the passed tests.
async fn groups(State(s): State<S>, Query(q): Query<Q>) -> Response {
    // Asking also reads the run back in if it was only a summary; the page then receives its
    // failures in full, which is why this goes through `mutate`.
    s.mutate(|st| match scope(st, &q) {
        Ok(n) => Json(json!({"ok": true, "groups": st.runs[&n].groups()})).into_response(),
        Err(e) => e,
    })
}

/// What the tests of a run left behind, and where on disk: for the CLI.
async fn agent_artifacts(State(s): State<S>, Query(q): Query<Q>) -> Response {
    s.mutate(|st| {
        let n = match scope(st, &q) {
            Ok(n) => n,
            Err(e) => return e,
        };
        let test = match q.test.as_deref().filter(|t| !t.is_empty()).map(|spec| st.find_test(n, spec)) {
            Some(Ok(i)) => Some(i),
            Some(Err(e)) => return err(StatusCode::NOT_FOUND, e),
            None => None,
        };
        let d = digest::artifacts(&st.runs[&n], test, q.tail.unwrap_or(30).max(1), q.path_only.unwrap_or(false));
        ok(d.text, d.data)
    })
}

/// A path inside a run's artifact folder, as a request names it. Nothing that climbs out of
/// the folder is accepted.
fn inside(rel: &str) -> Option<PathBuf> {
    let path = Path::new(rel);
    path.components().all(|c| matches!(c, std::path::Component::Normal(_))).then(|| path.to_path_buf())
}

/// A folder holds at most this many entries on the page; past that it says how many more there are.
const FOLDER_CAP: usize = 2000;

/// A file or a folder in a listing. A folder has no size of its own.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    name: String,
    folder: bool,
    size: u64,
}

/// The files and folders directly in `dir`, folders first, and how many more there are past
/// the cap. Links are left out: they may point anywhere.
fn list_folder(dir: &Path) -> Option<(Vec<Entry>, usize)> {
    let mut entries: Vec<Entry> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let kind = e.file_type().ok()?;
            let name = e.file_name().to_str()?.to_string();
            match (kind.is_dir(), kind.is_file()) {
                (true, _) => Some(Entry { name, folder: true, size: 0 }),
                (_, true) => Some(Entry { name, folder: false, size: e.metadata().map(|m| m.len()).unwrap_or(0) }),
                _ => None,
            }
        })
        .collect();
    entries.sort_by(|a, b| b.folder.cmp(&a.folder).then_with(|| a.name.cmp(&b.name)));
    let more = entries.len().saturating_sub(FOLDER_CAP);
    entries.truncate(FOLDER_CAP);
    Some((entries, more))
}

/// One folder of a run's artifacts, for the page's file explorer: the folder asked for, a
/// test's own, or the top. A folder that stands for a test of the run says which.
// As in `scope`: the error is the finished HTTP response.
#[allow(clippy::result_large_err)]
async fn files(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let found = s.mutate(|st| {
        let n = scope(st, &q)?;
        let rel = match (q.dir.as_deref(), q.test.as_deref().filter(|t| !t.is_empty())) {
            (Some(dir), _) => inside(dir).ok_or_else(|| err(StatusCode::BAD_REQUEST, "not a path inside the run's artifacts"))?,
            (None, Some(spec)) => {
                let i = st.find_test(n, spec).map_err(|e| err(StatusCode::NOT_FOUND, e))?;
                st.runs[&n].tests[i].key.artifact_path()
            }
            (None, None) => PathBuf::new(),
        };
        Ok::<_, Response>((n, st.runs[&n].artifacts_dir(), rel))
    });
    let (n, root, rel) = match found {
        Ok(found) => found,
        Err(e) => return e,
    };
    // Reading the folder is file work: it stays off the broker's lock.
    let folder = root.join(&rel);
    let listed = tokio::task::spawn_blocking(move || list_folder(&folder)).await.ok().flatten();
    let (entries, more) = listed.clone().unwrap_or_default();
    let st = s.lock();
    let run = st.runs.get(&n);
    let entries: Vec<Value> = entries
        .iter()
        .map(|e| {
            let path = rel.join(&e.name);
            let test = if e.folder { run.and_then(|r| r.test_at(&path).map(|i| &r.tests[i])) } else { None };
            json!({
                "name": e.name, "path": path, "folder": e.folder, "size": e.size,
                "test": test.map(|t| json!({"i": t.i, "handle": t.handle(), "status": t.status, "name": t.key.name})),
            })
        })
        .collect();
    Json(json!({"ok": true, "root": root, "dir": rel, "exists": listed.is_some(), "entries": entries, "more": more})).into_response()
}

/// How much of a file the page asks for to show it, and the most it can get in one piece.
const VIEW_BYTES: u64 = 2 << 20;
const RAW_BYTES: u64 = 64 << 20;

/// The first `limit` bytes of a file inside `root`, and the file's full size. A link inside
/// the folder may point out of it, so the file must really be inside once links are resolved.
fn read_inside(root: &Path, rel: &Path, limit: u64) -> Option<(Vec<u8>, u64)> {
    use std::io::Read;
    let root = root.canonicalize().ok()?;
    let path = root.join(rel).canonicalize().ok()?;
    let meta = std::fs::metadata(&path).ok()?;
    if !path.starts_with(&root) || !meta.is_file() {
        return None;
    }
    let mut data = Vec::new();
    std::fs::File::open(&path).ok()?.take(limit).read_to_end(&mut data).ok()?;
    Some((data, meta.len()))
}

/// One artifact file as it is on disk, or its beginning. A test can write anything, so a
/// file is never served as a page: it comes as an image, as text or as plain bytes, and a
/// browser that opens it directly may neither run nor load anything from it.
async fn file(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let root = {
        let st = s.lock();
        match st.find_run(q.run.as_deref(), q.ws.as_deref()) {
            Ok(n) => st.runs[&n].artifacts_dir(),
            Err(e) => return err(StatusCode::NOT_FOUND, e),
        }
    };
    let Some(rel) = q.path.as_deref().and_then(inside).filter(|p| !p.as_os_str().is_empty()) else {
        return err(StatusCode::BAD_REQUEST, "which file? give its path inside the run's artifacts");
    };
    let limit = q.bytes.unwrap_or(VIEW_BYTES).min(RAW_BYTES);
    let extension = rel.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let read = tokio::task::spawn_blocking(move || read_inside(&root, &rel, limit)).await.ok().flatten();
    let Some((data, size)) = read else { return err(StatusCode::NOT_FOUND, "no such file among the run's artifacts") };
    let kind = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        _ if data.iter().take(8192).all(|b| *b != 0) => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    Response::builder()
        .header(header::CONTENT_TYPE, kind)
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", "sandbox; default-src 'none'; style-src 'unsafe-inline'")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-duet-size", size.to_string())
        .body(Body::from(data))
        .unwrap_or_default()
}

async fn agent_slowest(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    match scope(&mut st, &q) {
        Ok(n) => {
            let d = digest::slowest(&st.runs[&n], q.tail.unwrap_or(15).clamp(1, 200));
            ok(d.text, d.data)
        }
        Err(e) => e,
    }
}

/// What all the runs of a workspace add up to: the last result of every test.
async fn agent_suite(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let (ws, config) = {
        let st = s.lock();
        let run = st.find_run(q.run.as_deref(), q.ws.as_deref()).ok().and_then(|n| st.runs.get(&n));
        let ws = run.map(|r| r.meta.workspace.clone()).or_else(|| q.ws.clone());
        let config = q.config.clone().or_else(|| run.map(|r| r.meta.selection.config())).unwrap_or_else(|| "default".into());
        (ws, config)
    };
    let Some(ws) = ws else { return err(StatusCode::NOT_FOUND, "no workspace given") };
    // Fingerprint the code as it is right now, to say which results predate it.
    let dir = ws.clone();
    let tree = tokio::task::spawn_blocking(move || crate::paths::tree(std::path::Path::new(&dir))).await.ok().flatten();
    let st = s.lock();
    let d = digest::suite(&ws, st.inventory.get(&ws), &config, tree.as_ref().map(|t| t.id.as_str()));
    ok(d.text, d.data)
}

/// Marks an actor as blocked in `wait` or `tail` for as long as it lives,
/// including when the client disconnects.
struct Waiting {
    s: S,
    actor: String,
}

impl Waiting {
    fn start(s: &S, actor: &str) -> Self {
        s.mutate(|st| st.set_waiting(actor, true));
        Waiting { s: s.clone(), actor: actor.to_string() }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.s.mutate(|st| st.set_waiting(&self.actor, false));
    }
}

/// Long-poll: returns when something worth an agent's attention happens.
async fn agent_wait(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let timeout = q.timeout.unwrap_or(60).min(3600);
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let until_done = q.until.as_deref() == Some("done");
    let full = q.full.unwrap_or(false);
    let footer = q.footer.unwrap_or(false);
    let actor = s.lock().actor_name(q.actor.as_deref());
    let mut watch = s.tx.subscribe();
    let _waiting = Waiting::start(&s, &actor);
    let mut timed_out = false;
    loop {
        let done = s.mutate(|st| -> Option<Response> {
            let n = match st.find_run(q.run.as_deref(), q.ws.as_deref()) {
                Ok(n) => n,
                // No run yet: keep waiting for one to start.
                Err(e) => return timed_out.then(|| err(StatusCode::NOT_FOUND, format!("{e} (waited {timeout}s)"))),
            };
            st.load(n);
            let cursor = st.actors.get(&actor).and_then(|a| a.cursors.get(&n)).copied().unwrap_or(0);
            let run = &st.runs[&n];
            if !timed_out && !digest::should_wake(run, cursor, &actor, until_done) {
                return None;
            }
            let d = if footer {
                digest::footer(run)
            } else if full {
                digest::status(run)
            } else {
                digest::delta(run, cursor, &actor, timed_out.then_some(timeout))
            };
            st.mark(n, &actor, &d.shown, false, true, "wait");
            Some(ok(d.text, d.data))
        });
        if let Some(r) = done {
            return r;
        }
        tokio::select! {
            _ = watch.changed() => {}
            _ = tokio::time::sleep_until(deadline) => timed_out = true,
        }
    }
}

/// Long-poll on one test's output: returns what is new since this actor last
/// tailed it, optionally holding on until a line matches `until`.
async fn agent_tail(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let timeout = q.timeout.unwrap_or(30).min(3600);
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let re = match q.until.as_deref().filter(|p| !p.is_empty()).map(regex_lite::Regex::new).transpose() {
        Ok(re) => re,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("bad --until pattern: {e}")),
    };
    let actor = s.lock().actor_name(q.actor.as_deref());
    let mut watch = s.tx.subscribe();
    let _waiting = Waiting::start(&s, &actor);
    let ansi = q.ansi.unwrap_or(false);
    // `seen` is what patterns are matched against; `raw` keeps the escapes for `--ansi`.
    let mut seen = String::new();
    let mut raw = String::new();
    let mut timed_out = false;
    loop {
        let done = s.mutate(|st| -> Option<Response> {
            let (n, i) = match target(st, &q) {
                Ok(x) => x,
                Err(e) => {
                    // Early in a run the test may simply not have been listed yet.
                    let starting = st.find_run(q.run.as_deref(), q.ws.as_deref()).is_ok_and(|n| st.runs[&n].state == RunState::Running);
                    return (!starting || timed_out).then_some(e);
                }
            };
            let t = &st.runs[&n].tests[i];
            let from = st.actors.get(&actor).and_then(|a| a.tails.get(&(n, i))).copied().unwrap_or(0);
            let refs: Vec<ChunkRef> = t.chunks.iter().skip(from).copied().collect();
            let next = t.chunks.len();
            let over = t.status != Status::Running && t.pid.is_none();
            let (handle, word) = (t.handle(), digest::status_word(t));
            let fresh = st.runs.get_mut(&n).map(|r| r.read_chunks(&refs).concat()).unwrap_or_default();
            seen.push_str(&strip_ansi(&fresh));
            if ansi {
                raw.push_str(&fresh);
            }

            let matched = re.as_ref().is_some_and(|re| seen.lines().any(|l| re.is_match(l)));
            let ready = matched || over || timed_out || (re.is_none() && !seen.is_empty());
            st.actors.entry(actor.clone()).or_default().tails.insert((n, i), next);
            if !ready {
                return None;
            }
            st.mark(n, &actor, &[i], true, false, "tail");
            let footer = if over {
                format!("[{handle} finished: {word}]")
            } else if matched {
                format!("[{handle} still running; pattern matched]")
            } else if timed_out && re.is_some() {
                format!("[{handle} still running; pattern not seen in {timeout}s]")
            } else if seen.is_empty() {
                format!("[{handle} still running; no new output in {timeout}s]")
            } else {
                format!("[{handle} still running]")
            };
            let body = if ansi { &raw } else { &seen };
            let mut text = body.clone();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            if ansi && !text.is_empty() {
                text.push_str("\x1b[0m");
            }
            text.push_str(&footer);
            Some(ok(text, json!({"output": body, "matched": matched, "finished": over})))
        });
        if let Some(r) = done {
            return r;
        }
        tokio::select! {
            _ = watch.changed() => {}
            _ = tokio::time::sleep_until(deadline) => timed_out = true,
        }
    }
}

// ───────────────────────── actions (page and CLI) ─────────────────────────

async fn note(State(s): State<S>, Json(q): Json<Q>) -> Response {
    let text = q.text.clone().unwrap_or_default().trim().to_string();
    if text.is_empty() {
        return err(StatusCode::BAD_REQUEST, "the note is empty");
    }
    s.mutate(|st| {
        let n = match scope(st, &q) {
            Ok(n) => n,
            Err(e) => return e,
        };
        let test = match q.test.as_deref().filter(|t| !t.is_empty()) {
            Some(spec) => match st.find_test(n, spec) {
                Ok(i) => Some(i),
                Err(e) => return err(StatusCode::NOT_FOUND, e),
            },
            None => None,
        };
        let actor = st.actor_name(q.actor.as_deref());
        st.record(n, Rec::Note { test, actor: actor.clone(), text, at: now() });
        st.mark(n, &actor, &[], false, false, "note");
        let on = test.and_then(|i| st.runs[&n].tests.get(i)).map(|t| t.handle()).unwrap_or_else(|| st.runs[&n].id.clone());
        ok(format!("noted on {on}"), Value::Null)
    })
}

async fn claim(State(s): State<S>, Json(q): Json<Q>) -> Response {
    s.mutate(|st| {
        let (n, i) = match target(st, &q) {
            Ok(x) => x,
            Err(e) => return e,
        };
        let actor = st.actor_name(q.actor.as_deref());
        let t = &st.runs[&n].tests[i];
        let (handle, held) = (t.handle(), t.claim.clone());
        if q.release.unwrap_or(false) {
            st.record(n, Rec::Claim { i, actor: None, at: now() });
            return ok(format!("released {handle}"), Value::Null);
        }
        if let Some(other) = held.filter(|h| *h != actor) {
            return err(StatusCode::CONFLICT, format!("{handle} is already claimed by {other}"));
        }
        st.record(n, Rec::Claim { i, actor: Some(actor.clone()), at: now() });
        st.mark(n, &actor, &[i], false, false, "claim");
        ok(format!("{handle} claimed by {actor}"), Value::Null)
    })
}

async fn kill(State(s): State<S>, Json(q): Json<Q>) -> Response {
    s.mutate(|st| {
        let (n, i) = match target(st, &q) {
            Ok(x) => x,
            Err(e) => return e,
        };
        let actor = st.actor_name(q.actor.as_deref());
        let run = &st.runs[&n];
        let t = &run.tests[i];
        let (handle, label) = (t.handle(), t.key.label());
        let Some(pid) = t.pid.filter(|p| *p > 1) else {
            let why = if run.meta.streaming { "" } else { " (this run has no live streaming, so its test processes are unknown)" };
            return err(StatusCode::CONFLICT, format!("{handle} has no running process{why}"));
        };
        st.record(n, Rec::Killed { i, actor, at: now() });
        // nextest gives each test its own process group; fall back to the process alone.
        unsafe {
            if libc::kill(-(pid as i32), libc::SIGTERM) != 0 {
                libc::kill(pid as i32, libc::SIGTERM);
            }
        }
        ok(format!("sent SIGTERM to {handle} {label} (pid {pid})"), json!({"pid": pid}))
    })
}

async fn cancel(State(s): State<S>, Json(q): Json<Q>) -> Response {
    s.mutate(|st| {
        let n = match scope(st, &q) {
            Ok(n) => n,
            Err(e) => return e,
        };
        let actor = st.actor_name(q.actor.as_deref());
        let run = &st.runs[&n];
        let id = run.id.clone();
        if run.state != RunState::Running {
            return err(StatusCode::CONFLICT, format!("{id} is not running"));
        }
        let Some(ctl) = run.ctl.clone() else {
            return err(StatusCode::CONFLICT, format!("{id} has no connected runner to cancel"));
        };
        st.record(n, Rec::Cancel { actor, at: now() });
        let _ = ctl.send(json!({"ctl": "cancel"}).to_string());
        ok(format!("cancelling {id}"), Value::Null)
    })
}

/// Started from the page, so there is no shell: the broker launches a detached runner.
async fn rerun(State(s): State<S>, Json(q): Json<Q>) -> Response {
    let (args, cwd, id, actor) = {
        let mut st = s.lock();
        let n = match scope(&mut st, &q) {
            Ok(n) => n,
            Err(e) => return e,
        };
        let args = match plan_rerun(&st, n, q.failed.unwrap_or(false)) {
            Ok(a) => a,
            Err(e) => return err(StatusCode::CONFLICT, e),
        };
        (args, st.runs[&n].meta.cwd.clone(), st.runs[&n].id.clone(), st.actor_name(q.actor.as_deref()))
    };
    let spawned = Command::new(&s.exe)
        .args(["--as", &actor, "run", "--detach", "--parent", &id, "--"])
        .args(&args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match spawned {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            ok(format!("rerunning {id}"), Value::Null)
        }
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot start the rerun: {e}")),
    }
}

/// Puts a run away (or, with `release`, brings it back). The run stays on disk.
async fn archive(State(s): State<S>, Json(q): Json<Q>) -> Response {
    s.mutate(|st| {
        let n = match st.find_run(q.run.as_deref(), q.ws.as_deref()) {
            Ok(n) => n,
            Err(e) => return err(StatusCode::NOT_FOUND, e),
        };
        let actor = st.actor_name(q.actor.as_deref());
        match st.archive(n, !q.release.unwrap_or(false), &actor) {
            Ok(msg) => ok(msg, Value::Null),
            Err(e) => err(StatusCode::CONFLICT, e),
        }
    })
}

/// Removes a run from disk for good. Only ever done on an explicit request.
async fn delete(State(s): State<S>, Json(q): Json<Q>) -> Response {
    s.mutate(|st| {
        let n = match st.find_run(q.run.as_deref(), None) {
            Ok(n) if q.run.is_some() => n,
            Ok(_) => return err(StatusCode::BAD_REQUEST, "name the run to delete, for example r12"),
            Err(e) => return err(StatusCode::NOT_FOUND, e),
        };
        match st.delete(n) {
            Ok(()) => ok(format!("deleted r{n} and its recorded output; its results stay in the test history"), Value::Null),
            Err(e) => err(StatusCode::CONFLICT, e),
        }
    })
}

/// The tests a tile shows for a run, without loading the whole run.
async fn brief(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let st = s.lock();
    match st.find_run(q.run.as_deref(), q.ws.as_deref()) {
        Ok(n) => Json(json!({"ok": true, "tests": st.runs[&n].brief()})).into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}

/// Which workspace and build configuration a catalog request is about.
fn catalog_scope(st: &Model, q: &Q) -> Option<(String, String)> {
    let run = st.find_run(q.run.as_deref(), q.ws.as_deref()).ok().and_then(|n| st.runs.get(&n));
    let ws = q.ws.clone().filter(|w| !w.is_empty()).or_else(|| run.map(|r| r.meta.workspace.clone()))?;
    let newest = st.runs.values().rev().find(|r| r.meta.workspace == ws);
    let config = q
        .config
        .clone()
        .filter(|c| !c.is_empty())
        .or_else(|| newest.map(|r| r.meta.selection.config()))
        .unwrap_or_else(|| "default".into());
    Some((ws, config))
}

/// The catalog rows a request asks for, plus the size of each group before filtering.
fn catalog_rows(st: &mut Model, ws: &str, config: &str, q: &Q) -> (Vec<super::state::CatRow>, Value) {
    let mut rows = st.catalog(ws, config);
    let count = |state: &str| rows.iter().filter(|r| r.state() == state).count();
    let counts = json!({
        "all": rows.iter().filter(|r| !r.gone).count(), "failing": count("failing"), "passing": count("passing"),
        "never": count("never run"), "ignored": count("ignored"), "gone": count("gone"),
        "unstable": rows.iter().filter(|r| r.agg.unstable > 0).count(),
    });
    let needle = q.find.as_deref().map(str::to_lowercase).filter(|f| !f.is_empty());
    let filter = q.sec.as_deref().unwrap_or("all");
    rows.retain(|r| {
        let kept = match filter {
            "failing" => r.state() == "failing",
            "passing" => r.state() == "passing",
            "never" => r.state() == "never run",
            "ignored" => r.state() == "ignored",
            "gone" => r.gone,
            "unstable" => r.agg.unstable > 0,
            // Tests that left the code are only shown when asked for.
            _ => !r.gone,
        };
        kept && needle.as_ref().is_none_or(|f| r.key.label().to_lowercase().contains(f))
    });
    match q.sort.as_deref() {
        Some("duration") => rows.sort_by_key(|r| std::cmp::Reverse(r.agg.last_ms)),
        Some("fails") => rows.sort_by_key(|r| std::cmp::Reverse((r.agg.fails, r.agg.flips))),
        Some("recent") => rows.sort_by_key(|r| std::cmp::Reverse(r.agg.last_at)),
        // What needs attention comes first; within a state the order stays alphabetical.
        _ => rows.sort_by_key(|r| match r.state() {
            "failing" => 0,
            "passing" if r.agg.unstable > 0 => 1,
            "passing" => 2,
            "ignored" => 3,
            "never run" => 4,
            _ => 5,
        }),
    }
    (rows, counts)
}

/// Every test known in a workspace, a page at a time.
async fn catalog(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    let Some((ws, config)) = catalog_scope(&st, &q) else { return err(StatusCode::NOT_FOUND, "no workspace given") };
    let (mut rows, counts) = catalog_rows(&mut st, &ws, &config, &q);
    rows.retain(|r| q.in_group(&r.key));
    let (offset, limit) = (q.after.unwrap_or(0), q.tail.unwrap_or(200).min(1000));
    let configs = st.inventory.get(&ws).map(|i| i.config_names.clone()).unwrap_or_default();
    let page: Vec<Value> = rows.iter().skip(offset).take(limit).map(|r| r.view()).collect();
    Json(json!({"ok": true, "workspace": ws, "config": config, "configs": configs, "counts": counts, "total": rows.len(), "tests": page}))
        .into_response()
}

/// The catalog rows a request asks for, counted per module of each test program.
async fn catalog_groups(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    let Some((ws, config)) = catalog_scope(&st, &q) else { return err(StatusCode::NOT_FOUND, "no workspace given") };
    let (rows, counts) = catalog_rows(&mut st, &ws, &config, &q);
    let mut by: std::collections::BTreeMap<(&str, &str, &str), (u32, u32)> = std::collections::BTreeMap::new();
    for r in &rows {
        let (n, failing) = by.entry((r.key.pkg.as_str(), r.key.bin.as_str(), r.key.module())).or_default();
        *n += 1;
        *failing += (r.state() == "failing") as u32;
    }
    let groups: Vec<Value> = by
        .into_iter()
        .map(|((pkg, bin, module), (n, failing))| json!({"bin": crate::proto::binary_id(pkg, bin), "module": module, "n": n, "failing": failing}))
        .collect();
    let configs = st.inventory.get(&ws).map(|i| i.config_names.clone()).unwrap_or_default();
    Json(
        json!({"ok": true, "workspace": ws, "config": config, "configs": configs, "counts": counts, "total": rows.len(), "groups": groups}),
    )
    .into_response()
}

/// One test's results across runs, newest first, with what is known about each run.
fn history_data(st: &mut Model, ws: &str, spec: &str) -> Result<Value, String> {
    let (id, key) = st.find_cataloged(ws, spec)?;
    let entries = st.test_history(ws, id);
    let inv = st.inventory.get(ws);
    let configs = inv.map(|i| i.config_names.clone()).unwrap_or_default();
    let mut list = Vec::new();
    let (mut fails, mut flips, mut unstable) = (0, 0, 0);
    let mut prev: std::collections::HashMap<u16, (bool, u32)> = std::collections::HashMap::new();
    for h in &entries {
        fails += h.failed() as u32;
        // A flip is a change of verdict against the previous run of the same configuration.
        let flipped = prev.get(&h.cfg).is_some_and(|(was, _)| *was != h.failed());
        let same_code = flipped && prev.get(&h.cfg).is_some_and(|(_, tree)| *tree != 0 && *tree == h.tree);
        flips += flipped as u32;
        unstable += same_code as u32;
        prev.insert(h.cfg, (h.failed(), h.tree));
        let run = st.runs.get(&h.run);
        list.push(json!({
            "run": format!("r{}", h.run), "exists": run.is_some(), "archived": run.is_some_and(|r| r.archived),
            "at": h.at, "status": match h.status { 1 => "passed", 3 => "timeout", _ => "failed" }, "ms": h.ms, "attempt": h.attempt,
            "config": configs.get(h.cfg as usize).cloned().unwrap_or_default(),
            "code": run.and_then(|r| r.meta.tree_label()).unwrap_or_else(|| if h.tree == 0 { String::new() } else { format!("~{:08x}", h.tree) }),
            "flipped": flipped, "same_code": same_code,
        }));
    }
    list.reverse();
    let last: Vec<Value> = inv
        .map(|i| {
            i.configs
                .iter()
                .filter_map(|(c, tests)| {
                    tests.get(&key).map(|l| json!({"config": c, "status": l.status, "run": l.run, "summary": l.summary}))
                })
                .collect()
        })
        .unwrap_or_default();
    let known = inv.and_then(|i| i.known.get(&key));
    Ok(json!({
        "id": id, "handle": format!("t{id}"), "label": key.label(), "pkg": key.pkg, "bin": key.bin, "name": key.name,
        "ignored": known.is_some_and(|k| k.ignored), "listed": known.is_some(),
        "runs": entries.len(), "fails": fails, "flips": flips, "unstable": unstable, "last": last, "entries": list,
    }))
}

async fn history(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    let Some((ws, _)) = catalog_scope(&st, &q) else { return err(StatusCode::NOT_FOUND, "no workspace given") };
    match history_data(&mut st, &ws, q.test.as_deref().unwrap_or("")) {
        Ok(data) => Json(json!({"ok": true, "data": data})).into_response(),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}

async fn agent_history(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    let Some((ws, _)) = catalog_scope(&st, &q) else { return err(StatusCode::NOT_FOUND, "no workspace given") };
    match history_data(&mut st, &ws, q.test.as_deref().unwrap_or("")) {
        Ok(data) => ok(digest::history(&data, q.tail.unwrap_or(20)), data),
        Err(e) => err(StatusCode::NOT_FOUND, e),
    }
}

async fn agent_tests(State(s): State<S>, Query(q): Query<Q>) -> Response {
    let mut st = s.lock();
    let Some((ws, config)) = catalog_scope(&st, &q) else { return err(StatusCode::NOT_FOUND, "no workspace given") };
    let (rows, counts) = catalog_rows(&mut st, &ws, &config, &q);
    let top = q.tail.unwrap_or(30).clamp(1, 500);
    let text = digest::tests(&ws, &config, &rows, &counts, q.sec.as_deref().unwrap_or("all"), top);
    ok(
        text,
        json!({"workspace": ws, "config": config, "counts": counts, "total": rows.len(), "tests": rows.iter().take(top).map(|r| r.view()).collect::<Vec<_>>()}),
    )
}

async fn shutdown(State(s): State<S>) -> Response {
    // Give this response time to leave before the process does.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        s.shutdown.notify_one();
    });
    ok("broker stopping", Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_inside_the_artifact_folder_are_read() {
        // What a request may name: plain steps down, nothing that climbs or starts over.
        assert_eq!(inside("pkg/walk/trace.json"), Some(PathBuf::from("pkg/walk/trace.json")));
        assert_eq!(inside(""), Some(PathBuf::new()));
        assert_eq!(inside("../events.jsonl"), None);
        assert_eq!(inside("pkg/../../summary.json"), None);
        assert_eq!(inside("/etc/hosts"), None);

        let dir = std::env::temp_dir().join(format!("duet-http-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("artifacts");
        std::fs::create_dir_all(root.join("pkg/t")).unwrap();
        std::fs::write(root.join("pkg/t/dump.txt"), "0123456789").unwrap();
        std::fs::write(dir.join("secret.txt"), "not an artifact").unwrap();
        // A test can leave a link that points out of its folder.
        std::os::unix::fs::symlink(dir.join("secret.txt"), root.join("pkg/t/link.txt")).unwrap();
        std::os::unix::fs::symlink(&dir, root.join("pkg/t/up")).unwrap();

        assert_eq!(read_inside(&root, Path::new("pkg/t/dump.txt"), 1 << 20), Some((b"0123456789".to_vec(), 10)));
        // Only the beginning, with the full size alongside.
        assert_eq!(read_inside(&root, Path::new("pkg/t/dump.txt"), 4), Some((b"0123".to_vec(), 10)));
        assert_eq!(read_inside(&root, Path::new("pkg/t/link.txt"), 1 << 20), None);
        assert_eq!(read_inside(&root, Path::new("pkg/t/up/secret.txt"), 1 << 20), None);
        assert_eq!(read_inside(&root, Path::new("pkg/t"), 1 << 20), None);
        assert_eq!(read_inside(&root, Path::new("pkg/t/missing.txt"), 1 << 20), None);

        // A folder lists its folders first, then its files; links are left out.
        let (entries, more) = list_folder(&root.join("pkg/t")).unwrap();
        assert_eq!(entries, [Entry { name: "dump.txt".into(), folder: false, size: 10 }]);
        assert_eq!(more, 0);
        assert!(list_folder(&root.join("nowhere")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
