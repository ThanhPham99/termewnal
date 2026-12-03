use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use iced::futures::SinkExt;
use iced::widget::{Id, button, column, container, row, scrollable, text, text_input};
use iced::{Alignment, Background, Border, Element, Length, Task, Theme};
use termewnal_core::{
    AppConfig, OpenSshHost, Profile, ThemePalette, VaultSession, vault::SecretStore,
};
use termewnal_pty::TerminalBuffer;
use termewnal_ssh::{
    AgentConnector, AuthPromptSubmission, BoxFuture, ConnectionSupervisor, HostKeyDecision,
    HostKeyPrompt, InteractivePromptItem, JumpHopSpec, KeyboardInteractiveChallenge,
    OsAgentConnector, PassphrasePromptRequest, PasswordPromptRequest, RememberedCredentialKind,
    SshConnectConfig, SshInteractionHandler, SshSession, SupervisorConfig, SupervisorEvent,
    TransportStatus,
};
use tokio::sync::{mpsc, oneshot};
use zeroize::{Zeroize, Zeroizing};

use crate::app::{Message, SessionId};
use crate::ui_theme::{
    ChromePalette, PillTone, apple_checkbox, modal_overlay, modal_width, mono_font,
    pill_button_style, status_dot, styled_input_style, tabby_scrollable_style,
};

/// Sentinel `SessionId` used for interactive TOFU/auth/MITM prompts owned by standalone SSH tunnels.
pub const STANDALONE_TUNNEL_PROMPT_SESSION_ID: SessionId = SessionId(0);

/// Returns a deterministic widget focus [`Id`] for `session_id`'s SSH auth prompt field `index`.
pub fn auth_prompt_input_id(session_id: SessionId, index: usize) -> Id {
    Id::from(format!("ssh-auth-{}-{}", session_id.0, index))
}

/// Shared oneshot responder resolving a TOFU unknown-host prompt.
pub type HostKeyResponder = Arc<Mutex<Option<oneshot::Sender<HostKeyDecision>>>>;

/// Interactive auth prompt reply carrying secret inputs and the user's "Remember in Vault" choice.
#[derive(Clone)]
pub struct AuthPromptReply {
    pub answers: Vec<Zeroizing<String>>,
    pub remember_in_vault: bool,
}

/// Shared oneshot responder resolving interactive passphrase, password, or 2FA/OTP prompts.
pub type AuthPromptResponder = Arc<Mutex<Option<oneshot::Sender<Option<AuthPromptReply>>>>>;

/// Target metadata and connection configuration for opening or restoring an SSH `Session`.
#[derive(Clone)]
pub struct SshTargetSpec {
    pub profile_id: Option<String>,
    pub title: String,
    pub connect_config: SshConnectConfig,
    pub supervisor_config: SupervisorConfig,
    pub agent_connector: Arc<dyn AgentConnector>,
    pub auto_connect_on_startup: bool,
}

impl fmt::Debug for SshTargetSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshTargetSpec")
            .field("profile_id", &self.profile_id)
            .field("title", &self.title)
            .field("host", &self.connect_config.host)
            .field("port", &self.connect_config.port)
            .field("username", &self.connect_config.username)
            .field("supervisor_config", &self.supervisor_config)
            .field("auto_connect_on_startup", &self.auto_connect_on_startup)
            .finish()
    }
}

impl SshTargetSpec {
    /// Builds an [`SshTargetSpec`] from a saved SSH [`Profile`] using default global keepalives.
    pub fn from_profile(
        profile: &Profile,
        cols: u16,
        rows: u16,
        scrollback_lines: usize,
    ) -> Result<Self, termewnal_ssh::SshError> {
        Self::from_profile_with_config(profile, &AppConfig::default(), cols, rows, scrollback_lines)
    }

    /// Builds an [`SshTargetSpec`] from a saved SSH [`Profile`] merged with global [`AppConfig`].
    pub fn from_profile_with_config(
        profile: &Profile,
        app_config: &AppConfig,
        cols: u16,
        rows: u16,
        scrollback_lines: usize,
    ) -> Result<Self, termewnal_ssh::SshError> {
        Self::from_profile_with_sources(
            profile,
            app_config,
            &[],
            &[],
            cols,
            rows,
            scrollback_lines,
        )
    }

    /// Builds an [`SshTargetSpec`] from a saved SSH [`Profile`], resolving `ProxyJump` aliases
    /// against Saved [`Profile`]s and `~/.ssh/config` [`OpenSshHost`] entries.
    pub fn from_profile_with_sources(
        profile: &Profile,
        app_config: &AppConfig,
        saved_profiles: &[Profile],
        openssh_hosts: &[OpenSshHost],
        cols: u16,
        rows: u16,
        scrollback_lines: usize,
    ) -> Result<Self, termewnal_ssh::SshError> {
        let connect_config = SshConnectConfig::from_profile_with_sources(
            profile,
            saved_profiles,
            openssh_hosts,
            cols,
            rows,
            scrollback_lines,
        )?;
        let supervisor_config = SupervisorConfig::from_configs(app_config, profile);
        Ok(Self {
            profile_id: Some(profile.id.clone()),
            title: profile.name.clone(),
            connect_config,
            supervisor_config,
            agent_connector: Arc::new(OsAgentConnector::default()),
            auto_connect_on_startup: profile.auto_connect_on_startup(),
        })
    }

    /// Overrides the resolved `ProxyJump` hop list on this target specification.
    pub fn with_proxy_jump(mut self, proxy_jump: Vec<JumpHopSpec>) -> Self {
        self.connect_config.proxy_jump = proxy_jump;
        self
    }

