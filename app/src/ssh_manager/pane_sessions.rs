//! Remembers which host and directory each terminal pane's SSH session was in, keyed by the pane's
//! persisted uuid, so a restarted Warp still knows what every SSH tab was.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use warpui::{AppContext, Entity, EntityId, SingletonEntity};

use crate::last_cli_agent;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneSshSession {
    /// The SSH manager profile the session was opened from.
    #[serde(default)]
    pub profile_id: Option<Uuid>,
    /// The profile name, or without a profile the `ssh` arguments that open the session again.
    pub target: String,
    /// The last directory the remote shell reported.
    #[serde(default)]
    pub directory: Option<String>,
}

#[derive(Default)]
pub struct PaneSshSessions {
    // shortcut: entries for panes closed while connected are never pruned; they cost about a
    // hundred bytes each.
    by_pane: HashMap<String, PaneSshSession>,
    path: Option<PathBuf>,
}

impl Entity for PaneSshSessions {
    type Event = ();
}

impl SingletonEntity for PaneSshSessions {}

impl PaneSshSessions {
    /// The SSH session the terminal is in, or was in when Warp last quit.
    pub fn session(terminal_view_id: EntityId, app: &mut AppContext) -> Option<PaneSshSession> {
        let pane = last_cli_agent::pane_key(terminal_view_id, app)?;
        Self::init_if_needed(app);
        Self::as_ref(app).by_pane.get(&pane).cloned()
    }

    /// Changes what is remembered for the terminal; `None` forgets it.
    pub fn set(terminal_view_id: EntityId, session: Option<PaneSshSession>, app: &mut AppContext) {
        let Some(pane) = last_cli_agent::pane_key(terminal_view_id, app) else {
            return;
        };
        Self::init_if_needed(app);
        Self::handle(app).update(app, |me, _| me.set_for_pane(pane, session));
    }

    fn init_if_needed(app: &mut AppContext) {
        if !app.has_singleton_model::<Self>() {
            app.add_singleton_model(|_| Self::load(last_cli_agent::storage_path(FILE_NAME)));
        }
    }

    fn load(path: Option<PathBuf>) -> Self {
        let by_pane = path
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| {
                serde_json::from_slice(&bytes)
                    .inspect_err(|err| log::warn!("Failed to read the SSH session panes: {err}"))
                    .ok()
            })
            .unwrap_or_default();
        Self { by_pane, path }
    }

    fn set_for_pane(&mut self, pane: String, session: Option<PaneSshSession>) {
        if self.by_pane.get(&pane) == session.as_ref() {
            return;
        }
        match session {
            Some(session) => self.by_pane.insert(pane, session),
            None => self.by_pane.remove(&pane),
        };
        if let Err(err) = self.save() {
            log::warn!("Failed to save the SSH session of each pane: {err:#}");
        }
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        // Renamed into place so quitting mid-write can't lose every pane's session.
        let partial = path.with_extension("json.partial");
        std::fs::write(&partial, serde_json::to_vec(&self.by_pane)?)
            .with_context(|| format!("writing {}", partial.display()))?;
        std::fs::rename(&partial, path).with_context(|| format!("replacing {}", path.display()))
    }
}

const FILE_NAME: &str = "pane-ssh-sessions.json";

#[cfg(test)]
#[path = "pane_sessions_tests.rs"]
mod tests;
