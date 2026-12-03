use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use futures::stream;
#[cfg(unix)]
use russh::keys::agent::client::AgentClient;
use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, EcdsaCurve, PrivateKey, PublicKey};
use russh::{Channel, ChannelId, MethodKind, MethodSet, server};
use tempfile::TempDir;
use termewnal_core::{
    SshAuthMethod, VaultBackend, VaultConfig,
    vault::{EncryptedVault, InMemorySecretStore, SecretStore, VaultSession},
};
use termewnal_pty::PtyEvent;
#[cfg(unix)]
use termewnal_ssh::AgentConnector;
use termewnal_ssh::{
    AuthPromptSubmission, BoxFuture, HostKeyDecision, HostKeyPrompt, KeyboardInteractiveChallenge,
    OsAgentConnector, PassphrasePromptRequest, PasswordPromptRequest, RememberedCredentialKind,
    ServerStatsCollector, SshConnectConfig, SshError, SshInteractionHandler, SshSession,
    SshTransport, TransportStatus, fingerprint_sha256, record_known_host_path,
};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

#[derive(Clone)]
enum ExpectedAuth {
    Password {
        username: String,
        password: String,
    },
    PublicKey {
        username: String,
        allowed_key: PublicKey,
    },
    KeyboardInteractive {
        username: String,
        otp_code: String,
        pin: String,
    },
}

struct TestServerState {
    expected_auth: ExpectedAuth,
    auth_attempted: AtomicBool,
    pty_requests: Mutex<Vec<(String, u32, u32)>>,
    window_changes: Mutex<Vec<(u32, u32)>>,
    exec_count: AtomicUsize,
}

struct TestSshHandler {
    state: Arc<TestServerState>,
    channels: HashMap<ChannelId, Channel<server::Msg>>,
    shell_channel: Option<ChannelId>,
    kbi_stage: u8,
}

impl server::Handler for TestSshHandler {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::reject())
    }

    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> Result<server::Auth, Self::Error> {
        self.state.auth_attempted.store(true, Ordering::SeqCst);
        match &self.state.expected_auth {
            ExpectedAuth::Password {
                username,
                password: expected,
            } if user == username && password == expected => Ok(server::Auth::Accept),
            _ => Ok(server::Auth::reject()),
        }
    }

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        _public_key: server::PublicKeyOffer<'_>,
    ) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<server::Auth, Self::Error> {
        self.state.auth_attempted.store(true, Ordering::SeqCst);
        match &self.state.expected_auth {
            ExpectedAuth::PublicKey {
                username,
                allowed_key,
            } if user == username && key.public_key == allowed_key => Ok(server::Auth::Accept),
            _ => Ok(server::Auth::reject()),
        }
    }

    async fn auth_keyboard_interactive(
        &mut self,
        user: &str,
        _submethods: &str,
        response: Option<server::Response<'_>>,
    ) -> Result<server::Auth, Self::Error> {
        self.state.auth_attempted.store(true, Ordering::SeqCst);
        let ExpectedAuth::KeyboardInteractive {
            username,
            otp_code,
            pin,
        } = &self.state.expected_auth
        else {
            return Ok(server::Auth::reject());
        };
        if user != username {
            return Ok(server::Auth::reject());
        }

        match (self.kbi_stage, response) {
            (0, None) => {
                self.kbi_stage = 1;
                Ok(server::Auth::Partial {
                    name: "2FA Verification".into(),
                    instructions: "Enter PIN and authenticator token".into(),
                    prompts: vec![
                        ("PIN: ".into(), false),
                        ("OTP Code: ".into(), true),
                    ]
                    .into(),
                })
            }
            (1, Some(mut resp)) => {
                let first = resp.next().map(|b| String::from_utf8_lossy(&b).into_owned());
                let second = resp.next().map(|b| String::from_utf8_lossy(&b).into_owned());
                if first.as_deref() == Some(pin.as_str())
                    && second.as_deref() == Some(otp_code.as_str())
                {
                    Ok(server::Auth::Accept)
                } else {
                    Ok(server::Auth::reject())
                }
            }
            _ => Ok(server::Auth::reject()),
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.state
            .pty_requests
            .lock()
            .unwrap()
            .push((term.to_string(), col_width, row_height));
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.shell_channel = Some(channel);
        session.channel_success(channel)?;
        session.data(channel, b"WELCOME_SSH\r\n".to_vec())?;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        _data: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let seq = self.state.exec_count.fetch_add(1, Ordering::SeqCst);
        let payload = match seq {
            0 => {
                "CPU 1000 0 200 8800 0 0 0 0\n\
                 UP 100.00\n\
                 MEM 1000000 420000 100000 50000 250000 20000\n\
                 NIF lo 100 100\n\
                 NIF eth0 1048576 524288\n\
                 DISK 100000000 74000000 26000000 74%\n"
            }
            1 => {
                "CPU 1160 0 220 9620 0 0 0 0\n\
                 UP 102.00\n\
                 MEM 1000000 420000 100000 50000 250000 20000\n\
                 NIF lo 500 500\n\
                 NIF eth0 1896448 1134592\n\
                 DISK 100000000 74000000 26000000 74%\n"
            }
            _ => {
                session.channel_failure(channel)?;
                return Ok(());
            }
        };
        session.channel_success(channel)?;
        session.data(channel, payload.as_bytes().to_vec())?;
        session.exit_status_request(channel, 0)?;
        session.eof(channel)?;
        session.close(channel)?;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        self.state
            .window_changes
            .lock()
            .unwrap()
            .push((col_width, row_height));
        let msg = format!("RESIZE:{col_width}x{row_height}\r\n");
        session.data(channel, msg.into_bytes())?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let mut out = Vec::new();
        for &b in data {
            if b == b'\r' {
                out.extend_from_slice(b"\r\n");
            } else {
                out.push(b);
            }
        }
        session.data(channel, out)?;
        if data.windows(4).any(|w| w == b"exit") {
            session.exit_status_request(channel, 0)?;
            session.eof(channel)?;
            session.close(channel)?;
        }
        Ok(())
    }
}

