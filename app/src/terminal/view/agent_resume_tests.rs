use warp_core::SessionId;
use warpui::App;

use super::*;
use crate::ssh_manager::pane_sessions::{PaneSshSession, PaneSshSessions};
use crate::terminal::cli_agent_sessions::event::parse_event;
use crate::terminal::cli_agent_sessions::{
    CLIAgentInputState, CLIAgentSession, CLIAgentSessionContext, CLIAgentSessionStatus,
};
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

const ID: &str = "fc0c1ac9-86d7-4775-bf9a-0e7c0f461205";

fn initialize(app: &mut App) -> ViewHandle<TerminalView> {
    initialize_app_for_terminal_view(app);
    app.update(crate::last_cli_agent::init);
    app.add_singleton_model(|_| PaneSshSessions::default());
    app.add_singleton_model(|_| PaneAgentSessions::default());
    let terminal = add_window_with_terminal(app, None);
    terminal.update(app, |_, ctx| {
        crate::last_cli_agent::register_pane(ctx.view_id(), &[1], ctx)
    });
    terminal
}

fn prompt(session_id: SessionId) -> BlockMetadata {
    BlockMetadata::new(Some(session_id), Some("/srv/app".to_string()))
}

fn stored(id: &str) -> PaneAgentSession {
    PaneAgentSession {
        agent: CLIAgent::Claude,
        session_id: Uuid::parse_str(id).ok(),
        title: Some("Fix login".to_string()),
        launch: LaunchCommand::default(),
    }
}

fn start_claude(ctx: &mut ViewContext<TerminalView>) {
    let view_id = ctx.view_id();
    CLIAgentSessionsModel::handle(ctx).update(ctx, |model, ctx| {
        model.set_session(
            view_id,
            CLIAgentSession {
                agent: CLIAgent::Claude,
                status: CLIAgentSessionStatus::InProgress,
                session_context: CLIAgentSessionContext::default(),
                input_state: CLIAgentInputState::Closed,
                should_auto_toggle_input: false,
                listener: None,
                plugin_version: None,
                remote_host: None,
                draft_text: None,
                custom_command_prefix: None,
                received_rich_notification: false,
            },
            ctx,
        )
    });
}

fn report_session_id(view: &mut TerminalView, id: &str, ctx: &mut ViewContext<TerminalView>) {
    let body = serde_json::json!({
        "v": 1, "agent": "claude", "event": "prompt_submit", "session_id": id,
    });
    let event = parse_event(Some("warp://cli-agent"), &body.to_string()).unwrap();
    let view_id = ctx.view_id();
    CLIAgentSessionsModel::handle(ctx).update(ctx, |model, ctx| {
        model.update_from_event(view_id, &event, ctx)
    });
    view.remember_running_agent(None, ctx);
}

#[test]
fn a_running_conversation_is_remembered_until_the_agent_exits() {
    App::test((), |mut app| async move {
        let terminal = initialize(&mut app);
        terminal.update(&mut app, |view, ctx| {
            start_claude(ctx);
            view.remember_running_agent(Some("✳ Fix login"), ctx);
            report_session_id(view, ID, ctx);
            assert_eq!(
                PaneAgentSessions::session(ctx.view_id(), ctx),
                Some(stored(ID))
            );

            report_session_id(view, "x; rm -rf ~", ctx);
            let command = PaneAgentSessions::session(ctx.view_id(), ctx)
                .and_then(|session| session.resume_command());
            assert_eq!(command.as_deref(), Some("claude --resume"));

            view.forget_finished_agent(ctx);
            assert_eq!(PaneAgentSessions::session(ctx.view_id(), ctx), None);
        });
    })
}

#[test]
fn a_local_conversation_is_offered_at_the_first_prompt() {
    App::test((), |mut app| async move {
        let terminal = initialize(&mut app);
        terminal.update(&mut app, |view, ctx| {
            PaneAgentSessions::set(ctx.view_id(), Some(stored(ID)), ctx);
            view.restore_agent_session(ctx);
            assert_eq!(view.terminal_title_from_shell(), "Fix login");
            view.handle_ssh_manager_precmd(&prompt(1.into()), ctx);
            assert!(view.agent_resume.banner.is_some());

            view.forget_finished_agent(ctx);
            assert_eq!(
                PaneAgentSessions::session(ctx.view_id(), ctx),
                Some(stored(ID)),
                "other commands must not lose the conversation"
            );
            view.forget_agent_from_last_run(ctx);
            assert!(view.agent_resume.banner.is_none());
            assert_eq!(PaneAgentSessions::session(ctx.view_id(), ctx), None);
        });
    })
}

#[test]
fn a_remote_conversation_is_offered_only_on_the_reconnected_host() {
    App::test((), |mut app| async move {
        let terminal = initialize(&mut app);
        terminal.update(&mut app, |view, ctx| {
            let ssh = PaneSshSession {
                profile_id: None,
                target: "root@remote".to_string(),
                directory: Some("/srv/app".to_string()),
            };
            PaneSshSessions::set(ctx.view_id(), Some(ssh), ctx);
            PaneAgentSessions::set(ctx.view_id(), Some(stored(ID)), ctx);
            view.restore_ssh_session(ctx);
            view.restore_agent_session(ctx);
            let (local, remote) = (1.into(), 2.into());

            view.handle_ssh_manager_precmd(&prompt(local), ctx);
            assert!(view.agent_resume.banner.is_none());

            view.active_block_metadata = Some(prompt(local));
            view.handle_ssh_manager_block_started("ssh root@remote", "ssh root@remote", ctx);
            view.handle_ssh_manager_precmd(&prompt(remote), ctx);
            assert!(
                view.agent_resume.banner.is_none(),
                "the shell isn't in the conversation's directory yet"
            );
            view.handle_ssh_manager_block_started("cd -- /srv/app", "cd -- /srv/app", ctx);
            view.handle_ssh_manager_precmd(&prompt(remote), ctx);
            assert!(view.agent_resume.banner.is_some());
        });
    })
}

