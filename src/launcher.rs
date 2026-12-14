use std::io::IsTerminal;
use std::path::Path;

use anyhow::{anyhow, Result};

use crate::adapters::{registry, Adapter};
use crate::config::AgentId;
use crate::model::{PermissionPolicy, Session};

fn adapter_for(session: &Session) -> Option<Box<dyn Adapter>> {
    adapter_for_agent(session.agent)
}

fn adapter_for_agent(agent: AgentId) -> Option<Box<dyn Adapter>> {
    registry::all().into_iter().find(|a| a.id() == agent)
}

pub fn resume_argv(session: &Session, yolo: bool) -> Result<Vec<String>> {
    let adapter = adapter_for(session)
        .ok_or_else(|| anyhow!("no adapter registered for agent {}", session.agent.as_str()))?;
    Ok(adapter.resume_command(session, yolo))
}

pub fn resume(session: &Session, yolo: bool) -> Result<std::convert::Infallible> {
    let argv = resume_argv(session, yolo)?;
    exec_in_dir(&argv, &session.directory)
}

pub fn can_fork(session: &Session) -> bool {
    adapter_for(session)
        .map(|a| a.supports_fork())
        .unwrap_or(false)
}

/// Whether a launch adds the agent's skip-permission flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YoloDecision {
    Off,

    On,
}

/// The decision for resuming or natively forking `session`. `--yolo` and the
/// `always_yolo` policy turn the flags on and `always_normal` turns them off.
/// Otherwise, with `inherit_known` or no stored policy, the session keeps the
/// mode it was started with, where its agent records that.
pub fn launch_permission_decision(
    session: &Session,
    flag_yolo: bool,
    policy: Option<PermissionPolicy>,
) -> YoloDecision {
    launch_permission_decision_for_agent(session.agent, flag_yolo, policy, inherited_yolo(session))
}

/// The same decision for a session of `agent` that does not exist yet: a
/// translated fork. `source_yolo` is the mode of the session it is made from.
pub fn launch_permission_decision_for_agent(
    agent: AgentId,
    flag_yolo: bool,
    policy: Option<PermissionPolicy>,
    source_yolo: bool,
) -> YoloDecision {
    let supported = adapter_for_agent(agent).is_some_and(|a| a.supports_yolo());
    let on = supported
        && match policy {
            _ if flag_yolo => true,
            Some(PermissionPolicy::AlwaysNormal) => false,
            Some(PermissionPolicy::AlwaysYolo) => true,
            Some(PermissionPolicy::InheritKnown) | None => source_yolo,
        };
    if on {
        YoloDecision::On
    } else {
        YoloDecision::Off
    }
}

/// Whether `session` was started with its agent's skip-permission mode, as
/// far as the agent's files say. Unknown counts as no.
pub fn inherited_yolo(session: &Session) -> bool {
    session.yolo && adapter_for(session).is_some_and(|a| a.detects_yolo())
}

pub fn supports_yolo(agent: AgentId) -> bool {
    adapter_for_agent(agent)
        .map(|a| a.supports_yolo())
        .unwrap_or(false)
}

pub fn fork_argv(
    session: &Session,
    new_id: Option<&str>,
    name: Option<&str>,
    yolo: bool,
) -> Result<Vec<String>> {
    let adapter = adapter_for(session)
        .ok_or_else(|| anyhow!("no adapter registered for agent {}", session.agent.as_str()))?;
    adapter
        .fork_command(session, new_id, name, yolo)
        .ok_or_else(|| anyhow!("{} has no native fork", session.agent.as_str()))
}

/// The command that makes a fork of `session` before anything is opened, for
/// an agent that cannot fork as it starts. `fork_argv` is not used then.
pub fn fork_request(session: &Session) -> Option<Vec<String>> {
    adapter_for(session)?.fork_request(session)
}

