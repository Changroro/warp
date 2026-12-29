//! Fork: remembers which conversation a pane's CLI agent was in, and offers to resume it after Warp
//! restarts, since quitting Warp kills the agent before it can print its own resume command.

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use warp_core::ui::icons::Icon;
use warp_core::ui::theme::color::internal_colors;
use warpui::elements::{
    Border, ConstrainedBox, Container, CornerRadius, CrossAxisAlignment, Expanded, Flex, Hoverable,
    MainAxisSize, MouseStateHandle, ParentElement, Radius, Text,
};
use warpui::fonts::{Properties, Weight};
use warpui::platform::Cursor;
use warpui::{
    AppContext, Element, Entity, SingletonEntity, TypedActionView, View, ViewContext, ViewHandle,
};

use super::{RichContentInsertionPosition, TerminalView};
use crate::Appearance;
use crate::ssh_manager::pane_sessions::{PaneState, PaneStates};
use crate::ssh_manager::reconnect_banner::render_button;
use crate::terminal::cli_agent::CLIAgent;
use crate::terminal::cli_agent_sessions::CLIAgentSessionsModel;
use crate::terminal::model::block::BlockMetadata;

/// The conversation a pane's CLI agent is in, or was in when Warp last quit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAgentSession {
    agent: CLIAgent,
    /// Missing when the agent doesn't report it.
    #[serde(default)]
    session_id: Option<Uuid>,
    #[serde(default)]
    title: Option<String>,
    /// How the user started the agent, when it differs from the agent's plain command.
    #[serde(default)]
    launch: LaunchCommand,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct LaunchCommand {
    /// A wrapper around the agent, such as `codex-proxy`.
    program: Option<String>,
    permission_flags: Vec<String>,
}

/// Flags that must be given again on resume, since the agents don't save them with a conversation.
const PERMISSION_FLAGS: &[&str] = &[
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--dangerously-bypass-approvals-and-sandbox",
    "--yolo",
];

impl LaunchCommand {
    /// Reads the command that started `agent`. Only wrappers named after the agent count, because
    /// other launchers may not pass the resume arguments on.
    fn parse(agent: CLIAgent, command: &str) -> Self {
        let mut words = command
            .split_whitespace()
            .skip_while(|word| word.contains('=') && !word.starts_with('-'));
        let prefix = agent.command_prefix();
        let program = words.next().filter(|program| {
            *program != prefix
                && program
                    .rsplit('/')
                    .next()
                    .is_some_and(|name| name.starts_with(prefix))
                && program
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./~".contains(c))
        });
        Self {
            program: program.map(str::to_string),
            permission_flags: words
                // A quoted prompt may mention these flags without using them.
                .take_while(|word| !word.contains(['"', '\'']))
                .filter(|word| PERMISSION_FLAGS.contains(word))
                .map(str::to_string)
                .collect(),
        }
    }
}

pub type PaneAgentSessions = PaneStates<PaneAgentSession>;

impl PaneState for PaneAgentSession {
    const FILE_NAME: &'static str = "pane-agent-sessions.json";
}

impl PaneAgentSession {
    /// Without a known conversation this opens the agent's own list of recent ones.
    fn resume_command(&self) -> Option<String> {
        let program = self.launch.program.as_deref();
        let mut command = vec![
            program.unwrap_or(self.agent.command_prefix()).to_string(),
            resume_argument(self.agent)?.to_string(),
        ];
        command.extend(self.session_id.map(|id| id.to_string()));
        command.extend(self.launch.permission_flags.iter().cloned());
        Some(command.join(" "))
    }

    fn description(&self) -> String {
        let agent = self.agent.display_name();
        match &self.title {
            Some(title) => format!("{agent}: {title}"),
            None => agent.to_string(),
        }
    }
}

fn resumed_session_id(agent: CLIAgent, command: &str) -> Option<Uuid> {
    let argument = resume_argument(agent)?;
    let mut words = command.split_whitespace();
    words.find(|word| *word == argument)?;
    Uuid::parse_str(words.next()?).ok()
}

fn resume_argument(agent: CLIAgent) -> Option<&'static str> {
    match agent {
        CLIAgent::Claude => Some("--resume"),
        CLIAgent::Codex => Some("resume"),
        CLIAgent::Gemini
        | CLIAgent::Amp
        | CLIAgent::Droid
        | CLIAgent::OpenCode
        | CLIAgent::Copilot
        | CLIAgent::Pi
        | CLIAgent::OhMyPi
        | CLIAgent::Auggie
        | CLIAgent::CursorCli
        | CLIAgent::Goose
        | CLIAgent::Hermes
        | CLIAgent::Vibe
        | CLIAgent::Antigravity
        | CLIAgent::Grok
        | CLIAgent::Kiro
        | CLIAgent::Muse
        | CLIAgent::WarpTui
        | CLIAgent::Unknown => None,
    }
}

