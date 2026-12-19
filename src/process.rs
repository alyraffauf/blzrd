use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

pub async fn run_with_env(cmd: &str, args: &[&str], envs: &[(&str, &str)]) -> Result<Vec<u8>> {
    let display = format!("{} {}", cmd, args.join(" "));

    let mut command = Command::new(cmd);
    command.args(args).kill_on_drop(true);
    for (key, value) in envs {
        command.env(key, value);
    }

    let output = command
        .output()
        .await
        .with_context(|| format!("failed to spawn {display}"))?;

    let was_success = output.status.success();

    if log::log_enabled!(log::Level::Debug) {
        let std_out = String::from_utf8_lossy(&output.stdout);
        let std_err = String::from_utf8_lossy(&output.stderr);
        log_debug(&display, &std_out, &std_err);
    }

    if !was_success {
        let std_err = String::from_utf8_lossy(&output.stderr);
        let detail = if std_err.trim().is_empty() {
            String::from_utf8_lossy(&output.stdout)
        } else {
            std_err
        };
        anyhow::bail!("{display} failed: {}", detail.trim());
    }

    Ok(output.stdout)
}

/// Report stderr as it arrives for commands whose stdout is unused.
pub async fn run_streaming_stderr(
    cmd: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    mut on_line: impl FnMut(&str),
) -> Result<()> {
    let display = format!("{} {}", cmd, args.join(" "));
    log::debug!("$ {display}");
    let mut child = Command::new(cmd)
        .args(args)
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to spawn {display}"))?;
    let stderr = child
        .stderr
        .take()
        .with_context(|| format!("failed to capture stderr from {display}"))?;
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut stderr_tail = Vec::new();
    while stderr
        .read_until(b'\n', &mut line)
        .await
        .with_context(|| format!("failed to read stderr from {display}"))?
        != 0
    {
        let message = String::from_utf8_lossy(&line);
        let message = message.trim_end_matches(['\r', '\n']);
        if !message.is_empty() {
            on_line(message);
            if stderr_tail.len() >= 25 {
                stderr_tail.remove(0);
            }
            stderr_tail.push(message.to_owned());
        }
        line.clear();
    }

    let status = child
        .wait()
        .await
        .with_context(|| format!("failed waiting for {display}"))?;
    if !status.success() {
        if stderr_tail.is_empty() {
            anyhow::bail!("{display} failed: {status}");
        }
        anyhow::bail!("{display} failed ({status}): {}", stderr_tail.join("\n"));
    }
    Ok(())
}

/// Run `cmd args...`, stream stderr lines to `on_stderr_line` as they arrive,
/// and deserialize stdout as JSON into `T`.
pub async fn run_json_streaming_stderr<T, OnLine>(
    cmd: &str,
    args: &[&str],
    envs: &[(&str, &str)],
    mut on_stderr_line: OnLine,
) -> Result<T>
where
    T: DeserializeOwned,
    OnLine: FnMut(&str),
{
    let display = format!("{} {}", cmd, args.join(" "));
    log::debug!("$ {display}");

    let mut child = Command::new(cmd)
        .args(args)
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to spawn {display}"))?;

    let mut stdout = child
        .stdout
        .take()
        .with_context(|| format!("failed to capture stdout from {display}"))?;
    let stderr = child
        .stderr
        .take()
        .with_context(|| format!("failed to capture stderr from {display}"))?;

    let stdout_task = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).await?;
        Ok::<Vec<u8>, std::io::Error>(bytes)
    });

    let mut stderr_reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut stderr_tail = Vec::new();
    let capture_debug = log::log_enabled!(log::Level::Debug);
    let mut stderr_debug = String::new();

    while stderr_reader
        .read_until(b'\n', &mut line)
        .await
        .with_context(|| format!("failed to read stderr from {display}"))?
        != 0
    {
        let message = String::from_utf8_lossy(&line);
        let message = message.trim_end_matches(['\r', '\n']);
        if !message.is_empty() {
            on_stderr_line(message);
            if capture_debug {
                stderr_debug.push_str(message);
                stderr_debug.push('\n');
            }
            if let Some(payload) = message.strip_prefix("@nix ") {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) {
                    if value.get("action").and_then(serde_json::Value::as_str) == Some("msg") {
                        if let Some(msg) = value.get("msg").and_then(serde_json::Value::as_str) {
                            let trimmed = msg.trim();
                            if !trimmed.is_empty() {
                                if stderr_tail.len() >= 25 {
                                    stderr_tail.remove(0);
                                }
                                stderr_tail.push(trimmed.to_owned());
                            }
                        }
                    }
                }
            } else {
                if stderr_tail.len() >= 25 {
                    stderr_tail.remove(0);
                }
                stderr_tail.push(message.to_owned());
            }
        }
        line.clear();
    }

    let status = child
        .wait()
        .await
        .with_context(|| format!("failed waiting for {display}"))?;
    let stdout_bytes = stdout_task
        .await
        .context("stdout reader task failed")?
        .with_context(|| format!("failed to read stdout from {display}"))?;

    if capture_debug {
        let stdout_str = String::from_utf8_lossy(&stdout_bytes);
        log_debug(&display, &stdout_str, &stderr_debug);
    }

    if !status.success() {
        let detail = if stderr_tail.is_empty() {
            let stdout_str = String::from_utf8_lossy(&stdout_bytes);
            if stdout_str.trim().is_empty() {
                status.to_string()
            } else {
                stdout_str.trim().to_owned()
            }
        } else {
            stderr_tail.join("\n")
        };
        anyhow::bail!("{display} failed: {detail}");
    }

    serde_json::from_slice(&stdout_bytes).with_context(|| format!("invalid JSON from {display}"))
}

