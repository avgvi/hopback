use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;

use anyhow::Result;

use crate::adapters::{registry, Adapter, KnownSessions};
use crate::config::AgentId;
use crate::model::{Session, SessionKey};
use crate::store::Store;

/// Bumped whenever parsing changes in a way that should re-read sessions that
/// are already indexed (new title rules, new fields). Pins, renames and hidden
/// flags live in their own table and survive the rebuild.
///
/// 4: forks are marked from the parent a session's own file names, sessions
/// carry their start time, and escape sequences are taken out of their text.
pub const INDEX_FORMAT: &str = "4";
const INDEX_FORMAT_KEY: &str = "index_format";

type OnSession<'a> = &'a mut dyn FnMut(&Session);
type OnDeleted<'a> = &'a mut dyn FnMut(AgentId, &[String]);

struct AdapterPass {
    agent: AgentId,
    upserts: Vec<Session>,
    deleted: Vec<String>,

    uses_fastpath: bool,
    dir_mtimes: Vec<(String, i64)>,
    removed_dirs: Vec<String>,
}

/// What an adapter's worker sends back: each session as it is read, then
/// the whole result.
enum ScanEvent {
    Session(Box<Session>),
    Finished(Box<Result<AdapterPass>>),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IndexStats {
    pub upserted: usize,
    pub deleted: usize,

    pub skipped_dirs: usize,
}

pub fn index(store: &mut Store, on_session: Option<OnSession<'_>>) -> Result<IndexStats> {
    run(store, registry::available(), false, on_session, None, None)
}

pub fn index_streaming(
    store: &mut Store,
    on_session: Option<OnSession<'_>>,
    on_deleted: Option<OnDeleted<'_>>,
) -> Result<IndexStats> {
    run(
        store,
        registry::available(),
        false,
        on_session,
        on_deleted,
        None,
    )
}

/// `index_streaming` that can be told to stop: once `stop` is set, nothing
/// more is written. What was written before stays, and the next run reads
/// the rest.
pub fn index_streaming_until(
    store: &mut Store,
    on_session: Option<OnSession<'_>>,
    on_deleted: Option<OnDeleted<'_>>,
    stop: &AtomicBool,
) -> Result<IndexStats> {
    run(
        store,
        registry::available(),
        false,
        on_session,
        on_deleted,
        Some(stop),
    )
}

pub fn rebuild(store: &mut Store, on_session: Option<OnSession<'_>>) -> Result<IndexStats> {
    run(store, registry::available(), true, on_session, None, None)
}

pub fn index_with(
    store: &mut Store,
    adapters: Vec<Box<dyn Adapter>>,
    force_rebuild: bool,
    on_session: Option<OnSession<'_>>,
) -> Result<IndexStats> {
    run(store, adapters, force_rebuild, on_session, None, None)
}

pub fn index_with_streaming(
    store: &mut Store,
    adapters: Vec<Box<dyn Adapter>>,
    force_rebuild: bool,
    on_session: Option<OnSession<'_>>,
    on_deleted: Option<OnDeleted<'_>>,
) -> Result<IndexStats> {
    run(store, adapters, force_rebuild, on_session, on_deleted, None)
}

pub fn index_with_streaming_until(
    store: &mut Store,
    adapters: Vec<Box<dyn Adapter>>,
    force_rebuild: bool,
    on_session: Option<OnSession<'_>>,
    on_deleted: Option<OnDeleted<'_>>,
    stop: &AtomicBool,
) -> Result<IndexStats> {
    run(
        store,
        adapters,
        force_rebuild,
        on_session,
        on_deleted,
        Some(stop),
    )
}

fn run(
    store: &mut Store,
    adapters: Vec<Box<dyn Adapter>>,
    force_rebuild: bool,
    mut on_session: Option<OnSession<'_>>,
    mut on_deleted: Option<OnDeleted<'_>>,
    stop: Option<&AtomicBool>,
) -> Result<IndexStats> {
    // Sessions indexed by an older build keep their old titles and may be
    // missing sessions the adapters now find. A format change re-reads all.
    let format_changed = store.get_setting(INDEX_FORMAT_KEY)?.as_deref() != Some(INDEX_FORMAT);
    let had_sessions = format_changed && store.session_count()? > 0;
    // Every session is read again, and an agent's stored sessions are
    // replaced when its own reading is done. Until then the old ones stay, so
    // a listing during a rebuild is never empty, and a rebuild that is
    // interrupted loses nothing.
    let replace = force_rebuild || had_sessions;

    let known: KnownSessions = if replace {
        store.clear_dir_mtimes()?;
        HashMap::new()
    } else {
        store.get_known_sessions()?
    };

    let mut dir_mtimes_by_agent: HashMap<AgentId, HashMap<String, i64>> = HashMap::new();
    for a in &adapters {
        if a.uses_dir_mtime_fastpath() {
            dir_mtimes_by_agent.insert(a.id(), store.get_dir_mtimes(a.id())?);
        }
    }

    let stopped = || stop.is_some_and(|flag| flag.load(Ordering::Relaxed));
    let (tx, rx) = mpsc::channel::<ScanEvent>();

    let mut stats = IndexStats::default();
    let mut failure: Option<anyhow::Error> = None;
    let mut cut_short = false;

    thread::scope(|scope| {
        let mut handles = Vec::new();
        for adapter in &adapters {
            let known = &known;
            let known_dirs = dir_mtimes_by_agent.get(&adapter.id()).cloned();
            let tx = tx.clone();
            let adapter = adapter.as_ref();
            handles.push(scope.spawn(move || {
                let pass = scan_one(adapter, known, known_dirs, &tx);
                let _ = tx.send(ScanEvent::Finished(Box::new(pass)));
            }));
        }

        drop(tx);

        // Each agent is written as soon as it has been read, not after the
        // slowest one, so stopping early keeps what is already done.
        for event in rx.iter() {
            let pass = match event {
                ScanEvent::Session(session) => {
                    if let Some(cb) = on_session.as_deref_mut() {
                        cb(&session);
                    }
                    continue;
                }
                ScanEvent::Finished(pass) => *pass,
            };
            if cut_short || stopped() {
                cut_short = true;
                continue;
            }
            let written = pass.and_then(|pass| {
                let gone = write_pass(store, &adapters, &pass, replace, &|| !stopped())?;
                Ok(gone.map(|gone| (pass.agent, pass.upserts.len(), gone)))
            });
            match written {
                Ok(Some((agent, upserted, gone))) => {
                    stats.upserted += upserted;
                    stats.deleted += gone.len();
                    if !gone.is_empty() {
                        if let Some(cb) = on_deleted.as_deref_mut() {
                            cb(agent, &gone);
                        }
                    }
                }
                Ok(None) => cut_short = true,
                Err(e) => {
                    failure.get_or_insert(e);
                }
            }
        }

        for handle in handles {
            if handle.join().is_err() {
                failure.get_or_insert_with(|| anyhow::anyhow!("adapter worker panicked"));
            }
        }
    });

    if let Some(e) = failure {
        return Err(e);
    }
    if cut_short {
        return Ok(stats);
    }

    if replace {
        let read: Vec<AgentId> = adapters.iter().map(|a| a.id()).collect();
        store.retain_agents(&read)?;
    }
    if format_changed {
        store.set_setting(INDEX_FORMAT_KEY, INDEX_FORMAT)?;
    }

    let _ = store.reconcile_fork_links();

    Ok(stats)
}

/// Stores one agent's result. Returns the ids of the sessions it removed, or
/// `None` when it was told to stop before it was done.
fn write_pass(
    store: &mut Store,
    adapters: &[Box<dyn Adapter>],
    pass: &AdapterPass,
    replace: bool,
    keep_going: &dyn Fn() -> bool,
) -> Result<Option<Vec<String>>> {
    // With nothing known beforehand an adapter cannot say what is gone:
    // it is whatever was stored and has not been read again.
    let gone: Vec<String> = if replace {
        let read: HashSet<&str> = pass.upserts.iter().map(|s| s.id.as_str()).collect();
        store
            .session_ids(pass.agent)?
            .into_iter()
            .filter(|id| !read.contains(id.as_str()))
            .collect()
    } else {
        pass.deleted.clone()
    };

    let (dir_agent, dirs, removed) = if pass.uses_fastpath {
        (
            Some(pass.agent),
            pass.dir_mtimes.as_slice(),
            pass.removed_dirs.as_slice(),
        )
    } else {
        (None, [].as_slice(), [].as_slice())
    };
    let written = store.apply_pass_with(
        pass.agent,
        &pass.upserts,
        &gone,
        replace,
        dir_agent,
        dirs,
        removed,
        keep_going,
    )?;
    if !written {
        return Ok(None);
    }

    // Forks whose own files name their parent, before the launches that
    // are still waiting for a session are matched by time.
    if let Some(adapter) = adapters.iter().find(|a| a.id() == pass.agent) {
        for session in &pass.upserts {
            if let Some(parent) = adapter.fork_parent(session) {
                let _ = store.record_declared_fork(
                    pass.agent,
                    &session.id,
                    &parent,
                    &session.directory,
                    session.timestamp,
                );
            }
        }
    }

    Ok(Some(gone))
}

fn scan_one(
    adapter: &dyn Adapter,
    known: &KnownSessions,
    known_dirs: Option<HashMap<String, i64>>,
    tx: &mpsc::Sender<ScanEvent>,
) -> Result<AdapterPass> {
    let agent = adapter.id();

    if !adapter.uses_dir_mtime_fastpath() {
        let mut emit = |s: &Session| {
            let mut s = s.clone();
            crate::title::finalize(&mut s);
            let _ = tx.send(ScanEvent::Session(Box::new(s)));
        };
        let mut res = adapter.find_incremental(known, &mut emit)?;
        for s in &mut res.upserts {
            crate::title::finalize(s);
        }
        return Ok(AdapterPass {
            agent,
            upserts: res.upserts,
            deleted: res.deleted,
            uses_fastpath: false,
            dir_mtimes: Vec::new(),
            removed_dirs: Vec::new(),
        });
    }

    let known_dirs = known_dirs.unwrap_or_default();
    let current_dirs = adapter.scan_dirs()?;
    if !adapter.is_available() {
        let deleted = known
            .iter()
            .filter(|(key, _)| key.agent == agent)
            .map(|(key, _)| key.id.clone())
            .collect();
        let removed_dirs = known_dirs.keys().cloned().collect();
        return Ok(AdapterPass {
            agent,
            upserts: Vec::new(),
            deleted,
            uses_fastpath: true,
            dir_mtimes: Vec::new(),
            removed_dirs,
        });
    }

    let current = adapter.scan()?;
    let mut upserts = Vec::new();

    for (id, (path, mtime)) in &current {
        let key = SessionKey::new(agent, id.clone());

        let dir = path
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("")
            .to_string();

        if let (Some(known_dir_mtime), Some(known_session_mtime)) =
            (known_dirs.get(&dir), known.get(&key))
        {
            if current_dirs.get(&dir) == Some(known_dir_mtime) && *known_session_mtime >= *mtime {
                continue;
            }
        }

        let changed = match known.get(&key) {
            None => true,
            Some(known_mtime) => *mtime > *known_mtime,
        };
        if !changed {
            continue;
        }
        match adapter.parse(path) {
            Ok(Some(mut session)) => {
                session.mtime = *mtime;
                crate::title::finalize(&mut session);
                let _ = tx.send(ScanEvent::Session(Box::new(session.clone())));
                upserts.push(session);
            }
            Ok(None) => {}
            Err(_) => {}
        }
    }

    let deleted = known
        .iter()
        .filter(|(key, _)| key.agent == agent && !current.contains_key(&key.id))
        .map(|(key, _)| key.id.clone())
        .collect();

    let dir_mtimes = current_dirs.iter().map(|(d, m)| (d.clone(), *m)).collect();
    let removed_dirs = known_dirs
        .keys()
        .filter(|d| !current_dirs.contains_key(*d))
        .cloned()
        .collect();

    Ok(AdapterPass {
        agent,
        upserts,
        deleted,
        uses_fastpath: true,
        dir_mtimes,
        removed_dirs,
    })
}
