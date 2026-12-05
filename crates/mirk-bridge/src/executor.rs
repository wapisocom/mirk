use anyhow::{Context, Result};
use mirk_core::protocol::StreamChannel;
use mirk_core::EngineId;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::path_norm::{normalize_path_for_dialect, ShellDialect};

#[derive(Debug, Clone)]
pub struct StreamLine {
    pub channel: StreamChannel,
    pub line: String,
}

#[derive(Debug, Clone)]
pub struct JobExecutionSummary {
    pub exec_exit_code: i32,
    pub verify_exit_code: i32,
    pub output_digest: String,
    pub touched_files: Vec<String>,
}

/// Discovers locally installed developer & AI agent CLIs on the host machine (`PATH`).
pub fn discover_installed_clis() -> Vec<String> {
    let candidates = [
        "claude", "gemini", "codex", "ollama", "git", "cargo", "node", "npm", "pwsh", "bash",
    ];
    candidates
        .into_iter()
        .filter(|bin| binary_exists_on_path(bin))
        .map(String::from)
        .collect()
}

fn binary_exists_on_path(bin: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        let full = dir.join(bin);
        if full.is_file() {
            return true;
        }
        #[cfg(target_os = "windows")]
        for ext in ["exe", "cmd", "bat", "ps1"] {
            if dir.join(format!("{bin}.{ext}")).is_file() {
                return true;
            }
        }
    }
    false
}

/// Resolves the command binary + arguments for triggering a local AI CLI (`claude`, `gemini`, `codex`, `ollama`).
/// Honors `MIRK_CLAUDE_BIN` / `MIRK_GEMINI_BIN` / `MIRK_CODEX_BIN` / `MIRK_OLLAMA_BIN` overrides.
pub fn resolve_engine_invocation(engine: EngineId, prompt: &str) -> (String, Vec<String>) {
    match engine {
        EngineId::ClaudeCode => {
            let bin = std::env::var("MIRK_CLAUDE_BIN").unwrap_or_else(|_| "claude".to_string());
            (
                bin,
                vec![
                    "-p".to_string(),
                    prompt.to_string(),
                    "--output-format".to_string(),
                    "stream-json".to_string(),
                    "--verbose".to_string(),
                ],
            )
        }
        EngineId::Gemini => {
            let bin = std::env::var("MIRK_GEMINI_BIN").unwrap_or_else(|_| "gemini".to_string());
            (bin, vec!["-p".to_string(), prompt.to_string()])
        }
        EngineId::Codex => {
            let bin = std::env::var("MIRK_CODEX_BIN").unwrap_or_else(|_| "codex".to_string());
            (bin, vec!["exec".to_string(), prompt.to_string()])
        }
        EngineId::LocalLlm => {
            let bin = std::env::var("MIRK_OLLAMA_BIN").unwrap_or_else(|_| "ollama".to_string());
            let model = std::env::var("MIRK_LOCAL_MODEL")
                .unwrap_or_else(|_| "qwen2.5-coder:7b".to_string());
            (bin, vec!["run".to_string(), model, prompt.to_string()])
        }
    }
}

/// Spawns a subprocess in `working_dir`, streams `stdout` and `stderr` line-by-line in real time,
/// and returns `(exit_code, sha256_digest_prefix)`.
pub async fn stream_process(
    program: &str,
    args: &[String],
    working_dir: &Path,
    tx: mpsc::UnboundedSender<StreamLine>,
) -> Result<(i32, String)> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(working_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| {
            format!(
                "Failed to spawn local process `{program}` in {:?}",
                working_dir
            )
        })?;

    let stdout = child.stdout.take().context("Missing stdout pipe")?;
    let stderr = child.stderr.take().context("Missing stderr pipe")?;

    let tx_out = tx.clone();
    let out_handle = tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut collected = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = tx_out.send(StreamLine {
                channel: StreamChannel::Stdout,
                line: line.clone(),
            });
            collected.push(line);
        }
        collected
    });

    let tx_err = tx.clone();
    let err_handle = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut collected = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let _ = tx_err.send(StreamLine {
                channel: StreamChannel::Stderr,
                line: line.clone(),
            });
            collected.push(line);
        }
        collected
    });

    let status = child.wait().await?;
    let out_lines = out_handle.await.unwrap_or_default();
    let err_lines = err_handle.await.unwrap_or_default();

    let mut hasher = Sha256::new();
    for l in &out_lines {
        hasher.update(l.as_bytes());
        hasher.update(b"\n");
    }
    for l in &err_lines {
        hasher.update(l.as_bytes());
        hasher.update(b"\n");
    }
    let digest = format!("sha256:{}", hex::encode(&hasher.finalize()[..8]));

    Ok((status.code().unwrap_or(-1), digest))
}

/// Runs a verification shell command (`cargo test`, `npm test`, etc.) using the host shell
/// (`powershell -NoProfile -Command` on Windows, `sh -c` on macOS/Linux).
pub async fn run_shell_verification(
    verify_cmd: &str,
    working_dir: &Path,
    tx: mpsc::UnboundedSender<StreamLine>,
) -> Result<i32> {
    let (shell, args) = if cfg!(target_os = "windows") {
        (
            "powershell",
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                verify_cmd.to_string(),
            ],
        )
    } else {
        ("sh", vec!["-c".to_string(), verify_cmd.to_string()])
    };

    let _ = tx.send(StreamLine {
        channel: StreamChannel::System,
        line: format!("[VERIFYING] Running verification gate: `{verify_cmd}`"),
    });

    let (code, _) = stream_process(shell, &args, working_dir, tx).await?;
    Ok(code)
}

/// Inspects git working tree modifications (`git status --porcelain`) if `working_dir` is a git repository.
pub async fn detect_git_touched_files(working_dir: &Path) -> Vec<String> {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(working_dir)
        .output()
        .await;

    let Ok(out) = output else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.get(3..).map(str::trim).map(String::from))
        .filter(|s| !s.is_empty())
        .collect()
}

/// Executes an end-to-end bridge job: normalizes path for host OS, invokes local AI CLI,
/// streams stdout/stderr live, detects touched files, and runs optional verification command.
pub async fn execute_bridge_job(
    engine: EngineId,
    raw_working_dir: &str,
    prompt_or_cmd: &str,
    verify_cmd: Option<&str>,
    tx: mpsc::UnboundedSender<StreamLine>,
) -> Result<JobExecutionSummary> {
    let host_dialect = ShellDialect::detect_host_default();
    let normalized_dir = normalize_path_for_dialect(raw_working_dir, host_dialect)
        .with_context(|| format!("Invalid working_dir `{raw_working_dir}`"))?;
    let dir_path = Path::new(&normalized_dir);

    let (bin, args) = resolve_engine_invocation(engine, prompt_or_cmd);
    let _ = tx.send(StreamLine {
        channel: StreamChannel::System,
        line: format!(
            "[BRIDGE] Launching `{bin}` on {:?} in `{normalized_dir}`",
            host_dialect
        ),
    });

    let (exec_exit_code, output_digest) = stream_process(&bin, &args, dir_path, tx.clone()).await?;
    let touched_files = detect_git_touched_files(dir_path).await;

    let verify_exit_code = if exec_exit_code != 0 {
        exec_exit_code
    } else if let Some(vcmd) = verify_cmd {
        run_shell_verification(vcmd, dir_path, tx).await?
    } else {
        0
    };

    Ok(JobExecutionSummary {
        exec_exit_code,
        verify_exit_code,
        output_digest,
        touched_files,
    })
}