    /// Creates a Quick Connect [`SshTargetSpec`] from explicit [`SshConnectConfig`].
    pub fn quick_connect(title: impl Into<String>, connect_config: SshConnectConfig) -> Self {
        Self {
            profile_id: None,
            title: title.into(),
            connect_config,
            supervisor_config: SupervisorConfig::default(),
            agent_connector: Arc::new(OsAgentConnector::default()),
            auto_connect_on_startup: false,
        }
    }

    /// Overrides the `known_hosts` file path (primarily for isolated tests).
    pub fn with_known_hosts_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.connect_config.known_hosts_path = Some(path.into());
        self
    }

    /// Overrides the [`AgentConnector`] implementation (primarily for isolated tests).
    pub fn with_agent_connector(mut self, connector: Arc<dyn AgentConnector>) -> Self {
        self.agent_connector = connector;
        self
    }

    /// Overrides the [`SupervisorConfig`] keepalive, backoff, and mux attach behavior.
    pub fn with_supervisor_config(mut self, supervisor_config: SupervisorConfig) -> Self {
        self.supervisor_config = supervisor_config;
        self
    }
}

/// Interactive SSH authentication prompt displayed to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SshAuthPrompt {
    Passphrase {
        key_path: PathBuf,
        target_label: String,
        attempt: u8,
        max_attempts: u8,
        failure_reason: Option<String>,
        can_remember: bool,
        default_remember: bool,
    },
    Password {
        username: String,
        host: String,
        attempt: u8,
        max_attempts: u8,
        failure_reason: Option<String>,
        can_remember: bool,
        default_remember: bool,
    },
    KeyboardInteractive(KeyboardInteractiveChallenge),
}

impl SshAuthPrompt {
    fn prompt_items(&self) -> Vec<InteractivePromptItem> {
        match self {
            Self::Passphrase { key_path, .. } => vec![InteractivePromptItem {
                prompt: format!("Passphrase for {}: ", key_path.display()),
                echo: false,
            }],
            Self::Password { username, host, .. } => vec![InteractivePromptItem {
                prompt: format!("Password for {username}@{host}: "),
                echo: false,
            }],
            Self::KeyboardInteractive(challenge) => challenge.prompts.clone(),
        }
    }

    fn can_remember(&self) -> bool {
        match self {
            Self::Passphrase { can_remember, .. } | Self::Password { can_remember, .. } => {
                *can_remember
            }
            Self::KeyboardInteractive(_) => false,
        }
    }

    fn default_remember(&self) -> bool {
        match self {
            Self::Passphrase {
                default_remember, ..
            }
            | Self::Password {
                default_remember, ..
            } => *default_remember,
            Self::KeyboardInteractive(_) => false,
        }
    }

    fn failure_banner(&self) -> Option<String> {
        match self {
            Self::Passphrase {
                attempt,
                max_attempts,
                failure_reason: Some(reason),
                ..
            }
            | Self::Password {
                attempt,
                max_attempts,
                failure_reason: Some(reason),
                ..
            } => Some(format!("Attempt {attempt}/{max_attempts}: {reason}")),
            _ => None,
        }
    }
}

/// Explicit MITM hard-block alert surfaced when a server's host key conflicts with `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MitmAlert {
    pub session_id: SessionId,
    pub host: String,
    pub port: u16,
    pub line: usize,
    pub key_type: String,
    pub expected_fingerprint: String,
    pub received_fingerprint: String,
}

/// Asynchronous SSH connection and interaction events delivered to [`AppState::update`].
#[derive(Clone)]
pub enum SshUiEvent {
    Connected {
        generation: u64,
        session: Option<Arc<SshSession>>,
        supervisor: Option<ConnectionSupervisor>,
    },
    TransportStatus {
        generation: u64,
        status: TransportStatus,
        last_error: Option<String>,
    },
    Reconnected {
        generation: u64,
        epoch: u64,
    },
    HostKeyPrompt {
        generation: u64,
        prompt: HostKeyPrompt,
        responder: HostKeyResponder,
    },
    AuthPrompt {
        generation: u64,
        prompt: SshAuthPrompt,
        responder: AuthPromptResponder,
    },
    CredentialRemembered {
        generation: u64,
        kind: RememberedCredentialKind,
        secret: Zeroizing<String>,
    },
    MitmBlocked {
        generation: u64,
        alert: MitmAlert,
    },
    Disconnected {
        generation: u64,
        error: Option<String>,
    },
}

impl fmt::Debug for SshUiEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connected { generation, .. } => f
                .debug_struct("Connected")
                .field("generation", generation)
                .finish(),
            Self::TransportStatus {
                generation,
                status,
                last_error,
            } => f
                .debug_struct("TransportStatus")
                .field("generation", generation)
                .field("status", status)
                .field("last_error", last_error)
                .finish(),
            Self::Reconnected { generation, epoch } => f
                .debug_struct("Reconnected")
                .field("generation", generation)
                .field("epoch", epoch)
                .finish(),
            Self::HostKeyPrompt {
                generation, prompt, ..
            } => f
                .debug_struct("HostKeyPrompt")
                .field("generation", generation)
                .field("prompt", prompt)
                .finish(),
            Self::AuthPrompt {
                generation, prompt, ..
            } => f
                .debug_struct("AuthPrompt")
                .field("generation", generation)
                .field("prompt", prompt)
                .finish(),
            Self::CredentialRemembered {
                generation, kind, ..
            } => f
                .debug_struct("CredentialRemembered")
                .field("generation", generation)
                .field("kind", kind)
                .finish(),
            Self::MitmBlocked { generation, alert } => f
                .debug_struct("MitmBlocked")
                .field("generation", generation)
                .field("alert", alert)
                .finish(),
            Self::Disconnected { generation, error } => f
                .debug_struct("Disconnected")
                .field("generation", generation)
                .field("error", error)
                .finish(),
        }
    }
}

