//! Agent-facing graph query helpers.
#![allow(
    clippy::uninlined_format_args,
    clippy::manual_let_else,
    clippy::collapsible_if,
    clippy::match_like_matches_macro,
    clippy::too_many_lines,
    clippy::doc_markdown,
    clippy::cast_precision_loss
)]

// Module list is alphabetized; each query lane lives in its own file.
mod advisories;
mod advisory_paths;
mod as_of;
mod async_blocking;
mod author_scope;
mod belief_timeline;
mod call_habits;
mod change_impact;
mod changes;
mod churn;
mod clone_divergence;
mod clones;
mod conflicts;
mod context;
mod cost;
mod coupling;
mod cycles;
mod dead_code;
mod debt_markers;
mod deleted_handle;
mod deleted_symbols;
mod deltas;
mod dep_usage;
mod deprecated_symbols;
mod deps;
mod diagnostics;
mod drift;
mod drift_reach;
mod dropped_errors;
mod effects;
mod error_context;
mod error_owners;
mod evidence_path;
mod failure_history;
mod failure_hotspots;
mod file_at_point;
mod hash_order;
mod held;
mod hidden_coupling;
mod hotspots;
mod implementors;
mod inventory_scope;
mod library_crates;
mod lifeline;
pub(crate) mod liveness;
mod load_bearing;
mod locate;
mod lock_order;
mod log_deltas;
pub(crate) mod marker_owner;
mod memory_audit;
mod memory_collapse;
mod memory_decisions;
mod method_owner;
mod name_suggestions;
mod near_clones;
mod orientation;
mod origin;
mod ownership;
mod panic_reach;
mod producer_drift;
mod public_api;
mod public_api_deltas;
mod recency;
mod redaction_audit;
mod rename_slips;
mod repo;
pub(crate) mod resolve;
mod risk_markers;
mod semantic;
mod single_identity;
mod stability;
mod stale_mentions;
mod subsystem;
mod symbols;
mod task_code_facts;
mod task_evidence;
// Appended (issue #161); kept at the end to minimize cross-lane merge conflicts.
mod task_ready;
// Appended (issue #150); kept at the end to minimize cross-lane merge conflicts.
mod blast_radius;
mod hot_paths;
mod span_stats;
mod task_overlap;
// Appended (issue #147); kept at the end to minimize cross-lane merge conflicts.
mod task_evidence_gate;
// Appended (issue #119); kept at the end to minimize cross-lane merge conflicts.
mod task_list;
mod test_hazards;
mod transaction_time;
mod transitive_callees;
mod transitive_callers;
mod tx_delta;
// Appended (issue #126); kept at the end to minimize cross-lane merge conflicts.
mod covering_tests;
mod undocumented;
mod unreferenced;
mod unsafe_reach;
mod unsafe_sites;
mod unwrap_expect;
mod verification_coverage;
mod who;
pub(crate) mod window_anchor;
// Appended (issue #225); kept at the end to minimize cross-lane merge conflicts.
mod path;
// Appended (issue #444); kept at the end to minimize cross-lane merge conflicts.
mod who_imports;
// Appended (issue #471); kept at the end to minimize cross-lane merge conflicts.
// Appended (issue #227); kept at the end to minimize cross-lane merge conflicts.
mod lint_suppressions;
// Appended (issue #214); kept at the end to minimize cross-lane merge conflicts.
mod brief;
mod swapped_args;
mod who_constructs;
mod who_matches;
// Appended (issue #112); kept at the end to minimize cross-lane merge conflicts.
mod sessions;
// Appended (issue #114); kept at the end to minimize cross-lane merge conflicts.
mod trust;
// Appended (issue #236); kept at the end to minimize cross-lane merge conflicts.
mod trust_audit;
mod unjoined;
// Appended (issue #228); kept at the end to minimize cross-lane merge conflicts.
mod neighborhood;
// Appended (issue #265); kept at the end to minimize cross-lane merge conflicts.
mod blind_spots;
// Appended (issue #262); kept at the end to minimize cross-lane merge conflicts.
mod track_record;
// Appended (issue #259); kept at the end to minimize cross-lane merge conflicts.
mod session_retrospective;
// Appended (issue #169); kept at the end to minimize cross-lane merge conflicts.
mod policy_context;
// Appended (issue #162); kept at the end to minimize cross-lane merge conflicts.
mod complexity;

