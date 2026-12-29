use std::path::PathBuf;
use std::time::Duration;

use chrono::Local;
use instant::Instant;
use settings::Setting as _;
use uuid::Uuid;
use warp_core::SessionId;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::theme::color::internal_colors;
use warp_core::ui::theme::{AnsiColorIdentifier, Fill as ThemeFill};
use warpui::r#async::Timer;
use warpui::clipboard::ClipboardContent;
use warpui::elements::{
    Border, Container, CrossAxisAlignment, Expanded, Flex, MainAxisSize, ParentElement, Text,
};
use warpui::fonts::{Properties, Weight};
use warpui::text_layout::ClipConfig;
use warpui::{AppContext, Element, EntityId, SingletonEntity as _, ViewContext, ViewHandle};
use warpui_extras::secure_storage::AppContextExt as _;
use zeroize::Zeroizing;

use super::{
    BRACKETED_PASTE_PREFIX, BRACKETED_PASTE_SUFFIX, RichContentInsertionPosition, TerminalView,
};
use crate::settings::SshSettings;
use crate::ssh_manager::control_master::{
    MAX_UPLOAD_BYTES, new_control_path, remote_image_path, upload, with_control_master,
};
use crate::ssh_manager::open_connections::SshOpenConnections;
use crate::ssh_manager::pane_sessions::{PaneSshSession, PaneSshSessions};
use crate::ssh_manager::profile::{SshHostProfile, shell_quote_arg, ssh_profile_password_key};
use crate::ssh_manager::reconnect::{
    AUTO_RECONNECT_DELAY, DisconnectReason, MAX_AUTO_RECONNECT_ATTEMPTS, STABLE_CONNECTION,
    disconnect_reason,
};
use crate::ssh_manager::reconnect_banner::{
    AutoReconnectCountdown, SshReconnectBanner, SshReconnectBannerEvent,
};
use crate::ssh_manager::ssh_command::{
    SSH_PROFILE_WARPIFY_DISABLED_COMMAND_TTL, normalize_ssh_command, same_ssh_command,
    ssh_command_target,
};
use crate::ssh_manager::ui::{
    ansi_color, badge_label, host_color, render_badge, render_chip, render_dot,
};
use crate::ssh_manager::{SshManagerAction, askpass};
use crate::terminal::model::block::BlockMetadata;
use crate::terminal::warpify::settings::WarpifySettings;
use crate::workspace::WorkspaceAction;

/// Per-terminal state for a connection started from the SSH manager.
#[derive(Default)]
pub(super) struct SshProfileSessionState {
    warpification_enabled_at_arm: bool,
    warpify_disabled_command: Option<String>,
    connection: Option<SshConnectionWatch>,
    reconnect_banner: Option<ViewHandle<SshReconnectBanner>>,
    remembered: Option<RememberedSsh>,
}

/// The running `ssh` whose host and directory are kept in [`PaneSshSessions`].
struct RememberedSsh {
    local_session_id: SessionId,
    /// The first remote shell. Shells nested inside it don't move the remembered directory.
    remote_session_id: Option<SessionId>,
}

/// The SSH command this terminal ran from the SSH manager, kept so it can be rerun after the
/// connection ends.
struct SshConnectionWatch {
    command: String,
    profile_id: Option<Uuid>,
    /// Shown to the user: the profile name, or the quick-connect arguments.
    target: String,
    control_path: Option<PathBuf>,
    /// The local shell's session while the command runs. A precmd from it means ssh has exited,
    /// whether or not the remote shell was Warpified in between.
    local_session_id: Option<SessionId>,
    started_at: Option<Instant>,
    /// Remote directory to `cd` into once the remote shell is ready, on every (re)connect.
    startup_directory: Option<String>,
    startup_directory_sent: bool,
    startup_directory_entered: bool,
    /// Whether to resume the agent conversation from the last run once in the startup directory.
    resume_agent: bool,
    /// Whether to read the host's WarpOss tabs once the remote shell is ready.
    read_remote_sessions_when_ready: bool,
    disconnected: bool,
    /// The connection was up when Warp last quit and hasn't been reopened.
    from_last_run: bool,
    /// Automatic reconnects since the connection was last stable.
    attempt: u32,
    /// Bumped to cancel a pending automatic reconnect.
    reconnect_generation: u64,
}