/// Run a command that emits one JSON value per line, streaming each parsed
/// value to `on_line` as soon as it arrives.
pub async fn run_json_lines<T, OnLine>(cmd: &str, args: &[&str], mut on_line: OnLine) -> Result<()>
where
    T: DeserializeOwned,
    OnLine: FnMut(T) -> Result<()>,
{
    let display = format!("{} {}", cmd, args.join(" "));

    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn {display}"))?;
    let stdout = child
        .stdout
        .take()
        .with_context(|| format!("failed to capture stdout from {display}"))?;
    let stderr = child
        .stderr
        .take()
        .with_context(|| format!("failed to capture stderr from {display}"))?;

    let stderr_task = tokio::spawn(async move {
        let mut text = String::new();
        BufReader::new(stderr).read_to_string(&mut text).await?;
        Ok::<String, std::io::Error>(text)
    });

    let capture_stdout = log::log_enabled!(log::Level::Debug);
    let mut stdout_lines = BufReader::new(stdout).lines();
    let mut stdout_text = String::new();
    while let Some(line) = stdout_lines
        .next_line()
        .await
        .with_context(|| format!("failed to read stdout from {display}"))?
    {
        if line.trim().is_empty() {
            continue;
        }

        if capture_stdout {
            stdout_text.push_str(&line);
            stdout_text.push('\n');
        }
        let value: T = serde_json::from_str(&line)
            .with_context(|| format!("invalid JSON from {display}: {line}"))?;
        on_line(value)?;
    }

    let status = child
        .wait()
        .await
        .with_context(|| format!("failed waiting for {display}"))?;
    let stderr_text = stderr_task
        .await
        .context("stderr reader task failed")?
        .with_context(|| format!("failed to read stderr from {display}"))?;

    if capture_stdout {
        log_debug(&display, &stdout_text, &stderr_text);
    }

    if !status.success() {
        let detail = if stderr_text.trim().is_empty() {
            &stdout_text
        } else {
            &stderr_text
        };
        anyhow::bail!("{display} failed: {}", detail.trim());
    }

    Ok(())
}

pub async fn run_json_with_env<T: DeserializeOwned>(
    cmd: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<T> {
    let display = format!("{} {}", cmd, args.join(" "));
    let output = run_with_env(cmd, args, envs).await?;
    serde_json::from_slice(&output).with_context(|| format!("invalid JSON from {display}"))
}

/// Emit subprocess details at the debug log level (only visible with `--debug`).
pub(crate) fn log_debug(command: &str, std_out: &str, std_err: &str) {
    log::debug!("$ {command}");
    if !std_out.trim().is_empty() {
        log::debug!("stdout:\n{}", std_out.trim());
    }
    if !std_err.trim().is_empty() {
        log::debug!("stderr:\n{}", std_err.trim());
    }
}
