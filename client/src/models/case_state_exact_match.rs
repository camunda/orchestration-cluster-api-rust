/*
 * Orchestration Cluster API
 *
 * @generated transparent wrapper (scripts/postprocess.py hook 17) — DO NOT EDIT.
 */

use crate::models;
use serde::{Deserialize, Serialize};

/// CaseStateExactMatch : Matches the value exactly.
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CaseStateExactMatch(pub models::CaseStateEnum);

impl CaseStateExactMatch {
    /// Matches the value exactly.
    pub fn new(value: models::CaseStateEnum) -> CaseStateExactMatch {
        CaseStateExactMatch(value)
    }
}