impl SshConnectionWatch {
    fn new(
        command: String,
        profile_id: Option<Uuid>,
        target: String,
        control_path: Option<PathBuf>,
        startup_directory: Option<String>,
    ) -> Self {
        Self {
            command,
            profile_id,
            target,
            control_path,
            local_session_id: None,
            started_at: None,
            startup_directory,
            startup_directory_sent: false,
            startup_directory_entered: false,
            resume_agent: false,
            read_remote_sessions_when_ready: false,
            disconnected: false,
            from_last_run: false,
            attempt: 0,
            reconnect_generation: 0,
        }
    }
}

/// How many characters of recent output to scan for ssh's disconnect message.
const DISCONNECT_SCAN_CHARS: usize = 600;
const SESSION_BAR_HEIGHT: f32 = 34.;
const CONTROL_PATH_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const CONTROL_PATH_ATTEMPTS: u32 = 30;

/// Turns a `command ssh ...` command into the one to run, plus the ControlMaster socket Warp owns
/// for it.
///
/// With SSH Warpification on, the command goes through Warp's `ssh` shell wrapper instead: the
/// wrapper owns the ControlMaster, and only wrapper sessions get the SSH extension that provides
/// remote file browsing.
fn connection_command(command: String, through_wrapper: bool) -> (String, Option<PathBuf>) {
    if through_wrapper {
        let command = command
            .strip_prefix("command ")
            .unwrap_or(&command)
            .to_string();
        return (command, None);
    }
    match new_control_path() {
        Some(control_path) => (
            with_control_master(&command, &control_path),
            Some(control_path),
        ),
        None => (command, None),
    }
}

fn last_chars(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars().rev().take(max_chars).collect::<Vec<_>>();
    chars.reverse();
    chars.into_iter().collect()
}

impl TerminalView {
    /// The saved SSH profile this terminal is connected to through the SSH manager, or was when
    /// Warp last quit.
    pub fn connected_ssh_profile_id(&self) -> Option<Uuid> {
        self.ssh_profile
            .connection
            .as_ref()
            .filter(|connection| !connection.disconnected || connection.from_last_run)
            .and_then(|connection| connection.profile_id)
    }

    /// The remote directory of the connection from [`Self::connected_ssh_profile_id`].
    pub fn ssh_directory(&self) -> Option<String> {
        match self.connection_from_last_run() {
            Some(connection) => connection.startup_directory.clone(),
            None => self.pwd(),
        }
    }

    /// Whether the prompt is in the shell this pane was in when Warp last quit: the local one, or
    /// for an SSH pane the reconnected remote one, once it is back in its directory.
    pub(super) fn is_shell_from_last_run(&self, block_metadata: &BlockMetadata) -> bool {
        let Some(session_id) = block_metadata.session_id() else {
            return false;
        };
        self.ssh_profile
            .connection
            .as_ref()
            .is_none_or(|connection| {
                !connection.disconnected
                    && connection.local_session_id != Some(session_id)
                    && (connection.startup_directory_entered
                        || connection.startup_directory.is_none())
            })
    }

    /// Whether reconnecting can also resume the agent conversation from the last run. Only a
    /// Warpified remote shell reports when it is ready for the command.
    fn reconnect_resumes_agent(&self, ctx: &AppContext) -> bool {
        self.has_agent_to_resume()
            && *WarpifySettings::as_ref(ctx)
                .enable_ssh_warpification
                .value()
    }

    /// Whether the user asked for the conversation along with this connection and the prompt is
    /// where it can run. True once per connection.
    pub(super) fn take_resume_after_reconnect(&mut self, block_metadata: &BlockMetadata) -> bool {
        let Some(connection) = self.ssh_profile.connection.as_mut() else {
            return false;
        };
        std::mem::take(&mut connection.resume_agent)
            && connection
                .startup_directory
                .as_deref()
                .is_none_or(|directory| {
                    block_metadata.current_working_directory() == Some(directory)
                })
    }

    fn connection_from_last_run(&self) -> Option<&SshConnectionWatch> {
        self.ssh_profile
            .connection
            .as_ref()
            .filter(|connection| connection.from_last_run)
    }

    /// `host:directory` of an SSH session from the last run that hasn't been reopened yet.
    pub(super) fn unreconnected_ssh_location(&self) -> Option<String> {
        let connection = self.connection_from_last_run()?;
        Some(match &connection.startup_directory {
            Some(directory) => format!("{}:{directory}", connection.target),
            None => connection.target.clone(),
        })
    }

    /// Like [`Self::unreconnected_ssh_location`], but short enough for a tab: the directory's name,
    /// then the host.
    pub(super) fn unreconnected_ssh_title(&self) -> Option<String> {
        let connection = self.connection_from_last_run()?;
        let directory = connection
            .startup_directory
            .as_deref()
            .and_then(|directory| directory.trim_end_matches('/').rsplit('/').next())
            .filter(|name| !name.is_empty());
        Some(match directory {
            Some(name) => format!("{name} · {}", connection.target),
            None => connection.target.clone(),
        })
    }

