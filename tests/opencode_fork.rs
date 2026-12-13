//! `hopback fork` on an OpenCode 2 session. OpenCode 2 cannot fork as its TUI
//! starts, so hopback asks it for the fork (`opencode api session.fork`) and
//! then resumes the new session. A stand-in `opencode` on PATH records how it
//! was called.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::{json, Value};

const FORK_REQUEST: &str = "api session.fork --param sessionID=ses_1 --data {}";

struct Sandbox {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    cache: PathBuf,
    bin: PathBuf,
    calls: PathBuf,
}

/// One OpenCode 2 session, `ses_1`, and an `opencode` that answers a fork
/// request with `reply` and exits with `status`.
fn sandbox(reply: &str, status: i32) -> Sandbox {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cache = tmp.path().join("cache");
    let bin = tmp.path().join("bin");
    let calls = tmp.path().join("calls");
    let data = home.join(".local/share/opencode");
    for dir in [&cache, &bin, &data] {
        fs::create_dir_all(dir).unwrap();
    }

    let conn = Connection::open(data.join("opencode.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT,
                                  title TEXT, time_created INTEGER, time_updated INTEGER);
         CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
                                       seq INTEGER, data TEXT);
         INSERT INTO session_v2 VALUES ('ses_1', NULL, '/work/shop', 'Cart drawer keys',
                                        1776554457825, 1776554457825);
         INSERT INTO session_message VALUES ('m1', 'ses_1', 'user', 1,
                                             '{\"text\":\"make the drawer usable with keys\"}');",
    )
    .unwrap();

    let reply_file = tmp.path().join("reply");
    fs::write(&reply_file, reply).unwrap();
    let script = format!(
        "#!/bin/sh\necho \"$*\" >> '{calls}'\nif [ \"$1\" = api ]; then cat '{reply}'; exit {status}; fi\n",
        calls = calls.display(),
        reply = reply_file.display(),
    );
    let program = bin.join("opencode");
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();

    Sandbox {
        _tmp: tmp,
        home,
        cache,
        bin,
        calls,
    }
}

fn forking_sandbox() -> Sandbox {
    sandbox(
        r#"{"data":{"id":"ses_2","fork":{"sessionID":"ses_1"},"title":"Cart drawer keys (fork #1)","time":{"created":1776554460000},"location":{"directory":"/work/shop"}}}"#,
        0,
    )
}

impl Sandbox {
    fn run(&self, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(env!("CARGO_BIN_EXE_hopback"))
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CACHE_HOME", &self.cache)
            .env_remove("XDG_CONFIG_HOME")
            .env("PATH", path)
            .output()
            .expect("spawn hopback")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "hopback {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(args)).expect("stdout is one JSON value")
    }

    /// The arguments of every `opencode` call so far, one call per entry.
    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }
}

#[test]
fn fork_asks_opencode_for_the_fork_and_resumes_it() {
    let sb = forking_sandbox();
    sb.ok(&["fork", "opencode:ses_1"]);
    assert_eq!(
        sb.calls(),
        [FORK_REQUEST, "/work/shop --session ses_2"],
        "the fork request, then the TUI on the new session"
    );
}

#[test]
fn fork_json_creates_the_fork_and_describes_it() {
    let sb = forking_sandbox();
    let v = sb.json(&["fork", "--json", "opencode:ses_1"]);

    assert_eq!(v["mode"], "native");
    assert_eq!(v["dry_run"], false);
    assert_eq!(v["created"], true);
    let resume = json!(["opencode", "/work/shop", "--session", "ses_2"]);
    assert_eq!(v["launch_command"], resume);
    let s = &v["session"];
    assert_eq!(s["id"], "ses_2");
    assert_eq!(s["agent"], "opencode");
    assert_eq!(s["title"], "Cart drawer keys (fork #1)");
    assert_eq!(s["directory"], "/work/shop");
    assert_eq!(
        s["forked_from"],
        json!({"agent": "opencode", "id": "ses_1"})
    );
    assert_eq!(s["resume_command"], resume);
    assert_eq!(sb.calls(), [FORK_REQUEST], "nothing is launched");

    // The fork is listed with its parent before OpenCode's database is read again.
    let list = sb.json(&["--json", "--all", "--no-refresh"]);
    let listed = list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "ses_2")
        .expect("the fork is in the index");
    assert_eq!(
        listed["forked_from"],
        json!({"agent": "opencode", "id": "ses_1"})
    );
}

#[test]
fn a_dry_run_asks_for_nothing() {
    let sb = forking_sandbox();
    let v = sb.json(&["fork", "--json", "--dry-run", "opencode:ses_1"]);
    assert_eq!(v["mode"], "native");
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["created"], false);
    assert!(v["session"].is_null());
    assert_eq!(v["launch_command"], json!([]));

    assert_eq!(
        sb.ok(&["fork", "--dry-run", "opencode:ses_1"]),
        "Would create a native fork with: opencode api session.fork --param sessionID=ses_1 --data '{}'\n"
    );
    assert!(sb.calls().is_empty(), "opencode is not run");
}

#[test]
fn no_launch_creates_the_fork_and_prints_how_to_open_it() {
    let sb = forking_sandbox();
    assert_eq!(
        sb.ok(&["fork", "--no-launch", "opencode:ses_1"]),
        "Created native fork: opencode:ses_1 -> opencode:ses_2\n\
         Resume: opencode /work/shop --session ses_2\n"
    );
    assert_eq!(sb.calls(), [FORK_REQUEST]);
}

#[test]
fn a_refused_fork_is_an_error_with_opencodes_reason() {
    let sb = sandbox(
        "{\"_tag\":\"SessionNotFoundError\",\"message\":\"Session not found: ses_1\"}\nHTTP 404 Not Found\n",
        1,
    );
    for args in [
        &["fork", "opencode:ses_1"][..],
        &["fork", "--json", "opencode:ses_1"][..],
    ] {
        let out = sb.run(args);
        assert_eq!(out.status.code(), Some(1), "hopback {args:?} should fail");
        assert!(out.stdout.is_empty(), "nothing on stdout for {args:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("OpenCode did not fork ses_1: Session not found: ses_1"),
            "{err}"
        );
    }
    assert_eq!(
        sb.calls(),
        [FORK_REQUEST, FORK_REQUEST],
        "no session is opened after a refused fork"
    );
}
