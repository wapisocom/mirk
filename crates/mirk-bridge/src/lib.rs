pub mod claude_export;
pub mod executor;
pub mod model_discovery;
pub mod path_norm;
pub mod providers;
pub mod session_importer;
pub mod tunnel;
pub mod usage;

pub use claude_export::{parse_claude_export_bytes, parse_claude_export_json, CLAUDE_APP_FOLDER};
pub use executor::{
    discover_installed_clis, execute_bridge_job, execute_bridge_job_with_policy,
    resolve_engine_invocation, resolve_engine_launch, validate_working_dir, verify_cmd_permitted,
    EngineLaunch, ExecPolicy, JobExecutionSummary, StreamLine, TIMEOUT_EXIT_CODE,
};
pub use model_discovery::{
    credential_fingerprint, credentials_from_env, credentials_from_lookup, discover_provider,
    discoverer_for, discovery_http_client, ollama_base_from_host, AnthropicDiscovery,
    AntigravityStatic, ClaudeCliAliases, CodexCliCache, DiscoveredModel, DiscoveryError,
    DiscoveryErrorKind, DiscoveryOutcome, DiscoveryService, GeminiDiscovery, ModelDiscovery,
    ModelSource, OllamaDiscovery, OpenAiDiscovery, ProviderCredentials, RunnableVia,
};
pub use path_norm::{
    is_path_hygienic, normalize_path_between_dialects, normalize_path_for_dialect, quote_shell_arg,
    try_quote_shell_arg, PathNormError, ShellDialect,
};
pub use providers::{
    apply_benchlm_scores, build_provider_routing_profiles, execute_provider_chat_turn,
    extract_real_git_diff, install_provider_sdk, launch_provider_sdk_login, locate_sdk_binary,
    open_claude_session_in_desktop, probe_all_providers, probe_all_providers_with_discovery,
    specs_from_discovered, ProviderDiscoveryInfo, ProviderId, ProviderModelSpec,
    ProviderProbeReport, ProviderTurnOutput, RealGitDiff, SdkActionOutcome,
};
pub use session_importer::{
    compile_handoff_capsule, discover_default_local_agent_sessions,
    discover_default_local_agent_sessions_with_report, normalize_timestamp,
    parse_claude_code_jsonl_file, parse_cursor_vscdb_readonly, parse_generic_agent_jsonl_file,
    parse_ide_vscdb_sessions, parse_raw_transcript_payload, parse_raw_transcript_payload_all,
    redact_sensitive_text, scan_external_transcript_directory,
    scan_external_transcript_directory_with_report, ExternalAgentSource, HandoffCapsule,
    ImportedAgentSession, ImportedTurn, ScanReport,
};
pub use tunnel::{
    agent_token_from_env, build_tunnel_request, default_agent_id, run_bridge_connection_once,
    run_bridge_connection_with_token, run_persistent_tunnel, validate_hub_url, BridgeConfig,
    AGENT_TOKEN_ENV,
};
pub use usage::{
    compute_model_limit_status, detect_limit_error, fetch_provider_usage, ModelLimitStatus,
    ProviderUsage, UsageWindow,
};
