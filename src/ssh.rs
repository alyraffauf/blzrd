use std::time::Duration;

use anyhow::{Context, Result};
use openssh::{KnownHosts, Session, SessionBuilder};

use crate::process::log_debug;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SERVER_ALIVE_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyPolicy {
    Strict,
    AcceptNew,
}

impl HostKeyPolicy {
    fn known_hosts(self) -> KnownHosts {
        match self {
            Self::Strict => KnownHosts::Strict,
            Self::AcceptNew => KnownHosts::Add,
        }
    }

    pub fn nix_ssh_option(self) -> &'static str {
        match self {
            Self::Strict => "-o StrictHostKeyChecking=yes",
            Self::AcceptNew => "-o StrictHostKeyChecking=accept-new",
        }
    }
}

/// Distinguishes SSH transport/connection loss from a non-zero remote exit code.
#[derive(Debug)]
pub enum RunError {
    Transport(anyhow::Error),
    RemoteFailure(anyhow::Error),
}

impl RunError {
    pub fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Transport(err) | Self::RemoteFailure(err) => err,
        }
    }
}

/// Reusable multiplexed OpenSSH `ControlMaster` connection to a single target.
pub struct Connection {
    target: String,
    host_key_policy: HostKeyPolicy,
    session: Option<Session>,
}

impl Connection {
    pub async fn connect(target: &str, host_key_policy: HostKeyPolicy) -> Result<Self> {
        let session = open_session(target, host_key_policy).await?;
        Ok(Self {
            target: target.to_owned(),
            host_key_policy,
            session: Some(session),
        })
    }

    /// Run a POSIX shell script via `sh -c` over the multiplexed session, returning
    /// whether any error was an SSH transport drop or a remote command failure.
    pub async fn run_shell_classified(&mut self, script: &str) -> Result<Vec<u8>, RunError> {
        let display = format!("ssh {} sh -c {script}", self.target);
        self.ensure_connected().await?;

        let session = self.session.as_ref().expect("session initialized above");
        let output = match session
            .shell(script)
            .output()
            .await
            .with_context(|| format!("failed to run {display}"))
        {
            Ok(output) => output,
            Err(error) => {
                self.drop_session().await;
                return Err(RunError::Transport(error));
            }
        };

        self.handle_output(&display, output).await
    }

    /// Run a remote command over the multiplexed session, returning whether any
    /// error was an SSH transport drop or a remote command failure.
    pub async fn run_classified(
        &mut self,
        program: &str,
        args: &[&str],
    ) -> Result<Vec<u8>, RunError> {
        self.run_once(program, args).await
    }

    /// Run a remote command over the multiplexed session.
    pub async fn run(&mut self, program: &str, args: &[&str]) -> Result<Vec<u8>> {
        self.run_once(program, args)
            .await
            .map_err(RunError::into_anyhow)
    }

    /// Run a remote command, reconnecting once if the underlying SSH transport dropped
    /// (for example, when activation restarts `sshd`).
    pub async fn run_reconnecting(&mut self, program: &str, args: &[&str]) -> Result<Vec<u8>> {
        match self.run_once(program, args).await {
            Ok(stdout) => Ok(stdout),
            Err(RunError::RemoteFailure(err)) => Err(err),
            Err(RunError::Transport(first_err)) => {
                log::debug!(
                    "SSH transport to {} dropped ({first_err:#}); reconnecting",
                    self.target
                );
                self.drop_session().await;
                self.run_once(program, args)
                    .await
                    .map_err(RunError::into_anyhow)
            }
        }
    }

    /// Close the underlying SSH `ControlMaster` cleanly.
    pub async fn close(mut self) {
        self.drop_session().await;
    }

    async fn drop_session(&mut self) {
        if let Some(session) = self.session.take() {
            if let Err(error) = session.close().await {
                log::debug!("failed to close SSH session to {}: {error}", self.target);
            }
        }
    }

    async fn ensure_connected(&mut self) -> Result<(), RunError> {
        if self.session.is_none() {
            let session = open_session(&self.target, self.host_key_policy)
                .await
                .map_err(RunError::Transport)?;
            self.session = Some(session);
        }
        Ok(())
    }

    async fn run_once(&mut self, program: &str, args: &[&str]) -> Result<Vec<u8>, RunError> {
        let display = format!("ssh {} {program} {}", self.target, args.join(" "));
        self.ensure_connected().await?;

        let session = self.session.as_ref().expect("session initialized above");
        let output = match session
            .command(program)
            .args(args)
            .output()
            .await
            .with_context(|| format!("failed to run {display}"))
        {
            Ok(output) => output,
            Err(error) => {
                self.drop_session().await;
                return Err(RunError::Transport(error));
            }
        };

        self.handle_output(&display, output).await
    }

    async fn handle_output(
        &mut self,
        display: &str,
        output: std::process::Output,
    ) -> Result<Vec<u8>, RunError> {
        if log::log_enabled!(log::Level::Debug) {
            let std_out = String::from_utf8_lossy(&output.stdout);
            let std_err = String::from_utf8_lossy(&output.stderr);
            log_debug(display, &std_out, &std_err);
        }

        if !output.status.success() {
            let std_err = String::from_utf8_lossy(&output.stderr);
            let detail = if std_err.trim().is_empty() {
                String::from_utf8_lossy(&output.stdout)
            } else {
                std_err
            };
            // OpenSSH exits 255 on transport/connection loss.
            if output.status.code() == Some(255) {
                self.drop_session().await;
                return Err(RunError::Transport(anyhow::anyhow!(
                    "{display} failed: {}",
                    detail.trim()
                )));
            }
            return Err(RunError::RemoteFailure(anyhow::anyhow!(
                "{display} failed: {}",
                detail.trim()
            )));
        }

        Ok(output.stdout)
    }
}

async fn open_session(target: &str, host_key_policy: HostKeyPolicy) -> Result<Session> {
    let mut builder = SessionBuilder::default();
    builder
        .known_hosts_check(host_key_policy.known_hosts())
        .connect_timeout(CONNECT_TIMEOUT)
        .server_alive_interval(SERVER_ALIVE_INTERVAL);

    builder
        .connect(target)
        .await
        .with_context(|| format!("failed to connect to {target}"))
}
