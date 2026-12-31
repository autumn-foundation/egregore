//! Consolidated integration test binary.
//!
//! Each module below was previously a standalone `tests/*.rs` integration
//! test binary. Compiling them as modules of a single test target keeps
//! link time and on-disk debug artifacts down without changing behavior.

// Many fixtures and helpers serve only the embedded-store tests, which are
// compiled out under `--no-default-features`; keep that configuration's
// clippy gate clean without scattering per-item gates (issue #519).
#![cfg_attr(
    not(feature = "embedded-aletheiadb"),
    allow(dead_code, unused_imports, clippy::missing_const_for_fn)
)]

// The module list below is alphabetized (one `mod` line per file); keep it
// that way so parallel PRs adding test files merge without conflicts.
mod accuracy;
mod advisories;
mod advisory_paths;
mod agent_sessions;
mod allocator;
mod ambiguous_time_views;
mod antigravity;
mod asof_file_symbols;
mod async_blocking;
mod author_attribution_doc;
mod autoindex;
mod bare_name_suggestions;
mod blast_radius;
mod brief;
mod broken_pipe;
mod bulk_ingest;
mod bundle;
mod bundle_prose_scrub;
mod call_callee_identity;
mod call_habits;
mod capture_bench;
mod capture_command_redaction;
mod capture_coverage;
mod capture_proof;
mod capture_tests;
mod change_impact;
mod changes_query;
mod citation_audit;
mod claude_code;
mod claude_code_self_verification;
mod cli;
mod clones;
mod co_change_coupling;
mod codex;
mod context_pack;
mod control_catalog;
mod corpus_flip_456;
mod corpus_narrowing_characterization;
mod crate_attribution;
mod criteria_coverage;
mod cross_file_calls;
mod cross_file_constructs;
mod daemon;
#[cfg(feature = "embedded-aletheiadb")]
mod daemon_history_reads;
mod daemon_start;
mod decision_write;
mod declared_names;
mod deep_syntax_scan;
mod dependency_floors;
mod deprecation_note_secret_truncation;
mod deps;
mod deterministic_scan;
mod doc_ingest;
mod doctor;
mod drift_reach;
#[cfg(all(feature = "embedded-aletheiadb", feature = "embeddings"))]
mod embed_fixture;
mod embed_model_identity;
mod embeddings;
mod encrypted_store;
mod error_context;
mod error_owners;
mod evidence_freshness;
mod evidence_link_audit;
mod evidence_pack;
mod evidence_path;
mod evidence_write;
mod failure_history;
mod failure_write;
mod feed_import;
mod five_domain_context_join;
mod forget;
mod forget_repo;
mod forget_repo_agent_links;
#[cfg(feature = "embedded-aletheiadb")]
mod forget_repo_history_lanes;
mod freshness;
mod git_scope_scan;
mod go_scan;
mod graph_index;
mod hash_order;
#[cfg(feature = "embedded-aletheiadb")]
mod head_anchor_versions_558;
#[cfg(feature = "embedded-aletheiadb")]
mod head_anchored_span_529;
mod history;
mod history_deltas;
mod history_first_parent;
mod history_head_view;
#[cfg(feature = "embedded-aletheiadb")]
mod history_other_branch;
mod history_window_disclosure;