/// The conversation's name in a terminal title, without the agent's leading status symbol.
fn conversation_title(agent: CLIAgent, terminal_title: &str) -> Option<String> {
    let title = terminal_title
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim_end();
    let is_generic = title.is_empty()
        || title.eq_ignore_ascii_case(agent.display_name())
        || title.eq_ignore_ascii_case(agent.command_prefix());
    (!is_generic).then(|| title.to_string())
}

#[derive(Default)]
pub(super) struct AgentResumeState {
    /// The conversation from the last run, until it is resumed, replaced, or dismissed.
    from_last_run: Option<PaneAgentSession>,
    banner: Option<ViewHandle<AgentResumeBanner>>,
}

impl TerminalView {
    /// Brings back which conversation this pane's agent was in when Warp last quit.
    pub fn restore_agent_session(&mut self, ctx: &mut ViewContext<Self>) {
        self.agent_resume.from_last_run = PaneAgentSessions::session(ctx.view_id(), ctx);
    }

    /// Remembers the running agent's conversation. `terminal_title` is a title the agent just set.
    pub(super) fn remember_running_agent(
        &mut self,
        terminal_title: Option<&str>,
        ctx: &mut ViewContext<Self>,
    ) {
        let Some((agent, session_id)) = CLIAgentSessionsModel::as_ref(ctx)
            .session(ctx.view_id())
            .map(|session| (session.agent, session.session_context.session_id.as_deref()))
        else {
            return;
        };
        if resume_argument(agent).is_none() {
            return;
        }
        let command = self
            .model
            .lock()
            .block_list()
            .active_block()
            .command_to_string();
        // Any program can print the id, and it ends up in a command, so only a UUID is accepted.
        // Codex reports the id of a resumed conversation only after the next prompt.
        let session_id = session_id
            .and_then(|id| Uuid::parse_str(id).ok())
            .or_else(|| resumed_session_id(agent, &command));
        self.dismiss_agent_resume(ctx);
        let title = match terminal_title.filter(|title| !title.trim().is_empty()) {
            Some(title) => conversation_title(agent, title),
            None => PaneAgentSessions::session(ctx.view_id(), ctx)
                .filter(|previous| {
                    previous.agent == agent
                        && (previous.session_id.is_none() || previous.session_id == session_id)
                })
                .and_then(|previous| previous.title),
        };
        let session = PaneAgentSession {
            agent,
            session_id,
            title,
            launch: LaunchCommand::parse(agent, &command),
        };
        PaneAgentSessions::set(ctx.view_id(), Some(session), ctx);
    }

    /// Forgets the conversation of an agent that exited while Warp was running.
    pub(super) fn forget_finished_agent(&mut self, ctx: &mut ViewContext<Self>) {
        if CLIAgentSessionsModel::as_ref(ctx)
            .session(ctx.view_id())
            .is_some()
        {
            PaneAgentSessions::set(ctx.view_id(), None, ctx);
        }
    }

    /// Drops the conversation from the last run for good.
    pub(super) fn forget_agent_from_last_run(&mut self, ctx: &mut ViewContext<Self>) {
        if self.agent_resume.from_last_run.is_some() {
            self.dismiss_agent_resume(ctx);
            PaneAgentSessions::set(ctx.view_id(), None, ctx);
        }
    }

    pub(super) fn has_agent_to_resume(&self) -> bool {
        self.agent_resume
            .from_last_run
            .as_ref()
            .is_some_and(|session| session.resume_command().is_some())
    }

    pub(super) fn agent_from_last_run_description(&self) -> Option<String> {
        Some(self.agent_resume.from_last_run.as_ref()?.description())
    }

    pub(super) fn agent_from_last_run_title(&self) -> Option<String> {
        self.agent_resume.from_last_run.as_ref()?.title.clone()
    }