struct SpawnedTestServer {
    addr: SocketAddr,
    host_pubkey: PublicKey,
    state: Arc<TestServerState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl Drop for SpawnedTestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn spawn_test_server(expected_auth: ExpectedAuth) -> SpawnedTestServer {
    let host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let host_pubkey = host_key.public_key().clone();

    let mut config = server::Config::default();
    config.auth_rejection_time = Duration::from_millis(1);
    config.auth_rejection_time_initial = Some(Duration::from_millis(1));
    config.inactivity_timeout = None;
    config.methods = MethodSet::from(
        &[
            MethodKind::Password,
            MethodKind::PublicKey,
            MethodKind::KeyboardInteractive,
        ][..],
    );
    config.keys.push(host_key);
    let config = Arc::new(config);

    let state = Arc::new(TestServerState {
        expected_auth,
        auth_attempted: AtomicBool::new(false),
        pty_requests: Mutex::new(Vec::new()),
        window_changes: Mutex::new(Vec::new()),
        exec_count: AtomicUsize::new(0),
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
    let srv_state = Arc::clone(&state);

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break; };
                    let cfg = Arc::clone(&config);
                    let st = Arc::clone(&srv_state);
                    tokio::spawn(async move {
                        let handler = TestSshHandler {
                            state: st,
                            channels: HashMap::new(),
                            shell_channel: None,
                            kbi_stage: 0,
                        };
                        let _ = server::run_stream(cfg, stream, handler).await;
                    });
                }
            }
        }
    });

    SpawnedTestServer {
        addr,
        host_pubkey,
        state,
        shutdown_tx: Some(shutdown_tx),
    }
}

struct ScriptedInteraction {
    host_decision: HostKeyDecision,
    tofu_prompts: Mutex<Vec<HostKeyPrompt>>,
    passphrase: Option<String>,
    passphrase_calls: AtomicUsize,
    password: Option<String>,
    password_calls: AtomicUsize,
    kbi_challenges: Mutex<Vec<KeyboardInteractiveChallenge>>,
    kbi_answers: Vec<String>,
}

impl ScriptedInteraction {
    fn accept_tofu() -> Arc<Self> {
        Arc::new(Self {
            host_decision: HostKeyDecision::AcceptAndSave,
            tofu_prompts: Mutex::new(Vec::new()),
            passphrase: None,
            passphrase_calls: AtomicUsize::new(0),
            password: None,
            password_calls: AtomicUsize::new(0),
            kbi_challenges: Mutex::new(Vec::new()),
            kbi_answers: Vec::new(),
        })
    }
}

impl SshInteractionHandler for ScriptedInteraction {
    fn verify_unknown_host(&self, prompt: HostKeyPrompt) -> BoxFuture<'_, HostKeyDecision> {
        self.tofu_prompts.lock().unwrap().push(prompt);
        let decision = self.host_decision;
        Box::pin(async move { decision })
    }

    fn prompt_key_passphrase(&self, _key_path: &Path) -> BoxFuture<'_, Option<Zeroizing<String>>> {
        self.passphrase_calls.fetch_add(1, Ordering::SeqCst);
        let pass = self.passphrase.clone().map(Zeroizing::new);
        Box::pin(async move { pass })
    }

    fn prompt_password(
        &self,
        _username: &str,
        _host: &str,
    ) -> BoxFuture<'_, Option<Zeroizing<String>>> {
        self.password_calls.fetch_add(1, Ordering::SeqCst);
        let pw = self.password.clone().map(Zeroizing::new);
        Box::pin(async move { pw })
    }

    fn prompt_keyboard_interactive(
        &self,
        challenge: KeyboardInteractiveChallenge,
    ) -> BoxFuture<'_, Option<Vec<Zeroizing<String>>>> {
        self.kbi_challenges.lock().unwrap().push(challenge);
        let answers = Some(
            self.kbi_answers
                .iter()
                .cloned()
                .map(Zeroizing::new)
                .collect(),
        );
        Box::pin(async move { answers })
    }
}