    /// Brings back what this pane's SSH session was when Warp last quit, without connecting.
    pub fn restore_ssh_session(&mut self, ctx: &mut ViewContext<Self>) {
        if self.ssh_profile.connection.is_some() || self.ssh_profile.remembered.is_some() {
            return;
        }
        let Some(session) = PaneSshSessions::session(ctx.view_id(), ctx) else {
            return;
        };
        let mut connection = SshConnectionWatch::new(
            format!("ssh {}", session.target),
            session.profile_id,
            session.target,
            None,
            session.directory,
        );
        connection.disconnected = true;
        connection.from_last_run = true;
        self.ssh_profile.connection = Some(connection);
        ctx.notify();
    }

    /// Remembers the host when an interactive `ssh` starts from the local shell.
    fn remember_ssh_start(
        &mut self,
        warpify_command: &str,
        is_watched: bool,
        ctx: &mut ViewContext<Self>,
    ) {
        let Some(local_session_id) = self.active_block_session_id() else {
            return;
        };
        if self
            .ssh_profile
            .remembered
            .as_ref()
            .is_some_and(|ssh| ssh.local_session_id != local_session_id)
        {
            return;
        }
        let watched = self
            .ssh_profile
            .connection
            .as_ref()
            .filter(|_| is_watched)
            .map(|connection| PaneSshSession {
                profile_id: connection.profile_id,
                target: connection.target.clone(),
                directory: connection.startup_directory.clone(),
            });
        let Some(session) = watched.or_else(|| {
            ssh_command_target(warpify_command)?;
            let args = normalize_ssh_command(warpify_command).strip_prefix("ssh ")?;
            Some(PaneSshSession {
                profile_id: None,
                target: args.trim().to_string(),
                directory: None,
            })
        }) else {
            return;
        };
        if !is_watched && self.connection_from_last_run().is_some() {
            self.remove_ssh_reconnect_banner();
            self.ssh_profile.connection = None;
            self.forget_agent_from_last_run(ctx);
        }
        self.ssh_profile.remembered = Some(RememberedSsh {
            local_session_id,
            remote_session_id: None,
        });
        PaneSshSessions::set(ctx.view_id(), Some(session), ctx);
    }

    /// Follows the remote shell's directory, and forgets the session once the user leaves it. A
    /// session the network dropped is still remembered.
    fn remember_ssh_prompt(&mut self, block_metadata: &BlockMetadata, ctx: &mut ViewContext<Self>) {
        let (Some(ssh), Some(session_id)) = (
            self.ssh_profile.remembered.as_mut(),
            block_metadata.session_id(),
        ) else {
            return;
        };
        if session_id == ssh.local_session_id {
            self.ssh_profile.remembered = None;
            if !self
                .recent_disconnect_reason()
                .is_some_and(|reason| reason.is_network_failure)
            {
                PaneSshSessions::set(ctx.view_id(), None, ctx);
            }
            return;
        }
        if *ssh.remote_session_id.get_or_insert(session_id) != session_id {
            return;
        }
        if let Some(directory) = block_metadata.current_working_directory()
            && let Some(session) = PaneSshSessions::session(ctx.view_id(), ctx)
        {
            let session = PaneSshSession {
                directory: Some(directory.to_string()),
                ..session
            };
            PaneSshSessions::set(ctx.view_id(), Some(session), ctx);
        }
    }

    fn recent_disconnect_reason(&self) -> Option<DisconnectReason> {
        let model = self.model.lock();
        let blocks = model.block_list().blocks();
        let recent_output = blocks
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(|block| last_chars(&block.output_to_string(), DISCONNECT_SCAN_CHARS))
            .collect::<Vec<_>>()
            .join("\n");
        disconnect_reason(&recent_output)
    }

