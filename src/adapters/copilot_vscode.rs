use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use super::{mtime_nanos, nanos_to_secs, Adapter};
use crate::config::AgentId;
use crate::model::{join_content, truncate_title, Session, ASSISTANT_PREFIX, USER_PREFIX};

const TITLE_MAX: usize = 100;

pub struct CopilotVscodeAdapter {
    workspace_storage: PathBuf,

    empty_window_dir: PathBuf,
}

impl CopilotVscodeAdapter {
    pub fn new() -> CopilotVscodeAdapter {
        let base = vscode_user_dir();
        CopilotVscodeAdapter {
            workspace_storage: base.join("workspaceStorage"),
            empty_window_dir: base.join("globalStorage").join("emptyWindowChatSessions"),
        }
    }

    pub fn with_paths(
        workspace_storage: PathBuf,
        empty_window_dir: PathBuf,
    ) -> CopilotVscodeAdapter {
        CopilotVscodeAdapter {
            workspace_storage,
            empty_window_dir,
        }
    }

    fn session_files(&self) -> Vec<(PathBuf, String)> {
        let mut out = Vec::new();

        if let Ok(hashes) = std::fs::read_dir(&self.workspace_storage) {
            for h in hashes.flatten() {
                let hash_dir = h.path();
                if !hash_dir.is_dir() {
                    continue;
                }
                let chat_dir = hash_dir.join("chatSessions");
                if !chat_dir.is_dir() {
                    continue;
                }
                let dir = workspace_dir(&hash_dir.join("workspace.json"));
                if let Ok(files) = std::fs::read_dir(&chat_dir) {
                    for f in files.flatten() {
                        let p = f.path();
                        if is_session_file(&p) {
                            out.push((p, dir.clone()));
                        }
                    }
                }
            }
        }

        if let Ok(files) = std::fs::read_dir(&self.empty_window_dir) {
            for f in files.flatten() {
                let p = f.path();
                if is_session_file(&p) {
                    out.push((p, String::new()));
                }
            }
        }

        out
    }
}

impl Default for CopilotVscodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

/// VS Code's user folder: under Application Support on macOS, and under the
/// config folder (`$XDG_CONFIG_HOME` or `~/.config`) elsewhere.
pub fn vscode_user_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    user_dir_for(cfg!(target_os = "macos"), &home, xdg.as_deref())
}

fn user_dir_for(macos: bool, home: &str, xdg_config_home: Option<&str>) -> PathBuf {
    let base = if macos {
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
    } else {
        match xdg_config_home.filter(|dir| !dir.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(home).join(".config"),
        }
    };
    base.join("Code").join("User")
}

/// A chat session is one `.json` document, or in newer VS Code versions a
/// `.jsonl` log of changes to that document.
fn is_session_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|x| x.to_str()),
        Some("json" | "jsonl")
    )
}

fn is_log(path: &Path) -> bool {
    path.extension().and_then(|x| x.to_str()) == Some("jsonl")
}

/// Rebuilds the session document from a `.jsonl` log. Each line is one
/// entry: `kind` 0 holds the whole document in `v`; 1 sets the value at the
/// path `k`; 2 appends the items of `v` to the array at `k`, first cutting
/// it to `i` items when `i` is given; 3 removes the value at `k`. A line
/// that is not JSON is skipped: the last one may be half written.
fn replay_log(bytes: &[u8]) -> Option<Value> {
    let mut state: Option<Value> = None;
    for line in bytes.split(|&b| b == b'\n') {
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(mut entry) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let kind = entry.get("kind").and_then(Value::as_u64);
        let value = entry.get_mut("v").map(Value::take);
        if kind == Some(0) {
            state = value;
            continue;
        }
        let (Some(doc), Some(path)) = (state.as_mut(), entry.get("k").and_then(Value::as_array))
        else {
            continue;
        };
        let Some((last, parents)) = path.split_last() else {
            continue;
        };
        let Some(parent) = parents.iter().try_fold(doc, child_mut) else {
            continue;
        };
        match kind {
            Some(1) => set_child(parent, last, value),
            Some(3) => set_child(parent, last, None),
            Some(2) => {
                let keep = entry.get("i").and_then(Value::as_u64);
                push_to_child(parent, last, value, keep);
            }
            _ => {}
        }
    }
    state
}

