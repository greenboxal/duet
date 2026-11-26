//! The per-test shim. nextest launches every test through this (it is set as
//! the Cargo target runner), and it tees the test's stdout and stderr to the
//! broker while leaving nextest's own capture untouched.
//!
//! It then `exec`s the real test, so the test remains the process nextest
//! spawned: exit codes, signals, timeouts and leak detection behave as before.
//! Anything that goes wrong here falls back to running the test unwrapped.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Output frame header: stream (1 = stdout, 2 = stderr), unix micros (u64 LE), length (u32 LE).
/// Must match `proto::FRAME_HDR`; this file stands alone so the shim binary stays tiny.
pub const FRAME_HDR: usize = 13;

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The first line when nextest lists a binary's tests: `proto::Hello::List`, written by hand.
pub fn list_line(run: &str, pkg: &str, bin: &str, ignored: bool) -> String {
    format!(
        "{{\"kind\":\"list\",\"run\":{},\"pkg\":{},\"bin\":{},\"ignored\":{ignored}}}\n",
        json_str(run),
        json_str(pkg),
        json_str(&bin.replace('-', "_"))
    )
}

/// Cargo names test binaries `<name>-<hash>`.
fn binary_name(args: &[OsString]) -> Option<String> {
    let stem = Path::new(&args[0]).file_name()?.to_str()?.to_string();
    Some(match stem.rsplit_once('-') {
        Some((b, h)) if h.len() >= 8 && h.bytes().all(|c| c.is_ascii_hexdigit()) => b.to_string(),
        _ => stem,
    })
}

/// The greeting for `<binary> --list --format terse [--ignored]`, which is how nextest discovers tests.
fn identify_list(args: &[OsString]) -> Option<String> {
    let run = std::env::var("DUET_RUN").ok()?;
    let has = |flag: &str| args.iter().any(|a| a == flag);
    if !has("--list") || !has("terse") {
        return None;
    }
    let pkg = std::env::var("CARGO_PKG_NAME").ok().filter(|p| !p.is_empty())?;
    Some(list_line(&run, &pkg, &binary_name(args)?, has("--ignored")))
}

/// The first line a test process sends the broker: `proto::Hello::Stream`, written by hand.
pub fn hello_line(run: &str, pkg: &str, bin: &str, name: &str, pid: u32) -> String {
    format!(
        "{{\"kind\":\"stream\",\"run\":{},\"test\":{{\"pkg\":{},\"bin\":{},\"name\":{}}},\"pid\":{pid}}}\n",
        json_str(run),
        json_str(pkg),
        json_str(&bin.replace('-', "_")),
        json_str(name)
    )
}

/// `args` is the test binary followed by its arguments.
pub fn main(args: Vec<OsString>) -> ! {
    if args.is_empty() {
        eprintln!("duet shim: no test binary given");
        std::process::exit(127);
    }
    let Some(hello) = identify(&args) else {
        // Not a test run. If nextest is listing this binary's tests, let the broker read along.
        if let Some(listing) = identify_list(&args) {
            hand_over(&listing);
        }
        exec(args, false)
    };
    // Preferred: hand the pipes to the runner process, which copies for every test of the run.
    if hand_over(&hello) {
        exec(args, wants_color());
    }
    // Otherwise a small forwarder process of our own does the copying.
    match announce(&hello) {
        Some(sock) => tee_and_exec(args, sock),
        None => exec(args, false),
    }
}

/// `duet run` decides; the shim only carries it out.
fn wants_color() -> bool {
    std::env::var_os("DUET_FORCE_COLOR").is_some()
}

/// Sends `data` along with open file descriptors over a Unix socket.
unsafe fn send_fds(sock: libc::c_int, data: &[u8], fds: &[libc::c_int]) -> bool {
    let bytes = std::mem::size_of_val(fds);
    let mut control = vec![0u8; libc::CMSG_SPACE(bytes as u32) as usize];
    let mut iov = libc::iovec { iov_base: data.as_ptr() as *mut libc::c_void, iov_len: data.len() };
    let mut msg: libc::msghdr = std::mem::zeroed();
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.len() as _;
    let cmsg = libc::CMSG_FIRSTHDR(&msg);
    (*cmsg).cmsg_level = libc::SOL_SOCKET;
    (*cmsg).cmsg_type = libc::SCM_RIGHTS;
    (*cmsg).cmsg_len = libc::CMSG_LEN(bytes as u32) as _;
    std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(cmsg), bytes);
    libc::sendmsg(sock, &msg, 0) == data.len() as isize
}

