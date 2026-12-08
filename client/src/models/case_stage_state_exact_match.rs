/*
 * Orchestration Cluster API
 *
 * @generated transparent wrapper (scripts/postprocess.py hook 17) — DO NOT EDIT.
 */

use crate::models;
use serde::{Deserialize, Serialize};

/// CaseStageStateExactMatch : Matches the value exactly.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CaseStageStateExactMatch(pub models::CaseStageStateEnum);

impl CaseStageStateExactMatch {
    /// Matches the value exactly.
    pub fn new(value: models::CaseStageStateEnum) -> CaseStageStateExactMatch {
        CaseStageStateExactMatch(value)
    }
}
