use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use russh::ChannelMsg;
use russh::client::Msg as ClientMsg;
use termewnal_core::{LoginScriptStep, vault::SecretStore};
use termewnal_pty::{LoginScriptRunner, PtyEvent, TerminalBuffer, TerminalSnapshot};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::TransportStatus;
use crate::auth::{AgentConnector, SshInteractionHandler};
use crate::client::{
    SshConnectConfig, SshTransport, await_channel_reply, request_channel_forwarding,
};
use crate::error::SshError;
use crate::supervisor::ConnectionSupervisor;

enum SessionCmd {
    WriteBytes(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Disconnect,
}

struct ChannelWriteSink {
    tx: mpsc::UnboundedSender<SessionCmd>,
}

impl Write for ChannelWriteSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.tx.send(SessionCmd::WriteBytes(buf.to_vec()));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Interactive PTY-backed SSH `Session` streaming terminal I/O into [`TerminalBuffer`].
pub struct SshSession {
    transport: Arc<SshTransport>,
    buffer: Arc<TerminalBuffer>,
    cmd_tx: Option<mpsc::UnboundedSender<SessionCmd>>,
    supervisor: Option<ConnectionSupervisor>,
    status: Arc<Mutex<TransportStatus>>,
    used_interactive_auth: bool,
}

impl SshSession {
    /// Connects to an SSH server, performs strict `known_hosts` verification and authentication,
    /// allocates a PTY shell channel, and starts streaming I/O into a new [`TerminalBuffer`].
    pub async fn connect(
        config: SshConnectConfig,
        vault: Option<&dyn SecretStore>,
        interaction: Arc<dyn SshInteractionHandler>,
        agent_connector: Arc<dyn AgentConnector>,
    ) -> Result<Self, SshError> {
        let transport =
            SshTransport::connect(&config, vault, interaction, agent_connector).await?;
        Self::open_on_transport_with_vault(transport, config, vault).await
    }

    /// Opens an interactive PTY shell channel on an already authenticated [`SshTransport`].
    pub async fn open_on_transport(
        transport: SshTransport,
        config: SshConnectConfig,
    ) -> Result<Self, SshError> {
        Self::open_on_transport_with_vault(transport, config, None).await
    }

    /// Opens an interactive PTY shell channel on an already authenticated [`SshTransport`] with
    /// optional `Vault` access for `LoginScriptStep::secret_ref` resolution.
    pub async fn open_on_transport_with_vault(
        transport: SshTransport,
        config: SshConnectConfig,
        vault: Option<&dyn SecretStore>,
    ) -> Result<Self, SshError> {
        let buffer = Arc::new(TerminalBuffer::new(
            config.cols,
            config.rows,
            config.scrollback_lines,
        ));
        Self::open_on_buffer_with_options(
            transport,
            buffer,
            config.cols,
            config.rows,
            &config.term_name,
            config.forward_agent,
            &config.login_scripts,
            vault,
        )
        .await
    }

    /// Attaches a fresh PTY shell channel on `transport` to an existing [`TerminalBuffer`]
    /// (preserving scrollback across reconnects).
    pub async fn open_on_buffer(
        transport: SshTransport,
        buffer: Arc<TerminalBuffer>,
        cols: u16,
        rows: u16,
        term_name: &str,
    ) -> Result<Self, SshError> {
        Self::open_on_buffer_with_options(transport, buffer, cols, rows, term_name, false, &[], None)
            .await
    }

    /// Attaches a fresh PTY shell channel with explicit forwarding and login script automation.
    #[allow(clippy::too_many_arguments)]
    pub async fn open_on_buffer_with_options(
        transport: SshTransport,
        buffer: Arc<TerminalBuffer>,
        cols: u16,
        rows: u16,
        term_name: &str,
        forward_agent: bool,
        login_scripts: &[LoginScriptStep],
        vault: Option<&dyn SecretStore>,
    ) -> Result<Self, SshError> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        buffer.resize(cols, rows);

        let transport = Arc::new(transport);
        let channel = transport.open_session_channel().await?;
        let (mut rx, tx) = channel.split();

        let mut initial_bytes = Vec::new();
        tx.request_pty(true, term_name, u32::from(cols), u32::from(rows), 0, 0, &[])
            .await
            .map_err(|err| SshError::Channel(err.to_string()))?;
        await_channel_reply(&mut rx, "PTY request", |data| {
            initial_bytes.extend_from_slice(data);
            buffer.feed_bytes(data);
        })
        .await?;

        let x11_auth = transport.x11_auth().cloned();
        request_channel_forwarding(
            &tx,
            &mut rx,
            forward_agent,
            x11_auth.as_ref(),
            &mut |data| {
                initial_bytes.extend_from_slice(data);
                buffer.feed_bytes(data);
            },
        )
        .await;

