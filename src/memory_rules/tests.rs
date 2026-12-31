use super::*;

/// A store with nothing in it.
struct Nothing;

impl StoredLookup for Nothing {
    fn read_back(&self, _: &str) -> AdapterResult<Option<GraphRecord>> {
        Ok(None)
    }

    fn has_commit_observation(&self, _: &str) -> bool {
        false
    }

    fn read_with_commits(&self, _: &BTreeSet<String>) -> AdapterResult<Vec<GraphRecord>> {
        Ok(Vec::new())
    }

    fn read_all_records_physical(&self) -> AdapterResult<Vec<GraphRecord>> {
        Ok(Vec::new())
    }
}

/// `eg decide` copies the evidence of a candidate, and checks each copy as a
/// new claim.
#[test]
fn a_copied_observation_without_its_fields_is_refused() {
    let id = "agent_memory:v1:obs-invalid".to_owned();
    let summary = "Observation node".to_owned();
    let mut observation = GraphRecord::node(id, NodeKind::Observation, None, None, None, summary);
    if let GraphRecord::Node {
        schema_version,
        domain,
        agent_id,
        agent_kind,
        session_id,
        observed_at,
        ingested_at,
        ..
    } = &mut observation
    {
        *schema_version = AGENT_MEMORY_SCHEMA_VERSION;
        *domain = Some("agent_memory".into());
        *agent_id = Some("agent_1".into());
        *agent_kind = Some("claude-code".into());
        *session_id = Some("session_1".into());
        *observed_at = Some("2026-06-01T12:00:00Z".into());
        *ingested_at = Some("2026-06-01T12:00:00Z".into());
    }
    let batch = [observation.clone()];
    let refused = validate_agent_memory_record_for_cli(&observation, &batch, &Nothing);
    let said = refused.unwrap_err().to_string();
    let fields = ["confidence", "text", "evidence_links"];
    assert!(fields.iter().any(|field| said.contains(field)), "{said}");
}
