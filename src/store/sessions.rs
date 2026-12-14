use std::collections::HashMap;

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};

use super::Store;
use crate::adapters::KnownSessions;
use crate::config::AgentId;
use crate::model::{Session, SessionKey};

const SESSION_COLS: &str = "s.id, s.agent, COALESCE(o.title, s.title) AS title, \
    s.directory, s.timestamp, s.content, s.message_count, s.mtime, s.yolo, s.source_path, s.created";
const VISIBLE_WHERE: &str = "COALESCE(o.hidden, 0) = 0";
const HIDDEN_WHERE: &str = "COALESCE(o.hidden, 0) = 1";

/// A session together with hopback's own metadata about it. `session.title`
/// is the title to show (the local rename when there is one);
/// `original_title` is what the agent's files say.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRecord {
    pub session: Session,
    pub original_title: String,
    pub pinned: bool,
    pub hidden: bool,
    pub forked_from: Option<SessionKey>,
}

const RECORD_EXTRA_COLS: &str = "s.title AS original_title, \
    COALESCE(o.pinned, 0) AS pinned, COALESCE(o.hidden, 0) AS hidden, \
    (SELECT f.parent_agent FROM fork_links f \
      WHERE f.fork_agent = s.agent AND f.fork_session_id = s.id \
      ORDER BY f.id DESC LIMIT 1) AS parent_agent, \
    (SELECT f.parent_session_id FROM fork_links f \
      WHERE f.fork_agent = s.agent AND f.fork_session_id = s.id \
      ORDER BY f.id DESC LIMIT 1) AS parent_id";

fn row_to_record(row: &rusqlite::Row) -> rusqlite::Result<SessionRecord> {
    let parent_agent: Option<String> = row.get("parent_agent")?;
    let parent_id: Option<String> = row.get("parent_id")?;
    let forked_from = match (
        parent_agent.as_deref().and_then(AgentId::from_id),
        parent_id,
    ) {
        (Some(agent), Some(id)) => Some(SessionKey::new(agent, id)),
        _ => None,
    };
    Ok(SessionRecord {
        session: row_to_session(row)?,
        original_title: row.get("original_title")?,
        pinned: row.get::<_, i64>("pinned")? != 0,
        hidden: row.get::<_, i64>("hidden")? != 0,
        forked_from,
    })
}

fn row_to_session(row: &rusqlite::Row) -> rusqlite::Result<Session> {
    let agent_str: String = row.get("agent")?;
    let agent = AgentId::from_id(&agent_str).unwrap_or(AgentId::Claude);
    Ok(Session {
        id: row.get("id")?,
        agent,
        title: row.get("title")?,
        directory: row.get("directory")?,
        timestamp: row.get("timestamp")?,
        content: row.get("content")?,
        message_count: row.get::<_, i64>("message_count")? as u32,
        mtime: row.get("mtime")?,
        yolo: row.get::<_, i64>("yolo")? != 0,
        source_path: row.get("source_path")?,
        created: row.get("created")?,
    })
}