    /// Handles a command starting. Returns whether `command` belongs to an SSH profile connection
    /// that has Warpification disabled, and if so suppresses the remote shell bootstrap until the
    /// command finishes.
    pub(super) fn handle_ssh_manager_block_started(
        &mut self,
        command: &str,
        warpify_command: &str,
        ctx: &mut ViewContext<Self>,
    ) -> bool {
        let local_session_id = self.active_block_session_id();
        let is_watched = self
            .ssh_profile
            .connection
            .as_ref()
            .is_some_and(|connection| {
                [command, warpify_command].into_iter().any(|command| {
                    normalize_ssh_command(command) == normalize_ssh_command(&connection.command)
                })
            });
        if let Some(connection) = self.ssh_profile.connection.as_mut()
            && is_watched
        {
            connection.local_session_id = local_session_id;
            connection.started_at = Some(Instant::now());
            connection.startup_directory_sent = false;
            connection.startup_directory_entered = false;
            connection.disconnected = false;
            connection.from_last_run = false;
            connection.reconnect_generation += 1;
            self.remove_ssh_reconnect_banner();
        } else if let Some(connection) = self.ssh_profile.connection.as_mut()
            && connection.disconnected
        {
            // The user moved on in the local shell, so don't rerun ssh under them.
            connection.reconnect_generation += 1;
        } else if let Some(connection) = self.ssh_profile.connection.as_mut() {
            connection.startup_directory_entered = connection.startup_directory_sent;
        }
        self.remember_ssh_start(warpify_command, is_watched, ctx);

        let suppress = !self.ssh_profile.warpification_enabled_at_arm
            && (self.ssh_profile_warpify_disabled_command_matches(command)
                || self.ssh_profile_warpify_disabled_command_matches(warpify_command));
        if suppress {
            self.model
                .lock()
                .ignore_bootstrapping_messages_until_command_finished();
            log::info!(
                "Suppressing SSH profile shell bootstrap because SSH Warpification is disabled"
            );
        }
        suppress
    }

    /// Runs `profile`'s SSH command in this terminal.
    pub fn connect_ssh_profile(&mut self, profile: &SshHostProfile, ctx: &mut ViewContext<Self>) {
        self.connect_ssh_profile_in(profile, None, ctx);
    }

    /// Runs `profile`'s SSH command in this terminal, then changes to `directory` on the host.
    /// The change needs a Warpified remote shell, which reports when it is ready for input.
    pub fn connect_ssh_profile_in(
        &mut self,
        profile: &SshHostProfile,
        directory: Option<String>,
        ctx: &mut ViewContext<Self>,
    ) {
        let enable_ssh_warpification = *WarpifySettings::as_ref(ctx)
            .enable_ssh_warpification
            .value();
        let (command, control_path) =
            connection_command(profile.to_ssh_command(), enable_ssh_warpification);
        let askpass_prefix = self
            .has_saved_ssh_password(profile.id, ctx)
            .then(|| askpass::env_prefix(profile))
            .flatten();
        log::info!(
            "Connecting SSH profile: profile_id={}, enable_ssh_warpification={enable_ssh_warpification}, saved_password={}",
            profile.id,
            askpass_prefix.is_some()
        );
        let command = format!("{}{command}", askpass_prefix.unwrap_or_default());
        self.arm_ssh_profile_connection(command.clone(), enable_ssh_warpification, ctx);
        self.ssh_profile.connection = Some(SshConnectionWatch::new(
            command.clone(),
            Some(profile.id),
            profile.name.clone(),
            control_path,
            directory,
        ));
        SshOpenConnections::connected(ctx.handle(), Some(profile.id), ctx);
        self.execute_command_or_set_pending(&command, ctx);
    }

    /// Runs `ssh` with the given arguments in this terminal.
    pub fn connect_ssh_destination(&mut self, args: String, ctx: &mut ViewContext<Self>) {
        let through_wrapper = *WarpifySettings::as_ref(ctx)
            .enable_ssh_warpification
            .value();
        let (command, control_path) =
            connection_command(format!("command ssh {args}"), through_wrapper);
        self.ssh_profile.connection = Some(SshConnectionWatch::new(
            command.clone(),
            None,
            args,
            control_path,
            None,
        ));
        SshOpenConnections::connected(ctx.handle(), None, ctx);
        self.execute_command_or_set_pending(&command, ctx);
    }

    /// Counts this terminal's connection as open only while the terminal is in a tab. Closed tabs
    /// stay alive for a while so they can be reopened, with ssh still running.
    pub fn set_ssh_manager_attached(&mut self, attached: bool, ctx: &mut ViewContext<Self>) {
        match self.ssh_profile.connection.as_ref() {
            Some(connection) if attached && !connection.disconnected => {
                let profile_id = connection.profile_id;
                SshOpenConnections::connected(ctx.handle(), profile_id, ctx);
            }
            _ => SshOpenConnections::disconnected(ctx.view_id(), ctx),
        }
    }