struct PendingHostKeyState {
    session_id: SessionId,
    prompt: HostKeyPrompt,
    responder: HostKeyResponder,
}

struct PendingAuthState {
    session_id: SessionId,
    prompt: SshAuthPrompt,
    items: Vec<InteractivePromptItem>,
    drafts: Vec<Zeroizing<String>>,
    remember_in_vault: bool,
    responder: AuthPromptResponder,
}

impl Drop for PendingAuthState {
    fn drop(&mut self) {
        for draft in &mut self.drafts {
            draft.zeroize();
        }
    }
}

/// Manages active TOFU modals, MITM hard-block alert banners, and 2FA/passphrase prompts.
#[derive(Default)]
pub struct SshUiState {
    host_key_queue: VecDeque<PendingHostKeyState>,
    auth_queue: VecDeque<PendingAuthState>,
    mitm_alerts: BTreeMap<SessionId, MitmAlert>,
}

impl SshUiState {
    /// Returns the currently visible unknown-host TOFU prompt, if any.
    pub fn active_host_key_prompt(&self) -> Option<&HostKeyPrompt> {
        self.host_key_queue.front().map(|entry| &entry.prompt)
    }

    /// Returns the `SessionId` owning the currently visible TOFU prompt.
    pub fn active_host_key_session(&self) -> Option<SessionId> {
        self.host_key_queue.front().map(|entry| entry.session_id)
    }

    /// Returns the currently visible interactive auth prompt, if any.
    pub fn active_auth_prompt(&self) -> Option<&SshAuthPrompt> {
        self.auth_queue.front().map(|entry| &entry.prompt)
    }

    /// Returns the `SessionId` owning the currently visible interactive auth prompt.
    pub fn active_auth_session(&self) -> Option<SessionId> {
        self.auth_queue.front().map(|entry| entry.session_id)
    }

    /// Returns a pending TOFU host-key prompt owned specifically by `session_id`, if any.
    pub fn host_key_prompt_for_session(&self, session_id: SessionId) -> Option<&HostKeyPrompt> {
        self.host_key_queue
            .iter()
            .find(|entry| entry.session_id == session_id)
            .map(|entry| &entry.prompt)
    }

    /// Returns a pending interactive auth prompt owned specifically by `session_id`, if any.
    pub fn auth_prompt_for_session(&self, session_id: SessionId) -> Option<&SshAuthPrompt> {
        self.auth_queue
            .iter()
            .find(|entry| entry.session_id == session_id)
            .map(|entry| &entry.prompt)
    }

    /// Returns `true` when `session_id` has an active TOFU or interactive auth prompt blocking input.
    pub fn session_has_blocking_prompt(&self, session_id: SessionId) -> bool {
        self.host_key_prompt_for_session(session_id).is_some()
            || self.auth_prompt_for_session(session_id).is_some()
    }

    /// Returns the active MITM hard-block alert for `session_id`, if present.
    pub fn mitm_alert(&self, session_id: SessionId) -> Option<&MitmAlert> {
        self.mitm_alerts.get(&session_id)
    }

    /// Returns all active MITM hard-block alerts keyed by `SessionId`.
    pub fn mitm_alerts(&self) -> &BTreeMap<SessionId, MitmAlert> {
        &self.mitm_alerts
    }

    /// Queues an unknown-host TOFU verification prompt for `session_id`.
    pub fn push_host_key_prompt(
        &mut self,
        session_id: SessionId,
        prompt: HostKeyPrompt,
        responder: HostKeyResponder,
    ) {
        self.host_key_queue.push_back(PendingHostKeyState {
            session_id,
            prompt,
            responder,
        });
    }