/// Gives the runner the read ends of two fresh pipes plus nextest's own stdout
/// and stderr, then points this process's stdout and stderr at the pipes.
/// Nothing is forked: the runner does the copying for all tests of the run.
fn hand_over(hello: &str) -> bool {
    use std::os::fd::AsRawFd;
    let Some(path) = std::env::var_os("DUET_TEE") else { return false };
    let Ok(sock) = UnixStream::connect(path) else { return false };
    // SAFETY: plain descriptor plumbing on descriptors this function creates or owns.
    unsafe {
        let mut out = [0 as libc::c_int; 2];
        let mut err = [0 as libc::c_int; 2];
        if libc::pipe(out.as_mut_ptr()) != 0 {
            return false;
        }
        if libc::pipe(err.as_mut_ptr()) != 0 {
            libc::close(out[0]);
            libc::close(out[1]);
            return false;
        }
        // Everything but the new stdout and stderr is closed when the test is exec'd.
        for fd in out.iter().chain(err.iter()) {
            libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        // Wait for the runner to confirm it holds the descriptors: on macOS they can be
        // lost if this side closes its socket before the other has received them.
        let mut ack = [0u8; 1];
        let mut delivered = send_fds(sock.as_raw_fd(), hello.as_bytes(), &[out[0], err[0], 1, 2])
            && sock.set_read_timeout(Some(Duration::from_secs(2))).is_ok();
        while delivered {
            match std::io::Read::read(&mut &sock, &mut ack) {
                Ok(1) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                _ => delivered = false,
            }
        }
        if !delivered {
            for fd in out.iter().chain(err.iter()) {
                libc::close(*fd);
            }
            return false;
        }
        libc::dup2(out[1], 1);
        libc::dup2(err[1], 2);
    }
    true
}

/// Replaces this process with the test. With `color`, the test is asked to keep its
/// colours: its output goes to a pipe, where most libraries would drop them.
fn exec(args: Vec<OsString>, color: bool) -> ! {
    let mut argv: Vec<OsString> = Vec::new();
    // A runner that was configured before duet took over the variable.
    if let Some(orig) = std::env::var_os("DUET_ORIG_RUNNER") {
        argv.extend(orig.to_string_lossy().split_whitespace().map(OsString::from));
    }
    argv.extend(args);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if color {
        // The test writes into a pipe, where colour-aware code turns its colours off. Tell it the
        // reader is a full-colour terminal: no NO_COLOR, the two "force" conventions, a capable
        // terminal type ("xterm or better") and 24-bit colour. (Mirrors `run::color_env`.)
        cmd.env_remove("NO_COLOR").env_remove("CLICOLOR");
        let value = |name: &str| std::env::var(name).unwrap_or_default();
        for var in ["CLICOLOR_FORCE", "FORCE_COLOR"] {
            if value(var).is_empty() || value(var) == "0" {
                cmd.env(var, "1");
            }
        }
        if matches!(value("TERM").as_str(), "" | "dumb" | "unknown") {
            cmd.env("TERM", "xterm-256color");
        }
        if value("COLORTERM").is_empty() {
            cmd.env("COLORTERM", "truecolor");
        }
    }
    let err = cmd.exec();
    eprintln!("duet shim: cannot run {}: {err}", Path::new(&argv[0]).display());
    std::process::exit(127)
}

/// The name of a test program, from its package and its (normalised) binary name: the same
/// shape nextest prints, `pkg` for the lib target and `pkg::bin` otherwise.
pub fn binary_id(pkg: &str, bin: &str) -> String {
    if pkg.is_empty() {
        bin.to_string()
    } else if bin == pkg.replace('-', "_") {
        pkg.to_string()
    } else {
        format!("{pkg}::{bin}")
    }
}

/// Splits a test name into its module path and the rest: `a::b::it_works` is `a::b` and
/// `it_works`. Only the `::` in the leading run of identifier characters separate modules, so
/// a parameter that contains them, as in `case("a::b")`, stays in one piece.
pub fn split_name(name: &str) -> (&str, &str) {
    let path = name.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':')).map_or(name, |end| &name[..end]);
    match path.rfind("::") {
        Some(at) if at > 0 && at + 2 < name.len() => (&name[..at], &name[at + 2..]),
        _ => ("", name),
    }
}