fn make_vault(temp: &TempDir) -> VaultSession {
    VaultSession::new(
        VaultConfig {
            backend: VaultBackend::Keyring,
            auto_lock_minutes: 30,
        },
        Arc::new(InMemorySecretStore::new()),
        EncryptedVault::open(temp.path().join("vault.enc")),
    )
}

fn connect_cfg(addr: SocketAddr, user: &str, auth: SshAuthMethod, kh: &Path) -> SshConnectConfig {
    SshConnectConfig {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        username: user.to_string(),
        auth,
        known_hosts_path: Some(kh.to_path_buf()),
        proxy_jump: Vec::new(),
        nodelay: true,
        term_name: "xterm-256color".to_string(),
        cols: 80,
        rows: 24,
        scrollback_lines: 10_000,
        ..SshConnectConfig::default()
    }
}

#[tokio::test]
async fn tofu_reject_aborts_before_auth_and_tofu_accept_persists_known_hosts() {
    let temp = TempDir::new().unwrap();
    let known_hosts = temp.path().join("known_hosts");
    let vault = make_vault(&temp);
    vault.set_secret("ssh/pw", "hunter2").unwrap();

    let srv = spawn_test_server(ExpectedAuth::Password {
        username: "alice".to_string(),
        password: "hunter2".to_string(),
    })
    .await;

    let cfg = connect_cfg(
        srv.addr,
        "alice",
        SshAuthMethod::Password {
            vault_secret_ref: Some("ssh/pw".to_string()),
        },
        &known_hosts,
    );

    // 1. Reject TOFU -> fails with HostKeyRejected, never attempts auth, never writes known_hosts.
    let reject_handler = Arc::new(ScriptedInteraction {
        host_decision: HostKeyDecision::Reject,
        ..Arc::try_unwrap(ScriptedInteraction::accept_tofu()).unwrap_or_else(|_| unreachable!())
    });
    let err = SshSession::connect(
        cfg.clone(),
        Some(&vault),
        reject_handler.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .err()
    .expect("rejecting TOFU must abort connection");

    assert!(matches!(err, SshError::HostKeyRejected { .. }), "got: {err:?}");
    assert!(!srv.state.auth_attempted.load(Ordering::SeqCst));
    assert!(!known_hosts.exists());
    let prompts = reject_handler.tofu_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        prompts[0].fingerprint_sha256,
        fingerprint_sha256(&srv.host_pubkey)
    );

    // 2. Accept TOFU -> saves key, connects, and second connection does not re-prompt.
    let accept_handler = ScriptedInteraction::accept_tofu();
    let session1 = SshSession::connect(
        cfg.clone(),
        Some(&vault),
        accept_handler.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("accepting TOFU connects");
    assert_eq!(accept_handler.tofu_prompts.lock().unwrap().len(), 1);
    assert!(known_hosts.exists());
    session1.disconnect();

    let second_handler = ScriptedInteraction::accept_tofu();
    let session2 = SshSession::connect(
        cfg,
        Some(&vault),
        second_handler.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("known host connects without TOFU prompt");
    assert!(second_handler.tofu_prompts.lock().unwrap().is_empty());
    session2.disconnect();
}

#[tokio::test]
async fn host_key_mismatch_hard_blocks_mitm_before_auth() {
    let temp = TempDir::new().unwrap();
    let known_hosts = temp.path().join("known_hosts");
    let vault = make_vault(&temp);
    vault.set_secret("ssh/pw", "hunter2").unwrap();

    let srv = spawn_test_server(ExpectedAuth::Password {
        username: "alice".to_string(),
        password: "hunter2".to_string(),
    })
    .await;

    let wrong_host_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .unwrap()
        .public_key()
        .clone();
    record_known_host_path("127.0.0.1", srv.addr.port(), &wrong_host_key, &known_hosts).unwrap();
    let before = std::fs::read_to_string(&known_hosts).unwrap();

    let handler = ScriptedInteraction::accept_tofu();
    let err = SshSession::connect(
        connect_cfg(
            srv.addr,
            "alice",
            SshAuthMethod::Password {
                vault_secret_ref: Some("ssh/pw".to_string()),
            },
            &known_hosts,
        ),
        Some(&vault),
        handler.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .err()
    .expect("key change must hard block");

    assert!(
        matches!(
            err,
            SshError::HostKeyMismatch { line: 1, ref expected_fingerprint, ref received_fingerprint, .. }
            if expected_fingerprint == &fingerprint_sha256(&wrong_host_key)
                && received_fingerprint == &fingerprint_sha256(&srv.host_pubkey)
        ),
        "unexpected error: {err:?}"
    );
    assert!(!srv.state.auth_attempted.load(Ordering::SeqCst));
    assert!(handler.tofu_prompts.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(&known_hosts).unwrap(), before);
}

#[tokio::test]
async fn publickey_auth_supports_ed25519_rsa_ecdsa_and_encrypted_keys_via_vault_or_prompt() {
    let temp = TempDir::new().unwrap();
    let vault = make_vault(&temp);

    for (label, key) in [
        (
            "ed25519",
            PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap(),
        ),
        (
            "ecdsa",
            PrivateKey::random(
                &mut rand::rng(),
                Algorithm::Ecdsa {
                    curve: EcdsaCurve::NistP256,
                },
            )
            .unwrap(),
        ),
        (
            "rsa",
            PrivateKey::from(
                russh::keys::ssh_key::private::RsaKeypair::random(&mut rand::rng(), 2048).unwrap(),
            ),
        ),
    ] {
        let key_path = temp.path().join(format!("id_{label}"));
        std::fs::write(&key_path, key.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();

        let kh = temp.path().join(format!("kh_{label}"));
        let srv = spawn_test_server(ExpectedAuth::PublicKey {
            username: "deploy".to_string(),
            allowed_key: key.public_key().clone(),
        })
        .await;
        record_known_host_path("127.0.0.1", srv.addr.port(), &srv.host_pubkey, &kh).unwrap();

        let session = SshSession::connect(
            connect_cfg(
                srv.addr,
                "deploy",
                SshAuthMethod::PublicKey {
                    key_path: Some(key_path),
                    vault_secret_ref: None,
                },
                &kh,
            ),
            Some(&vault),
            ScriptedInteraction::accept_tofu(),
            Arc::new(OsAgentConnector::default()),
        )
        .await
        .unwrap_or_else(|e| panic!("{label} publickey auth failed: {e}"));

        assert!(!session.used_interactive_auth());
        assert!(
            session
                .wait_for_output_async(Duration::from_secs(3), |s| {
                    s.visible_text().contains("WELCOME_SSH")
                })
                .await
        );
        session.disconnect();
    }

    // Encrypted OpenSSH key backed by VaultSession passphrase (no interactive prompt).
    let enc_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let enc_pem = enc_key
        .encrypt(&mut rand::rng(), "vault-key-pass")
        .unwrap()
        .to_openssh(LineEnding::LF)
        .unwrap();
    let enc_path = temp.path().join("id_enc_openssh");
    std::fs::write(&enc_path, enc_pem.as_bytes()).unwrap();
    vault.set_secret("keys/enc-openssh", "vault-key-pass").unwrap();

    let kh_enc = temp.path().join("kh_enc");
    let srv_enc = spawn_test_server(ExpectedAuth::PublicKey {
        username: "deploy".to_string(),
        allowed_key: enc_key.public_key().clone(),
    })
    .await;
    record_known_host_path("127.0.0.1", srv_enc.addr.port(), &srv_enc.host_pubkey, &kh_enc)
        .unwrap();

    let vault_handler = ScriptedInteraction::accept_tofu();
    let session_vault = SshSession::connect(
        connect_cfg(
            srv_enc.addr,
            "deploy",
            SshAuthMethod::PublicKey {
                key_path: Some(enc_path.clone()),
                vault_secret_ref: Some("keys/enc-openssh".to_string()),
            },
            &kh_enc,
        ),
        Some(&vault),
        vault_handler.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("encrypted key via VaultSession should authenticate");
    assert_eq!(vault_handler.passphrase_calls.load(Ordering::SeqCst), 0);
    assert!(!session_vault.used_interactive_auth());
    session_vault.disconnect();

    // Encrypted PKCS#8 key without Vault entry -> interactive passphrase callback.
    let mut pkcs8_buf = Vec::new();
    russh::keys::encode_pkcs8_pem_encrypted(&enc_key, b"prompt-pass", 8, &mut pkcs8_buf).unwrap();
    let pkcs8_path = temp.path().join("id_enc_pkcs8");
    std::fs::write(&pkcs8_path, &pkcs8_buf).unwrap();

    let prompt_handler = Arc::new(ScriptedInteraction {
        host_decision: HostKeyDecision::AcceptAndSave,
        tofu_prompts: Mutex::new(Vec::new()),
        passphrase: Some("prompt-pass".to_string()),
        passphrase_calls: AtomicUsize::new(0),
        password: None,
        password_calls: AtomicUsize::new(0),
        kbi_challenges: Mutex::new(Vec::new()),
        kbi_answers: Vec::new(),
    });
    let session_prompt = SshSession::connect(
        connect_cfg(
            srv_enc.addr,
            "deploy",
            SshAuthMethod::PublicKey {
                key_path: Some(pkcs8_path),
                vault_secret_ref: None,
            },
            &kh_enc,
        ),
        Some(&vault),
        prompt_handler.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("encrypted PKCS#8 key via interactive passphrase should authenticate");
    assert_eq!(prompt_handler.passphrase_calls.load(Ordering::SeqCst), 1);
    assert!(session_prompt.used_interactive_auth());
    session_prompt.disconnect();
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_agent_auth_connects_over_unix_agent_socket_and_authenticates() {
    let temp = TempDir::new().unwrap();
    let agent_sock = temp.path().join("agent.sock");
    let listener = UnixListener::bind(&agent_sock).unwrap();

    let accept_stream = stream::unfold(listener, |l| async move {
        match l.accept().await {
            Ok((stream, _)) => Some((Ok(stream), l)),
            Err(err) => Some((Err(err), l)),
        }
    });
    tokio::spawn(async move {
        let _ = russh::keys::agent::server::serve(Box::pin(accept_stream), ()).await;
    });

    let agent_key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let stream = tokio::net::UnixStream::connect(&agent_sock).await.unwrap();
    let mut setup_client = AgentClient::connect(stream);
    setup_client.add_identity(&agent_key, &[]).await.unwrap();

    let kh = temp.path().join("known_hosts");
    let srv = spawn_test_server(ExpectedAuth::PublicKey {
        username: "agentuser".to_string(),
        allowed_key: agent_key.public_key().clone(),
    })
    .await;
    record_known_host_path("127.0.0.1", srv.addr.port(), &srv.host_pubkey, &kh).unwrap();

    let agent_connector: Arc<dyn AgentConnector> =
        Arc::new(OsAgentConnector::from_unix_socket(&agent_sock));
    let session = SshSession::connect(
        connect_cfg(srv.addr, "agentuser", SshAuthMethod::Agent, &kh),
        None,
        ScriptedInteraction::accept_tofu(),
        agent_connector,
    )
    .await
    .expect("SSH Agent auth should succeed");

    assert!(!session.used_interactive_auth());
    assert!(
        session
            .wait_for_output_async(Duration::from_secs(3), |s| {
                s.visible_text().contains("WELCOME_SSH")
            })
            .await
    );
    session.disconnect();
}

#[tokio::test]
async fn keyboard_interactive_2fa_pty_io_and_resize_stream_into_terminal_buffer() {
    let temp = TempDir::new().unwrap();
    let kh = temp.path().join("known_hosts");
    let srv = spawn_test_server(ExpectedAuth::KeyboardInteractive {
        username: "secops".to_string(),
        pin: "4242".to_string(),
        otp_code: "987654".to_string(),
    })
    .await;
    record_known_host_path("127.0.0.1", srv.addr.port(), &srv.host_pubkey, &kh).unwrap();

    let handler = Arc::new(ScriptedInteraction {
        host_decision: HostKeyDecision::AcceptAndSave,
        tofu_prompts: Mutex::new(Vec::new()),
        passphrase: None,
        passphrase_calls: AtomicUsize::new(0),
        password: None,
        password_calls: AtomicUsize::new(0),
        kbi_challenges: Mutex::new(Vec::new()),
        kbi_answers: vec!["4242".to_string(), "987654".to_string()],
    });

    let session = SshSession::connect(
        connect_cfg(srv.addr, "secops", SshAuthMethod::KeyboardInteractive, &kh),
        None,
        handler.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("keyboard-interactive 2FA auth should succeed");

    assert!(session.used_interactive_auth());
    assert!(matches!(
        session.transport_status(),
        TransportStatus::Connected { .. }
    ));

    let challenges = handler.kbi_challenges.lock().unwrap();
    assert_eq!(challenges.len(), 1);
    assert_eq!(challenges[0].name, "2FA Verification");
    assert_eq!(challenges[0].prompts.len(), 2);
    assert!(!challenges[0].prompts[0].echo);
    assert!(challenges[0].prompts[1].echo);

    let mut rx = session.take_event_receiver().expect("ssh event receiver");

    // Verify initial PTY output rendered in TerminalBuffer.
    assert!(
        session
            .wait_for_output_async(Duration::from_secs(3), |s| {
                s.visible_text().contains("WELCOME_SSH")
            })
            .await
    );
    assert_eq!(
        srv.state.pty_requests.lock().unwrap().as_slice(),
        &[("xterm-256color".to_string(), 80, 24)]
    );

    // Send interactive shell input & verify echoed output.
    session.write_bytes(b"hello_ssh\r").unwrap();
    assert!(
        session
            .wait_for_output_async(Duration::from_secs(3), |s| {
                s.visible_text().contains("hello_ssh")
            })
            .await
    );

    // Resize terminal & verify window_change propagated to server + buffer dimensions updated.
    session.resize(120, 42).unwrap();
    assert_eq!(session.dimensions(), (120, 42));
    assert!(
        session
            .wait_for_output_async(Duration::from_secs(3), |s| {
                s.visible_text().contains("RESIZE:120x42")
            })
            .await
    );
    assert_eq!(
        srv.state.window_changes.lock().unwrap().as_slice(),
        &[(120, 42)]
    );

    // Clean exit command delivers PtyEvent::Exited(Some(0)).
    session.write_bytes(b"exit\r").unwrap();
    let exited = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = rx.recv().await {
            if let PtyEvent::Exited(code) = ev {
                return Some(code);
            }
        }
        None
    })
    .await
    .expect("timeout waiting for SSH PtyEvent::Exited");
    assert_eq!(exited, Some(Some(0)));
}

#[tokio::test]
async fn password_auth_falls_back_to_interactive_prompt_when_absent_from_vault_and_rejects_bad_password() {
    let temp = TempDir::new().unwrap();
    let kh = temp.path().join("known_hosts");
    let vault = make_vault(&temp);
    let srv = spawn_test_server(ExpectedAuth::Password {
        username: "bob".to_string(),
        password: "correct-password".to_string(),
    })
    .await;
    record_known_host_path("127.0.0.1", srv.addr.port(), &srv.host_pubkey, &kh).unwrap();

    // Missing Vault ref -> prompts interactively and succeeds.
    let ok_handler = Arc::new(ScriptedInteraction {
        host_decision: HostKeyDecision::AcceptAndSave,
        tofu_prompts: Mutex::new(Vec::new()),
        passphrase: None,
        passphrase_calls: AtomicUsize::new(0),
        password: Some("correct-password".to_string()),
        password_calls: AtomicUsize::new(0),
        kbi_challenges: Mutex::new(Vec::new()),
        kbi_answers: Vec::new(),
    });
    let session = SshSession::connect(
        connect_cfg(
            srv.addr,
            "bob",
            SshAuthMethod::Password {
                vault_secret_ref: Some("ssh/missing".to_string()),
            },
            &kh,
        ),
        Some(&vault),
        ok_handler.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("interactive password fallback should authenticate");
    assert_eq!(ok_handler.password_calls.load(Ordering::SeqCst), 1);
    assert!(session.used_interactive_auth());
    session.disconnect();

    // Wrong password in Vault -> AuthenticationFailed.
    vault.set_secret("ssh/bad", "wrong-password").unwrap();
    let err = SshSession::connect(
        connect_cfg(
            srv.addr,
            "bob",
            SshAuthMethod::Password {
                vault_secret_ref: Some("ssh/bad".to_string()),
            },
            &kh,
        ),
        Some(&vault),
        ScriptedInteraction::accept_tofu(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .err()
    .expect("wrong password must fail");
    assert!(matches!(
        err,
        SshError::AuthenticationFailed {
            method: "password",
            ..
        }
    ));
}

#[tokio::test]
async fn exec_channel_collects_remote_server_stats_without_interfering_with_pty() {
    let dir = TempDir::new().unwrap();
    let kh = dir.path().join("known_hosts");
    let srv = spawn_test_server(ExpectedAuth::Password {
        username: "ops".to_string(),
        password: "pw".to_string(),
    })
    .await;
    record_known_host_path("127.0.0.1", srv.addr.port(), &srv.host_pubkey, &kh).unwrap();

    let vault = InMemorySecretStore::default();
    vault.set_secret("ssh/ops", "pw").unwrap();
    let transport = SshTransport::connect(
        &connect_cfg(
            srv.addr,
            "ops",
            SshAuthMethod::Password {
                vault_secret_ref: Some("ssh/ops".to_string()),
            },
            &kh,
        ),
        Some(&vault),
        ScriptedInteraction::accept_tofu(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("transport must connect");

    let mut collector = ServerStatsCollector::new();
    let s1 = transport
        .collect_server_stats(&mut collector, Duration::from_secs(2))
        .await
        .expect("first stats probe must succeed");
    assert_eq!(s1.cpu_percent, None);
    assert!((s1.ram_percent.unwrap() - 58.0).abs() < 0.01);
    assert!((s1.disk_percent.unwrap() - 74.0).abs() < 0.01);

    let s2 = transport
        .collect_server_stats(&mut collector, Duration::from_secs(2))
        .await
        .expect("second stats probe must compute CPU and network deltas");
    assert!((s2.cpu_percent.unwrap() - 18.0).abs() < 0.01);
    assert_eq!(s2.net_rx_bytes_per_sec, Some(423_936));
    assert_eq!(s2.net_tx_bytes_per_sec, Some(305_152));

    let rejected = transport
        .collect_server_stats(&mut collector, Duration::from_secs(2))
        .await
        .expect_err("rejected exec request must surface channel error cleanly");
    assert!(rejected.to_string().contains("rejected"));

    transport.disconnect().await.unwrap();
}

#[tokio::test]
async fn password_and_passphrase_retry_remember_in_vault_and_quick_connect_fallback() {
    struct RetryScriptedInteraction {
        password_attempts: Mutex<Vec<PasswordPromptRequest>>,
        password_replies: Mutex<Vec<Option<AuthPromptSubmission>>>,
        passphrase_attempts: Mutex<Vec<PassphrasePromptRequest>>,
        passphrase_replies: Mutex<Vec<Option<AuthPromptSubmission>>>,
        remembered: Mutex<Vec<(RememberedCredentialKind, String)>>,
    }

    impl SshInteractionHandler for RetryScriptedInteraction {
        fn verify_unknown_host(&self, _prompt: HostKeyPrompt) -> BoxFuture<'_, HostKeyDecision> {
            Box::pin(async { HostKeyDecision::AcceptAndSave })
        }

        fn prompt_key_passphrase(
            &self,
            _key_path: &Path,
        ) -> BoxFuture<'_, Option<Zeroizing<String>>> {
            Box::pin(async { None })
        }

        fn prompt_password(
            &self,
            _username: &str,
            _host: &str,
        ) -> BoxFuture<'_, Option<Zeroizing<String>>> {
            Box::pin(async { None })
        }

        fn prompt_keyboard_interactive(
            &self,
            _challenge: KeyboardInteractiveChallenge,
        ) -> BoxFuture<'_, Option<Vec<Zeroizing<String>>>> {
            Box::pin(async { None })
        }

        fn supports_interactive_retry(&self) -> bool {
            true
        }

        fn prompt_password_with_context(
            &self,
            request: PasswordPromptRequest,
        ) -> BoxFuture<'_, Option<AuthPromptSubmission>> {
            self.password_attempts.lock().unwrap().push(request);
            let next = self.password_replies.lock().unwrap().remove(0);
            Box::pin(async move { next })
        }

        fn prompt_key_passphrase_with_context(
            &self,
            request: PassphrasePromptRequest,
        ) -> BoxFuture<'_, Option<AuthPromptSubmission>> {
            self.passphrase_attempts.lock().unwrap().push(request);
            let next = self.passphrase_replies.lock().unwrap().remove(0);
            Box::pin(async move { next })
        }

        fn on_credential_remembered(
            &self,
            kind: RememberedCredentialKind,
            secret: Zeroizing<String>,
        ) -> BoxFuture<'_, ()> {
            self.remembered
                .lock()
                .unwrap()
                .push((kind, (*secret).clone()));
            Box::pin(async {})
        }
    }

    struct FailingAgentConnector;
    impl termewnal_ssh::AgentConnector for FailingAgentConnector {
        fn connect(
            &self,
        ) -> BoxFuture<'_, Result<termewnal_ssh::BoxedAgentClient, SshError>> {
            Box::pin(async { Err(SshError::Agent("no agent available".to_string())) })
        }
    }

    let temp = TempDir::new().unwrap();
    let kh = temp.path().join("known_hosts");
    let vault = make_vault(&temp);
    let srv = spawn_test_server(ExpectedAuth::Password {
        username: "bob".to_string(),
        password: "new-password".to_string(),
    })
    .await;
    record_known_host_path("127.0.0.1", srv.addr.port(), &srv.host_pubkey, &kh).unwrap();

    // 1. Wrong Vault password -> prompt attempt 1 fails -> attempt 2 succeeds with remember=true -> updates Vault.
    vault.set_secret("ssh/bob", "stale-password").unwrap();
    let retry_remember = Arc::new(RetryScriptedInteraction {
        password_attempts: Mutex::new(Vec::new()),
        password_replies: Mutex::new(vec![
            Some(AuthPromptSubmission {
                secret: Zeroizing::new("typo-pass".to_string()),
                remember_in_vault: true,
            }),
            Some(AuthPromptSubmission {
                secret: Zeroizing::new("new-password".to_string()),
                remember_in_vault: true,
            }),
        ]),
        passphrase_attempts: Mutex::new(Vec::new()),
        passphrase_replies: Mutex::new(Vec::new()),
        remembered: Mutex::new(Vec::new()),
    });
    let session = SshSession::connect(
        connect_cfg(
            srv.addr,
            "bob",
            SshAuthMethod::Password {
                vault_secret_ref: Some("ssh/bob".to_string()),
            },
            &kh,
        ),
        Some(&vault),
        retry_remember.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("password retry should succeed on second attempt");
    session.disconnect();
    let attempts = retry_remember.password_attempts.lock().unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts[0].failure_reason.is_some());
    assert!(attempts[0].default_remember);
    assert_eq!(attempts[1].attempt, 2);
    assert_eq!(
        vault.get_secret("ssh/bob").unwrap().as_ref().map(|z| z.as_str()),
        Some("new-password")
    );
    assert_eq!(retry_remember.remembered.lock().unwrap().len(), 1);

    // 2. Wrong Vault password -> retry succeeds with remember=false -> Vault keeps previous secret.
    vault.set_secret("ssh/bob-no-save", "stale-password").unwrap();
    let retry_no_save = Arc::new(RetryScriptedInteraction {
        password_attempts: Mutex::new(Vec::new()),
        password_replies: Mutex::new(vec![Some(AuthPromptSubmission {
            secret: Zeroizing::new("new-password".to_string()),
            remember_in_vault: false,
        })]),
        passphrase_attempts: Mutex::new(Vec::new()),
        passphrase_replies: Mutex::new(Vec::new()),
        remembered: Mutex::new(Vec::new()),
    });
    let session2 = SshSession::connect(
        connect_cfg(
            srv.addr,
            "bob",
            SshAuthMethod::Password {
                vault_secret_ref: Some("ssh/bob-no-save".to_string()),
            },
            &kh,
        ),
        Some(&vault),
        retry_no_save.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("password retry without remember should still connect");
    session2.disconnect();
    assert_eq!(
        vault
            .get_secret("ssh/bob-no-save")
            .unwrap()
            .as_ref()
            .map(|z| z.as_str()),
        Some("stale-password")
    );
    assert!(retry_no_save.remembered.lock().unwrap().is_empty());

    // 3. Encrypted key with wrong Vault passphrase -> retry succeeds -> updates Vault passphrase.
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let pubkey = key.public_key().clone();
    let enc_key_pem = key
        .encrypt(&mut rand::rng(), "good-key-pass")
        .unwrap()
        .to_openssh(LineEnding::LF)
        .unwrap();
    let key_path = temp.path().join("id_retry_ed25519");
    std::fs::write(&key_path, enc_key_pem.as_bytes()).unwrap();
    vault.set_secret("ssh/key-pass", "bad-key-pass").unwrap();
    let key_srv = spawn_test_server(ExpectedAuth::PublicKey {
        username: "bob".to_string(),
        allowed_key: pubkey,
    })
    .await;
    record_known_host_path("127.0.0.1", key_srv.addr.port(), &key_srv.host_pubkey, &kh).unwrap();
    let key_retry = Arc::new(RetryScriptedInteraction {
        password_attempts: Mutex::new(Vec::new()),
        password_replies: Mutex::new(Vec::new()),
        passphrase_attempts: Mutex::new(Vec::new()),
        passphrase_replies: Mutex::new(vec![Some(AuthPromptSubmission {
            secret: Zeroizing::new("good-key-pass".to_string()),
            remember_in_vault: true,
        })]),
        remembered: Mutex::new(Vec::new()),
    });
    let key_session = SshSession::connect(
        connect_cfg(
            key_srv.addr,
            "bob",
            SshAuthMethod::PublicKey {
                key_path: Some(key_path),
                vault_secret_ref: Some("ssh/key-pass".to_string()),
            },
            &kh,
        ),
        Some(&vault),
        key_retry.clone(),
        Arc::new(OsAgentConnector::default()),
    )
    .await
    .expect("passphrase retry should unlock key and connect");
    key_session.disconnect();
    assert_eq!(key_retry.passphrase_attempts.lock().unwrap().len(), 1);
    assert_eq!(
        vault
            .get_secret("ssh/key-pass")
            .unwrap()
            .as_ref()
            .map(|z| z.as_str()),
        Some("good-key-pass")
    );

    // 4. Quick Connect auth fallback: Agent fails -> falls back to interactive password prompt.
    let mut quick_cfg = connect_cfg(srv.addr, "bob", SshAuthMethod::Agent, &kh);
    quick_cfg.auth_fallback_to_interactive = true;
    let fallback_handler = Arc::new(RetryScriptedInteraction {
        password_attempts: Mutex::new(Vec::new()),
        password_replies: Mutex::new(vec![Some(AuthPromptSubmission {
            secret: Zeroizing::new("new-password".to_string()),
            remember_in_vault: false,
        })]),
        passphrase_attempts: Mutex::new(Vec::new()),
        passphrase_replies: Mutex::new(Vec::new()),
        remembered: Mutex::new(Vec::new()),
    });
    let fallback_session = SshSession::connect(
        quick_cfg,
        Some(&vault),
        fallback_handler.clone(),
        Arc::new(FailingAgentConnector),
    )
    .await
    .expect("auth_fallback_to_interactive should fall back from failed Agent to Password");
    fallback_session.disconnect();
    assert_eq!(fallback_handler.password_attempts.lock().unwrap().len(), 1);
}