    /// Resolves the active TOFU prompt for `session_id` with `accept` (`true` => Trust & Save).
    pub fn respond_host_key(&mut self, session_id: SessionId, accept: bool) {
        if let Some(pos) = self
            .host_key_queue
            .iter()
            .position(|entry| entry.session_id == session_id)
            && let Some(entry) = self.host_key_queue.remove(pos)
        {
            let decision = if accept {
                HostKeyDecision::AcceptAndSave
            } else {
                HostKeyDecision::Reject
            };
            if let Ok(mut guard) = entry.responder.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(decision);
            }
        }
    }

    /// Queues an interactive auth prompt (2FA/OTP, passphrase, or password) for `session_id`.
    pub fn push_auth_prompt(
        &mut self,
        session_id: SessionId,
        prompt: SshAuthPrompt,
        responder: AuthPromptResponder,
    ) {
        let items = prompt.prompt_items();
        let drafts = vec![Zeroizing::new(String::new()); items.len()];
        let remember_in_vault = prompt.default_remember();
        self.auth_queue.push_back(PendingAuthState {
            session_id,
            prompt,
            items,
            drafts,
            remember_in_vault,
            responder,
        });
    }

    /// Updates input draft `index` on the active auth prompt for `session_id`.
    pub fn set_auth_draft(&mut self, session_id: SessionId, index: usize, value: String) {
        if let Some(entry) = self
            .auth_queue
            .iter_mut()
            .find(|entry| entry.session_id == session_id)
            && let Some(slot) = entry.drafts.get_mut(index)
        {
            slot.zeroize();
            **slot = value;
        }
    }

    /// Updates the "Remember in Vault" toggle on the active auth prompt for `session_id`.
    pub fn set_auth_remember(&mut self, session_id: SessionId, remember: bool) {
        if let Some(entry) = self
            .auth_queue
            .iter_mut()
            .find(|entry| entry.session_id == session_id)
        {
            entry.remember_in_vault = remember;
        }
    }

    /// Returns the current "Remember in Vault" toggle value for `session_id`'s active auth prompt.
    pub fn auth_remember_for_session(&self, session_id: SessionId) -> Option<bool> {
        self.auth_queue
            .iter()
            .find(|entry| entry.session_id == session_id)
            .map(|entry| entry.remember_in_vault)
    }

    /// Submits the entered auth answers for `session_id` and zeroizes the UI draft buffers.
    pub fn submit_auth_prompt(&mut self, session_id: SessionId) {
        if let Some(pos) = self
            .auth_queue
            .iter()
            .position(|entry| entry.session_id == session_id)
            && let Some(mut entry) = self.auth_queue.remove(pos)
        {
            let answers = std::mem::take(&mut entry.drafts);
            let remember_in_vault = entry.remember_in_vault;
            if let Ok(mut guard) = entry.responder.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(Some(AuthPromptReply {
                    answers,
                    remember_in_vault,
                }));
            }
        }
    }

    /// Cancels the interactive auth prompt for `session_id`, aborting authentication cleanly.
    pub fn cancel_auth_prompt(&mut self, session_id: SessionId) {
        if let Some(pos) = self
            .auth_queue
            .iter()
            .position(|entry| entry.session_id == session_id)
            && let Some(entry) = self.auth_queue.remove(pos)
            && let Ok(mut guard) = entry.responder.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(None);
        }
    }

    /// Records a MITM host-key mismatch alert for `alert.session_id`.
    pub fn record_mitm_alert(&mut self, alert: MitmAlert) {
        self.clear_session_prompts(alert.session_id);
        self.mitm_alerts.insert(alert.session_id, alert);
    }

    /// Dismisses the MITM alert banner for `session_id`.
    pub fn dismiss_mitm_alert(&mut self, session_id: SessionId) {
        self.mitm_alerts.remove(&session_id);
    }

    /// Clears and cancels any pending TOFU/auth prompts and MITM alerts owned by `session_id`.
    pub fn clear_session_prompts(&mut self, session_id: SessionId) {
        self.mitm_alerts.remove(&session_id);
        let mut idx = 0;
        while idx < self.host_key_queue.len() {
            if self.host_key_queue[idx].session_id == session_id {
                self.respond_host_key(session_id, false);
            } else {
                idx += 1;
            }
        }
        let mut auth_idx = 0;
        while auth_idx < self.auth_queue.len() {
            if self.auth_queue[auth_idx].session_id == session_id {
                self.cancel_auth_prompt(session_id);
            } else {
                auth_idx += 1;
            }
        }
    }

    /// Renders persistent red MITM hard-block alert banners.
    pub fn view_mitm_alerts(
        &self,
        palette: &ThemePalette,
    ) -> Option<Element<'_, Message, Theme, iced::Renderer>> {
        if self.mitm_alerts.is_empty() {
            return None;
        }
        let mut list = column![].spacing(6).width(Length::Fill);
        for &sid in self.mitm_alerts.keys() {
            if let Some(banner) = self.view_mitm_alert_for_session(sid, palette) {
                list = list.push(banner);
            }
        }
        Some(list.into())
    }

    /// Renders a MITM hard-block alert banner scoped specifically to `session_id`.
    pub fn view_mitm_alert_for_session(
        &self,
        session_id: SessionId,
        palette: &ThemePalette,
    ) -> Option<Element<'_, Message, Theme, iced::Renderer>> {
        let alert = self.mitm_alerts.get(&session_id)?;
        let chrome = ChromePalette::from_palette(palette);
        let fingerprint_info = format!(
            "known_hosts line {}, {} — Expected {}, Received {}",
            alert.line, alert.key_type, alert.expected_fingerprint, alert.received_fingerprint
        );
        let left_info = column![
            row![
                status_dot(chrome.danger),
                text(format!(
                    "HOST KEY VERIFICATION FAILED (POSSIBLE MITM ATTACK) for {}:{}",
                    alert.host, alert.port
                ))
                .size(12)
                .color(chrome.text_primary),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            text(fingerprint_info)
                .size(11)
                .font(mono_font())
                .color(chrome.text_secondary),
        ]
        .spacing(4);
        let actions = row![
            button(text("Copy Fingerprint").size(11))
                .padding([4, 10])
                .style(pill_button_style(chrome, PillTone::Subtle))
                .on_press(Message::CopyClipboardText(
                    alert.received_fingerprint.clone()
                )),
            button(text("Reset & Retry").size(11))
                .padding([4, 10])
                .style(pill_button_style(chrome, PillTone::Danger))
                .on_press(Message::ResetMitmBlock(alert.session_id)),
            button(text("Dismiss").size(11))
                .padding([4, 10])
                .style(pill_button_style(chrome, PillTone::Subtle))
                .on_press(Message::DismissMitmAlert(alert.session_id)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        let banner = container(
            row![container(left_info).width(Length::Fill), actions]
                .spacing(10)
                .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .padding([8, 12])
        .style(move |_| container::Style {
            background: Some(Background::Color(chrome.danger_soft)),
            border: Border {
                color: chrome.danger,
                width: 1.0,
                radius: 0.0.into(),
            },
            text_color: Some(chrome.text_primary),
            ..Default::default()
        });
        Some(banner.into())
    }

    /// Renders the interactive Trust On First Use (TOFU) host key confirmation panel.
    pub fn view_tofu_modal(
        &self,
        palette: &ThemePalette,
    ) -> Option<Element<'_, Message, Theme, iced::Renderer>> {
        let entry = self.host_key_queue.front()?;
        self.view_tofu_modal_for_session(entry.session_id, 560.0, palette)
    }

    /// Renders a scrollable TOFU host-key confirmation card scoped to `session_id` and clamped to `pane_avail_w`.
    pub fn view_tofu_modal_for_session(
        &self,
        session_id: SessionId,
        pane_avail_w: f32,
        palette: &ThemePalette,
    ) -> Option<Element<'_, Message, Theme, iced::Renderer>> {
        let entry = self
            .host_key_queue
            .iter()
            .find(|entry| entry.session_id == session_id)?;
        let chrome = ChromePalette::from_palette(palette);
        let prompt = &entry.prompt;
        let sid = entry.session_id;
        let card_w = (pane_avail_w - 16.0)
            .clamp(200.0, 560.0)
            .min(pane_avail_w.max(200.0));

        let mut col = column![
            row![
                status_dot(chrome.warning),
                text(format!(
                    "Unknown SSH Host Key: {}:{} ({})",
                    prompt.host, prompt.port, prompt.key_type
                ))
                .size(13)
                .color(chrome.text_primary),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            text(format!("SHA256 Fingerprint: {}", prompt.fingerprint_sha256))
                .size(12)
                .font(mono_font())
                .color(chrome.text_secondary),
        ]
        .spacing(8);
        if !prompt.existing_other_algorithms.is_empty() {
            col = col.push(
                text(format!(
                    "Warning: known_hosts already contains key(s) for this host using different algorithm(s): {}",
                    prompt.existing_other_algorithms.join(", ")
                ))
                .size(11)
                .color(chrome.warning),
            );
        }
        col = col.push(
            row![
                button(text("Trust & Save to known_hosts").size(12))
                    .padding([5, 12])
                    .style(pill_button_style(chrome, PillTone::Primary))
                    .on_press(Message::RespondHostKeyPrompt {
                        session_id: sid,
                        accept: true,
                    }),
                button(text("Copy Fingerprint").size(12))
                    .padding([5, 12])
                    .style(pill_button_style(chrome, PillTone::Subtle))
                    .on_press(Message::CopyClipboardText(
                        prompt.fingerprint_sha256.clone()
                    )),
                button(text("Reject").size(12))
                    .padding([5, 12])
                    .style(pill_button_style(chrome, PillTone::Danger))
                    .on_press(Message::RespondHostKeyPrompt {
                        session_id: sid,
                        accept: false,
                    }),
            ]
            .spacing(8)
            .wrap()
            .vertical_spacing(6),
        );

        let inner = scrollable(col)
            .height(Length::Shrink)
            .style(tabby_scrollable_style(chrome));

        let card = container(inner)
            .id(Id::from(format!("ssh-tofu-card-{}", sid.0)))
            .width(Length::Fixed(card_w))
            .max_height(220.0)
            .padding([10, 14])
            .style(move |_| container::Style {
                background: Some(Background::Color(chrome.panel_bg)),
                border: Border {
                    color: chrome.accent,
                    width: 1.0,
                    radius: 0.0.into(),
                },
                text_color: Some(chrome.text_primary),
                ..Default::default()
            });

        Some(card.into())
    }

    /// Renders the active interactive passphrase, password, or 2FA/OTP prompt bar.
    pub fn view_auth_prompt(
        &self,
        palette: &ThemePalette,
    ) -> Option<Element<'_, Message, Theme, iced::Renderer>> {
        let entry = self.auth_queue.front()?;
        self.view_auth_prompt_for_session(entry.session_id, 560.0, palette)
    }

    /// Renders a scrollable interactive auth prompt card scoped to `session_id` and clamped to `pane_avail_w`.
    pub fn view_auth_prompt_for_session(
        &self,
        session_id: SessionId,
        pane_avail_w: f32,
        palette: &ThemePalette,
    ) -> Option<Element<'_, Message, Theme, iced::Renderer>> {
        let entry = self
            .auth_queue
            .iter()
            .find(|entry| entry.session_id == session_id)?;
        let chrome = ChromePalette::from_palette(palette);
        let sid = entry.session_id;
        let card_w = (pane_avail_w - 16.0)
            .clamp(220.0, 560.0)
            .min(pane_avail_w.max(200.0));
        let input_w = (card_w - 40.0).clamp(140.0, 260.0);

        let header = match &entry.prompt {
            SshAuthPrompt::Passphrase {
                key_path,
                target_label,
                ..
            } => {
                if target_label.is_empty() {
                    format!("Private Key Passphrase Required ({})", key_path.display())
                } else {
                    format!(
                        "Private Key Passphrase Required for {target_label} ({})",
                        key_path.display()
                    )
                }
            }
            SshAuthPrompt::Password { username, host, .. } => {
                format!("SSH Password Required ({username}@{host})")
            }
            SshAuthPrompt::KeyboardInteractive(challenge) => {
                if challenge.instructions.is_empty() {
                    if challenge.name.is_empty() {
                        "SSH Interactive Verification".to_string()
                    } else {
                        challenge.name.clone()
                    }
                } else if challenge.name.is_empty() {
                    challenge.instructions.clone()
                } else {
                    format!("{} — {}", challenge.name, challenge.instructions)
                }
            }
        };

        let mut col = column![
            row![
                status_dot(chrome.accent),
                text(header).size(13).color(chrome.text_primary),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
        ]
        .spacing(8);
        if let Some(failure_msg) = entry.prompt.failure_banner() {
            col = col.push(
                container(text(failure_msg).size(12).color(chrome.danger))
                    .width(Length::Fill)
                    .padding([5, 8])
                    .style(move |_| container::Style {
                        background: Some(Background::Color(chrome.danger_soft)),
                        border: Border {
                            color: chrome.danger,
                            width: 1.0,
                            radius: 0.0.into(),
                        },
                        ..Default::default()
                    }),
            );
        }
        for (idx, item) in entry.items.iter().enumerate() {
            let val = entry
                .drafts
                .get(idx)
                .map(|z| z.as_str())
                .unwrap_or_default();
            let input = text_input(item.prompt.trim(), val)
                .id(auth_prompt_input_id(sid, idx))
                .secure(!item.echo)
                .width(Length::Fixed(input_w))
                .size(12)
                .padding([5, 8])
                .style(styled_input_style(chrome))
                .on_input(move |v| Message::SshAuthInputChanged {
                    session_id: sid,
                    index: idx,
                    value: v,
                })
                .on_submit(Message::SubmitSshAuthPrompt(sid));
            col = col.push(
                row![
                    text(item.prompt.as_str())
                        .size(12)
                        .color(chrome.text_secondary),
                    input
                ]
                .spacing(8)
                .wrap()
                .vertical_spacing(6),
            );
        }

        if entry.prompt.can_remember() {
            col = col.push(apple_checkbox(
                entry.remember_in_vault,
                "Remember in Vault",
                move |remember| Message::SshAuthRememberToggled {
                    session_id: sid,
                    remember,
                },
                chrome,
            ));
        }

        col = col.push(
            row![
                button(text("Submit").size(12))
                    .padding([5, 12])
                    .style(pill_button_style(chrome, PillTone::Primary))
                    .on_press(Message::SubmitSshAuthPrompt(sid)),
                button(text("Cancel").size(12))
                    .padding([5, 12])
                    .style(pill_button_style(chrome, PillTone::Subtle))
                    .on_press(Message::CancelSshAuthPrompt(sid)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );

        Some(
            container(
                scrollable(col)
                    .height(Length::Shrink)
                    .style(tabby_scrollable_style(chrome)),
            )
            .id(Id::from(format!("ssh-auth-card-{}", sid.0)))
            .width(Length::Fixed(card_w))
            .max_height(280.0)
            .padding([10, 14])
            .style(move |_| container::Style {
                background: Some(Background::Color(chrome.panel_bg)),
                border: Border {
                    color: chrome.accent,
                    width: 1.0,
                    radius: 0.0.into(),
                },
                text_color: Some(chrome.text_primary),
                ..Default::default()
            })
            .into(),
        )
    }

    /// Renders a compact top action bar inside a disconnected SSH pane allowing click or Enter to connect.
    pub fn view_disconnected_ssh_bar<'a>(
        session_id: SessionId,
        host: &str,
        port: u16,
        blocked_by_mitm: bool,
        last_error: Option<&str>,
        palette: &ThemePalette,
    ) -> Element<'a, Message, Theme, iced::Renderer> {
        let chrome = ChromePalette::from_palette(palette);
        let copy = if blocked_by_mitm {
            format!("SSH blocked for {host}:{port} — host key mismatch detected (see MITM alert)")
        } else if let Some(err) = last_error {
            format!("SSH Disconnected ({host}:{port}) — {err} — Press Enter or click Connect")
        } else {
            format!("SSH Disconnected ({host}:{port}) — Press Enter or click Connect")
        };

        let mut bar = row![
            status_dot(if blocked_by_mitm {
                chrome.danger
            } else {
                chrome.warning
            }),
            text(copy).size(12).color(chrome.text_primary),
        ]
        .spacing(8);

        if blocked_by_mitm {
            bar = bar.push(
                button(
                    text("Reset & Retry")
                        .size(12)
                        .font(crate::ui_theme::ui_font_medium()),
                )
                .padding([3, 10])
                .style(crate::ui_theme::tab_bar_button_style(chrome, false, true))
                .on_press(Message::ResetMitmBlock(session_id)),
            );
        } else {
            bar = bar.push(
                button(
                    text("Connect")
                        .size(12)
                        .font(crate::ui_theme::ui_font_medium()),
                )
                    .padding([3, 10])
                    .style(crate::ui_theme::tab_bar_button_style(chrome, true, false))
                    .on_press(Message::ConnectSshSession(session_id)),
            );
        }

        container(bar.wrap().vertical_spacing(4))
            .width(Length::Fill)
            .padding([5, 10])
            .style(move |_| container::Style {
                background: Some(Background::Color(chrome.bg_more)),
                border: Border {
                    color: chrome.secondary,
                    width: 1.0,
                    radius: 0.0.into(),
                },
                text_color: Some(chrome.text_primary),
                ..Default::default()
            })
            .into()
    }

    /// Renders active TOFU, interactive auth, or MITM prompts for standalone SSH tunnels as a modal overlay.
    pub fn view_standalone_prompts(
        &self,
        palette: &ThemePalette,
    ) -> Option<Element<'_, Message, Theme, iced::Renderer>> {
        self.view_standalone_prompts_responsive(palette, 1280.0)
    }

    /// Renders active TOFU, interactive auth, or MITM prompts for standalone SSH tunnels clamped to `window_width`.
    pub fn view_standalone_prompts_responsive(
        &self,
        palette: &ThemePalette,
        window_width: f32,
    ) -> Option<Element<'_, Message, Theme, iced::Renderer>> {
        let card_w = modal_width(560.0, window_width);
        let mut col = column![].spacing(10).width(Length::Shrink);
        let mut any = false;
        if let Some(mitm) =
            self.view_mitm_alert_for_session(STANDALONE_TUNNEL_PROMPT_SESSION_ID, palette)
        {
            col = col.push(mitm);
            any = true;
        }
        if let Some(tofu) =
            self.view_tofu_modal_for_session(STANDALONE_TUNNEL_PROMPT_SESSION_ID, card_w, palette)
        {
            col = col.push(tofu);
            any = true;
        }
        if let Some(auth) =
            self.view_auth_prompt_for_session(STANDALONE_TUNNEL_PROMPT_SESSION_ID, card_w, palette)
        {
            col = col.push(auth);
            any = true;
        }
        if !any {
            return None;
        }
        Some(modal_overlay(col.into(), None, 24.0))
    }
}

