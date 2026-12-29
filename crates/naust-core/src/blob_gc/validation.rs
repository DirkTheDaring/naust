use super::policy::PolicyContext;
use crate::manifest_lifecycle::LifecycleJournalRecord;
use crate::ref_index_port::RefIndexPort;
use crate::registry::digest::Digest;
use crate::storage;
use std::sync::Arc;
use std::time::SystemTime;

/// Specific category explaining why a GC blob candidate was protected from deletion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcProtectionReason {
    /// Blob is actively pinned by an in-flight or finalizing upload session.
    ActiveUploadPin,
    /// Blob has one or more active or pending repository memberships.
    RepositoryMembership { count: usize },
    /// Blob is reachable from an active manifest or tag root under configured policy.
    ManifestOrTagReachable,
    /// Blob is referenced as target or subject by an in-progress lifecycle journal record.
    ActiveLifecycleJournal { repository: String, op_id: String },
    /// Candidate age does not satisfy the minimum retention policy.
    PolicyAgeProtected,
}

impl std::fmt::Display for GcProtectionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ActiveUploadPin => write!(f, "active upload pin in ref-index"),
            Self::RepositoryMembership { count } => {
                write!(
                    f,
                    "blob has {count} active or pending repository memberships"
                )
            }
            Self::ManifestOrTagReachable => write!(f, "reachable from manifest or tag root"),
            Self::ActiveLifecycleJournal { repository, op_id } => {
                write!(
                    f,
                    "active lifecycle journal op {op_id} in repo '{repository}' references target blob"
                )
            }
            Self::PolicyAgeProtected => {
                write!(f, "candidate age does not satisfy minimum retention policy")
            }
        }
    }
}