/// One name of an artifact path. A `/` cannot be part of a file name, and `.` and `..` mean
/// something else, so those are written as `%2F` and `%2E` (and `%` itself as `%25`).
fn path_part(name: &str) -> String {
    match name {
        "." => "%2E".to_string(),
        ".." => "%2E%2E".to_string(),
        _ => name.replace('%', "%25").replace('/', "%2F"),
    }
}

/// Where a test's artifacts go, relative to its run's artifact folder: the test program,
/// then one folder per module of the test's path, then the test's own name. The test
/// `walk::tests::it_works` of program `mycrate::integration` has
/// `mycrate::integration/walk/tests/it_works`. The folders follow the test names, so a
/// file's place says which test it belongs to, whoever wrote it.
pub fn artifact_path(pkg: &str, bin: &str, name: &str) -> PathBuf {
    let mut path = PathBuf::from(path_part(&binary_id(pkg, &bin.replace('-', "_"))));
    let (module, test) = split_name(name);
    path.extend(module.split("::").filter(|m| !m.is_empty()).map(path_part));
    path.push(path_part(test));
    path
}

/// What an earlier attempt of this test left in the folder moves into `try-1`, `try-2`, …,
/// so the folder itself always holds what the last attempt left.
fn set_aside(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let is_earlier = |name: &str| name.strip_prefix("try-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let (earlier, left): (Vec<_>, Vec<_>) = entries.flatten().partition(|e| is_earlier(&e.file_name().to_string_lossy()));
    if left.is_empty() {
        return;
    }
    let aside = dir.join(format!("try-{}", earlier.len() + 1));
    if std::fs::create_dir(&aside).is_ok() {
        for e in left {
            let _ = std::fs::rename(e.path(), aside.join(e.file_name()));
        }
    }
}

/// Makes the folder a test can leave files in and names it in `DUET_ARTIFACTS`. The folder
/// sits inside the run's own directory, so what the test leaves is kept, and deleted, with
/// the run. Without a run to file them under, the test gets no folder.
fn offer_artifacts(pkg: &str, bin: &str, name: &str) {
    let Some(root) = std::env::var_os("DUET_ARTIFACTS_ROOT") else { return };
    let dir = Path::new(&root).join(artifact_path(pkg, bin, name));
    if let Some(parent) = dir.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::create_dir(&dir) {
        Ok(()) => {}
        // The test ran before in this run: this is a retry.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => set_aside(&dir),
        Err(_) => return,
    }
    std::env::set_var("DUET_ARTIFACTS", &dir);
}

/// Works out which test this process is, as the greeting line for the broker.
/// Returns `None` whenever the test should simply run untouched.
fn identify(args: &[OsString]) -> Option<String> {
    let run = std::env::var("DUET_RUN").ok()?;
    let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    // nextest also lists tests through the runner; that output is not test output.
    if strs.iter().any(|a| a == "--list") {
        return None;
    }
    let name = std::env::var("NEXTEST_TEST_NAME").ok().or_else(|| {
        let i = strs.iter().position(|a| a == "--exact")?;
        strs.get(i + 1).cloned()
    })?;
    let bin = binary_name(args)?;
    let pkg = std::env::var("CARGO_PKG_NAME").unwrap_or_default();
    offer_artifacts(&pkg, &bin, &name);

    Some(hello_line(&run, &pkg, &bin, &name, std::process::id()))
}

/// Connects to the broker and announces this test process.
fn announce(hello: &str) -> Option<UnixStream> {
    let stream = UnixStream::connect(std::env::var_os("DUET_SOCK")?).ok()?;
    // A stalled broker must never hold a test up for long.
    stream.set_write_timeout(Some(Duration::from_millis(500))).ok()?;
    (&stream).write_all(hello.as_bytes()).ok()?;
    Some(stream)
}

fn tee_and_exec(args: Vec<OsString>, sock: UnixStream) -> ! {
    // SAFETY: this process is single-threaded here, so fork is sound, and the
    // forwarder only calls async-signal-safe functions plus plain reads/writes.
    let teeing = unsafe {
        let mut out = [0 as libc::c_int; 2];
        let mut err = [0 as libc::c_int; 2];
        if libc::pipe(out.as_mut_ptr()) != 0 {
            exec(args, false);
        }
        if libc::pipe(err.as_mut_ptr()) != 0 {
            exec(args, false);
        }
        for fd in out.iter().chain(err.iter()) {
            libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        let pid = libc::fork();
        if pid < 0 {
            exec(args, false);
        }
        if pid == 0 {
            // Fork twice so the forwarder is not a child the test could wait on.
            let pid2 = libc::fork();
            if pid2 > 0 {
                libc::_exit(0);
            }
            if pid2 < 0 {
                libc::_exit(1);
            }
            libc::close(out[1]);
            libc::close(err[1]);
            // nextest signals the whole process group; the forwarder leaves on EOF instead.
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGPIPE] {
                libc::signal(sig, libc::SIG_IGN);
            }
            forward(out[0], err[0], sock);
            libc::_exit(0);
        }

        let mut status = 0;
        libc::waitpid(pid, &mut status, 0);
        let forwarder_started = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
        if forwarder_started {
            libc::dup2(out[1], 1);
            libc::dup2(err[1], 2);
        }
        forwarder_started
    };
    drop(sock);
    exec(args, teeing && wants_color())
}

fn errno_is_interrupt() -> bool {
    matches!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock)
}