/// Creates a UI-bridged [`SshInteractionHandler`] for standalone SSH tunnels.
pub fn standalone_tunnel_interaction_handler(
    events_tx: mpsc::UnboundedSender<SshUiEvent>,
) -> Arc<dyn SshInteractionHandler> {
    Arc::new(UiSshInteractionHandler {
        generation: 0,
        events_tx,
    })
}

struct UiSshInteractionHandler {
    generation: u64,
    events_tx: mpsc::UnboundedSender<SshUiEvent>,
}

impl SshInteractionHandler for UiSshInteractionHandler {
    fn verify_unknown_host(&self, prompt: HostKeyPrompt) -> BoxFuture<'_, HostKeyDecision> {
        let generation = self.generation;
        let tx = self.events_tx.clone();
        Box::pin(async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            let responder = Arc::new(Mutex::new(Some(reply_tx)));
            if tx
                .send(SshUiEvent::HostKeyPrompt {
                    generation,
                    prompt,
                    responder,
                })
                .is_err()
            {
                return HostKeyDecision::Reject;
            }
            reply_rx.await.unwrap_or(HostKeyDecision::Reject)
        })
    }

    fn prompt_key_passphrase(&self, key_path: &Path) -> BoxFuture<'_, Option<Zeroizing<String>>> {
        let path = key_path.to_path_buf();
        Box::pin(async move {
            self.prompt_key_passphrase_with_context(PassphrasePromptRequest {
                key_path: path,
                target_label: String::new(),
                attempt: 1,
                max_attempts: 1,
                failure_reason: None,
                can_remember: true,
                default_remember: false,
            })
            .await
            .map(|sub| sub.secret)
        })
    }

    fn prompt_password(
        &self,
        username: &str,
        host: &str,
    ) -> BoxFuture<'_, Option<Zeroizing<String>>> {
        let username = username.to_string();
        let host = host.to_string();
        Box::pin(async move {
            self.prompt_password_with_context(PasswordPromptRequest {
                username,
                host,
                attempt: 1,
                max_attempts: 1,
                failure_reason: None,
                can_remember: true,
                default_remember: false,
            })
            .await
            .map(|sub| sub.secret)
        })
    }

    fn prompt_keyboard_interactive(
        &self,
        challenge: KeyboardInteractiveChallenge,
    ) -> BoxFuture<'_, Option<Vec<Zeroizing<String>>>> {
        let generation = self.generation;
        let tx = self.events_tx.clone();
        Box::pin(async move {
            request_auth_inputs(&tx, generation, SshAuthPrompt::KeyboardInteractive(challenge))
                .await
                .map(|reply| reply.answers)
        })
    }

    fn supports_interactive_retry(&self) -> bool {
        true
    }

    fn prompt_password_with_context(
        &self,
        request: PasswordPromptRequest,
    ) -> BoxFuture<'_, Option<AuthPromptSubmission>> {
        let generation = self.generation;
        let tx = self.events_tx.clone();
        Box::pin(async move {
            let mut reply = request_auth_inputs(
                &tx,
                generation,
                SshAuthPrompt::Password {
                    username: request.username,
                    host: request.host,
                    attempt: request.attempt,
                    max_attempts: request.max_attempts,
                    failure_reason: request.failure_reason,
                    can_remember: request.can_remember,
                    default_remember: request.default_remember,
                },
            )
            .await?;
            let secret = reply.answers.drain(..).next()?;
            Some(AuthPromptSubmission {
                secret,
                remember_in_vault: reply.remember_in_vault,
            })
        })
    }

    fn prompt_key_passphrase_with_context(
        &self,
        request: PassphrasePromptRequest,
    ) -> BoxFuture<'_, Option<AuthPromptSubmission>> {
        let generation = self.generation;
        let tx = self.events_tx.clone();
        Box::pin(async move {
            let mut reply = request_auth_inputs(
                &tx,
                generation,
                SshAuthPrompt::Passphrase {
                    key_path: request.key_path,
                    target_label: request.target_label,
                    attempt: request.attempt,
                    max_attempts: request.max_attempts,
                    failure_reason: request.failure_reason,
                    can_remember: request.can_remember,
                    default_remember: request.default_remember,
                },
            )
            .await?;
            let secret = reply.answers.drain(..).next()?;
            Some(AuthPromptSubmission {
                secret,
                remember_in_vault: reply.remember_in_vault,
            })
        })
    }

    fn on_credential_remembered(
        &self,
        kind: RememberedCredentialKind,
        secret: Zeroizing<String>,
    ) -> BoxFuture<'_, ()> {
        let generation = self.generation;
        let tx = self.events_tx.clone();
        Box::pin(async move {
            let _ = tx.send(SshUiEvent::CredentialRemembered {
                generation,
                kind,
                secret,
            });
        })
    }
}

