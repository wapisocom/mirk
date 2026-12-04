use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use mirk_core::protocol::{AgentWsMessage, ServerToAgentCommand, StreamChannel};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{error, info, warn};

use crate::executor::{discover_installed_clis, execute_bridge_job, StreamLine};
use crate::path_norm::ShellDialect;

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub agent_id: String,
    pub hub_ws_url: String,
}

/// Connects outbound once to `mirkd` (`/ws/agent`), registers host capabilities,
/// and processes streamed execution jobs until the connection closes.
pub async fn run_bridge_connection_once(cfg: &BridgeConfig) -> Result<()> {
    let (ws_stream, _) = connect_async(&cfg.hub_ws_url)
        .await
        .with_context(|| format!("Failed to connect outbound tunnel to {}", cfg.hub_ws_url))?;

    let (mut ws_sink, mut ws_source) = ws_stream.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<AgentWsMessage>();

    let register_msg = AgentWsMessage::Register {
        agent_id: cfg.agent_id.clone(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        default_shell: ShellDialect::detect_host_default().as_str().to_string(),
        detected_clis: discover_installed_clis(),
    };
    out_tx.send(register_msg)?;

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Ok(json) = serde_json::to_string(&msg) {
                if ws_sink.send(Message::Text(json)).await.is_err() {
                    break;
                }
            }
        }
    });

    while let Some(frame) = ws_source.next().await {
        let msg = frame?;
        let Message::Text(text) = msg else {
            continue;
        };

        let Ok(cmd) = serde_json::from_str::<ServerToAgentCommand>(&text) else {
            warn!("Ignored unrecognized frame from server: {}", text);
            continue;
        };

        match cmd {
            ServerToAgentCommand::Registered { agent_id } => {
                info!("Bridge agent `{agent_id}` registered on hub");
            }
            ServerToAgentCommand::Ping => {
                let _ = out_tx.send(AgentWsMessage::Heartbeat {
                    agent_id: cfg.agent_id.clone(),
                });
            }
            ServerToAgentCommand::ExecuteJob {
                session_id,
                job_id,
                engine,
                working_dir,
                prompt_or_cmd,
                verify_cmd,
            } => {
                let tx_job = out_tx.clone();
                tokio::spawn(async move {
                    let (line_tx, mut line_rx) = mpsc::unbounded_channel::<StreamLine>();
                    let tx_chunks = tx_job.clone();
                    let sid_clone = session_id.clone();
                    let jid_clone = job_id.clone();

                    let forwarder = tokio::spawn(async move {
                        while let Some(sl) = line_rx.recv().await {
                            let _ = tx_chunks.send(AgentWsMessage::StreamChunk {
                                session_id: sid_clone.clone(),
                                job_id: jid_clone.clone(),
                                stream: sl.channel,
                                line: sl.line,
                            });
                        }
                    });

                    let exec_res = execute_bridge_job(
                        engine,
                        &working_dir,
                        &prompt_or_cmd,
                        verify_cmd.as_deref(),
                        line_tx,
                    )
                    .await;

                    let _ = forwarder.await;

                    match exec_res {
                        Ok(summary) => {
                            let _ = tx_job.send(AgentWsMessage::JobCompleted {
                                session_id,
                                job_id,
                                exec_exit_code: summary.exec_exit_code,
                                verify_exit_code: summary.verify_exit_code,
                                output_digest: summary.output_digest,
                                touched_files: summary.touched_files,
                            });
                        }
                        Err(err) => {
                            let _ = tx_job.send(AgentWsMessage::StreamChunk {
                                session_id: session_id.clone(),
                                job_id: job_id.clone(),
                                stream: StreamChannel::Stderr,
                                line: format!("Bridge execution error: {err:#}"),
                            });
                            let _ = tx_job.send(AgentWsMessage::JobCompleted {
                                session_id,
                                job_id,
                                exec_exit_code: 127,
                                verify_exit_code: 127,
                                output_digest: "sha256:error".to_string(),
                                touched_files: Vec::new(),
                            });
                        }
                    }
                });
            }
        }
    }

    writer_task.abort();
    Ok(())
}

/// Resilient outbound tunnel loop with bounded exponential backoff for long-lived workstation agents.
pub async fn run_persistent_tunnel(cfg: BridgeConfig) -> Result<()> {
    let mut backoff_ms = 500u64;
    loop {
        match run_bridge_connection_once(&cfg).await {
            Ok(()) => {
                warn!("Tunnel closed cleanly; reconnecting in 1s...");
                backoff_ms = 1000;
            }
            Err(err) => {
                error!("Outbound tunnel disconnected: {err:#}; retrying in {backoff_ms}ms");
                backoff_ms = (backoff_ms * 2).min(15_000);
            }
        }
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
    }
}