/// Runs `fork_request` and returns the new session, to be opened with `resume`.
pub fn create_fork(session: &Session) -> Result<Session> {
    adapter_for(session)
        .ok_or_else(|| anyhow!("no adapter registered for agent {}", session.agent.as_str()))?
        .create_fork(session)
}

/// Starts the agent on a fork of `session`. `new_id` is the fork's id, for an
/// agent that takes it from the command.
pub fn fork(
    session: &Session,
    new_id: Option<&str>,
    name: Option<&str>,
    yolo: bool,
) -> Result<std::convert::Infallible> {
    let argv = fork_argv(session, new_id, name, yolo)?;
    exec_in_dir(&argv, &session.directory)
}

pub fn exec_in_dir(argv: &[String], dir: &str) -> Result<std::convert::Infallible> {
    let (program, rest) = argv
        .split_first()
        .ok_or_else(|| anyhow!("empty resume command"))?;

    if !dir.is_empty() {
        let path = Path::new(dir);
        if path.is_dir() {
            std::env::set_current_dir(path).map_err(|e| anyhow!("chdir to {dir}: {e}"))?;
        }
    }

    // Some agents draw nothing while a long session loads; say what is coming.
    if std::io::stderr().is_terminal() {
        let cwd = std::env::current_dir().unwrap_or_default();
        eprintln!("hopback: starting {program} in {}...", cwd.display());
    }
    do_exec(program, rest)
}

#[cfg(unix)]
fn do_exec(program: &str, args: &[String]) -> Result<std::convert::Infallible> {
    use std::os::unix::process::CommandExt;

    let err = std::process::Command::new(program).args(args).exec();
    Err(anyhow!("exec {program}: {err}"))
}