/// Writes everything to `fd`. Returns false once the reader has gone away.
unsafe fn write_fd(fd: libc::c_int, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = libc::write(fd, data.as_ptr() as *const libc::c_void, data.len());
        if n < 0 {
            if errno_is_interrupt() {
                continue;
            }
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

/// Copies both pipes to nextest's original stdout/stderr (this process's fds
/// 1 and 2) and to the broker, until the test and its children close them.
unsafe fn forward(out: libc::c_int, err: libc::c_int, sock: UnixStream) {
    let mut sock = Some(sock);
    // Where each stream goes on nextest's side; see `DUET_STDOUT_TO_STDERR` in run.rs.
    let dest = [if std::env::var_os("DUET_STDOUT_TO_STDERR").is_some() { 2 } else { 1 }, 2];
    let mut dest_ok = [true, true];
    let mut fds = [libc::pollfd { fd: out, events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: err, events: libc::POLLIN, revents: 0 }];
    let mut open = 2;
    let mut buf = vec![0u8; 64 * 1024];
    let mut frame = Vec::with_capacity(FRAME_HDR + buf.len());

    while open > 0 {
        if libc::poll(fds.as_mut_ptr(), 2, -1) < 0 {
            if errno_is_interrupt() {
                continue;
            }
            break;
        }
        for (idx, pfd) in fds.iter_mut().enumerate() {
            if pfd.fd < 0 || pfd.revents == 0 {
                continue;
            }
            let n = libc::read(pfd.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
            if n < 0 && errno_is_interrupt() {
                continue;
            }
            if n <= 0 {
                libc::close(pfd.fd);
                pfd.fd = -1;
                open -= 1;
                continue;
            }
            let data = &buf[..n as usize];
            // nextest first: its view of the test must never depend on the broker.
            if dest_ok[idx] {
                dest_ok[idx] = write_fd(dest[idx], data);
            }
            if let Some(s) = sock.as_mut() {
                let micros = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
                frame.clear();
                frame.push(idx as u8 + 1);
                frame.extend_from_slice(&micros.to_le_bytes());
                frame.extend_from_slice(&(data.len() as u32).to_le_bytes());
                frame.extend_from_slice(data);
                if s.write_all(&frame).is_err() {
                    sock = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_finds_its_folder_empty_and_the_earlier_files_set_aside() {
        let dir = std::env::temp_dir().join(format!("duet-shim-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let names = |d: &Path| {
            let mut names: Vec<String> =
                std::fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            names.sort();
            names
        };

        // Nothing but an empty folder was left: there is nothing to set aside.
        std::fs::remove_dir(dir.join("sub")).unwrap();
        set_aside(&dir);
        assert!(names(&dir).is_empty());

        // The first attempt left a file and a folder.
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("dump.json"), "1").unwrap();
        std::fs::write(dir.join("sub/log.txt"), "first").unwrap();
        set_aside(&dir);
        assert_eq!(names(&dir), ["try-1"]);
        assert_eq!(names(&dir.join("try-1")), ["dump.json", "sub"]);
        assert_eq!(std::fs::read_to_string(dir.join("try-1/sub/log.txt")).unwrap(), "first");

        // The second attempt's files go next to the first's, not on top of them.
        std::fs::write(dir.join("dump.json"), "2").unwrap();
        set_aside(&dir);
        assert_eq!(names(&dir), ["try-1", "try-2"]);
        assert_eq!(std::fs::read_to_string(dir.join("try-2/dump.json")).unwrap(), "2");
        assert_eq!(std::fs::read_to_string(dir.join("try-1/dump.json")).unwrap(), "1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