fn reconnect_and_prompt_in(app: &mut App, directory: &str) -> ViewHandle<TerminalView> {
    let terminal = initialize(app);
    terminal.update(app, |view, ctx| {
        let ssh = PaneSshSession {
            profile_id: None,
            target: "root@remote".to_string(),
            directory: Some("/srv/app".to_string()),
        };
        PaneSshSessions::set(ctx.view_id(), Some(ssh), ctx);
        PaneAgentSessions::set(ctx.view_id(), Some(stored(ID)), ctx);
        view.restore_ssh_session(ctx);
        view.restore_agent_session(ctx);
        let (local, remote) = (1.into(), 2.into());

        view.handle_ssh_manager_precmd(&prompt(local), ctx);
        view.reconnect_ssh(true, ctx);
        view.active_block_metadata = Some(prompt(local));
        let ssh = "ssh root@remote";
        view.handle_ssh_manager_block_started(ssh, ssh, ctx);
        view.handle_ssh_manager_precmd(&prompt(remote), ctx);
        assert!(view.agent_resume.from_last_run.is_some());

        view.handle_ssh_manager_block_started("cd -- /srv/app", "cd -- /srv/app", ctx);
        // The test shell never runs the pending commands, so they stay in the input.
        view.input.update(ctx, |input, ctx| {
            input.clear_buffer_and_reset_undo_stack(ctx)
        });
        let prompt = BlockMetadata::new(Some(remote), Some(directory.to_string()));
        view.handle_ssh_manager_precmd(&prompt, ctx);
    });
    terminal
}

#[test]
fn reconnecting_resumes_the_conversation_in_its_directory() {
    App::test((), |mut app| async move {
        let terminal = reconnect_and_prompt_in(&mut app, "/srv/app");
        terminal.update(&mut app, |view, ctx| {
            assert!(view.agent_resume.from_last_run.is_none());
            assert!(view.agent_resume.banner.is_none());
            assert_eq!(
                view.input.as_ref(ctx).buffer_text(ctx),
                format!("claude --resume {ID}")
            );
        });
    })
}

#[test]
fn reconnecting_only_offers_the_conversation_when_its_directory_is_gone() {
    App::test((), |mut app| async move {
        let terminal = reconnect_and_prompt_in(&mut app, "/root");
        terminal.update(&mut app, |view, _| {
            assert!(view.agent_resume.banner.is_some());
        });
    })
}

#[test]
fn resume_commands_and_titles_per_agent() {
    let codex = PaneAgentSession {
        agent: CLIAgent::Codex,
        ..stored(ID)
    };
    assert_eq!(codex.resume_command(), Some(format!("codex resume {ID}")));
    assert_eq!(stored(ID).description(), "Claude Code: Fix login");
    assert_eq!(conversation_title(CLIAgent::Claude, "✳ Claude Code"), None);
    assert_eq!(conversation_title(CLIAgent::Codex, "codex"), None);
    assert_eq!(
        conversation_title(CLIAgent::Claude, "⠂ 앱 런칭 준비").as_deref(),
        Some("앱 런칭 준비")
    );
}

#[test]
fn resuming_keeps_the_wrapper_and_permission_flags() {
    let resume = |agent, command: &str| {
        PaneAgentSession {
            agent,
            launch: LaunchCommand::parse(agent, command),
            ..stored(ID)
        }
        .resume_command()
        .unwrap()
    };
    for (agent, command, expected) in [
        (CLIAgent::Codex, "codex", format!("codex resume {ID}")),
        (
            CLIAgent::Codex,
            "codex-proxy resume 01a2bf10-6aa3-7872-adb7-f19e6a158600",
            format!("codex-proxy resume {ID}"),
        ),
        (
            CLIAgent::Claude,
            "FOO=1 claude-proxy --dangerously-skip-permissions 'fix it'",
            format!("claude-proxy --resume {ID} --dangerously-skip-permissions"),
        ),
        (
            CLIAgent::Claude,
            "claude 'what does --dangerously-skip-permissions do'",
            format!("claude --resume {ID}"),
        ),
        (
            CLIAgent::Claude,
            "npx claude",
            format!("claude --resume {ID}"),
        ),
        (
            CLIAgent::Claude,
            "claude;reboot",
            format!("claude --resume {ID}"),
        ),
    ] {
        assert_eq!(resume(agent, command), expected, "{command}");
    }
}

#[test]
fn sessions_saved_without_a_launch_command_still_load() {
    let saved = format!(r#"{{"agent":"Claude","session_id":"{ID}","title":"Fix login"}}"#);
    let session: PaneAgentSession = serde_json::from_str(&saved).unwrap();
    assert_eq!(session, stored(ID));
}

#[test]
fn resumed_conversation_is_known_from_the_command() {
    let id = Uuid::parse_str(ID).ok();
    for (agent, command, expected) in [
        (CLIAgent::Codex, format!("codex-proxy resume {ID}"), id),
        (CLIAgent::Claude, format!("claude --resume {ID} --yolo"), id),
        (CLIAgent::Codex, "codex resume --last".to_string(), None),
        (CLIAgent::Codex, format!("codex {ID}"), None),
        (CLIAgent::Claude, "claude --resume".to_string(), None),
    ] {
        assert_eq!(resumed_session_id(agent, &command), expected, "{command}");
    }
}