    /// Reads the host's WarpOss tabs through this connection once its remote shell is ready.
    pub fn read_remote_sessions_when_ready(&mut self) {
        if let Some(connection) = self.ssh_profile.connection.as_mut() {
            connection.read_remote_sessions_when_ready = true;
        }
    }

    /// The SSH wrapper's socket is only known once the remote session is registered, which can
    /// trail the first remote prompt while Warp installs its remote server.
    fn read_remote_sessions_once_control_path_is_known(
        &mut self,
        profile_id: Uuid,
        attempts_left: u32,
        ctx: &mut ViewContext<Self>,
    ) {
        if let Some(control_path) = self.ssh_upload_control_path(ctx) {
            ctx.dispatch_typed_action(&WorkspaceAction::SshManager(
                SshManagerAction::ReadRemoteSessions {
                    profile_id,
                    control_path,
                },
            ));
            return;
        }
        let connected = self
            .ssh_profile
            .connection
            .as_ref()
            .is_some_and(|connection| !connection.disconnected);
        if !connected || attempts_left == 0 {
            self.show_error_toast(
                "Couldn't read the host's Warp tabs: the SSH connection has no ControlMaster socket."
                    .to_string(),
                ctx,
            );
            return;
        }
        ctx.spawn(
            async {
                Timer::after(CONTROL_PATH_RETRY_INTERVAL).await;
            },
            move |me, _, ctx| {
                me.read_remote_sessions_once_control_path_is_known(
                    profile_id,
                    attempts_left - 1,
                    ctx,
                )
            },
        );
    }

    /// The ControlMaster socket of the live connection: Warp's own for an SSH manager connection,
    /// otherwise the SSH wrapper's, which also covers `ssh` typed into the terminal.
    pub fn ssh_upload_control_path(&self, app: &AppContext) -> Option<PathBuf> {
        self.ssh_profile
            .connection
            .as_ref()
            .filter(|connection| connection.local_session_id.is_some())
            .and_then(|connection| connection.control_path.clone())
            .or_else(|| {
                let session = self
                    .sessions
                    .as_ref(app)
                    .get(self.active_block_session_id()?)?;
                session.ssh_wrapper_socket_path().map(PathBuf::from)
            })
    }

    /// Sends a clipboard image to the remote host of a connected SSH manager session and pastes its
    /// remote path, since programs on the remote host can't read the local clipboard. Returns
    /// whether the paste was handled.
    pub(super) fn paste_image_over_ssh(
        &mut self,
        clipboard_content: &ClipboardContent,
        ctx: &mut ViewContext<Self>,
    ) -> bool {
        let Some(control_path) = self.ssh_upload_control_path(ctx) else {
            return false;
        };
        // Text copied from apps like spreadsheets often carries an image rendition too.
        if !clipboard_content.plain_text.is_empty() || clipboard_content.paths.is_some() {
            return false;
        }
        let Some(image) = clipboard_content
            .images
            .as_ref()
            .and_then(|images| images.first())
        else {
            return false;
        };
        if image.data.len() > MAX_UPLOAD_BYTES {
            self.show_error_toast(
                format!(
                    "The image is too large to send over SSH (over {} MB).",
                    MAX_UPLOAD_BYTES / (1024 * 1024)
                ),
                ctx,
            );
            return true;
        }

        let remote_path = remote_image_path(&image.mime_type);
        let data = image.data.clone();
        let path_to_paste = remote_path.clone();
        let uploaded_through = control_path.clone();
        ctx.spawn(
            upload(control_path, data, remote_path),
            move |me, result, ctx| match result {
                Ok(()) if me.ssh_upload_control_path(ctx) != Some(uploaded_through.clone()) => {
                    log::info!("Not pasting the uploaded image path: the SSH connection ended");
                }
                Ok(()) => {
                    let text = if me.model.lock().needs_bracketed_paste() {
                        format!("{BRACKETED_PASTE_PREFIX}{path_to_paste}{BRACKETED_PASTE_SUFFIX}")
                    } else {
                        path_to_paste
                    };
                    me.write_user_bytes_to_pty(text.into_bytes(), ctx);
                }
                Err(err) => {
                    log::warn!("Failed to send a pasted image over SSH: {err:#}");
                    me.show_error_toast(format!("Couldn't send the image over SSH: {err:#}"), ctx);
                }
            },
        );
        true
    }