        tx.request_shell(true)
            .await
            .map_err(|err| SshError::Channel(err.to_string()))?;
        await_channel_reply(&mut rx, "shell request", |data| {
            initial_bytes.extend_from_slice(data);
            buffer.feed_bytes(data);
        })
        .await?;

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        buffer.set_write_sink(Some(Box::new(ChannelWriteSink { tx: cmd_tx.clone() })));

        let mut login_runner = LoginScriptRunner::compile(login_scripts, vault);
        let initial_dispatches = login_runner.advance(&initial_bytes);
        schedule_login_dispatches(&cmd_tx, initial_dispatches);

        let status = Arc::new(Mutex::new(TransportStatus::Connected { latency_ms: None }));
        let used_interactive_auth = transport.used_interactive_auth();

        spawn_channel_pump(
            Arc::clone(&transport),
            rx,
            tx,
            cmd_tx.clone(),
            cmd_rx,
            Arc::clone(&buffer),
            Arc::clone(&status),
            login_runner,
        );

        Ok(Self {
            transport,
            buffer,
            cmd_tx: Some(cmd_tx),
            supervisor: None,
            status,
            used_interactive_auth,
        })
    }

    /// Wraps an active supervised [`SshTransport`] and [`ConnectionSupervisor`] as an [`SshSession`]
    /// adapter for `Primary Transport` consumers (e.g. SFTP fallback and UI session callers).
    pub fn from_supervised(transport: Arc<SshTransport>, supervisor: &ConnectionSupervisor) -> Self {
        let used_interactive_auth = transport.used_interactive_auth();
        Self {
            transport,
            buffer: Arc::clone(supervisor.buffer()),
            cmd_tx: None,
            supervisor: Some(supervisor.clone()),
            status: Arc::new(Mutex::new(supervisor.status())),
            used_interactive_auth,
        }
    }

    /// Returns the active SSH `Primary Transport` backing this `Session`.
    pub fn primary_transport(&self) -> &Arc<SshTransport> {
        &self.transport
    }

    /// Returns the shared [`TerminalBuffer`] fed by this SSH session.
    pub fn buffer(&self) -> &Arc<TerminalBuffer> {
        &self.buffer
    }

    /// Takes the async [`PtyEvent`] receiver once for driving an external event loop.
    pub fn take_event_receiver(&self) -> Option<mpsc::UnboundedReceiver<PtyEvent>> {
        self.buffer.take_event_receiver()
    }

    /// Writes keyboard or paste bytes to the remote SSH shell channel.
    pub fn write_bytes(&self, bytes: &[u8]) -> Result<(), SshError> {
        if bytes.is_empty() {
            return Ok(());
        }
        if let Some(sup) = &self.supervisor {
            return sup.write_bytes(bytes);
        }
        self.cmd_tx
            .as_ref()
            .ok_or(SshError::Disconnected)?
            .send(SessionCmd::WriteBytes(bytes.to_vec()))
            .map_err(|_| SshError::Disconnected)
    }

    /// Resizes the local [`TerminalBuffer`] and notifies the remote SSH PTY via `window_change`.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), SshError> {
        if let Some(sup) = &self.supervisor {
            return sup.resize(cols, rows);
        }
        let cols = cols.max(1);
        let rows = rows.max(1);
        self.buffer.resize(cols, rows);
        self.cmd_tx
            .as_ref()
            .ok_or(SshError::Disconnected)?
            .send(SessionCmd::Resize { cols, rows })
            .map_err(|_| SshError::Disconnected)
    }

    /// Returns the current `(cols, rows)` terminal dimensions.
    pub fn dimensions(&self) -> (u16, u16) {
        self.buffer.dimensions()
    }

    /// Captures an immutable snapshot of the current terminal viewport.
    pub fn snapshot(&self) -> TerminalSnapshot {
        self.buffer.snapshot()
    }

    /// Blocks up to `timeout` until `predicate(&snapshot)` evaluates to `true`.
    pub fn wait_for_output<F>(&self, timeout: Duration, predicate: F) -> bool
    where
        F: FnMut(&TerminalSnapshot) -> bool,
    {
        self.buffer.wait_for_output(timeout, predicate)
    }

    /// Asynchronously awaits up to `timeout` until `predicate(&snapshot)` evaluates to `true`.
    pub async fn wait_for_output_async<F>(&self, timeout: Duration, predicate: F) -> bool
    where
        F: FnMut(&TerminalSnapshot) -> bool,
    {
        self.buffer.wait_for_output_async(timeout, predicate).await
    }

    /// Returns the current [`TransportStatus`] snapshot for this SSH session.
    pub fn transport_status(&self) -> TransportStatus {
        if let Some(sup) = &self.supervisor {
            return sup.status();
        }
        self.status
            .lock()
            .expect("ssh status mutex poisoned")
            .clone()
    }

    /// Returns `true` if this connection used interactive auth (2FA/OTP or prompt).
    pub fn used_interactive_auth(&self) -> bool {
        self.used_interactive_auth
    }

    /// Gracefully closes the SSH session channel and underlying transport.
    pub fn disconnect(&self) {
        if let Some(sup) = &self.supervisor {
            sup.disconnect();
        } else if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(SessionCmd::Disconnect);
        }
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        if self.supervisor.is_none() {
            self.disconnect();
        }
    }
}