    /// Offers to resume the conversation at the first prompt of the shell the agent ran in.
    pub(super) fn show_agent_resume_banner(
        &mut self,
        block_metadata: &BlockMetadata,
        ctx: &mut ViewContext<Self>,
    ) {
        if self.agent_resume.banner.is_some() || !self.is_shell_from_last_run(block_metadata) {
            return;
        }
        let Some(session) = self.agent_resume.from_last_run.as_ref() else {
            return;
        };
        let Some(command) = session.resume_command() else {
            return;
        };
        let description = session.description();
        // The command would be appended to whatever the user is typing and run with it.
        if self.take_resume_after_reconnect(block_metadata)
            && self.input.as_ref(ctx).buffer_text(ctx).trim().is_empty()
        {
            self.dismiss_agent_resume(ctx);
            self.execute_command_or_set_pending(&command, ctx);
            return;
        }
        let banner = ctx.add_typed_action_view(|_| AgentResumeBanner {
            description,
            command,
            resume_mouse_state: Default::default(),
            close_mouse_state: Default::default(),
        });
        ctx.subscribe_to_view(&banner, |me, _, event, ctx| match event {
            AgentResumeBannerEvent::Resume(command) => {
                me.dismiss_agent_resume(ctx);
                me.execute_command_or_set_pending(command, ctx);
            }
            AgentResumeBannerEvent::Dismissed => me.forget_agent_from_last_run(ctx),
        });
        self.insert_rich_content(
            None,
            banner.clone(),
            None,
            RichContentInsertionPosition::Append {
                insert_below_long_running_block: true,
            },
            ctx,
        );
        self.agent_resume.banner = Some(banner);
    }

    fn dismiss_agent_resume(&mut self, ctx: &mut ViewContext<Self>) {
        self.agent_resume.from_last_run = None;
        if let Some(banner) = self.agent_resume.banner.take() {
            self.remove_rich_content_view(banner.id());
            ctx.notify();
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum AgentResumeBannerAction {
    Resume,
    Dismiss,
}

pub(super) enum AgentResumeBannerEvent {
    Resume(String),
    Dismissed,
}

pub(super) struct AgentResumeBanner {
    description: String,
    command: String,
    resume_mouse_state: MouseStateHandle,
    close_mouse_state: MouseStateHandle,
}

impl Entity for AgentResumeBanner {
    type Event = AgentResumeBannerEvent;
}

impl View for AgentResumeBanner {
    fn ui_name() -> &'static str {
        "AgentResumeBanner"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        let appearance = Appearance::as_ref(app);
        let theme = appearance.theme();
        let muted = theme.sub_text_color(theme.background()).into_solid();
        let text = Flex::column()
            .with_main_axis_size(MainAxisSize::Min)
            .with_spacing(2.)
            .with_child(
                Text::new_inline(self.description.clone(), appearance.ui_font_family(), 13.)
                    .with_color(theme.active_ui_text_color().into_solid())
                    .with_style(Properties::default().weight(Weight::Semibold))
                    .finish(),
            )
            .with_child(
                Text::new(
                    self.command.clone(),
                    appearance.monospace_font_family(),
                    11.5,
                )
                .soft_wrap(true)
                .with_color(muted)
                .finish(),
            )
            .finish();
        let close = Hoverable::new(self.close_mouse_state.clone(), move |_| {
            ConstrainedBox::new(Icon::X.to_warpui_icon(muted.into()).finish())
                .with_width(16.)
                .with_height(16.)
                .finish()
        })
        .with_cursor(Cursor::PointingHand)
        .on_click(|ctx, _, _| ctx.dispatch_typed_action(AgentResumeBannerAction::Dismiss))
        .finish();
        let row = Flex::row()
            .with_main_axis_size(MainAxisSize::Max)
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_spacing(12.)
            .with_child(Expanded::new(1., text).finish())
            .with_child(render_button(
                "Resume".to_string(),
                true,
                self.resume_mouse_state.clone(),
                AgentResumeBannerAction::Resume,
                appearance,
            ))
            .with_child(close)
            .finish();
        Container::new(
            Container::new(row)
                .with_background(internal_colors::fg_overlay_1(theme))
                .with_border(Border::all(1.).with_border_fill(theme.outline()))
                .with_corner_radius(CornerRadius::with_all(Radius::Pixels(8.)))
                .with_horizontal_padding(14.)
                .with_vertical_padding(12.)
                .finish(),
        )
        .with_horizontal_padding(12.)
        .with_vertical_padding(8.)
        .finish()
    }
}

impl TypedActionView for AgentResumeBanner {
    type Action = AgentResumeBannerAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        ctx.emit(match action {
            AgentResumeBannerAction::Resume => AgentResumeBannerEvent::Resume(self.command.clone()),
            AgentResumeBannerAction::Dismiss => AgentResumeBannerEvent::Dismissed,
        });
    }
}

#[cfg(test)]
#[path = "agent_resume_tests.rs"]
mod tests;
