pub mod claude_export;
pub mod executor;
pub mod path_norm;
pub mod providers;
pub mod session_importer;
pub mod tunnel;
pub mod usage;

pub use claude_export::{parse_claude_export_bytes, parse_claude_export_json, CLAUDE_APP_FOLDER};
pub use executor::{
    discover_installed_clis, execute_bridge_job, resolve_engine_invocation, JobExecutionSummary,
    StreamLine,
};
pub use path_norm::{
    is_path_hygienic, normalize_path_for_dialect, quote_shell_arg, PathNormError, ShellDialect,
};
pub use providers::{
    execute_provider_chat_turn, extract_real_git_diff, install_provider_sdk,
    launch_provider_sdk_login, locate_sdk_binary, open_claude_session_in_desktop,
    probe_all_providers, ProviderId, ProviderModelSpec, ProviderProbeReport, ProviderTurnOutput,
    RealGitDiff, SdkActionOutcome,
};
pub use session_importer::{
    compile_handoff_capsule, discover_default_local_agent_sessions, parse_claude_code_jsonl_file,
    parse_cursor_vscdb_readonly, parse_generic_agent_jsonl_file, parse_raw_transcript_payload,
    redact_sensitive_text, scan_external_transcript_directory, ExternalAgentSource, HandoffCapsule,
    ImportedAgentSession, ImportedTurn,
};
pub use tunnel::{run_bridge_connection_once, run_persistent_tunnel, BridgeConfig};
pub use usage::{
    compute_model_limit_status, detect_limit_error, fetch_provider_usage, ModelLimitStatus,
    ProviderUsage, UsageWindow,
};