mod clone_divergence;
mod dropped_errors;
mod effects;
mod hidden_coupling;
mod history_abandoned_line;
#[cfg(feature = "embedded-aletheiadb")]
mod history_reappearing_edge;
mod history_safety;
mod history_source_memo;
mod history_streamed_resume;
mod history_streaming;
mod history_unit_cache;
mod history_versions;
mod history_window;
mod history_window_anchor;
mod hot_paths;
mod identity;
mod import_github;
mod import_github_behaviour;
mod incremental;
mod ingest;
mod ingest_chunked;
mod init;
mod inspect_store;
mod inventory_scope_errors;
mod lane_manifest;
mod line_ending_determinism;
mod line_ending_stability;
mod link_evidence;
mod link_logs;
mod lint_suppression_embedded;
mod load_bearing;
mod local_project;
mod local_project_jsonl_doc;
mod lock_order;
mod log_deltas;
mod manifest_deps;
mod mcp;
mod mcp_contract;
mod mcp_failure_history;
mod mcp_freshness;
#[cfg(feature = "embedded-aletheiadb")]
mod mcp_head_view;
mod mcp_record_observation;
mod mcp_search_code;
mod mcp_stdio;
mod mcp_symbol_at;
mod memory_audit;
mod memory_collapse;
mod memory_evidence_health;
mod memory_health;
mod memory_recall;
mod memory_recall_corpus;
mod mentions_contract;
mod near_clones;
mod not_a_store;
mod old_layout;
mod onramp_bounded_history;
mod onramp_mcp_registration;
mod onramp_skill_recipes;
mod open_receiver_calls;
mod panic_reach;
mod phantom_call_edges;
mod policy_context;
mod preference_approval;
mod private_key_redaction;
mod producer_drift;
mod producer_version;
mod project_config;
mod protected_artifacts;
mod provenance_chain_eval;
mod public_api_deltas;
mod python_scan;
mod query;
mod query_at;
mod query_belief_timeline;
mod query_budget;
mod query_churn;
mod query_cli;
mod query_completeness;
mod query_complexity;
mod query_conflicts;
mod query_cycles;
mod query_debt_markers;
mod query_decisions;
mod query_dep_usage;
mod query_deprecated_symbols;
mod query_diagram;
mod query_failure_hotspots;
mod query_file_head_anchor;
mod query_history_windows;
mod query_hotspots;
mod query_implementors;
mod query_latency_budget;
mod query_lifeline;
mod query_locate;
mod query_orient;
mod query_origin;
mod query_ownership;
mod query_path;
mod query_public_api;
mod query_recency;
mod query_redaction_audit;
mod query_risk_markers;
mod query_subsystem;
mod query_symbol_roles;
mod query_symbols;
mod query_symbols_history_585;
mod query_track_record;
mod query_trust_audit;
mod query_tx_delta;
mod query_undocumented;
mod query_unreferenced;
mod query_unsafe_sites;
mod quoted_env_secret_redaction;
mod rename_slips;
mod risk;
mod scan_scope;
mod stability;
mod stale_mentions;
mod unsafe_reach;
// Appended (issue #227); kept at the end to minimize cross-lane merge conflicts.
mod query_suppressions;
// Appended (issue #265); kept at the end to minimize cross-lane merge conflicts.
mod query_blind_spots;
mod query_unwrap_expect;
mod query_verification_coverage;
mod query_verification_freshness;
mod query_who;
mod query_who_constructs;
mod query_who_imports;
mod range_delta_repo_gating;
mod range_deltas;
mod read_snapshot;
mod record_budget;
mod record_resolve;
mod redaction;
mod redaction_report;
mod reembed;
mod refresh;
#[cfg(feature = "embedded-aletheiadb")]
mod refresh_watch;
mod reingest_noop;
mod repair;
mod repeated_imports;
mod repo_catalog;
mod repo_scope;
mod resolve_frames;
mod resolve_frames_by_name;
mod retire;
mod review_coverage;
mod route_registration;
mod scan_coverage;
mod scan_logs;
mod schema_constraints;
mod schema_export;
mod schema_versioning;
mod scip_export;
mod semantic_confidence;
mod semantic_drift;
mod semantic_drift_calibration;
mod semantic_index_identity;
mod semantic_index_unreadable;
mod semantic_provenance;
mod semantic_relevance;
mod semantic_relevance_gate;
mod semantic_tx_as_of;
mod serve;
mod serve_engine;
mod serve_feed;
mod served_history;
mod session_retrospective;
mod similar_symbols;
mod store_contention;
mod store_export;
#[cfg(feature = "embedded-aletheiadb")]
mod store_write_order;
#[cfg(feature = "embedded-aletheiadb")]
mod stored_record_repair;
mod supersede_write;
mod symbol_latency;
mod symbol_metadata;
#[cfg(feature = "embedded-aletheiadb")]
mod task_corpus;
mod task_evidence_gate;
mod task_list_cli;
mod task_overlap_cli;
mod task_query;
mod task_ready;
mod task_ready_cli;
mod task_ready_import;
mod task_render_control_chars;
mod temporal;
mod temporal_status;
mod test_hazards;
mod token_cost;
mod trait_dispatch;
mod trait_method_signatures;
mod traj;
mod traj_cost;
mod transaction_time;
mod transitive_callees;
mod transitive_callers;
mod trust_class;
mod typescript_scan;
mod unparseable_scan;
mod validate;
mod verify_scan;
mod watch;
// Appended (issue #246); kept at the end to minimize cross-lane merge conflicts.
mod query_diagnostics;
// Appended (issue #126); kept at the end to minimize cross-lane merge conflicts.
mod covering_tests;
// Appended (issue #240); kept at the end to minimize cross-lane merge conflicts.
mod query_dead_code;
// Appended (issue #196); kept at the end to minimize cross-lane merge conflicts.
mod query_store_coverage;
mod text_render_control_chars;
mod transcript_test_verification;
// Warden: credential URLs in scan-logs input must be redacted (database_url).
mod http_credential_redaction;
mod log_frame_host_paths;
mod scan_logs_credential_urls;
// Warden: a repository's .git/config never makes a read command run a program.
mod git_config_command_exec;
// Warden: eg scan never reads a file outside the repository through a symlink.
mod scan_symlink_escape;
// Warden: eg never writes its own files through a planted symlink.
mod planted_write_symlink;
// Wayfinder: every `eg write` invalid_field rejection names the accepted shape.
mod write_error_remedy;
// Warden: one long name in a source file never exhausts memory in eg scan.
mod long_name_scan;
// Warden: eg scan holds the graph it writes once, not several times over.
mod scan_memory_peak;
// Issue #777: a file with a syntax error never answers `complete`.
mod syntax_errors;
mod who_matches;