pub(super) fn upsert_one(conn: &Connection, s: &Session) -> Result<()> {
    // The session's row in the search table, when it has one. `None` for a
    // session that is new to the index, which has no search row to replace.
    let old_fts: Option<Option<i64>> = conn
        .query_row(
            "SELECT fts_rowid FROM sessions WHERE agent = ?1 AND id = ?2",
            params![s.agent.as_str(), s.id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(old) = old_fts {
        delete_fts_row(conn, s.agent, &s.id, old)?;
    }

    conn.execute(
        "INSERT INTO sessions_fts (title, content, agent, id) VALUES (?1, ?2, ?3, ?4)",
        params![s.title, s.content, s.agent.as_str(), s.id],
    )?;
    let fts_rowid = conn.last_insert_rowid();

    conn.execute(
        "INSERT INTO sessions
            (agent, id, title, directory, timestamp, content, message_count, mtime, yolo,
             source_path, created, fts_rowid)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(agent, id) DO UPDATE SET
            title=excluded.title, directory=excluded.directory,
            timestamp=excluded.timestamp, content=excluded.content,
            message_count=excluded.message_count, mtime=excluded.mtime, yolo=excluded.yolo,
            source_path=excluded.source_path, created=excluded.created,
            fts_rowid=excluded.fts_rowid",
        params![
            s.agent.as_str(),
            s.id,
            s.title,
            s.directory,
            s.timestamp,
            s.content,
            s.message_count as i64,
            s.mtime,
            s.yolo as i64,
            s.source_path,
            s.created,
            fts_rowid,
        ],
    )?;
    Ok(())
}

/// Removes a session's row from the search table. The row is found by the
/// number stored with the session. Looking it up by agent and id reads the
/// whole table, because the search table has no index on them, so that is
/// kept for a session whose number is missing or no longer its own: one that
/// an older hopback wrote.
fn delete_fts_row(conn: &Connection, agent: AgentId, id: &str, rowid: Option<i64>) -> Result<()> {
    if let Some(rowid) = rowid {
        let removed = conn.execute(
            "DELETE FROM sessions_fts WHERE rowid = ?1 AND agent = ?2 AND id = ?3",
            params![rowid, agent.as_str(), id],
        )?;
        if removed > 0 {
            return Ok(());
        }
    }
    conn.execute(
        "DELETE FROM sessions_fts WHERE agent = ?1 AND id = ?2",
        params![agent.as_str(), id],
    )?;
    Ok(())
}

pub(super) fn delete_one(conn: &Connection, agent: AgentId, id: &str) -> Result<()> {
    let old_fts: Option<Option<i64>> = conn
        .query_row(
            "SELECT fts_rowid FROM sessions WHERE agent = ?1 AND id = ?2",
            params![agent.as_str(), id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(old) = old_fts else {
        return Ok(());
    };
    delete_fts_row(conn, agent, id, old)?;
    conn.execute(
        "DELETE FROM sessions WHERE agent = ?1 AND id = ?2",
        params![agent.as_str(), id],
    )?;
    Ok(())
}

/// Removes every session of one agent, and their rows in the search table.
pub(super) fn delete_agent(conn: &Connection, agent: AgentId) -> Result<()> {
    conn.execute(
        "DELETE FROM sessions_fts WHERE agent = ?1",
        params![agent.as_str()],
    )?;
    conn.execute(
        "DELETE FROM sessions WHERE agent = ?1",
        params![agent.as_str()],
    )?;
    Ok(())
}

impl Store {
    pub fn upsert_sessions(&mut self, sessions: &[Session]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for s in sessions {
            upsert_one(&tx, s)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_sessions(&mut self, agent: AgentId, ids: &[String]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for id in ids {
            delete_one(&tx, agent, id)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn apply_incremental(
        &mut self,
        agent: AgentId,
        upserts: &[Session],
        deleted: &[String],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        for id in deleted {
            delete_one(&tx, agent, id)?;
        }
        for s in upserts {
            upsert_one(&tx, s)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The ids of one agent's indexed sessions.
    pub fn session_ids(&self, agent: AgentId) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM sessions WHERE agent = ?1")?;
        let rows = stmt.query_map(params![agent.as_str()], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Removes the sessions of every agent that is not in `agents`: after a
    /// rebuild, those are agents whose files are no longer there.
    pub fn retain_agents(&mut self, agents: &[AgentId]) -> Result<()> {
        let mut stmt = self.conn.prepare("SELECT DISTINCT agent FROM sessions")?;
        let stored: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);
        let tx = self.conn.transaction()?;
        for name in stored {
            if agents.iter().any(|agent| agent.as_str() == name) {
                continue;
            }
            tx.execute("DELETE FROM sessions_fts WHERE agent = ?1", params![name])?;
            tx.execute("DELETE FROM sessions WHERE agent = ?1", params![name])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_known_sessions(&self) -> Result<KnownSessions> {
        let mut stmt = self.conn.prepare("SELECT agent, id, mtime FROM sessions")?;
        let rows = stmt.query_map([], |row| {
            let agent_str: String = row.get(0)?;
            let agent = AgentId::from_id(&agent_str).unwrap_or(AgentId::Claude);
            Ok((
                SessionKey::new(agent, row.get::<_, String>(1)?),
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = HashMap::new();
        for r in rows {
            let (id, val) = r?;
            out.insert(id, val);
        }
        Ok(out)
    }

    pub fn get_all_sessions(&self) -> Result<Vec<Session>> {
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions s
             LEFT JOIN session_overrides o ON o.agent = s.agent AND o.session_id = s.id
             WHERE {VISIBLE_WHERE}
             ORDER BY s.timestamp DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_session)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every indexed session with its pin, hidden flag, rename and fork
    /// parent, newest first. Hidden sessions are left out unless asked for.
    pub fn list_records(&self, include_hidden: bool) -> Result<Vec<SessionRecord>> {
        let filter = if include_hidden {
            "1 = 1"
        } else {
            VISIBLE_WHERE
        };
        let sql = format!(
            "SELECT {SESSION_COLS}, {RECORD_EXTRA_COLS} FROM sessions s
             LEFT JOIN session_overrides o ON o.agent = s.agent AND o.session_id = s.id
             WHERE {filter}
             ORDER BY s.timestamp DESC, s.agent, s.id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_record)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// One session with its metadata, whether or not it is hidden.
    pub fn get_record(&self, key: &SessionKey) -> Result<Option<SessionRecord>> {
        let sql = format!(
            "SELECT {SESSION_COLS}, {RECORD_EXTRA_COLS} FROM sessions s
             LEFT JOIN session_overrides o ON o.agent = s.agent AND o.session_id = s.id
             WHERE s.agent = ?1 AND s.id = ?2"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query_map(params![key.agent.as_str(), key.id], row_to_record)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn get_session(&self, key: &SessionKey) -> Result<Option<Session>> {
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions s
             LEFT JOIN session_overrides o ON o.agent = s.agent AND o.session_id = s.id
             WHERE s.agent = ?1 AND s.id = ?2 AND {VISIBLE_WHERE}"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query_map(params![key.agent.as_str(), key.id], row_to_session)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn find_sessions_by_raw_id(&self, id: &str) -> Result<Vec<Session>> {
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions s
             LEFT JOIN session_overrides o ON o.agent = s.agent AND o.session_id = s.id
             WHERE s.id = ?1 AND {VISIBLE_WHERE}
             ORDER BY s.timestamp DESC, s.agent"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params![id], row_to_session)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn session_count(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM sessions s
             LEFT JOIN session_overrides o ON o.agent = s.agent AND o.session_id = s.id
             WHERE COALESCE(o.hidden, 0) = 0",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn get_hidden_sessions(&self) -> Result<Vec<Session>> {
        let sql = format!(
            "SELECT {SESSION_COLS} FROM sessions s
             INNER JOIN session_overrides o ON o.agent = s.agent AND o.session_id = s.id
             WHERE {HIDDEN_WHERE}
             ORDER BY s.timestamp DESC, s.agent"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_session)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn clear_sessions(&mut self) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM sessions_fts", [])?;
        tx.execute("DELETE FROM sessions", [])?;
        tx.execute("DELETE FROM dir_mtimes", [])?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(agent: AgentId, id: &str) -> SessionKey {
        SessionKey::new(agent, id)
    }

    fn sess(id: &str, agent: AgentId, ts: i64, mtime: i64) -> Session {
        Session {
            id: id.into(),
            agent,
            title: format!("title {id}"),
            directory: "/work".into(),
            timestamp: ts,
            content: format!("» hello {id}\n\n  reply {id}"),
            message_count: 2,
            mtime,
            yolo: false,
            source_path: Some(format!("/tmp/{id}.jsonl")),
            created: None,
        }
    }

    #[test]
    fn insert_reopen_read_back_identically() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let path = dir.path().join("hopback.db");

        let a = sess("a", AgentId::Claude, 100, 1000);
        let b = sess("b", AgentId::Codex, 200, 2000);
        {
            let mut s = Store::open(&path).unwrap();
            s.upsert_sessions(&[a.clone(), b.clone()]).unwrap();
        }

        let s = Store::open(&path).unwrap();
        let all = s.get_all_sessions().unwrap();

        assert_eq!(all, vec![b.clone(), a.clone()]);
        assert_eq!(s.get_session(&key(AgentId::Claude, "a")).unwrap(), Some(a));
        assert_eq!(
            s.get_session(&key(AgentId::Claude, "missing")).unwrap(),
            None
        );
    }

    #[test]
    fn known_sessions_round_trip() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_sessions(&[
            sess("a", AgentId::Claude, 1, 111),
            sess("b", AgentId::Codex, 2, 222),
        ])
        .unwrap();
        let known = s.get_known_sessions().unwrap();
        assert_eq!(known.get(&key(AgentId::Claude, "a")), Some(&111));
        assert_eq!(known.get(&key(AgentId::Codex, "b")), Some(&222));
    }

    #[test]
    fn same_raw_id_can_exist_for_multiple_agents() {
        let mut s = Store::open_in_memory().unwrap();
        let claude = sess("same", AgentId::Claude, 1, 10);
        let codex = sess("same", AgentId::Codex, 2, 20);
        s.upsert_sessions(&[claude.clone(), codex.clone()]).unwrap();

        assert_eq!(s.session_count().unwrap(), 2);
        assert_eq!(
            s.get_session(&key(AgentId::Claude, "same")).unwrap(),
            Some(claude)
        );
        assert_eq!(
            s.get_session(&key(AgentId::Codex, "same")).unwrap(),
            Some(codex)
        );
        assert_eq!(s.find_sessions_by_raw_id("same").unwrap().len(), 2);
    }

    #[test]
    fn upsert_updates_not_duplicates() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_sessions(&[sess("a", AgentId::Claude, 1, 1)])
            .unwrap();

        for ts in 2..=6 {
            let mut updated = sess("a", AgentId::Claude, ts, ts * 10);
            updated.title = format!("v{ts}");
            s.upsert_sessions(&[updated]).unwrap();
        }
        assert_eq!(s.session_count().unwrap(), 1);

        let fts_n: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM sessions_fts WHERE id='a'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fts_n, 1);
        assert_eq!(
            s.get_session(&key(AgentId::Claude, "a"))
                .unwrap()
                .unwrap()
                .title,
            "v6"
        );
    }

    fn fts_rows(s: &Store, id: &str) -> Vec<String> {
        let mut stmt = s
            .conn
            .prepare("SELECT title FROM sessions_fts WHERE id = ?1 ORDER BY rowid")
            .unwrap();
        let rows = stmt.query_map([id], |r| r.get(0)).unwrap();
        rows.collect::<rusqlite::Result<Vec<String>>>().unwrap()
    }

    #[test]
    fn a_session_written_by_an_older_hopback_gets_one_search_row() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_sessions(&[sess("a", AgentId::Claude, 1, 1)])
            .unwrap();
        // An older hopback stored no row number with the session.
        s.conn
            .execute("UPDATE sessions SET fts_rowid = NULL", [])
            .unwrap();

        let mut updated = sess("a", AgentId::Claude, 2, 2);
        updated.title = "second".into();
        s.upsert_sessions(&[updated]).unwrap();
        assert_eq!(fts_rows(&s, "a"), vec!["second"]);
    }

    #[test]
    fn a_stale_search_row_number_never_removes_another_sessions_row() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_sessions(&[
            sess("a", AgentId::Claude, 1, 1),
            sess("b", AgentId::Claude, 1, 1),
        ])
        .unwrap();
        // The number stored with `a` now points at the row of `b`.
        s.conn
            .execute(
                "UPDATE sessions SET fts_rowid =
                    (SELECT fts_rowid FROM sessions WHERE id = 'b')
                 WHERE id = 'a'",
                [],
            )
            .unwrap();

        let mut updated = sess("a", AgentId::Claude, 2, 2);
        updated.title = "second".into();
        s.upsert_sessions(&[updated]).unwrap();
        assert_eq!(fts_rows(&s, "a"), vec!["second"]);
        assert_eq!(fts_rows(&s, "b").len(), 1);

        s.delete_sessions(AgentId::Claude, &["a".into()]).unwrap();
        assert!(fts_rows(&s, "a").is_empty());
        assert_eq!(fts_rows(&s, "b").len(), 1);
    }

    #[test]
    fn the_start_time_is_stored_and_read_back() {
        let mut s = Store::open_in_memory().unwrap();
        let mut started = sess("a", AgentId::Goose, 500, 1);
        started.created = Some(100);
        s.upsert_sessions(&[started, sess("b", AgentId::Goose, 500, 1)])
            .unwrap();
        let get = |id: &str| s.get_session(&key(AgentId::Goose, id)).unwrap().unwrap();
        assert_eq!(get("a").created, Some(100));
        assert_eq!(get("b").created, None);
    }

    #[test]
    fn delete_removes_row_and_fts() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_sessions(&[sess("a", AgentId::Claude, 1, 1)])
            .unwrap();
        s.delete_sessions(AgentId::Claude, &["a".into(), "nonexistent".into()])
            .unwrap();
        assert_eq!(s.session_count().unwrap(), 0);
        let fts_n: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM sessions_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_n, 0);
    }

    #[test]
    fn hidden_sessions_are_excluded_from_normal_reads_but_stay_known() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_sessions(&[
            sess("a", AgentId::Claude, 1, 10),
            sess("b", AgentId::Claude, 2, 20),
        ])
        .unwrap();
        let hidden_key = key(AgentId::Claude, "a");
        s.set_hidden(&hidden_key, true).unwrap();

        let all = s.get_all_sessions().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "b");
        assert!(s.get_session(&hidden_key).unwrap().is_none());
        assert!(s.find_sessions_by_raw_id("a").unwrap().is_empty());
        assert_eq!(s.session_count().unwrap(), 1);
        assert!(s.get_known_sessions().unwrap().contains_key(&hidden_key));
        assert_eq!(s.get_hidden_sessions().unwrap()[0].id, "a");
    }

    #[test]
    fn apply_incremental_deletes_then_upserts_atomically() {
        let mut s = Store::open_in_memory().unwrap();
        s.upsert_sessions(&[
            sess("old", AgentId::Claude, 1, 1),
            sess("keep", AgentId::Codex, 2, 2),
        ])
        .unwrap();
        let new = sess("new", AgentId::Claude, 5, 5);
        s.apply_incremental(AgentId::Claude, std::slice::from_ref(&new), &["old".into()])
            .unwrap();
        let ids: Vec<_> = s
            .get_all_sessions()
            .unwrap()
            .into_iter()
            .map(|x| x.id)
            .collect();

        assert_eq!(ids, vec!["new".to_string(), "keep".to_string()]);
    }
}
