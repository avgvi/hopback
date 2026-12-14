//! Which session a native fork's `↳` mark lands on. `hopback fork` runs with
//! a PATH that holds only stand-in agents, so nothing real is ever started.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use hopback::output::rfc3339_utc;
use serde_json::{json, Value};

struct Sandbox {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    cache: PathBuf,
    bin: PathBuf,
    calls: PathBuf,
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn claude_session(home: &Path, id: &str, ts: &str, prompt: &str) {
    write(
        &home.join(format!(".claude/projects/-work-app/{id}.jsonl")),
        &format!(
            "{{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"timestamp\":\"{ts}\",\"sessionId\":\"{id}\",\"cwd\":\"/work/app\",\"message\":{{\"role\":\"user\",\"content\":\"{prompt}\"}}}}\n\
             {{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"timestamp\":\"{ts}\",\"sessionId\":\"{id}\",\"cwd\":\"/work/app\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude\",\"content\":[{{\"type\":\"text\",\"text\":\"On it.\"}}]}}}}\n"
        ),
    );
}

fn codex_session(home: &Path, id: &str, ts: &str, prompt: &str) {
    write(
        &home.join(format!(
            ".codex/sessions/2026/06/01/rollout-2026-06-01T10-00-00-{id}.jsonl"
        )),
        &format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"timestamp\":\"{ts}\",\"cwd\":\"/work/api\",\"source\":\"cli\"}}}}\n\
             {{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"{prompt}\"}}]}}}}\n\
             {{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"Done.\"}}]}}}}\n"
        ),
    );
}

/// A Pi session in `/work/app`. `parent` is the file a fork was made from.
fn pi_session(home: &Path, id: &str, ts: &str, parent: Option<&Path>) -> PathBuf {
    let path = home.join(format!(
        ".pi/agent/sessions/--work-app--/{}_{id}.jsonl",
        ts.replace(':', "-")
    ));
    let parent = parent
        .map(|p| format!(",\"parentSession\":\"{}\"", p.display()))
        .unwrap_or_default();
    write(
        &path,
        &format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"timestamp\":\"{ts}\",\"cwd\":\"/work/app\"{parent}}}\n\
             {{\"type\":\"message\",\"id\":\"u1\",\"parentId\":null,\"timestamp\":\"{ts}\",\"message\":{{\"role\":\"user\",\"content\":\"tidy the changelog\"}}}}\n"
        ),
    );
    path
}

/// A time `secs` from now, as the agents write it.
fn from_now(secs: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    rfc3339_utc(now + secs)
}

/// One Claude Code session `c1` and one Codex session `x2`, both old.
fn sandbox() -> Sandbox {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cache = tmp.path().join("cache");
    let bin = tmp.path().join("bin");
    for dir in [&cache, &bin] {
        fs::create_dir_all(dir).unwrap();
    }
    claude_session(
        &home,
        "c1",
        "2026-06-01T10:00:00Z",
        "fix the login redirect",
    );
    codex_session(
        &home,
        "x2",
        "2026-06-02T10:00:00Z",
        "refactor the api client",
    );
    Sandbox {
        calls: tmp.path().join("calls"),
        _tmp: tmp,
        home,
        cache,
        bin,
    }
}

impl Sandbox {
    /// Puts a stand-in for `agent` on PATH that records its arguments.
    fn install(&self, agent: &str) {
        let program = self.bin.join(agent);
        fs::write(
            &program,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\n", self.calls.display()),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_hopback"))
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CACHE_HOME", &self.cache)
            .env_remove("XDG_CONFIG_HOME")
            .env("PATH", &self.bin)
            .output()
            .expect("spawn hopback")
    }

    fn calls(&self) -> String {
        fs::read_to_string(&self.calls).unwrap_or_default()
    }

    /// `forked_from` of a listed session, `Null` when it is not a fork.
    fn forked_from(&self, agent: &str, id: &str) -> Value {
        let out = self.run(&["--json", "--all"]);
        assert!(out.status.success());
        let list: Value = serde_json::from_slice(&out.stdout).unwrap();
        list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["agent"] == agent && s["id"] == id)
            .unwrap_or_else(|| panic!("{agent}:{id} not listed"))["forked_from"]
            .clone()
    }
}