/// The value one step down a path: by key in an object, by index in an array.
fn child_mut<'a>(value: &'a mut Value, step: &Value) -> Option<&'a mut Value> {
    match (value, step) {
        (Value::Object(map), Value::String(key)) => map.get_mut(key),
        (Value::Array(items), Value::Number(index)) => {
            items.get_mut(usize::try_from(index.as_u64()?).ok()?)
        }
        _ => None,
    }
}

fn set_child(parent: &mut Value, step: &Value, value: Option<Value>) {
    match (parent, step) {
        (Value::Object(map), Value::String(key)) => match value {
            Some(value) => {
                map.insert(key.clone(), value);
            }
            None => {
                map.remove(key);
            }
        },
        (Value::Array(items), Value::Number(index)) => {
            let Some(index) = index.as_u64().and_then(|i| usize::try_from(i).ok()) else {
                return;
            };
            let value = value.unwrap_or(Value::Null);
            if index < items.len() {
                items[index] = value;
            } else if index == items.len() {
                items.push(value);
            }
        }
        _ => {}
    }
}

fn push_to_child(parent: &mut Value, step: &Value, values: Option<Value>, keep: Option<u64>) {
    let slot = match (parent, step) {
        (Value::Object(map), Value::String(key)) => map
            .entry(key.clone())
            .or_insert_with(|| Value::Array(Vec::new())),
        (parent @ Value::Array(_), step @ Value::Number(_)) => match child_mut(parent, step) {
            Some(slot) => slot,
            None => return,
        },
        _ => return,
    };
    let Value::Array(items) = slot else {
        return;
    };
    if let Some(keep) = keep.and_then(|n| usize::try_from(n).ok()) {
        items.truncate(keep);
    }
    if let Some(Value::Array(values)) = values {
        items.extend(values);
    }
}

fn workspace_dir(workspace_json: &Path) -> String {
    let Ok(bytes) = std::fs::read(workspace_json) else {
        return String::new();
    };
    let Ok(json) = serde_json::from_slice::<Value>(&bytes) else {
        return String::new();
    };
    let Some(folder) = json.get("folder").and_then(|v| v.as_str()) else {
        return String::new();
    };
    decode_file_uri(folder)
}

