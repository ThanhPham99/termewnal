//! `ProxyCommand` child process stdio stream adapter for SSH transport tunneling.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use crate::error::SshError;

const MAX_STDERR_TAIL_BYTES: usize = 4096;

fn references_token(template: &str, token: char) -> bool {
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('%') => {
                    chars.next();
                }
                Some(next) if next == token => return true,
                _ => {}
            }
        }
    }
    false
}

fn validate_proxy_token(value: &str, field: &str) -> Result<(), SshError> {
    if value.is_empty() {
        return Err(SshError::Connection {
            host: value.to_string(),
            port: 0,
            reason: format!("ProxyCommand {field} token cannot be empty"),
        });
    }
    const SHELL_METACHARS: &[char] = &[
        ';', '|', '&', '$', '`', '(', ')', '<', '>', '\\', '\'', '"', '*', '?', '[', ']', '~',
        '#', '!',
    ];
    if value
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || SHELL_METACHARS.contains(&c))
    {
        return Err(SshError::Connection {
            host: value.to_string(),
            port: 0,
            reason: format!(
                "ProxyCommand {field} contains unsafe whitespace, control, or shell metacharacters"
            ),
        });
    }
    Ok(())
}

/// Validates `%h` and `%r` tokens (when referenced) against shell injection before expanding `template`.
pub fn expand_proxy_command_safe(
    template: &str,
    host: &str,
    port: u16,
    username: &str,
) -> Result<String, SshError> {
    if references_token(template, 'h') {
        validate_proxy_token(host, "%h")?;
    }
    if references_token(template, 'r') {
        validate_proxy_token(username, "%r")?;
    }
    Ok(expand_proxy_command(template, host, port, username))
}

/// Expands OpenSSH `ProxyCommand` tokens (`%h` host, `%p` port, `%r` user, `%%` literal `%`).
pub fn expand_proxy_command(template: &str, host: &str, port: u16, username: &str) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('h') => {
                    chars.next();
                    out.push_str(host);
                }
                Some('p') => {
                    chars.next();
                    out.push_str(&port.to_string());
                }
                Some('r') => {
                    chars.next();
                    out.push_str(username);
                }
                Some('%') => {
                    chars.next();
                    out.push('%');
                }
                _ => out.push('%'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Bidirectional `AsyncRead + AsyncWrite` wrapper around a spawned `ProxyCommand` child process.
pub struct ProxyCommandStream {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr_tail: Arc<Mutex<String>>,
    stderr_drain: Option<JoinHandle<()>>,
    saw_stdout_bytes: bool,
}

impl ProxyCommandStream {
    /// Spawns `template` (expanded for `host`, `port`, `username`) and connects its piped stdio.
    pub fn spawn(
        template: &str,
        host: &str,
        port: u16,
        username: &str,
    ) -> Result<Self, SshError> {
        let expanded = expand_proxy_command_safe(template.trim(), host, port, username)
            .map_err(|err| match err {
                SshError::Connection { reason, .. } => SshError::Connection {
                    host: host.to_string(),
                    port,
                    reason,
                },
                other => other,
            })?;
        if expanded.trim().is_empty() {
            return Err(SshError::Connection {
                host: host.to_string(),
                port,
                reason: "ProxyCommand is empty".to_string(),
            });
        }

        let mut cmd = build_shell_command(&expanded);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| SshError::Connection {
            host: host.to_string(),
            port,
            reason: format!("failed to spawn ProxyCommand `{expanded}`: {err}"),
        })?;

        let stdin = child.stdin.take().ok_or_else(|| SshError::Connection {
            host: host.to_string(),
            port,
            reason: "ProxyCommand missing stdin pipe".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| SshError::Connection {
            host: host.to_string(),
            port,
            reason: "ProxyCommand missing stdout pipe".to_string(),
        })?;
        let stderr = child.stderr.take();
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let stderr_drain = stderr.and_then(|err_pipe| {
            let tail = Arc::clone(&stderr_tail);
            tokio::runtime::Handle::try_current()
                .ok()
                .map(|rt| rt.spawn(drain_stderr_tail(err_pipe, tail)))
        });

        Ok(Self {
            child,
            stdin,
            stdout,
            stderr_tail,
            stderr_drain,
            saw_stdout_bytes: false,
        })
    }

    /// Returns up to 4 KiB of captured trailing `stderr` output from the `ProxyCommand` child.
    pub fn stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

async fn drain_stderr_tail(mut stderr: ChildStderr, tail: Arc<Mutex<String>>) {
    let mut buf = [0u8; 1024];
    let mut raw_tail: Vec<u8> = Vec::new();
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                raw_tail.extend_from_slice(&buf[..n]);
                if raw_tail.len() > MAX_STDERR_TAIL_BYTES {
                    let excess = raw_tail.len() - MAX_STDERR_TAIL_BYTES;
                    raw_tail.drain(..excess);
                }
                if let Ok(mut guard) = tail.lock() {
                    *guard = String::from_utf8_lossy(&raw_tail).into_owned();
                }
            }
        }
    }
}

impl Drop for ProxyCommandStream {
    fn drop(&mut self) {
        if let Some(handle) = self.stderr_drain.take() {
            handle.abort();
        }
        let _ = self.child.start_kill();
    }
}

impl AsyncRead for ProxyCommandStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.stdout).poll_read(cx, buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {
                let read_bytes = buf.filled().len().saturating_sub(before);
                if read_bytes > 0 {
                    self.saw_stdout_bytes = true;
                    return Poll::Ready(Ok(()));
                }
                if !self.saw_stdout_bytes {
                    if let Some(handle) = self.stderr_drain.as_mut() {
                        match Pin::new(handle).poll(cx) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(_) => {
                                self.stderr_drain = None;
                            }
                        }
                    }
                    let tail = self.stderr_tail();
                    let trimmed = tail.trim();
                    if !trimmed.is_empty() {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!("ProxyCommand exited: {trimmed}"),
                        )));
                    }
                }
                Poll::Ready(Ok(()))
            }
        }
    }
}

impl AsyncWrite for ProxyCommandStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

#[cfg(unix)]
fn build_shell_command(expanded: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(expanded);
    cmd
}

#[cfg(windows)]
fn build_shell_command(expanded: &str) -> Command {
    let mut cmd = Command::new("cmd");
    cmd.arg("/S").arg("/C").raw_arg(format!("\"{expanded}\""));
    cmd
}