fn schedule_login_dispatches(
    cmd_tx: &mpsc::UnboundedSender<SessionCmd>,
    dispatches: Vec<termewnal_pty::LoginScriptDispatch>,
) {
    if dispatches.is_empty() {
        return;
    }
    let mut iter = dispatches.into_iter().peekable();
    while let Some(next) = iter.peek() {
        if !next.delay.is_zero() {
            break;
        }
        let step = iter.next().expect("peeked login dispatch");
        if cmd_tx.send(SessionCmd::WriteBytes(step.bytes.to_vec())).is_err() {
            return;
        }
    }
    let remaining: Vec<_> = iter.collect();
    if remaining.is_empty() {
        return;
    }
    let tx = cmd_tx.clone();
    tokio::spawn(async move {
        for step in remaining {
            if !step.delay.is_zero() {
                tokio::time::sleep(step.delay).await;
            }
            if tx.send(SessionCmd::WriteBytes(step.bytes.to_vec())).is_err() {
                break;
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_channel_pump(
    transport: Arc<SshTransport>,
    mut rx: russh::ChannelReadHalf,
    tx: russh::ChannelWriteHalf<ClientMsg>,
    cmd_tx: mpsc::UnboundedSender<SessionCmd>,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCmd>,
    buffer: Arc<TerminalBuffer>,
    status: Arc<Mutex<TransportStatus>>,
    mut login_runner: LoginScriptRunner,
) {
    tokio::spawn(async move {
        let mut exit_code: Option<i32> = None;
        let mut cmd_open = true;

        loop {
            tokio::select! {
                msg = rx.wait() => {
                    match msg {
                        Some(ChannelMsg::Data { data }) => {
                            buffer.feed_bytes(&data);
                            if !login_runner.is_finished() {
                                schedule_login_dispatches(&cmd_tx, login_runner.advance(&data));
                            }
                        }
                        Some(ChannelMsg::ExtendedData { data, .. }) => {
                            buffer.feed_bytes(&data);
                            if !login_runner.is_finished() {
                                schedule_login_dispatches(&cmd_tx, login_runner.advance(&data));
                            }
                        }
                        Some(ChannelMsg::ExitStatus { exit_status }) => {
                            exit_code = Some(exit_status as i32);
                        }
                        Some(ChannelMsg::Eof) => {
                            debug!("SSH channel received EOF");
                        }
                        Some(ChannelMsg::Close) | None => {
                            debug!("SSH channel closed");
                            break;
                        }
                        Some(_) => {}
                    }
                }
                cmd = cmd_rx.recv(), if cmd_open => {
                    match cmd {
                        Some(SessionCmd::WriteBytes(bytes)) => {
                            if let Err(err) = tx.data_bytes(bytes).await {
                                warn!(error = %err, "failed writing bytes to SSH channel");
                                break;
                            }
                        }
                        Some(SessionCmd::Resize { cols, rows }) => {
                            if let Err(err) = tx
                                .window_change(u32::from(cols), u32::from(rows), 0, 0)
                                .await
                            {
                                warn!(error = %err, "failed sending SSH window_change");
                            }
                        }
                        Some(SessionCmd::Disconnect) | None => {
                            let _ = tx.close().await;
                            break;
                        }
                    }
                    if cmd_rx.is_closed() {
                        cmd_open = false;
                    }
                }
            }
        }

        if let Ok(mut guard) = status.lock() {
            *guard = TransportStatus::Disconnected;
        }
        buffer.mark_exited(exit_code);
        let _ = transport.disconnect_shared().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn schedule_login_dispatches_preserves_sequential_order() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        // Deliberately give step 1 a longer delay than step 2: concurrent spawning would reorder them.
        let step1 = LoginScriptStep {
            expect: String::new(),
            send: "first".to_string(),
            is_regex: false,
            append_newline: false,
            delay_ms: 45,
            secret_ref: None,
        };
        let step2 = LoginScriptStep {
            expect: String::new(),
            send: "second".to_string(),
            is_regex: false,
            append_newline: false,
            delay_ms: 5,
            secret_ref: None,
        };
        let mut runner = LoginScriptRunner::compile(&[step1, step2], None);
        let dispatches = runner.advance(b"");
        assert_eq!(dispatches.len(), 2);

        schedule_login_dispatches(&tx, dispatches);

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("first timeout")
            .expect("first cmd");
        let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("second timeout")
            .expect("second cmd");

        match (first, second) {
            (SessionCmd::WriteBytes(b1), SessionCmd::WriteBytes(b2)) => {
                assert_eq!(b1, b"first");
                assert_eq!(b2, b"second");
            }
            _ => panic!("unexpected SessionCmd variants"),
        }
    }
}