fn decode_file_uri(uri: &str) -> String {
    let Some(rest) = uri.strip_prefix("file://") else {
        return String::new();
    };

    let path = match rest.find('/') {
        Some(i) => &rest[i..],
        None => rest,
    };
    let decoded = percent_decode(path);

    if decoded.len() >= 3
        && decoded.as_bytes()[0] == b'/'
        && decoded.as_bytes()[2] == b':'
        && decoded.as_bytes()[1].is_ascii_alphabetic()
    {
        decoded[1..].to_string()
    } else {
        decoded
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_session(
    bytes: &[u8],
    id_fallback: &str,
    directory: &str,
    mtime_ns: i64,
) -> Option<Session> {
    let json: Value = serde_json::from_slice(bytes).ok()?;
    session_from_document(&json, id_fallback, directory, mtime_ns)
}

/// A session from a `.jsonl` log of changes.
pub fn parse_session_log(
    bytes: &[u8],
    id_fallback: &str,
    directory: &str,
    mtime_ns: i64,
) -> Option<Session> {
    session_from_document(&replay_log(bytes)?, id_fallback, directory, mtime_ns)
}

fn session_from_document(
    json: &Value,
    id_fallback: &str,
    directory: &str,
    mtime_ns: i64,
) -> Option<Session> {
    let session_id = json
        .get("sessionId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(id_fallback)
        .to_string();

    let requests = json.get("requests").and_then(|v| v.as_array());
    let requests = match requests {
        Some(r) if !r.is_empty() => r,
        _ => return None,
    };

    let mut messages: Vec<String> = Vec::new();
    let mut first_user = String::new();
    let mut turn_count: u32 = 0;

    for req in requests {
        if let Some(text) = req
            .get("message")
            .and_then(|m| m.get("text"))
            .and_then(|v| v.as_str())
        {
            if !text.is_empty() {
                messages.push(format!("{USER_PREFIX}{text}"));
                turn_count += 1;
                if first_user.is_empty() {
                    first_user = text.to_string();
                }
            }
        }

        if let Some(resp) = req.get("response").and_then(|v| v.as_array()) {
            let mut chunks = Vec::new();
            for part in resp {
                if let Some(v) = part.get("value").and_then(|v| v.as_str()) {
                    if !v.is_empty() {
                        chunks.push(v);
                    }
                }
            }
            if !chunks.is_empty() {
                messages.push(format!("{ASSISTANT_PREFIX}{}", chunks.join("")));
                turn_count += 1;
            }
        }
    }

    if messages.is_empty() {
        return None;
    }

    let custom = json
        .get("customTitle")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let title_source = custom.unwrap_or(&first_user);

    let timestamp = json
        .get("lastMessageDate")
        .and_then(|v| v.as_i64())
        .filter(|&v| v > 0)
        // The log format has no date for the whole chat, only one a request.
        .or_else(|| {
            requests
                .iter()
                .filter_map(|req| req.get("timestamp").and_then(|v| v.as_i64()))
                .filter(|&v| v > 0)
                .max()
        })
        .or_else(|| {
            json.get("creationDate")
                .and_then(|v| v.as_i64())
                .filter(|&v| v > 0)
        })
        .map(|ms| ms / 1000)
        .unwrap_or_else(|| nanos_to_secs(mtime_ns));

    Some(Session {
        id: session_id,
        agent: AgentId::CopilotVscode,
        title: truncate_title(title_source, TITLE_MAX, true),
        directory: directory.to_string(),
        timestamp,
        content: join_content(&messages),
        message_count: turn_count,
        mtime: mtime_ns,
        yolo: false,
        source_path: None,
        created: None,
    })
}

impl Adapter for CopilotVscodeAdapter {
    fn id(&self) -> AgentId {
        AgentId::CopilotVscode
    }

    fn is_available(&self) -> bool {
        self.workspace_storage.is_dir() || self.empty_window_dir.is_dir()
    }

    fn scan(&self) -> Result<HashMap<String, (PathBuf, i64)>> {
        let mut out = HashMap::new();
        for (path, _dir) in self.session_files() {
            let Ok(mtime) = mtime_nanos(&path) else {
                continue;
            };
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if id.is_empty() {
                continue;
            }
            // A chat that VS Code moved to the log format can still have its
            // old `.json` file beside it: the file written last is current.
            match out.get(&id) {
                Some((_, known)) if *known >= mtime => {}
                _ => {
                    out.insert(id, (path, mtime));
                }
            }
        }
        Ok(out)
    }

    fn parse(&self, path: &Path) -> Result<Option<Session>> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };
        let mtime = mtime_nanos(path).unwrap_or(0);
        let id_fallback = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");

        let directory = path
            .parent()
            .and_then(|chat| chat.parent())
            .map(|hash| workspace_dir(&hash.join("workspace.json")))
            .unwrap_or_default();
        let mut session = if is_log(path) {
            parse_session_log(&bytes, id_fallback, &directory, mtime)
        } else {
            parse_session(&bytes, id_fallback, &directory, mtime)
        };
        if let Some(s) = &mut session {
            s.source_path = Some(path.to_string_lossy().to_string());
        }
        Ok(session)
    }

    fn resume_command(&self, session: &Session, _yolo: bool) -> Vec<String> {
        if session.directory.is_empty() {
            vec!["code".to_string()]
        } else {
            vec!["code".to_string(), session.directory.clone()]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = r#"{
        "version": 3,
        "sessionId": "vsc-1",
        "creationDate": 1700000000000,
        "lastMessageDate": 1700000500000,
        "requests": [
            {"message": {"text": "fix the build error"},
             "response": [{"value": "Looking at "}, {"value": "the logs now."}]},
            {"message": {"text": "thanks"}, "response": []}
        ]
    }"#;

    #[test]
    fn parses_requests_into_turns() {
        let s = parse_session(SESSION.as_bytes(), "fallback", "/work/app", 9_000_000_000).unwrap();
        assert_eq!(s.id, "vsc-1");
        assert_eq!(s.agent, AgentId::CopilotVscode);
        assert_eq!(s.directory, "/work/app");
        assert_eq!(s.title, "fix the build error");

        assert_eq!(s.message_count, 3);
        assert!(s.content.contains("» fix the build error"));
        assert!(s.content.contains("  Looking at the logs now."));
        assert!(s.content.contains("» thanks"));
        assert_eq!(s.timestamp, 1_700_000_500);
        assert!(!s.yolo);
    }

    #[test]
    fn custom_title_wins() {
        let f = r#"{"sessionId":"x","customTitle":"My Chat","creationDate":1700000000000,
                    "requests":[{"message":{"text":"hello there friend"}}]}"#;
        let s = parse_session(f.as_bytes(), "fb", "", 0).unwrap();
        assert_eq!(s.title, "My Chat");
    }

    #[test]
    fn empty_requests_returns_none() {
        let f = r#"{"sessionId":"x","requests":[]}"#;
        assert!(parse_session(f.as_bytes(), "fb", "", 0).is_none());
    }

    #[test]
    fn timestamp_falls_back_to_creation_then_mtime() {
        let f = r#"{"sessionId":"x","creationDate":1700000000000,
                    "requests":[{"message":{"text":"a question here"}}]}"#;
        assert_eq!(
            parse_session(f.as_bytes(), "fb", "", 0).unwrap().timestamp,
            1_700_000_000
        );

        let g = r#"{"sessionId":"x","requests":[{"message":{"text":"a question here"}}]}"#;
        assert_eq!(
            parse_session(g.as_bytes(), "fb", "", 7_000_000_000)
                .unwrap()
                .timestamp,
            7
        );
    }

    /// A chat as newer VS Code versions write it: the empty document, then
    /// one entry a change.
    const LOG: &str = r#"{"kind":0,"v":{"version":3,"creationDate":1700000000000,"sessionId":"vsc-log","requests":[],"inputState":{}}}
{"kind":1,"k":["inputState","selectedModel"],"v":{"id":"m"}}
{"kind":2,"k":["requests"],"v":[{"requestId":"r1","timestamp":1700000100000,"message":{"text":"fix the build error"},"response":[]}]}
{"kind":2,"k":["requests",0,"response"],"v":[{"value":"Looking at "},{"value":"a draft"}]}
{"kind":2,"k":["requests",0,"response"],"v":[{"value":"the logs now."}],"i":1}
{"kind":1,"k":["customTitle"],"v":"Build error"}
{"kind":2,"k":["requests"],"v":[{"requestId":"r2","timestamp":1700000500000,"message":{"text":"thanks"},"response":[{"value":"Welcome."}]}]}
{"kind":1,"k":["requests",1,"message","text"],"v":"thank you"}
{"kind":3,"k":["requests",1,"response"]}
"#;

    #[test]
    fn a_jsonl_log_is_replayed_into_the_same_session() {
        let s = parse_session_log(LOG.as_bytes(), "fallback", "/work/app", 9_000_000_000).unwrap();
        assert_eq!(s.id, "vsc-log");
        assert_eq!(s.title, "Build error");
        assert_eq!(s.directory, "/work/app");
        assert_eq!(s.message_count, 3);
        assert!(s.content.contains("» fix the build error"));
        assert!(
            s.content.contains("  Looking at the logs now."),
            "an entry with `i` cuts the array before it appends: {}",
            s.content
        );
        assert!(s.content.contains("» thank you"));
        assert!(!s.content.contains("Welcome."), "the response was removed");
        assert_eq!(s.timestamp, 1_700_000_500, "the last request's time");
    }

    #[test]
    fn a_log_with_no_requests_or_a_broken_start_gives_no_session() {
        let empty = r#"{"kind":0,"v":{"sessionId":"x","requests":[]}}"#;
        assert!(parse_session_log(empty.as_bytes(), "fb", "", 0).is_none());
        let headless = r#"{"kind":2,"k":["requests"],"v":[{"message":{"text":"hello there"}}]}"#;
        assert!(parse_session_log(headless.as_bytes(), "fb", "", 0).is_none());
        assert!(parse_session_log(b"", "fb", "", 0).is_none());
    }

    #[test]
    fn a_half_written_last_line_and_odd_entries_are_skipped() {
        let log = r#"{"kind":0,"v":{"sessionId":"x","requests":[{"message":{"text":"a question here"}}]}}
{"kind":1,"k":[],"v":{"sessionId":"other"}}
{"kind":1,"k":["missing","deep","path"],"v":1}
{"kind":2,"k":["requests",7,"response"],"v":[{"value":"lost"}]}
{"kind":9,"k":["requests"]}
{"kind":2,"k":["requests"],"v":[{"message":{"text":"second ques"#;
        let s = parse_session_log(log.as_bytes(), "fb", "", 0).unwrap();
        assert_eq!(s.id, "x");
        assert_eq!(s.message_count, 1);
    }

    #[test]
    fn both_file_formats_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let chats = dir.path().join("ws").join("abc").join("chatSessions");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(
            dir.path().join("ws").join("abc").join("workspace.json"),
            r#"{"folder":"file:///work/app"}"#,
        )
        .unwrap();
        std::fs::write(chats.join("old.json"), SESSION).unwrap();
        std::fs::write(chats.join("new.jsonl"), LOG).unwrap();
        std::fs::write(chats.join("notes.txt"), "not a chat").unwrap();

        let a = CopilotVscodeAdapter::with_paths(dir.path().join("ws"), dir.path().join("none"));
        let found = a.scan().unwrap();
        assert_eq!(found.len(), 2);
        let log = a.parse(&found["new"].0).unwrap().unwrap();
        assert_eq!(log.id, "vsc-log");
        assert_eq!(log.directory, "/work/app");
        assert_eq!(a.parse(&found["old"].0).unwrap().unwrap().id, "vsc-1");
    }

    #[test]
    fn the_user_folder_follows_the_platform() {
        assert_eq!(
            user_dir_for(true, "/Users/u", None),
            PathBuf::from("/Users/u/Library/Application Support/Code/User")
        );
        assert_eq!(
            user_dir_for(false, "/home/u", None),
            PathBuf::from("/home/u/.config/Code/User")
        );
        assert_eq!(
            user_dir_for(false, "/home/u", Some("/cfg")),
            PathBuf::from("/cfg/Code/User")
        );
        assert_eq!(
            user_dir_for(false, "/home/u", Some("")),
            PathBuf::from("/home/u/.config/Code/User")
        );
    }

    #[test]
    fn decode_file_uri_handles_paths() {
        assert_eq!(decode_file_uri("file:///Users/u/proj"), "/Users/u/proj");
        assert_eq!(
            decode_file_uri("file:///Users/u/my%20proj"),
            "/Users/u/my proj"
        );
        assert_eq!(decode_file_uri("file:///C:/code/app"), "C:/code/app");
        assert_eq!(decode_file_uri("not-a-uri"), "");
    }

    #[test]
    fn resume_opens_vscode_in_directory() {
        let a = CopilotVscodeAdapter::with_paths(PathBuf::from("/nope"), PathBuf::from("/nope2"));
        let s = parse_session(SESSION.as_bytes(), "fb", "/work/app", 0).unwrap();
        assert_eq!(a.resume_command(&s, false), vec!["code", "/work/app"]);

        let empty = parse_session(SESSION.as_bytes(), "fb", "", 0).unwrap();
        assert_eq!(a.resume_command(&empty, false), vec!["code"]);
        assert!(!a.supports_fork());
        assert!(!a.supports_yolo());
    }
}
