//! `record_observation`, `record_failure` and `record_decision`: what an agent
//! says, with the code, the tasks or the checks that it is about.
//!
//! The rules and the redaction of a claim are those of `eg write`. A claim
//! names nodes that the store has. When one is not there, nothing is written.

use crate::engine::extract::{Dangling, find, write_reports};
use crate::engine::store::read::Entry;
use crate::engine::store::{NodeLabel, Store, Tally, ValidTime};
use crate::evidence::{
    DecisionRequest, EVIDENCE_DOMAINS, EvidenceProvenance, EvidenceWriteOutcome, FailureRequest,
    ObservationRequest, ProvenanceError, build_decision_records, build_failure_records,
    build_observation_records, one_of,
};
use crate::ir::{EdgeLabel as Relation, EvidenceLink};
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};

use crate::engine::tools::error::ToolError;
use crate::engine::tools::explore::domain_of;
use crate::engine::tools::view::{View, by_id, id_of};
use crate::engine::tools::{at, row};

/// Who makes a claim, and from what.
#[derive(Debug, Clone, Copy, Default)]
pub struct Author<'a> {
    /// The agent.
    pub agent: &'a str,
    /// Its kind, such as `littleguy`. `other` when it is empty.
    pub kind: &'a str,
    /// Its session.
    pub session: &'a str,
    /// When it saw this, in RFC 3339. Now when it is empty.
    pub observed_at: &'a str,
    /// The path or the hash of what the claim comes from.
    pub source: &'a str,
}

/// A node that a claim is about.
#[derive(Debug, Clone, Copy, Default)]
pub struct Evidence<'a> {
    /// Its ID in an answer, or its record ID.
    pub id: &'a str,
    /// `codegraph` or `verification`.
    pub domain: &'a str,
    /// The commit at which the claim is true: a SHA or the start of it.
    pub commit: Option<&'a str>,
}

/// Something that an agent saw.
#[derive(Debug, Clone, Copy, Default)]
pub struct Observation<'a> {
    /// Who saw it.
    pub author: Author<'a>,
    /// What it says.
    pub text: &'a str,
    /// How sure it is, from 0 to 1.
    pub confidence: Option<f64>,
    /// What it is about. At least one.
    pub evidence: &'a [Evidence<'a>],
}

/// Something that an agent decided.
#[derive(Debug, Clone, Copy, Default)]
pub struct Decision<'a> {
    /// Who decided.
    pub author: Author<'a>,
    /// The decision.
    pub text: &'a str,
    /// Why.
    pub rationale: &'a str,
    /// The repository, module or task that it covers.
    pub scope: &'a str,
    /// How sure it is, from 0 to 1.
    pub confidence: Option<f64>,
    /// What it is about. At least one.
    pub evidence: &'a [Evidence<'a>],
}

/// Something that did not work.
#[derive(Debug, Clone, Copy, Default)]
pub struct Failure<'a> {
    /// Who tried it.
    pub author: Author<'a>,
    /// `command_failure`, `patch_invalid`, `assumption_rejected` or
    /// `workflow_blocked`.
    pub kind: &'a str,
    /// What failed.
    pub text: &'a str,
    /// The exit code of a command or a patch.
    pub exit_code: Option<i64>,
    /// The code that it failed on.
    pub failed_on: &'a [&'a str],
    /// The tasks that it was for.
    pub tasks: &'a [&'a str],
}

/// Writes an observation.
///
/// # Errors
///
/// When the store cannot be read or written.
pub fn record_observation(store: &Store, claim: &Observation<'_>) -> Result<Value, ToolError> {
    let targets = Targets::new(store)?;
    let request = targets.evidence(claim.confidence, claim.evidence)?;
    let request = request.and_then(|(confidence, evidence_links)| {
        Ok(ObservationRequest {
            provenance: author(&claim.author)?,
            text: required("text", claim.text)?,
            confidence,
            evidence_links,
            supersession: None,
        })
    });
    let built = request.and_then(|request| Ok(build_observation_records(&request)?));
    targets.write(built)
}

/// Writes a decision.
///
/// # Errors
///
/// When the store cannot be read or written.
pub fn record_decision(store: &Store, claim: &Decision<'_>) -> Result<Value, ToolError> {
    let targets = Targets::new(store)?;
    let request = targets.evidence(claim.confidence, claim.evidence)?;
    let request = request.and_then(|(confidence, evidence_links)| {
        Ok(DecisionRequest {
            provenance: author(&claim.author)?,
            decision_text: required("decision_text", claim.text)?,
            rationale_summary: required("rationale_summary", claim.rationale)?,
            scope: required("scope", claim.scope)?,
            confidence,
            evidence_links,
        })
    });
    let built = request.and_then(|request| Ok(build_decision_records(&request)?));
    targets.write(built)
}

