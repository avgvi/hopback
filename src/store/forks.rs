use anyhow::Result;
use rusqlite::{params, OptionalExtension};

use super::Store;
use crate::config::AgentId;
use crate::model::{ForkLink, ForkMode};

fn row_to_fork_link(row: &rusqlite::Row) -> rusqlite::Result<ForkLink> {
    let parent_agent_str: String = row.get("parent_agent")?;
    let fork_agent_str: String = row.get("fork_agent")?;
    let mode_str: String = row.get("mode")?;
    Ok(ForkLink {
        fork_session_id: row.get("fork_session_id")?,
        parent_session_id: row.get("parent_session_id")?,
        parent_agent: AgentId::from_id(&parent_agent_str).unwrap_or(AgentId::Claude),
        fork_agent: AgentId::from_id(&fork_agent_str).unwrap_or(AgentId::Claude),
        mode: mode_str.parse().unwrap_or(ForkMode::Native),
        directory: row.get("directory")?,
        created: row.get("created")?,
    })
}

/// How long after a native fork was launched a new session can still be
/// taken for it. The agents that pick the fork's id themselves create it as
/// they start, so the fork is the first session that follows closely.
const PENDING_FORK_WINDOW_SECS: i64 = 600;

impl Store {
    pub fn insert_fork_link(&self, link: &ForkLink) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO fork_links
                (fork_session_id, parent_session_id, parent_agent, fork_agent, mode, directory, created)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                link.fork_session_id,
                link.parent_session_id,
                link.parent_agent.as_str(),
                link.fork_agent.as_str(),
                link.mode.as_str(),
                link.directory,
                link.created,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn set_fork_session_id(&self, rowid: i64, fork_session_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE fork_links SET fork_session_id = ?1 WHERE id = ?2",
            params![fork_session_id, rowid],
        )?;
        Ok(())
    }

    /// Records that `fork_id` is a native fork of `parent_id`, as the agent's
    /// own files say. A launch of that parent that is still waiting for its
    /// session takes the id; otherwise a new link is added. Returns false
    /// when the fork was already known.
    pub fn record_declared_fork(
        &self,
        agent: AgentId,
        fork_id: &str,
        parent_id: &str,
        directory: &str,
        created: i64,
    ) -> Result<bool> {
        let known: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM fork_links
                            WHERE fork_agent = ?1 AND fork_session_id = ?2)",
            params![agent.as_str(), fork_id],
            |r| r.get(0),
        )?;
        if known {
            return Ok(false);
        }
        let waiting: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM fork_links
                 WHERE fork_session_id IS NULL AND mode = 'native'
                   AND parent_agent = ?1 AND fork_agent = ?1
                   AND parent_session_id = ?2
                 ORDER BY created, id
                 LIMIT 1",
                params![agent.as_str(), parent_id],
                |r| r.get(0),
            )
            .optional()?;
        match waiting {
            Some(rowid) => self.set_fork_session_id(rowid, fork_id)?,
            None => {
                self.insert_fork_link(&ForkLink {
                    fork_session_id: Some(fork_id.to_string()),
                    parent_session_id: parent_id.to_string(),
                    parent_agent: agent,
                    fork_agent: agent,
                    mode: ForkMode::Native,
                    directory: directory.to_string(),
                    created,
                })?;
            }
        }
        Ok(true)
    }

    pub fn delete_fork_link(&self, rowid: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM fork_links WHERE id = ?1", params![rowid])?;
        Ok(())
    }

    pub fn list_fork_links(&self) -> Result<Vec<ForkLink>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM fork_links ORDER BY created DESC, id DESC")?;
        let rows = stmt.query_map([], row_to_fork_link)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Gives each native fork that was launched without a known id the
    /// session it became: the first session of that agent in that folder
    /// that was started within `PENDING_FORK_WINDOW_SECS` of the launch. The
    /// start is `created` where the agent's `timestamp` is its last activity,
    /// so an older session that is used again after the launch is not taken
    /// for the fork, and a fork is found however long it has been used. A launch that is older
    /// than that and still has no session made none, and is forgotten, so it
    /// cannot be pinned on an unrelated session later.
    pub fn reconcile_fork_links(&self) -> Result<usize> {
        self.reconcile_fork_links_at(crate::tui::format::now_unix_secs())
    }

    fn reconcile_fork_links_at(&self, now: i64) -> Result<usize> {
        let pending: Vec<(i64, String, String, String, i64)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, parent_session_id, fork_agent, directory, created
                 FROM fork_links
                 WHERE fork_session_id IS NULL
                   AND mode = 'native'
                   AND parent_agent = fork_agent",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut reconciled = 0;
        for (rowid, parent, agent, dir, created) in pending {
            let candidate: Option<String> = self
                .conn
                .query_row(
                    "SELECT s.id FROM sessions s
                     WHERE s.agent = ?1 AND s.directory = ?2
                       AND COALESCE(s.created, s.timestamp) >= ?3
                       AND COALESCE(s.created, s.timestamp) <= ?3 + ?5
                       AND s.id != ?4
                       AND NOT EXISTS (
                           SELECT 1 FROM fork_links f
                           WHERE f.fork_agent = s.agent
                             AND f.fork_session_id IS NOT NULL
                             AND f.fork_session_id = s.id
                       )
                     ORDER BY COALESCE(s.created, s.timestamp), s.id
                     LIMIT 1",
                    params![agent, dir, created, parent, PENDING_FORK_WINDOW_SECS],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;

            if let Some(new_id) = candidate {
                self.set_fork_session_id(rowid, &new_id)?;
                reconciled += 1;
            } else if created + PENDING_FORK_WINDOW_SECS < now {
                self.delete_fork_link(rowid)?;
            }
        }
        Ok(reconciled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn native_link(
        agent: AgentId,
        parent: &str,
        fork: Option<&str>,
        dir: &str,
        created: i64,
    ) -> ForkLink {
        ForkLink {
            fork_session_id: fork.map(str::to_string),
            parent_session_id: parent.into(),
            parent_agent: agent,
            fork_agent: agent,
            mode: ForkMode::Native,
            directory: dir.into(),
            created,
        }
    }

    #[test]
    fn fork_link_insert_and_lazy_reconcile() {
        let s = Store::open_in_memory().unwrap();
        let link = native_link(AgentId::Codex, "parent-1", None, "/work", 7);
        let rowid = s.insert_fork_link(&link).unwrap();

        assert_eq!(s.list_fork_links().unwrap()[0].fork_session_id, None);

        s.set_fork_session_id(rowid, "child-9").unwrap();
        assert_eq!(
            s.list_fork_links().unwrap()[0].fork_session_id,
            Some("child-9".to_string())
        );
    }

    fn sess(id: &str, agent: AgentId, dir: &str, ts: i64) -> crate::model::Session {
        crate::model::Session {
            id: id.into(),
            agent,
            title: id.into(),
            directory: dir.into(),
            timestamp: ts,
            content: String::new(),
            message_count: 1,
            mtime: ts,
            yolo: false,
            source_path: None,
            created: None,
        }
    }

    #[test]
    fn reconcile_matches_the_first_same_agent_dir_session_after_the_launch() {
        let mut s = Store::open_in_memory().unwrap();

        s.insert_fork_link(&native_link(AgentId::Codex, "parent-1", None, "/work", 100))
            .unwrap();

        s.upsert_sessions(&[
            sess("parent-1", AgentId::Codex, "/work", 50),
            sess("child-new", AgentId::Codex, "/work", 150),
            sess("started-later", AgentId::Codex, "/work", 300),
            sess("other-agent", AgentId::Claude, "/work", 110),
            sess("other-folder", AgentId::Codex, "/elsewhere", 110),
        ])
        .unwrap();

        let n = s.reconcile_fork_links_at(400).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            s.list_fork_links().unwrap()[0].fork_session_id,
            Some("child-new".to_string()),
            "the first session of that agent and folder after the launch, not the parent"
        );

        assert_eq!(s.reconcile_fork_links_at(400).unwrap(), 0);
    }

    #[test]
    fn reconcile_leaves_link_pending_when_no_candidate() {
        let mut s = Store::open_in_memory().unwrap();
        s.insert_fork_link(&native_link(AgentId::Codex, "parent-1", None, "/work", 100))
            .unwrap();

        s.upsert_sessions(&[sess("parent-1", AgentId::Codex, "/work", 50)])
            .unwrap();
        assert_eq!(s.reconcile_fork_links_at(100 + 30).unwrap(), 0);
        assert_eq!(s.list_fork_links().unwrap()[0].fork_session_id, None);
    }

    fn sess_started(id: &str, dir: &str, started: i64, last_used: i64) -> crate::model::Session {
        crate::model::Session {
            created: Some(started),
            ..sess(id, AgentId::Goose, dir, last_used)
        }
    }

    #[test]
    fn an_older_session_used_after_the_launch_does_not_take_the_fork_mark() {
        let mut s = Store::open_in_memory().unwrap();
        let launched = 1_000;
        s.insert_fork_link(&native_link(
            AgentId::Goose,
            "parent",
            None,
            "/work",
            launched,
        ))
        .unwrap();
        s.upsert_sessions(&[
            sess_started("parent", "/work", 10, 500),
            // Started long before the launch, and given a message just after it.
            sess_started("older", "/work", 20, launched + 5),
            sess_started("fork", "/work", launched + 2, launched + 60),
        ])
        .unwrap();

        assert_eq!(s.reconcile_fork_links_at(launched + 90).unwrap(), 1);
        assert_eq!(
            s.list_fork_links().unwrap()[0].fork_session_id.as_deref(),
            Some("fork")
        );
    }

    #[test]
    fn a_fork_used_for_longer_than_the_window_is_still_marked() {
        let mut s = Store::open_in_memory().unwrap();
        let launched = 1_000;
        s.insert_fork_link(&native_link(
            AgentId::Goose,
            "parent",
            None,
            "/work",
            launched,
        ))
        .unwrap();
        let last_used = launched + PENDING_FORK_WINDOW_SECS * 3;
        s.upsert_sessions(&[
            sess_started("parent", "/work", 10, 500),
            sess_started("fork", "/work", launched + 2, last_used),
        ])
        .unwrap();

        assert_eq!(s.reconcile_fork_links_at(last_used + 5).unwrap(), 1);
        assert_eq!(
            s.list_fork_links().unwrap()[0].fork_session_id.as_deref(),
            Some("fork")
        );
    }

    #[test]
    fn a_launch_that_made_no_session_is_not_pinned_on_a_later_one() {
        let mut s = Store::open_in_memory().unwrap();
        let launched = 1_000;
        s.insert_fork_link(&native_link(
            AgentId::Codex,
            "parent-1",
            None,
            "/work",
            launched,
        ))
        .unwrap();
        let unrelated = launched + PENDING_FORK_WINDOW_SECS + 1;
        s.upsert_sessions(&[
            sess("parent-1", AgentId::Codex, "/work", 50),
            sess("unrelated", AgentId::Codex, "/work", unrelated),
        ])
        .unwrap();

        assert_eq!(s.reconcile_fork_links_at(unrelated + 5).unwrap(), 0);
        assert!(
            s.list_fork_links().unwrap().is_empty(),
            "the launch is forgotten once its window has passed"
        );
    }

    #[test]
    fn a_fork_is_still_found_when_the_index_is_read_long_after() {
        let mut s = Store::open_in_memory().unwrap();
        s.insert_fork_link(&native_link(
            AgentId::Codex,
            "parent-1",
            None,
            "/work",
            1_000,
        ))
        .unwrap();
        s.upsert_sessions(&[sess("child", AgentId::Codex, "/work", 1_004)])
            .unwrap();

        assert_eq!(s.reconcile_fork_links_at(900_000).unwrap(), 1);
        assert_eq!(
            s.list_fork_links().unwrap()[0].fork_session_id,
            Some("child".to_string())
        );
    }

    #[test]
    fn a_declared_fork_is_recorded_once() {
        let s = Store::open_in_memory().unwrap();
        assert!(s
            .record_declared_fork(AgentId::Pi, "child", "parent", "/work", 10)
            .unwrap());
        assert!(!s
            .record_declared_fork(AgentId::Pi, "child", "parent", "/work", 10)
            .unwrap());
        let links = s.list_fork_links().unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].fork_session_id.as_deref(), Some("child"));
        assert_eq!(links[0].parent_session_id, "parent");
        assert_eq!(links[0].fork_agent, AgentId::Pi);
        assert_eq!(links[0].mode, ForkMode::Native);
    }

    #[test]
    fn a_declared_fork_settles_the_launch_that_waits_for_it() {
        let s = Store::open_in_memory().unwrap();
        s.insert_fork_link(&native_link(AgentId::Pi, "parent", None, "/work", 100))
            .unwrap();
        s.insert_fork_link(&native_link(AgentId::Pi, "other", None, "/work", 101))
            .unwrap();
        s.insert_fork_link(&native_link(AgentId::Codex, "parent", None, "/work", 102))
            .unwrap();

        assert!(s
            .record_declared_fork(AgentId::Pi, "child", "parent", "/work", 105)
            .unwrap());
        let links = s.list_fork_links().unwrap();
        assert_eq!(links.len(), 3, "the waiting launch is used, not a new link");
        let settled: Vec<_> = links
            .iter()
            .filter(|l| l.fork_session_id.is_some())
            .collect();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].fork_agent, AgentId::Pi);
        assert_eq!(settled[0].parent_session_id, "parent");
        assert_eq!(settled[0].created, 100);
    }

    #[test]
    fn delete_fork_link_removes_only_that_link() {
        let s = Store::open_in_memory().unwrap();
        let gone = s
            .insert_fork_link(&native_link(AgentId::Codex, "a", None, "/work", 1))
            .unwrap();
        s.insert_fork_link(&native_link(AgentId::Codex, "b", None, "/work", 2))
            .unwrap();
        s.delete_fork_link(gone).unwrap();
        let left = s.list_fork_links().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].parent_session_id, "b");
    }

    #[test]
    fn reconcile_claimed_ids_are_scoped_by_agent() {
        let mut s = Store::open_in_memory().unwrap();

        s.insert_fork_link(&native_link(
            AgentId::Claude,
            "claude-parent",
            Some("child"),
            "/work",
            90,
        ))
        .unwrap();
        s.insert_fork_link(&native_link(
            AgentId::Codex,
            "codex-parent",
            None,
            "/work",
            100,
        ))
        .unwrap();
        s.upsert_sessions(&[
            sess("codex-parent", AgentId::Codex, "/work", 50),
            sess("child", AgentId::Codex, "/work", 150),
        ])
        .unwrap();

        assert_eq!(s.reconcile_fork_links_at(200).unwrap(), 1);
        assert!(s
            .list_fork_links()
            .unwrap()
            .iter()
            .any(|link| link.fork_agent == AgentId::Codex
                && link.fork_session_id == Some("child".into())));
    }

    #[test]
    fn reconcile_ignores_translated_links() {
        let mut s = Store::open_in_memory().unwrap();
        s.insert_fork_link(&ForkLink {
            fork_session_id: None,
            parent_session_id: "parent-1".into(),
            parent_agent: AgentId::Claude,
            fork_agent: AgentId::Codex,
            mode: ForkMode::Translated,
            directory: "/work".into(),
            created: 100,
        })
        .unwrap();
        s.upsert_sessions(&[sess("child", AgentId::Codex, "/work", 150)])
            .unwrap();

        assert_eq!(s.reconcile_fork_links_at(200).unwrap(), 0);
        assert_eq!(s.list_fork_links().unwrap()[0].fork_session_id, None);
    }
}