#[cfg(not(unix))]
fn do_exec(program: &str, args: &[String]) -> Result<std::convert::Infallible> {
    let _ = (program, args);
    Err(anyhow!(
        "process handoff is only implemented on Unix (Windows support is P3.3)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentId;

    fn sess(agent: AgentId, id: &str, dir: &str) -> Session {
        Session {
            id: id.into(),
            agent,
            title: "t".into(),
            directory: dir.into(),
            timestamp: 0,
            content: String::new(),
            message_count: 0,
            mtime: 0,
            yolo: false,
            source_path: None,
            created: None,
        }
    }

    #[test]
    fn resume_argv_uses_the_owning_adapter() {
        let c = sess(AgentId::Claude, "abc", "/tmp");
        assert_eq!(
            resume_argv(&c, false).unwrap(),
            vec!["claude", "--resume", "abc"]
        );
        assert_eq!(
            resume_argv(&c, true).unwrap(),
            vec![
                "claude",
                "--dangerously-skip-permissions",
                "--resume",
                "abc"
            ]
        );

        let x = sess(AgentId::Codex, "z9", "/tmp");
        assert_eq!(
            resume_argv(&x, false).unwrap(),
            vec!["codex", "resume", "z9"]
        );
    }

    #[test]
    fn empty_command_is_an_error() {
        let r = exec_in_dir(&[], "/tmp");
        assert!(r.is_err());
    }

    fn sess_yolo(agent: AgentId, yolo: bool) -> Session {
        let mut s = sess(agent, "id", "/tmp");
        s.yolo = yolo;
        s
    }

    #[test]
    fn launch_permission_flag_forces_on() {
        assert_eq!(
            launch_permission_decision(&sess_yolo(AgentId::Claude, false), true, None),
            YoloDecision::On
        );
        assert_eq!(
            launch_permission_decision(&sess_yolo(AgentId::Codex, false), true, None),
            YoloDecision::On
        );
    }

    #[test]
    fn launch_permission_no_policy_keeps_the_mode_of_the_session() {
        for agent in [AgentId::Claude, AgentId::Codex] {
            assert_eq!(
                launch_permission_decision(&sess_yolo(agent, false), false, None),
                YoloDecision::Off
            );
            assert_eq!(
                launch_permission_decision(&sess_yolo(agent, true), false, None),
                YoloDecision::On
            );
        }
        // An agent whose files do not record the mode resumes normally.
        assert_eq!(
            launch_permission_decision(&sess_yolo(AgentId::Gemini, true), false, None),
            YoloDecision::Off
        );
    }

    #[test]
    fn a_translated_fork_keeps_the_mode_of_its_source() {
        assert_eq!(
            launch_permission_decision_for_agent(AgentId::Codex, false, None, true),
            YoloDecision::On
        );
        assert_eq!(
            launch_permission_decision_for_agent(AgentId::Codex, false, None, false),
            YoloDecision::Off
        );
        assert_eq!(
            launch_permission_decision_for_agent(
                AgentId::Codex,
                false,
                Some(PermissionPolicy::AlwaysNormal),
                true
            ),
            YoloDecision::Off
        );
    }

    #[test]
    fn launch_permission_always_policies_do_not_prompt() {
        assert_eq!(
            launch_permission_decision(
                &sess_yolo(AgentId::Claude, false),
                false,
                Some(PermissionPolicy::AlwaysYolo)
            ),
            YoloDecision::On
        );
        assert_eq!(
            launch_permission_decision(
                &sess_yolo(AgentId::Codex, true),
                false,
                Some(PermissionPolicy::AlwaysNormal)
            ),
            YoloDecision::Off
        );
    }

    #[test]
    fn launch_permission_inherit_known_uses_stored_for_detecting_agents() {
        assert_eq!(
            launch_permission_decision(
                &sess_yolo(AgentId::Codex, true),
                false,
                Some(PermissionPolicy::InheritKnown)
            ),
            YoloDecision::On
        );
        assert_eq!(
            launch_permission_decision(
                &sess_yolo(AgentId::Codex, false),
                false,
                Some(PermissionPolicy::InheritKnown)
            ),
            YoloDecision::Off
        );
        assert_eq!(
            launch_permission_decision(
                &sess_yolo(AgentId::Claude, true),
                false,
                Some(PermissionPolicy::InheritKnown)
            ),
            YoloDecision::On
        );
    }

    #[test]
    fn launch_permission_off_for_non_yolo_agents() {
        assert_eq!(
            launch_permission_decision(&sess_yolo(AgentId::OpenCode, false), false, None),
            YoloDecision::Off
        );
        assert_eq!(
            launch_permission_decision(&sess_yolo(AgentId::CopilotVscode, false), false, None),
            YoloDecision::Off
        );
    }

    #[test]
    fn can_fork_reflects_adapter_support() {
        assert!(can_fork(&sess(AgentId::Claude, "a", "/tmp")));
        assert!(can_fork(&sess(AgentId::Codex, "b", "/tmp")));
    }

    #[test]
    fn fork_argv_builds_native_fork_command() {
        let c = sess(AgentId::Claude, "abc", "/tmp");
        assert_eq!(
            fork_argv(&c, None, None, false).unwrap(),
            vec!["claude", "--resume", "abc", "--fork-session"]
        );
        assert_eq!(
            fork_argv(&c, None, Some("mybranch"), false).unwrap(),
            vec![
                "claude",
                "--resume",
                "abc",
                "--fork-session",
                "--name",
                "mybranch"
            ]
        );

        let x = sess(AgentId::Codex, "z9", "/tmp");
        assert_eq!(
            fork_argv(&x, None, None, false).unwrap(),
            vec!["codex", "fork", "z9"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn exec_of_missing_binary_errors_after_chdir() {
        let original = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let canon = std::fs::canonicalize(dir.path()).unwrap();

        let r = exec_in_dir(
            &["definitely-not-a-real-binary-xyzzy".to_string()],
            canon.to_str().unwrap(),
        );
        assert!(r.is_err(), "exec of a missing binary must return Err");
        assert_eq!(
            std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap(),
            canon,
            "chdir should have happened before the failed exec"
        );

        std::env::set_current_dir(&original).unwrap();
    }
}
