//! The CLI side: finds (or starts) the broker and talks to it over HTTP.

use std::io::IsTerminal;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

use crate::paths::{self, BrokerInfo};
use crate::run::{self, RunOpts};

/// The broker is up when its socket accepts a connection.
pub fn alive() -> Option<BrokerInfo> {
    UnixStream::connect(paths::sock()).ok()?;
    paths::read_info()
}

/// Starts the broker in the background if it is not already running.
pub fn ensure_broker() -> Result<BrokerInfo, String> {
    if let Some(info) = alive() {
        return Ok(info);
    }
    let home = paths::home();
    std::fs::create_dir_all(&home).map_err(|e| format!("cannot create {}: {e}", home.display()))?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("broker.log"))
        .map_err(|e| format!("cannot open the broker log: {e}"))?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.args(["broker", "run"]).stdin(Stdio::null()).stderr(log.try_clone().map_err(|e| e.to_string())?).stdout(log);
    // Its own session, so closing this terminal does not take the broker down.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| format!("cannot start the broker: {e}"))?;
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(50));
        if let Some(info) = alive() {
            return Ok(info);
        }
    }
    Err(format!("the broker did not start; see {}", home.join("broker.log").display()))
}

fn decode(r: Result<ureq::Response, ureq::Error>) -> Result<Value, String> {
    match r {
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => {
            let code = resp.status();
            resp.into_json::<Value>().map_err(|_| format!("the broker answered with HTTP {code}"))
        }
        Err(e) => Err(format!("cannot reach the broker: {e}")),
    }
}

pub fn fetch(info: &BrokerInfo, path: &str, params: &[(&str, &str)], timeout_secs: u64) -> Result<Value, String> {
    let mut req = ureq::get(&format!("http://127.0.0.1:{}{path}", info.port))
        .set("Authorization", &format!("Bearer {}", info.token))
        .timeout(Duration::from_secs(timeout_secs));
    for (k, v) in params {
        req = req.query(k, v);
    }
    decode(req.call())
}

pub fn post(info: &BrokerInfo, path: &str, body: Value) -> Result<Value, String> {
    let req = ureq::post(&format!("http://127.0.0.1:{}{path}", info.port))
        .set("Authorization", &format!("Bearer {}", info.token))
        .timeout(Duration::from_secs(30));
    decode(req.send_json(body))
}

/// What every command needs: who is asking, about which run, in which format.
pub struct Ctx {
    pub actor: String,
    pub json: bool,
    pub run: Option<String>,
    /// Keep ANSI escapes in output that is read back.
    pub ansi: bool,
    /// Ask tests to emit colour when starting a run.
    pub color: Option<bool>,
}

impl Ctx {
    /// An explicit `--run` wins; otherwise the newest run of this workspace.
    fn scope(&self) -> (&'static str, String) {
        match &self.run {
            Some(r) => ("run", r.clone()),
            None => ("ws", paths::workspace(&std::env::current_dir().unwrap_or_default())),
        }
    }

    fn finish(&self, r: Result<Value, String>) -> i32 {
        match r {
            Ok(v) => {
                let ok = v["ok"].as_bool().unwrap_or(false);
                let text = v["text"].as_str().unwrap_or("");
                if self.json {
                    let out = if ok { v["data"].clone() } else { json!({"error": text}) };
                    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                } else if ok {
                    if !text.is_empty() {
                        println!("{text}");
                    }
                } else {
                    eprintln!("duet: {text}");
                }
                if ok {
                    0
                } else {
                    1
                }
            }
            Err(e) => {
                eprintln!("duet: {e}");
                1
            }
        }
    }

    /// A read. `extra` adds to the scope and actor that go with every request.
    pub fn query(&self, path: &str, extra: &[(&str, String)], timeout_secs: u64) -> i32 {
        let r = ensure_broker().and_then(|info| {
            let (k, v) = self.scope();
            let mut params: Vec<(&str, &str)> = vec![(k, v.as_str()), ("actor", self.actor.as_str())];
            if self.ansi {
                params.push(("ansi", "true"));
            }
            params.extend(extra.iter().map(|(k, v)| (*k, v.as_str())));
            fetch(&info, path, &params, timeout_secs)
        });
        self.finish(r)
    }

    /// A change. `extra` is merged into the JSON body.
    pub fn action(&self, path: &str, extra: Value) -> i32 {
        let r = ensure_broker().and_then(|info| {
            let (k, v) = self.scope();
            let mut body = json!({ k: v, "actor": self.actor });
            if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
                b.extend(e.clone());
            }
            post(&info, path, body)
        });
        self.finish(r)
    }

    /// Runs a past run again from this shell, so it gets this shell's environment.
    pub fn rerun(&self, failed: bool, detach: bool) -> i32 {
        let plan = ensure_broker().and_then(|info| {
            let (k, v) = self.scope();
            fetch(&info, "/api/agent/rerun-args", &[(k, v.as_str()), ("failed", if failed { "true" } else { "false" })], 30)
        });
        let v = match plan {
            Ok(v) if v["ok"].as_bool() == Some(true) => v,
            other => return self.finish(other),
        };
        let data = &v["data"];
        let args: Vec<String> = data["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(str::to_string)).collect();
        if let Some(cwd) = data["cwd"].as_str() {
            if let Err(e) = std::env::set_current_dir(cwd) {
                eprintln!("duet: cannot enter {cwd}: {e}");
                return 1;
            }
        }
        run::run(RunOpts {
            args,
            detach,
            no_stream: false,
            actor: self.actor.clone(),
            parent: data["run"].as_str().map(str::to_string),
            json: self.json,
            color: self.color,
        })
    }

    pub fn open(&self) -> i32 {
        let info = match ensure_broker() {
            Ok(i) => i,
            Err(e) => {
                eprintln!("duet: {e}");
                return 1;
            }
        };
        let url = info.url(self.run.as_deref().unwrap_or(""));
        println!("{url}");
        if std::io::stdout().is_terminal() {
            let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
            let _ = Command::new(opener).arg(&url).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        }
        0
    }
}

fn stop() -> Result<bool, String> {
    let Some(info) = alive() else { return Ok(false) };
    // The broker may exit before its answer arrives; what counts is that it goes away.
    let asked = post(&info, "/api/shutdown", json!({}));
    for _ in 0..60 {
        if alive().is_none() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(asked.err().unwrap_or_else(|| format!("the broker (pid {}) did not stop", info.pid)))
}

pub fn broker(action: &str) -> i32 {
    let report = |r: Result<String, String>| match r {
        Ok(msg) => {
            println!("{msg}");
            0
        }
        Err(e) => {
            eprintln!("duet: {e}");
            1
        }
    };
    let describe = |i: BrokerInfo| format!("broker {} running (pid {}) · {}", i.version, i.pid, i.url(""));
    match action {
        "run" => crate::broker::main(),
        "start" => report(ensure_broker().map(describe)),
        "stop" => report(stop().map(|was| if was { "broker stopped".into() } else { "no broker was running".to_string() })),
        "restart" => report(stop().and_then(|_| ensure_broker()).map(describe)),
        _ => report(Ok(alive().map(describe).unwrap_or_else(|| "no broker running (it starts with the first `duet run`)".into()))),
    }
}
