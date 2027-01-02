pub mod agents;
pub mod auth_detect;
pub mod claude_export;
mod claude_rows;
pub mod cloud;
pub mod computers;
pub mod devsly;
pub mod executor;
pub mod file_swap;
pub mod gentle_reading;
pub mod judge;
pub mod known_transcripts;
pub mod model_discovery;
pub mod morse_agent;
pub mod page_sign_in;
pub mod path_norm;
#[cfg(windows)]
pub mod processes;
pub mod project_copy;
pub mod project_files;
pub mod provider_setup;
pub mod providers;
pub mod restore_files;
pub mod running_agents;
pub mod saved_changes;
pub mod sdk_bin;
pub mod session_importer;
pub mod shell_text;
pub mod skill_install;
pub mod ssh;
pub mod ssh_sign_in;
pub mod tool_install;
pub mod tunnel;
mod turn_diff;
pub mod usage;

pub use auth_detect::{AuthReport, AuthSource, AuthState, GeminiAuthKind};
pub use claude_export::{parse_claude_export_bytes, parse_claude_export_json, CLAUDE_APP_FOLDER};
pub use claude_rows::TooLarge;
pub use devsly::{DevslyHub, DevslyLookup, LookupOutcome, SkillHit};
pub use executor::{
    discover_installed_clis, execute_bridge_job, execute_bridge_job_with_policy,
    resolve_engine_invocation, resolve_engine_launch, validate_working_dir, verify_cmd_permitted,
    EngineLaunch, ExecPolicy, JobExecutionSummary, StreamLine, TIMEOUT_EXIT_CODE,
};
pub use judge::{
    execute_arbiter_review_turn, execute_arbiter_review_turn_with_creds, parse_arbiter_verdict,
    ArbiterReviewOutput, JudgedRequest, JUDGE_ADVISORY_MIN_SCORE,
};
pub use model_discovery::{
    claude_known_catalog_models, credential_fingerprint, credentials_from_env,
    credentials_from_env_and_home, credentials_from_lookup, discover_provider, discoverer_for,
    discovery_http_client, morse_fallback_models, ollama_base_from_host, supplement_claude_catalog,
    AnthropicDiscovery, AntigravityDiscovery, ClaudeCliAliases, CodexCliCache, DiscoveredModel,
    DiscoveryError, DiscoveryErrorKind, DiscoveryOutcome, DiscoveryService, GeminiDiscovery,
    ModelDiscovery, ModelSource, MorseDiscovery, OllamaDiscovery, OpenAiDiscovery,
    ProviderCredentials, RunnableVia,
};
pub use morse_agent::{
    clear_provider_api_key, compact_conversation_history, credentials_vault_path,
    delete_morse_session_jsonl, execute_morse_agent_turn, execute_morse_agent_turn_streaming,
    execute_morse_agent_turn_streaming_with_diff, execute_morse_agent_turn_streaming_with_tasks,
    execute_morse_arbiter_turn, load_stored_credentials, masked_key_prefix, morse_sessions_dir,
    normalize_morse_base_url, parse_morse_sessions_dir, persist_morse_session_jsonl,
    save_provider_api_key, validate_api_key_input, verify_morse_api_key, CompactedHistory,
    MorseKeyVerification, MorseLiveProgress, MorsePersistedTurn, MorseTaskStep, MorseTurnOutcome,
    MorseUsage, StoredApiCredentials, MORSE_DEFAULT_BASE,
};
pub use page_sign_in::{answer_page_sign_in, page_sign_in, PageSignIn};
pub use path_norm::{
    is_path_hygienic, normalize_path_between_dialects, normalize_path_for_dialect, quote_shell_arg,
    try_quote_shell_arg, PathNormError, ShellDialect,
};
pub use provider_setup::{
    cancel_provider_login, install_provider_sdk_detailed, install_provider_sdk_with,
    launch_provider_sdk_login_detailed, login_status_poll, plan_terminal_launch,
    provider_auth_status, sign_in_changed_at, summarize_npm_failure, CancelHandle, InstallOptions,
    LoginHow, LoginPollOptions, LoginPollOutcome, NextStep, ProviderAuthStatus, SdkActionDetail,
};
pub use providers::{
    apply_benchlm_scores, build_provider_routing_profiles, execute_provider_chat_turn,
    execute_provider_chat_turn_streaming, execute_provider_chat_turn_streaming_with_perms,
    execute_provider_chat_turn_streaming_with_tasks, execute_provider_chat_turn_with_creds,
    extract_real_git_diff, install_provider_sdk, is_safe_session_id, launch_provider_sdk_login,
    locate_sdk_binary, open_claude_session_in_desktop, probe_all_providers,
    probe_all_providers_detailed, probe_all_providers_detailed_with,
    probe_all_providers_with_discovery, specs_from_discovered, take_finished_steps,
    ProviderDiscoveryInfo, ProviderId, ProviderModelSpec, ProviderProbeDetail, ProviderProbeReport,
    ProviderTurnOutput, RealGitDiff, SdkActionOutcome,
};
pub use session_importer::{
    chat_title, compile_handoff_capsule, discover_claude_desktop_sessions,
    discover_default_local_agent_sessions, discover_default_local_agent_sessions_with_report,
    normalize_timestamp, parse_claude_code_jsonl_file, parse_cursor_vscdb_readonly,
    parse_gemini_cli_jsonl_file, parse_generic_agent_jsonl_file, parse_ide_global_cursor_disk_kv,
    parse_ide_vscdb_sessions, parse_ollama_desktop_sqlite, parse_raw_transcript_payload,
    parse_raw_transcript_payload_all, read_claude_code_jsonl_file, redact_sensitive_text,
    scan_external_transcript_directory, scan_external_transcript_directory_with_report, AppPart,
    ExternalAgentSource, HandoffCapsule, ImportedAgentSession, ImportedTurn, ScanReport,
};
pub use tunnel::{
    agent_token_from_env, build_tunnel_request, default_agent_id, run_bridge_connection_once,
    run_bridge_connection_with_token, run_persistent_tunnel, validate_hub_url, BridgeConfig,
    AGENT_TOKEN_ENV,
};
pub use usage::{
    ask_for_limits, compute_model_limit_status, detect_limit_error, fetch_provider_usage,
    forget_claude_limits, is_morse_empty, keep_claude_limits, limit_reset_told, refused_slugs,
    try_claude_again, LimitQuestion, ModelLimitStatus, ProviderUsage, Refusal, UsageWindow,
    REFUSAL_HOLDS,
};