/// Typed error model for failures occurring during authoritative GC candidate deletion.
#[derive(Debug, thiserror::Error)]
pub enum GcCandidateDeletionError {
    #[error("durable reference index health check failed: {0}")]
    IndexHealth(#[from] crate::blob_ref_index::RefIndexError),

    #[error("failed to query repository memberships for blob {digest}: {source}")]
    RepositoryMembershipQuery {
        digest: Digest,
        #[source]
        source: crate::storage::StorageError,
    },

    #[error("repository enumeration failed during lifecycle journal pre-delete check: {0}")]
    RepositoryEnumeration(#[source] crate::storage::StorageError),

    #[error("failed to read lifecycle journal for repository '{repository}': {source}")]
    LifecycleJournalRead {
        repository: String,
        #[source]
        source: crate::storage::StorageError,
    },

    #[error("corrupt lifecycle journal record in repository '{repository}': {source}")]
    LifecycleJournalCorrupt {
        repository: String,
        #[source]
        source: serde_json::Error,
    },

    #[error("storage conditional deletion failed for blob {digest}: {source}")]
    StorageDelete {
        digest: Digest,
        #[source]
        source: crate::storage::StorageError,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreDeleteValidation {
    Eligible,
    Protected(GcProtectionReason),
}

/// Explicit per-blob lifecycle states across the 3-phase Blob GC engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobGcState {
    Active,
    Eligible,
    Quarantined,
    Restored,
    Deleted,
}

/// Pure evidence collected across the 5 fail-closed GC safety axes:
/// 1. Active upload pin lease
/// 2. Repository blob membership count
/// 3. Policy reachability (tags/manifests)
/// 4. Active manifest lifecycle WAL journal
/// 5. Minimum retention age
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FiveAxisEvidence {
    pub has_active_pin: bool,
    pub membership_count: usize,
    pub policy_reachable: bool,
    pub active_journal: Option<(String, String)>,
    pub age_satisfied: bool,
}

/// Pure, deterministic 5-axis fail-closed safety evaluator.
pub fn evaluate_five_axes(evidence: &FiveAxisEvidence) -> PreDeleteValidation {
    if evidence.has_active_pin {
        return PreDeleteValidation::Protected(GcProtectionReason::ActiveUploadPin);
    }
    if evidence.membership_count > 0 {
        return PreDeleteValidation::Protected(GcProtectionReason::RepositoryMembership {
            count: evidence.membership_count,
        });
    }
    if evidence.policy_reachable {
        return PreDeleteValidation::Protected(GcProtectionReason::ManifestOrTagReachable);
    }
    if let Some((ref repository, ref op_id)) = evidence.active_journal {
        return PreDeleteValidation::Protected(GcProtectionReason::ActiveLifecycleJournal {
            repository: repository.clone(),
            op_id: op_id.clone(),
        });
    }
    if !evidence.age_satisfied {
        return PreDeleteValidation::Protected(GcProtectionReason::PolicyAgeProtected);
    }
    PreDeleteValidation::Eligible
}

/// Pure state transition function for a GC blob candidate.
pub fn transition_gc_state(current: BlobGcState, validation: &PreDeleteValidation) -> BlobGcState {
    match (current, validation) {
        (BlobGcState::Active, PreDeleteValidation::Eligible) => BlobGcState::Eligible,
        (BlobGcState::Active, PreDeleteValidation::Protected(_)) => BlobGcState::Active,
        (BlobGcState::Eligible, PreDeleteValidation::Eligible) => BlobGcState::Quarantined,
        (BlobGcState::Eligible, PreDeleteValidation::Protected(_)) => BlobGcState::Active,
        (BlobGcState::Quarantined, PreDeleteValidation::Eligible) => BlobGcState::Deleted,
        (BlobGcState::Quarantined, PreDeleteValidation::Protected(_)) => BlobGcState::Restored,
        (BlobGcState::Restored, PreDeleteValidation::Eligible) => BlobGcState::Eligible,
        (BlobGcState::Restored, PreDeleteValidation::Protected(_)) => BlobGcState::Active,
        (BlobGcState::Deleted, _) => BlobGcState::Deleted,
    }
}

/// Authoritative pre-delete candidate revalidation executed immediately before physical deletion.
///
/// Invariants:
/// - Fails closed if reference index is unhealthy.
/// - Protects candidate if pinned by active upload sessions.
/// - Protects candidate if repository memberships > 0.
/// - Protects candidate if reachable from tags/manifests under current policy.
/// - Protects candidate if referenced in any repository lifecycle journal WAL.
/// - Fails closed if any repository lifecycle journal is unreadable or malformed.
pub(crate) async fn revalidate_candidate_before_delete(
    storage: &Arc<dyn storage::GcServiceStoragePort>,
    idx: &dyn RefIndexPort,
    candidate: &storage::GcBlobCandidate,
    now: SystemTime,
    policy_ctx: &mut PolicyContext,
    _guard: &crate::consistency::GcRevalidationGuard,
) -> Result<PreDeleteValidation, GcCandidateDeletionError> {
    // 1. Ref-index health check (fail closed)
    idx.check_health()?;

    // Short-circuit expensive scans as soon as an earlier axis protects the blob,
    // routing every decision through `evaluate_five_axes`.
    let has_active_pin = policy_ctx.is_pinned(&candidate.digest, now)?;
    if has_active_pin {
        return Ok(evaluate_five_axes(&FiveAxisEvidence {
            has_active_pin: true,
            membership_count: 0,
            policy_reachable: false,
            active_journal: None,
            age_satisfied: true,
        }));
    }

    let membership_count = storage
        .count_repo_blob_memberships(&candidate.digest)
        .await
        .map_err(
            |source| GcCandidateDeletionError::RepositoryMembershipQuery {
                digest: candidate.digest.clone(),
                source,
            },
        )?;
    if membership_count > 0 {
        return Ok(evaluate_five_axes(&FiveAxisEvidence {
            has_active_pin: false,
            membership_count,
            policy_reachable: false,
            active_journal: None,
            age_satisfied: true,
        }));
    }

    let policy_reachable = policy_ctx.is_referenced(&candidate.digest).await?;
    if policy_reachable {
        return Ok(evaluate_five_axes(&FiveAxisEvidence {
            has_active_pin: false,
            membership_count: 0,
            policy_reachable: true,
            active_journal: None,
            age_satisfied: true,
        }));
    }

    // 4. Active WAL Lifecycle Journals
    let repos = storage
        .list_repositories()
        .await
        .map_err(GcCandidateDeletionError::RepositoryEnumeration)?;

    let mut active_journal = None;
    for repo in repos {
        match storage.read_lifecycle_journal(&repo).await {
            Ok(Some(journal_bytes)) => {
                let rec: LifecycleJournalRecord =
                    serde_json::from_slice(&journal_bytes).map_err(|source| {
                        GcCandidateDeletionError::LifecycleJournalCorrupt {
                            repository: repo.clone(),
                            source,
                        }
                    })?;

                if rec.target_digest == candidate.digest
                    || rec.subject_digest.as_ref() == Some(&candidate.digest)
                {
                    active_journal = Some((repo.clone(), rec.op_id));
                    break;
                }
            }
            Ok(None) => {}
            Err(e) => {
                return Err(GcCandidateDeletionError::LifecycleJournalRead {
                    repository: repo.clone(),
                    source: e,
                });
            }
        }
    }

    Ok(evaluate_five_axes(&FiveAxisEvidence {
        has_active_pin: false,
        membership_count: 0,
        policy_reachable: false,
        active_journal,
        age_satisfied: true,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcCandidateDeletionOutcome {
    Deleted {
        size: u64,
    },
    Protected(GcProtectionReason),
    NotFound,
    PreconditionFailed {
        current_version: Option<storage::BlobObjectVersion>,
    },
}

/// Centralized execution helper for safe, guarded candidate deletion.
///
/// Invariants enforced:
/// - Fails closed if pre-delete candidate revalidation fails.
/// - Performs conditional physical mutation only when candidate is validated as Eligible.
/// - Classifies the final deletion outcome into structured types.
pub(crate) async fn execute_guarded_gc_deletion(
    storage: &Arc<dyn storage::GcServiceStoragePort>,
    idx: &dyn RefIndexPort,
    candidate: &storage::GcBlobCandidate,
    now: SystemTime,
    policy_ctx: &mut PolicyContext,
    permit: &crate::storage::mutation_authority::GcMutationPermit<'_>,
    reval_guard: &crate::consistency::GcRevalidationGuard,
) -> Result<GcCandidateDeletionOutcome, GcCandidateDeletionError> {
    // 1. Authoritative pre-delete revalidation
    match revalidate_candidate_before_delete(storage, idx, candidate, now, policy_ctx, reval_guard)
        .await?
    {
        PreDeleteValidation::Eligible => {}
        PreDeleteValidation::Protected(reason) => {
            return Ok(GcCandidateDeletionOutcome::Protected(reason));
        }
    }

    // 2. Conditional physical deletion against authoritative storage
    let del_res = storage
        .delete_blob_conditional(permit, &candidate.digest, Some(&candidate.version))
        .await;

    // 3. Outcome classification
    match del_res {
        Ok(storage::GcDeleteResult::Deleted) => Ok(GcCandidateDeletionOutcome::Deleted {
            size: candidate.size,
        }),
        Ok(storage::GcDeleteResult::NotFound) => Ok(GcCandidateDeletionOutcome::NotFound),
        Ok(storage::GcDeleteResult::PreconditionFailed { current_version }) => {
            Ok(GcCandidateDeletionOutcome::PreconditionFailed { current_version })
        }
        Err(source) => Err(GcCandidateDeletionError::StorageDelete {
            digest: candidate.digest.clone(),
            source,
        }),
    }
}

#[cfg(test)]
mod state_machine_tests {
    use super::*;

    fn clear_evidence() -> FiveAxisEvidence {
        FiveAxisEvidence {
            has_active_pin: false,
            membership_count: 0,
            policy_reachable: false,
            active_journal: None,
            age_satisfied: true,
        }
    }

    #[test]
    fn five_axes_fail_closed_on_each_axis() {
        assert_eq!(
            evaluate_five_axes(&clear_evidence()),
            PreDeleteValidation::Eligible
        );

        let mut e = clear_evidence();
        e.has_active_pin = true;
        assert_eq!(
            evaluate_five_axes(&e),
            PreDeleteValidation::Protected(GcProtectionReason::ActiveUploadPin)
        );

        let mut e = clear_evidence();
        e.membership_count = 2;
        assert_eq!(
            evaluate_five_axes(&e),
            PreDeleteValidation::Protected(GcProtectionReason::RepositoryMembership { count: 2 })
        );

        let mut e = clear_evidence();
        e.policy_reachable = true;
        assert_eq!(
            evaluate_five_axes(&e),
            PreDeleteValidation::Protected(GcProtectionReason::ManifestOrTagReachable)
        );

        let mut e = clear_evidence();
        e.active_journal = Some(("acme/app".into(), "op-1".into()));
        assert_eq!(
            evaluate_five_axes(&e),
            PreDeleteValidation::Protected(GcProtectionReason::ActiveLifecycleJournal {
                repository: "acme/app".into(),
                op_id: "op-1".into(),
            })
        );

        let mut e = clear_evidence();
        e.age_satisfied = false;
        assert_eq!(
            evaluate_five_axes(&e),
            PreDeleteValidation::Protected(GcProtectionReason::PolicyAgeProtected)
        );
    }

    #[test]
    fn gc_state_transitions_cover_quarantine_restore_and_delete() {
        let ok = PreDeleteValidation::Eligible;
        let prot = PreDeleteValidation::Protected(GcProtectionReason::ActiveUploadPin);

        assert_eq!(
            transition_gc_state(BlobGcState::Active, &ok),
            BlobGcState::Eligible
        );
        assert_eq!(
            transition_gc_state(BlobGcState::Active, &prot),
            BlobGcState::Active
        );
        assert_eq!(
            transition_gc_state(BlobGcState::Eligible, &ok),
            BlobGcState::Quarantined
        );
        assert_eq!(
            transition_gc_state(BlobGcState::Eligible, &prot),
            BlobGcState::Active
        );
        assert_eq!(
            transition_gc_state(BlobGcState::Quarantined, &ok),
            BlobGcState::Deleted
        );
        assert_eq!(
            transition_gc_state(BlobGcState::Quarantined, &prot),
            BlobGcState::Restored
        );
        assert_eq!(
            transition_gc_state(BlobGcState::Restored, &ok),
            BlobGcState::Eligible
        );
        assert_eq!(
            transition_gc_state(BlobGcState::Deleted, &prot),
            BlobGcState::Deleted
        );
    }
}
