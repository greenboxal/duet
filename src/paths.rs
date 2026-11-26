//! Where duet keeps its state, and small environment helpers.

use std::collections::HashMap;
use std::io::IsTerminal;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::proto::{Changed, Tree};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// `$DUET_HOME`, or `~/.duet`.
pub fn home() -> PathBuf {
    if let Some(h) = std::env::var_os("DUET_HOME") {
        return PathBuf::from(h);
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into())).join(".duet")
}

/// The broker's ingest socket. Unix socket paths are capped near 104 bytes,
/// so a long home falls back to the per-user temp dir.
pub fn sock() -> PathBuf {
    let p = home().join("broker.sock");
    if p.as_os_str().len() < 100 {
        return p;
    }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in p.as_os_str().as_encoded_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    std::env::temp_dir().join(format!("duet-{hash:x}.sock"))
}

pub fn runs_dir() -> PathBuf {
    home().join("runs")
}

/// Where the tests of a run leave files: a folder inside the run's own directory, so the
/// files are kept, archived and deleted with the run.
pub fn artifacts_dir(run: &str) -> PathBuf {
    runs_dir().join(run).join("artifacts")
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct BrokerInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub version: String,
}

impl BrokerInfo {
    pub fn url(&self, fragment: &str) -> String {
        let frag = if fragment.is_empty() { String::new() } else { format!("#{fragment}") };
        format!("http://127.0.0.1:{}/?t={}{}", self.port, self.token, frag)
    }
}

pub fn info_file() -> PathBuf {
    home().join("broker.json")
}

pub fn read_info() -> Option<BrokerInfo> {
    serde_json::from_slice(&std::fs::read(info_file()).ok()?).ok()
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(cwd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The scope a run belongs to: the git worktree root, or the directory itself.
pub fn workspace(cwd: &Path) -> String {
    let root = git(cwd, &["rev-parse", "--show-toplevel"]).map(PathBuf::from).unwrap_or_else(|| cwd.to_path_buf());
    std::fs::canonicalize(&root).unwrap_or(root).to_string_lossy().into_owned()
}

pub fn branch(cwd: &Path) -> Option<String> {
    git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
}

pub fn sha(cwd: &Path) -> Option<String> {
    git(cwd, &["rev-parse", "--short", "HEAD"])
}

/// Uncommitted files beyond this many are counted but not fingerprinted one by one.
const MAX_DIRTY: usize = 300;

/// Feeds `input` to a git command and returns its stdout.
fn git_stdin(root: &Path, args: &[&str], input: &str) -> Option<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(input.as_bytes()).ok()?;
    let out = child.wait_with_output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Fingerprints the code a run is about to test: HEAD plus the content of
/// every uncommitted file. Nothing is written to the repository.
pub fn tree(cwd: &Path) -> Option<Tree> {
    let root = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let head = git(&root, &["rev-parse", "HEAD"]).unwrap_or_default();
    let status = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;

    let mut paths: Vec<String> = Vec::new();
    let mut fields = status.stdout.split(|b| *b == 0).filter(|f| f.len() > 3);
    while let Some(entry) = fields.next() {
        let entry = String::from_utf8_lossy(entry);
        // Each entry is `XY path`; a rename or copy is followed by the old path.
        if entry.starts_with('R') || entry.starts_with('C') {
            fields.next();
        }
        paths.push(entry[3..].to_string());
    }
    paths.sort();
    paths.dedup();
    let short = |s: &str| s.chars().take(12).collect::<String>();
    if paths.is_empty() {
        return Some(Tree { id: short(&head), head, dirty: Vec::new(), truncated: false });
    }

    let truncated = paths.len() > MAX_DIRTY;
    let listed = &paths[..paths.len().min(MAX_DIRTY)];
    let files: Vec<&str> = listed.iter().map(String::as_str).filter(|p| !p.contains('\n') && root.join(p).is_file()).collect();
    let mut blobs: HashMap<&str, String> = HashMap::new();
    if !files.is_empty() {
        if let Some(out) = git_stdin(&root, &["hash-object", "--stdin-paths"], &(files.join("\n") + "\n")) {
            blobs = files.iter().copied().zip(out.lines().map(str::to_string)).collect();
        }
    }
    let dirty: Vec<Changed> =
        listed.iter().map(|p| Changed { blob: blobs.get(p.as_str()).cloned().unwrap_or_else(|| "gone".into()), path: p.clone() }).collect();

    let mut listing = format!("{head}\n");
    for c in &dirty {
        listing.push_str(&format!("{} {}\n", c.blob, c.path));
    }
    for p in paths.iter().skip(MAX_DIRTY) {
        listing.push_str(&format!("? {p}\n"));
    }
    let id = git_stdin(&root, &["hash-object", "--stdin"], &listing).map(|h| short(h.trim())).unwrap_or_else(|| short(&head));
    Some(Tree { head, id, dirty, truncated })
}

pub fn user() -> String {
    std::env::var("USER").or_else(|_| std::env::var("LOGNAME")).unwrap_or_else(|_| "you".into())
}

/// Who is acting: an explicit name, else the user on a terminal, else an agent.
pub fn actor(explicit: Option<String>) -> String {
    if let Some(a) = explicit.filter(|a| !a.trim().is_empty()) {
        return a;
    }
    if std::io::stderr().is_terminal() {
        user()
    } else if std::env::var_os("CLAUDECODE").is_some() {
        "claude".into()
    } else {
        "agent".into()
    }
}