pub use advisories::*;
pub use advisory_paths::*;
pub use as_of::*;
pub use author_scope::*;
pub use belief_timeline::*;
pub use change_impact::*;
pub use changes::*;
pub use churn::*;
pub use clones::*;
pub use conflicts::*;
pub use context::*;
pub use cost::*;
pub use coupling::*;
pub use cycles::*;
pub use dead_code::*;
pub use debt_markers::*;
pub use deleted_handle::*;
pub use deleted_symbols::*;
pub use deltas::*;
pub use dep_usage::*;
pub use deprecated_symbols::*;
pub use deps::*;
pub use diagnostics::*;
pub use drift::*;
pub use drift_reach::*;
pub use dropped_errors::*;
pub use effects::*;
pub use error_context::*;
pub use error_owners::*;
pub use evidence_path::*;
pub use failure_history::*;
pub use failure_hotspots::*;
pub use file_at_point::*;
pub use implementors::*;
pub use inventory_scope::InventoryScopeError;
pub(crate) use library_crates::library_crate_dir;
pub use lifeline::*;
pub use load_bearing::*;
pub use locate::*;
pub use lock_order::*;
pub use log_deltas::*;
pub use memory_audit::*;
pub use memory_decisions::*;
pub use name_suggestions::*;
pub use near_clones::*;
pub use orientation::*;
pub use origin::*;
pub use ownership::*;
pub use panic_reach::*;
pub use producer_drift::*;
pub use public_api::*;
pub use public_api_deltas::*;
pub use recency::*;
pub use redaction_audit::*;
pub use rename_slips::*;
pub use repo::*;
pub use risk_markers::*;
pub use semantic::*;
pub use single_identity::*;
pub use stability::*;
pub use stale_mentions::*;
pub use subsystem::*;
pub use symbols::*;
pub use task_code_facts::*;
pub use task_evidence::*;
pub use test_hazards::*;
pub use transaction_time::*;
pub use transitive_callees::*;
pub use transitive_callers::*;
pub use tx_delta::*;
pub use undocumented::*;
pub use unreferenced::*;
// Appended (issue #126).
pub use covering_tests::*;
pub use unsafe_reach::*;
pub use unsafe_sites::*;
pub use unwrap_expect::*;
pub use verification_coverage::*;
pub use who::*;
// Appended (issue #225); kept at the end to minimize cross-lane merge conflicts.
pub use path::*;
// Appended (issue #444); kept at the end to minimize cross-lane merge conflicts.
pub use who_imports::*;
// Appended (issue #471); kept at the end to minimize cross-lane merge conflicts.
pub use swapped_args::*;
pub use who_constructs::*;
pub use who_matches::*;
// Appended (issue #112); kept at the end to minimize cross-lane merge conflicts.
pub use sessions::*;
// Appended (issue #227); kept at the end to minimize cross-lane merge conflicts.
pub use lint_suppressions::*;
// Appended (issue #114); kept at the end to minimize cross-lane merge conflicts.
pub use trust::{TrustClass, TrustIndex};
// Appended (issue #265); kept at the end to minimize cross-lane merge conflicts.
pub use blind_spots::*;
// Appended (issue #262); kept at the end to minimize cross-lane merge conflicts.
pub use track_record::*;
// Appended (issue #259); kept at the end to minimize cross-lane merge conflicts.
pub use policy_context::*;
pub use session_retrospective::*;
// Appended (issue #214); kept at the end to minimize cross-lane merge conflicts.
pub use brief::*;
pub use unjoined::*;
// The verification-outcome rule is shared with `crate::criteria_coverage` and
// the write path, but it is not public API: re-exported crate-internally
// so the shared rule cannot fork, without widening `egregore::query`.
#[cfg_attr(not(feature = "embedded-aletheiadb"), allow(unused_imports))]
pub(crate) use trust::{
    VerificationOutcome, has_evidence_handle, is_closure_target_kind, is_verification_domain_kind,
    is_verification_domain_record, verification_outcome,
};
// Appended (issue #236); kept at the end to minimize cross-lane merge conflicts.
pub use trust_audit::*;
// Appended (issue #228); kept at the end to minimize cross-lane merge conflicts.
pub use neighborhood::*;
// Appended (issue #163); kept at the end to minimize cross-lane merge conflicts.
pub use memory_collapse::*;
// Appended (issue #162); kept at the end to minimize cross-lane merge conflicts.
pub use async_blocking::*;
pub use call_habits::*;
pub use clone_divergence::*;
pub use complexity::*;
pub use hash_order::*;
pub use held::Held;
pub use hidden_coupling::*;
pub use hotspots::*;
// Appended (issue #161); kept at the end to minimize cross-lane merge conflicts.
pub use task_ready::*;
// Appended (issue #150); kept at the end to minimize cross-lane merge conflicts.
pub use blast_radius::*;
pub use hot_paths::*;
pub use span_stats::*;
pub use task_overlap::*;
// Appended (issue #147); kept at the end to minimize cross-lane merge conflicts.
pub use task_evidence_gate::*;
// Appended (issue #119); kept at the end to minimize cross-lane merge conflicts.
pub use task_list::*;