    /// Shows the reconnect banner once the local shell reports a prompt after a watched SSH
    /// command started, and schedules an automatic reconnect when the network dropped.
    pub(super) fn handle_ssh_manager_precmd(
        &mut self,
        block_metadata: &BlockMetadata,
        ctx: &mut ViewContext<Self>,
    ) {
        self.remember_ssh_prompt(block_metadata, ctx);
        self.show_agent_resume_banner(block_metadata, ctx);
        if block_metadata.session_id().is_some()
            && self.ssh_profile.reconnect_banner.is_none()
            && let Some(connection) = self.connection_from_last_run()
        {
            let target = connection.target.clone();
            let session = [
                connection.startup_directory.clone(),
                self.agent_from_last_run_description(),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            let session = (!session.is_empty()).then(|| session.join(" · "));
            let when = "when Warp quit".to_string();
            self.show_ssh_reconnect_banner(target, session, false, when, ctx);
        }
        let Some(connection) = self.ssh_profile.connection.as_mut() else {
            return;
        };
        if connection.local_session_id.is_none() {
            return;
        }
        if connection.local_session_id != block_metadata.session_id() {
            if block_metadata.session_id().is_none() {
                return;
            }
            let directory = if connection.startup_directory_sent {
                None
            } else {
                connection.startup_directory.clone()
            };
            connection.startup_directory_sent = true;
            let read_remote_sessions =
                std::mem::take(&mut connection.read_remote_sessions_when_ready)
                    .then_some(connection.profile_id)
                    .flatten();
            if let Some(directory) = directory {
                self.execute_command_or_set_pending(
                    &format!("cd -- {}", shell_quote_arg(&directory)),
                    ctx,
                );
            }
            if let Some(profile_id) = read_remote_sessions {
                self.read_remote_sessions_once_control_path_is_known(
                    profile_id,
                    CONTROL_PATH_ATTEMPTS,
                    ctx,
                );
            }
            return;
        }

        let reason = self.recent_disconnect_reason();
        let is_network_failure = reason
            .as_ref()
            .is_some_and(|reason| reason.is_network_failure);

        let Some(connection) = self.ssh_profile.connection.as_mut() else {
            return;
        };
        connection.local_session_id = None;
        connection.disconnected = true;
        if connection
            .started_at
            .is_some_and(|started_at| started_at.elapsed() >= STABLE_CONNECTION)
        {
            connection.attempt = 0;
        }
        let auto_reconnect = is_network_failure && connection.attempt < MAX_AUTO_RECONNECT_ATTEMPTS;
        if auto_reconnect {
            connection.attempt += 1;
        }
        connection.reconnect_generation += 1;
        let generation = connection.reconnect_generation;
        let attempt = connection.attempt;
        let target = connection.target.clone();

        SshOpenConnections::disconnected(ctx.view_id(), ctx);
        self.show_ssh_reconnect_banner(
            target,
            reason.map(|reason| reason.message),
            is_network_failure,
            Local::now().format("%H:%M:%S").to_string(),
            ctx,
        );
        if auto_reconnect {
            self.tick_ssh_auto_reconnect(
                generation,
                attempt,
                Instant::now() + AUTO_RECONNECT_DELAY,
                ctx,
            );
        }
        ctx.notify();
    }

    fn tick_ssh_auto_reconnect(
        &mut self,
        generation: u64,
        attempt: u32,
        deadline: Instant,
        ctx: &mut ViewContext<Self>,
    ) {
        let still_pending = self
            .ssh_profile
            .connection
            .as_ref()
            .is_some_and(|connection| connection.reconnect_generation == generation);
        let Some(banner) = self.ssh_profile.reconnect_banner.clone() else {
            return;
        };
        if !still_pending {
            banner.update(ctx, |banner, ctx| banner.set_countdown(None, ctx));
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            self.reconnect_ssh(false, ctx);
            return;
        }
        banner.update(ctx, |banner, ctx| {
            banner.set_countdown(
                Some(AutoReconnectCountdown {
                    seconds_left: remaining.as_secs_f32().ceil() as u64,
                    attempt,
                }),
                ctx,
            )
        });
        let wait = remaining.min(Duration::from_secs(1));
        ctx.spawn(
            async move {
                Timer::after(wait).await;
            },
            move |me, _, ctx| me.tick_ssh_auto_reconnect(generation, attempt, deadline, ctx),
        );
    }

    fn cancel_ssh_auto_reconnect(&mut self, ctx: &mut ViewContext<Self>) {
        if let Some(connection) = self.ssh_profile.connection.as_mut() {
            connection.reconnect_generation += 1;
        }
        if let Some(banner) = self.ssh_profile.reconnect_banner.clone() {
            banner.update(ctx, |banner, ctx| banner.set_countdown(None, ctx));
        }
    }

    fn show_ssh_reconnect_banner(
        &mut self,
        target: String,
        reason: Option<String>,
        is_network_failure: bool,
        disconnected_at: String,
        ctx: &mut ViewContext<Self>,
    ) {
        self.remove_ssh_reconnect_banner();
        let resumes_agent = self.reconnect_resumes_agent(ctx);
        let banner = ctx.add_typed_action_view(|_| {
            SshReconnectBanner::new(
                target,
                reason,
                is_network_failure,
                disconnected_at,
                resumes_agent,
            )
        });
        ctx.subscribe_to_view(&banner, |me, _, event, ctx| match event {
            SshReconnectBannerEvent::Reconnect => me.reconnect_ssh(true, ctx),
            SshReconnectBannerEvent::StopAutoReconnect => me.cancel_ssh_auto_reconnect(ctx),
            SshReconnectBannerEvent::Dismissed => {
                me.remove_ssh_reconnect_banner();
                me.forget_agent_from_last_run(ctx);
                me.ssh_profile.connection = None;
                if me.ssh_profile.remembered.is_none() {
                    PaneSshSessions::set(ctx.view_id(), None, ctx);
                }
                ctx.notify();
            }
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
        self.ssh_profile.reconnect_banner = Some(banner);
    }

    fn remove_ssh_reconnect_banner(&mut self) {
        let Some(banner) = self.ssh_profile.reconnect_banner.take() else {
            return;
        };
        self.remove_rich_content_view(banner.id());
    }

    pub(super) fn remove_rich_content_view(&mut self, view_id: EntityId) {
        self.model
            .lock()
            .block_list_mut()
            .remove_rich_content(view_id);
        self.rich_content_views
            .retain(|rich_content| rich_content.view_id() != view_id);
    }

    /// Reruns the watched connection. A manual reconnect starts the automatic retry count over.
    pub(super) fn reconnect_ssh(&mut self, manual: bool, ctx: &mut ViewContext<Self>) {
        // The ssh command would be appended to whatever the user is typing and run with it.
        if !self.input.as_ref(ctx).buffer_text(ctx).trim().is_empty() {
            self.cancel_ssh_auto_reconnect(ctx);
            if manual {
                self.show_error_toast("Clear the command line to reconnect.".to_string(), ctx);
            }
            return;
        }
        let Some(connection) = self.ssh_profile.connection.as_ref() else {
            return;
        };
        let attempt = if manual { 0 } else { connection.attempt };
        let resume_agent = if manual {
            self.reconnect_resumes_agent(ctx)
        } else {
            connection.resume_agent
        };
        let profile_id = connection.profile_id;
        let target = connection.target.clone();
        let startup_directory = connection.startup_directory.clone();
        let profile = profile_id.and_then(|profile_id| {
            SshSettings::as_ref(ctx)
                .saved_ssh_host_profiles
                .value()
                .iter()
                .find(|profile| profile.id == profile_id)
                .cloned()
        });
        self.remove_ssh_reconnect_banner();
        match (profile, profile_id) {
            (Some(profile), _) => self.connect_ssh_profile(&profile, ctx),
            (None, Some(_)) => {
                self.show_error_toast(
                    format!("Can't reconnect: the SSH host \"{target}\" was removed."),
                    ctx,
                );
                return;
            }
            (None, None) => self.connect_ssh_destination(target, ctx),
        }
        if let Some(connection) = self.ssh_profile.connection.as_mut() {
            connection.attempt = attempt;
            connection.startup_directory = startup_directory;
            connection.resume_agent = resume_agent;
        }
    }

    /// Puts the session bar for an SSH manager connection above the terminal contents.
    pub(super) fn wrap_with_ssh_session_bar(
        &self,
        element: Box<dyn Element>,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let Some(connection) = self.ssh_profile.connection.as_ref() else {
            return element;
        };
        let appearance = Appearance::as_ref(app);
        let theme = appearance.theme();
        let profile = connection.profile_id.and_then(|profile_id| {
            SshSettings::as_ref(app)
                .saved_ssh_host_profiles
                .value()
                .iter()
                .find(|profile| profile.id == profile_id)
                .cloned()
        });
        let color = profile.as_ref().and_then(host_color);
        let line_color = color
            .map(|color| ansi_color(color, appearance))
            .unwrap_or_else(|| theme.outline().into_solid());
        let (status_color, status) = if connection.local_session_id.is_some() {
            (AnsiColorIdentifier::Green, "Connected")
        } else if connection.disconnected {
            (AnsiColorIdentifier::Red, "Disconnected")
        } else {
            (AnsiColorIdentifier::Yellow, "Connecting…")
        };
        let sub_color = theme.sub_text_color(theme.background());

        let mut row = Flex::row()
            .with_main_axis_size(MainAxisSize::Max)
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_spacing(10.);
        match &profile {
            Some(profile) => {
                row = row
                    .with_child(render_badge(&badge_label(profile), color, appearance))
                    .with_child(
                        Text::new_inline(profile.name.clone(), appearance.ui_font_family(), 13.)
                            .with_color(theme.active_ui_text_color().into())
                            .with_style(Properties::default().weight(Weight::Semibold))
                            .finish(),
                    )
                    .with_child(
                        Text::new_inline(
                            format!("{}:{}", profile.target(), profile.port),
                            appearance.monospace_font_family(),
                            12.,
                        )
                        .with_clip(ClipConfig::ellipsis())
                        .with_color(sub_color.into())
                        .finish(),
                    );
                if let Some(jump_host) = profile.jump_hosts.first() {
                    row =
                        row.with_child(render_chip(&format!("via {}", jump_host.host), appearance));
                }
            }
            None => {
                row = row.with_child(
                    Text::new_inline(
                        format!("ssh {}", connection.target),
                        appearance.monospace_font_family(),
                        12.,
                    )
                    .with_clip(ClipConfig::ellipsis())
                    .with_color(theme.active_ui_text_color().into())
                    .finish(),
                );
            }
        }
        row = row
            .with_child(
                Container::new(warpui::elements::Empty::new().finish())
                    .with_border(Border::left(1.).with_border_fill(theme.outline()))
                    .finish(),
            )
            .with_child(
                Flex::row()
                    .with_cross_axis_alignment(CrossAxisAlignment::Center)
                    .with_spacing(6.)
                    .with_child(render_dot(ansi_color(status_color, appearance), 8.))
                    .with_child(
                        Text::new_inline(status, appearance.ui_font_family(), 12.)
                            .with_color(sub_color.into())
                            .finish(),
                    )
                    .finish(),
            )
            .with_child(Expanded::new(1., warpui::elements::Empty::new().finish()).finish());

        let bar = warpui::elements::ConstrainedBox::new(
            Container::new(row.finish())
                .with_background(internal_colors::fg_overlay_1(theme))
                .with_border(Border::top(2.).with_border_fill(ThemeFill::Solid(line_color)))
                .with_horizontal_padding(14.)
                .finish(),
        )
        .with_height(SESSION_BAR_HEIGHT)
        .finish();

        Flex::column()
            .with_main_axis_size(MainAxisSize::Max)
            .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
            .with_child(
                Container::new(bar)
                    .with_border(Border::bottom(1.).with_border_fill(theme.outline()))
                    .finish(),
            )
            .with_child(Expanded::new(1., element).finish())
            .finish()
    }

    fn has_saved_ssh_password(&self, profile_id: Uuid, ctx: &mut ViewContext<Self>) -> bool {
        ctx.secure_storage()
            .read_value(&ssh_profile_password_key(profile_id))
            .is_ok_and(|password| !Zeroizing::new(password).is_empty())
    }

    pub(super) fn arm_ssh_profile_connection(
        &mut self,
        command: String,
        ssh_warpification_enabled: bool,
        ctx: &mut ViewContext<Self>,
    ) {
        self.ssh_profile.warpification_enabled_at_arm = ssh_warpification_enabled;
        self.ssh_profile.warpify_disabled_command = (!ssh_warpification_enabled).then_some(command);
        if !ssh_warpification_enabled {
            let command_to_clear = self.ssh_profile.warpify_disabled_command.clone();
            ctx.spawn(
                async {
                    Timer::after(SSH_PROFILE_WARPIFY_DISABLED_COMMAND_TTL).await;
                },
                move |terminal_view, _, _| {
                    if terminal_view.ssh_profile.warpify_disabled_command == command_to_clear {
                        terminal_view.ssh_profile.warpify_disabled_command = None;
                        terminal_view.ssh_profile.warpification_enabled_at_arm = false;
                    }
                },
            );
        }
    }

    fn ssh_profile_warpify_disabled_command_matches(&self, command: &str) -> bool {
        self.ssh_profile
            .warpify_disabled_command
            .as_deref()
            .is_some_and(|profile_command| {
                same_ssh_command(askpass::strip_env_prefix(profile_command), command)
                    || normalize_ssh_command(profile_command) == normalize_ssh_command(command)
            })
    }
}

#[cfg(test)]
#[path = "ssh_manager_tests.rs"]
mod tests;