async fn request_auth_inputs(
    events_tx: &mpsc::UnboundedSender<SshUiEvent>,
    generation: u64,
    prompt: SshAuthPrompt,
) -> Option<AuthPromptReply> {
    let (reply_tx, reply_rx) = oneshot::channel();
    let responder = Arc::new(Mutex::new(Some(reply_tx)));
    events_tx
        .send(SshUiEvent::AuthPrompt {
            generation,
            prompt,
            responder,
        })
        .ok()?;
    reply_rx.await.ok().flatten()
}

/// Spawns an `iced::Task` that connects an SSH `Session`, wiring TOFU/2FA/MITM prompts back to
/// `Message::SshEvent`.
pub fn connect_ssh_task(
    session_id: SessionId,
    generation: u64,
    spec: SshTargetSpec,
    buffer: Arc<TerminalBuffer>,
    vault: Arc<VaultSession>,
) -> Task<Message> {
    Task::stream(iced::stream::channel(32, async move |mut output| {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let driver = tokio::spawn(drive_ssh_connect(
            session_id,
            generation,
            spec,
            buffer,
            vault,
            tx,
        ));

        while let Some(event) = rx.recv().await {
            if output
                .send(Message::SshEvent { session_id, event })
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = driver.await;
    }))
}

/// Drives a supervised SSH connection lifecycle against `spec` and emits [`SshUiEvent`]s on `events_tx`.
pub async fn drive_ssh_connect(
    session_id: SessionId,
    generation: u64,
    spec: SshTargetSpec,
    buffer: Arc<TerminalBuffer>,
    vault: Arc<VaultSession>,
    events_tx: mpsc::UnboundedSender<SshUiEvent>,
) {
    let interaction: Arc<dyn SshInteractionHandler> = Arc::new(UiSshInteractionHandler {
        generation,
        events_tx: events_tx.clone(),
    });

    let vault_store: Arc<dyn SecretStore> = vault;
    let (supervisor, mut sup_rx) = ConnectionSupervisor::connect_on_buffer_with_events(
        spec.connect_config,
        spec.supervisor_config,
        buffer,
        Some(vault_store),
        interaction,
        Arc::clone(&spec.agent_connector),
    );

    let mut sent_initial_connected = false;
    let mut saw_reconnecting = false;
    let mut last_disconnect_error: Option<String> = None;

    while let Some(ev) = sup_rx.recv().await {
        match ev {
            SupervisorEvent::StatusChanged(status_ev) => {
                if matches!(
                    status_ev.status,
                    TransportStatus::Reconnecting { .. } | TransportStatus::Degraded { .. }
                ) {
                    saw_reconnecting = true;
                }
                if !sent_initial_connected {
                    match status_ev.status {
                        TransportStatus::Connecting => {
                            if saw_reconnecting
                                && events_tx
                                    .send(SshUiEvent::TransportStatus {
                                        generation,
                                        status: status_ev.status,
                                        last_error: status_ev.last_error,
                                    })
                                    .is_err()
                            {
                                break;
                            }
                        }
                        TransportStatus::Connected { .. } => {
                            sent_initial_connected = true;
                            let session = supervisor.current_transport().map(|transport| {
                                Arc::new(SshSession::from_supervised(transport, &supervisor))
                            });
                            if events_tx
                                .send(SshUiEvent::Connected {
                                    generation,
                                    session,
                                    supervisor: Some(supervisor.clone()),
                                })
                                .is_err()
                            {
                                break;
                            }
                            if saw_reconnecting {
                                saw_reconnecting = false;
                                if events_tx
                                    .send(SshUiEvent::Reconnected {
                                        generation,
                                        epoch: 0,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            if let TransportStatus::Connected {
                                latency_ms: Some(_),
                            } = status_ev.status
                            {
                                let _ = events_tx.send(SshUiEvent::TransportStatus {
                                    generation,
                                    status: status_ev.status,
                                    last_error: status_ev.last_error,
                                });
                            }
                        }
                        TransportStatus::Disconnected => {
                            // Initial failure handled by SupervisorEvent::Disconnected right after.
                        }
                        other => {
                            let _ = events_tx.send(SshUiEvent::TransportStatus {
                                generation,
                                status: other,
                                last_error: status_ev.last_error,
                            });
                        }
                    }
                } else if events_tx
                    .send(SshUiEvent::TransportStatus {
                        generation,
                        status: status_ev.status,
                        last_error: status_ev.last_error,
                    })
                    .is_err()
                {
                    break;
                }
            }
            SupervisorEvent::Reconnected { epoch, .. } => {
                saw_reconnecting = false;
                if events_tx
                    .send(SshUiEvent::Reconnected { generation, epoch })
                    .is_err()
                {
                    break;
                }
            }
            SupervisorEvent::MitmBlocked {
                host,
                port,
                line,
                key_type,
                expected_fingerprint,
                received_fingerprint,
            } => {
                let _ = events_tx.send(SshUiEvent::MitmBlocked {
                    generation,
                    alert: MitmAlert {
                        session_id,
                        host,
                        port,
                        line,
                        key_type,
                        expected_fingerprint,
                        received_fingerprint,
                    },
                });
                supervisor.disconnect();
                return;
            }
            SupervisorEvent::Disconnected { error } => {
                last_disconnect_error = error.clone();
                if !sent_initial_connected {
                    let _ = events_tx.send(SshUiEvent::Disconnected {
                        generation,
                        error,
                    });
                    supervisor.disconnect();
                    return;
                }
            }
        }
    }

    if sent_initial_connected {
        let _ = events_tx.send(SshUiEvent::Disconnected {
            generation,
            error: last_disconnect_error,
        });
    }
    supervisor.disconnect();
}