#[test]
fn a_fork_that_cannot_start_marks_nothing() {
    let sb = sandbox();
    let out = sb.run(&["fork", "codex:x2"]);
    assert!(!out.status.success(), "there is no codex to start");

    codex_session(&sb.home, "x9", &from_now(2), "an unrelated new session");
    assert_eq!(sb.forked_from("codex", "x9"), Value::Null);
}

#[test]
fn a_codex_fork_is_the_first_session_after_its_launch() {
    let sb = sandbox();
    sb.install("codex");
    assert!(sb.run(&["fork", "codex:x2"]).status.success());
    assert_eq!(sb.calls(), "fork x2\n");

    codex_session(&sb.home, "x9", &from_now(2), "carry on from the fork");
    assert_eq!(
        sb.forked_from("codex", "x9"),
        json!({"agent": "codex", "id": "x2"})
    );
}

#[test]
fn a_claude_fork_gets_its_id_from_hopback_and_only_that_session_is_marked() {
    let sb = sandbox();
    sb.install("claude");
    assert!(sb.run(&["fork", "claude:c1"]).status.success());

    let calls = sb.calls();
    let args: Vec<&str> = calls.split_whitespace().collect();
    assert_eq!(
        args[..4],
        ["--resume", "c1", "--fork-session", "--session-id"]
    );
    let fork_id = args[4];
    assert_eq!(fork_id.len(), 36, "a fresh uuid: {fork_id}");

    // The fork keeps the first prompt's old time; a new session is started too.
    claude_session(
        &sb.home,
        fork_id,
        "2026-06-01T10:00:00Z",
        "fix the login redirect",
    );
    claude_session(&sb.home, "c7", &from_now(2), "an unrelated new session");

    assert_eq!(
        sb.forked_from("claude", fork_id),
        json!({"agent": "claude", "id": "c1"})
    );
    assert_eq!(sb.forked_from("claude", "c7"), Value::Null);
}

#[test]
fn a_fork_made_in_pi_is_marked_from_its_own_header() {
    let sb = sandbox();
    let parent = pi_session(&sb.home, "p1", "2026-06-01T10:00:00.000Z", None);
    pi_session(&sb.home, "p2", "2026-06-03T10:00:00.000Z", Some(&parent));
    pi_session(&sb.home, "p3", "2026-06-04T10:00:00.000Z", None);

    assert_eq!(sb.forked_from("pi", "p1"), Value::Null);
    assert_eq!(
        sb.forked_from("pi", "p2"),
        json!({"agent": "pi", "id": "p1"})
    );
    assert_eq!(sb.forked_from("pi", "p3"), Value::Null);
}

#[test]
fn a_pi_fork_started_by_hopback_is_marked_once_and_exactly() {
    let sb = sandbox();
    sb.install("pi");
    let parent = pi_session(&sb.home, "p1", "2026-06-01T10:00:00.000Z", None);

    let out = sb.run(&["fork", "--json", "--dry-run", "pi:p1"]);
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["mode"], "native");
    assert_eq!(plan["launch_command"], json!(["pi", "--fork", "p1"]));
    assert!(plan["session"].is_null(), "Pi picks the new id itself");

    assert!(sb.run(&["fork", "pi:p1"]).status.success());
    assert_eq!(sb.calls(), "--fork p1\n");

    // Pi writes the fork with its parent; another session starts just before.
    pi_session(&sb.home, "p8", &from_now(1), None);
    pi_session(&sb.home, "p9", &from_now(2), Some(&parent));
    assert_eq!(
        sb.forked_from("pi", "p9"),
        json!({"agent": "pi", "id": "p1"})
    );
    assert_eq!(
        sb.forked_from("pi", "p8"),
        Value::Null,
        "the launch is settled by the fork's header, not by the first new session"
    );
}