/// Writes a failure.
///
/// # Errors
///
/// When the store cannot be read or written.
pub fn record_failure(store: &Store, claim: &Failure<'_>) -> Result<Value, ToolError> {
    let targets = Targets::new(store)?;
    let code = targets.all("failed_on", claim.failed_on, Domain::Code)?;
    let tasks = targets.all("references_task", claim.tasks, Domain::Project)?;
    let request = code.and_then(|failed_on| {
        let mut provenance = author(&claim.author)?;
        if provenance.agent_kind.is_empty() {
            "other".clone_into(&mut provenance.agent_kind);
        }
        Ok(FailureRequest {
            provenance,
            failure_kind: required("failure_kind", claim.kind)?,
            text: required("text", claim.text)?,
            exit_code: claim.exit_code,
            failed_on,
            references_task: tasks?,
        })
    });
    let built = request.and_then(|request| Ok(build_failure_records(&request)?));
    targets.write(built)
}

/// Why a claim is not written.
enum Refused {
    /// A field is missing or wrong.
    Field(ProvenanceError),
    /// The store does not have what the claim is about.
    Target(String),
}

impl From<ProvenanceError> for Refused {
    fn from(error: ProvenanceError) -> Self {
        Self::Field(error)
    }
}

impl Refused {
    fn answer(self) -> Value {
        match self {
            Self::Target(detail) => {
                let message = "the store rejected the write; nothing was persisted";
                row::error("write_rejected", Some(message), json!({ "detail": detail }))
            }
            Self::Field(error) => {
                let field = &error.field;
                let mut about = json!({ "field": field });
                let message = error.expected.as_ref().map_or_else(
                    || format!("{field} is required"),
                    |expected| format!("{field} is invalid: expected {expected}"),
                );
                if let Some(expected) = &error.expected {
                    about["expected"] = json!(expected);
                }
                row::error(error.code, Some(&message), about)
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Domain {
    Code,
    Project,
    Verification,
}

impl Domain {
    const fn name(self) -> &'static str {
        match self {
            Self::Code => "codegraph",
            Self::Project => "project",
            Self::Verification => "verification",
        }
    }

    fn has(self, entry: &Entry) -> bool {
        match self {
            Self::Code => matches!(entry.label, NodeLabel::Symbol | NodeLabel::File),
            Self::Project => matches!(entry.label, NodeLabel::Task | NodeLabel::Criterion),
            // A check that only an agent vouches for proves no claim.
            Self::Verification => domain_of(entry) == self.name(),
        }
    }
}

/// The nodes that a claim is about.
struct Targets<'s> {
    view: View<'s>,
}

impl<'s> Targets<'s> {
    fn new(store: &'s Store) -> Result<Self, ToolError> {
        Ok(Self {
            view: View::new(store)?,
        })
    }

    /// The record ID of a node. A claim can name a node by its old record ID
    /// or by its new one. Both give the same ID here, so the same claim is
    /// the same node.
    fn one(
        &self,
        field: &str,
        id: &str,
        domain: Domain,
    ) -> Result<Result<(String, Entry), Refused>, ToolError> {
        let id = id.trim();
        if id.is_empty() {
            return Ok(Err(ProvenanceError::missing(field).into()));
        }
        let Some(entry) = by_id(self.view.store, id)? else {
            let id = row::cut(id, 200);
            let detail = format!("{field}: the store has no record {id}");
            return Ok(Err(Refused::Target(detail)));
        };
        if !domain.has(&entry) {
            let (label, of) = (entry.label.name(), domain_of(&entry));
            let expected = format!("a {} record, not a {label} of {of}", domain.name());
            return Ok(Err(ProvenanceError::invalid(field, expected).into()));
        }
        // A record ID ends with 64 digits. A key is the first 32 of them.
        let id = format!("{}:v1:{key}{key}", domain.name(), key = entry.key());
        Ok(Ok((id, entry)))
    }

    fn all(
        &self,
        field: &str,
        ids: &[&str],
        domain: Domain,
    ) -> Result<Result<Vec<String>, Refused>, ToolError> {
        let mut found = Vec::new();
        for id in ids {
            match self.one(field, id, domain)? {
                Ok((id, _)) => found.push(id),
                Err(refused) => return Ok(Err(refused)),
            }
        }
        Ok(Ok(found))
    }

    /// The links of a claim to its evidence.
    fn evidence(
        &self,
        confidence: Option<f64>,
        evidence: &[Evidence<'_>],
    ) -> Result<Result<(f64, Vec<EvidenceLink>), Refused>, ToolError> {
        let missing = |field: &str| Ok(Err(ProvenanceError::missing(field).into()));
        let Some(confidence) = confidence else {
            return missing("confidence");
        };
        if evidence.is_empty() {
            return missing("evidence");
        }
        let mut links = Vec::new();
        for target in evidence {
            let (domain, relation) = match target.domain {
                "" => return missing("evidence.target_domain"),
                "codegraph" => (Domain::Code, Relation::Observes),
                "verification" => (Domain::Verification, Relation::ValidatedBy),
                _ => {
                    let expected = one_of(EVIDENCE_DOMAINS);
                    let error = ProvenanceError::invalid("evidence.target_domain", expected);
                    return Ok(Err(error.into()));
                }
            };
            let (id, entry) = match self.one("evidence.target_record_id", target.id, domain)? {
                Ok(found) => found,
                Err(refused) => return Ok(Err(refused)),
            };
            let as_of_commit = match target.commit.map(|sha| self.commit(&entry, sha)) {
                None => None,
                Some(found) => match found? {
                    Ok(sha) => Some(sha),
                    Err(refused) => return Ok(Err(refused)),
                },
            };
            links.push(EvidenceLink {
                target_record_id: Some(id),
                target_domain: domain.name().to_owned(),
                relation: relation.as_str().to_owned(),
                confidence: confidence.to_string(),
                as_of_commit,
                target_repo_relative_path: None,
                target_span: None,
                target_git_commit: None,
            });
        }
        Ok(Ok((confidence, links)))
    }

    /// The whole SHA of a commit at which the code was there.
    fn commit(&self, code: &Entry, sha: &str) -> Result<Result<String, Refused>, ToolError> {
        let sha = sha.trim();
        if sha.is_empty() {
            let expected = "a non-empty commit SHA, or omit the field";
            return Ok(Err(ProvenanceError::invalid(
                "evidence.as_of_commit",
                expected,
            )
            .into()));
        }
        let owner = self.view.owner(code)?;
        let mut found = Vec::new();
        // A store without the history of the repository knows its last scan.
        let head = owner.and_then(|repo| repo.stored.text("head"));
        if let Some(head) = head.filter(|head| code.live && head.starts_with(sha)) {
            found.push(head.to_owned());
        }
        for commit in at::commits(self.view.store, sha)? {
            let time = ValidTime::from_micros(commit.stored.integer("time").unwrap_or_default());
            let then = self.view.store.entry_at(&code.node(), time, None)?;
            if commit.stored.text("repo") == owner.map(Entry::key)
                && then.is_some_and(|then| then.live)
            {
                found.extend(commit.stored.text("sha").map(str::to_owned));
            }
        }
        found.sort_unstable();
        found.dedup();
        Ok(match &mut found[..] {
            [sha] => Ok(std::mem::take(sha)),
            [] => Err(Refused::Target(format!(
                "evidence.as_of_commit: the store has no {} at commit {}",
                id_of(code),
                row::cut(sha, 64)
            ))),
            _ => Err(Refused::Target(format!(
                "evidence.as_of_commit: several commits start with {}",
                row::cut(sha, 64)
            ))),
        })
    }

    fn write(&self, built: Result<EvidenceWriteOutcome, Refused>) -> Result<Value, ToolError> {
        let built = match built {
            Ok(built) => built,
            Err(refused) => return Ok(refused.answer()),
        };
        let store = self.view.store;
        let done = write_reports(store, &built.records, None, Dangling::Refuse)?;
        let id = find(store, &built.record_id)?;
        // The same claim again is the same node, and gets the same answer.
        let said = |tally: Tally| tally.versions() + tally.unchanged;
        let receipt = done.receipt;
        Ok(json!({
            "ok": true,
            "record_id": id.map(|node| format!("{}:{}", node.label.name(), node.key)),
            "records_written": said(receipt.nodes) + said(receipt.edges),
        }))
    }
}

fn required(field: &str, text: &str) -> Result<String, Refused> {
    if text.trim().is_empty() {
        return Err(ProvenanceError::missing(field).into());
    }
    Ok(text.to_owned())
}

fn author(author: &Author<'_>) -> Result<EvidenceProvenance, Refused> {
    let observed_at = if author.observed_at.is_empty() {
        Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
    } else {
        author.observed_at.to_owned()
    };
    Ok(EvidenceProvenance {
        agent_id: required("agent_id", author.agent)?,
        agent_kind: author.kind.to_owned(),
        session_id: required("session_id", author.session)?,
        observed_at,
        source_handle: Some(required("source_handle", author.source)?),
    })
}
