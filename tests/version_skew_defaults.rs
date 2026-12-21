//! Responses from servers that predate a newly required field must still
//! deserialize. Hook 08 (version-skew-tolerance) adds `#[serde(default)]` to
//! these fields; this guards them against regeneration drift.

use camunda_orchestration_sdk::models::CamundaUserResult;

#[test]
fn deserializes_authenticated_user_without_is_anonymous() {
    // `isAnonymous` was added in 8.10.10; earlier servers omit it.
    let value = serde_json::json!({
        "username": "demo",
        "displayName": "Demo User",
        "email": "demo@example.com",
        "authorizedComponents": ["*"],
        "tenants": [],
        "groups": [],
        "roles": [],
        "salesPlanType": null,
        "c8Links": {},
        "canLogout": true
    });
    let user: CamundaUserResult = serde_json::from_value(value)
        .expect("a /authentication/me response without `isAnonymous` must deserialize");
    assert!(
        !user.is_anonymous,
        "absent isAnonymous must default to false"
    );
}

#[test]
fn an_omitted_incident_state_is_unknown_not_active() {
    use camunda_orchestration_sdk::models::{IncidentResult, IncidentStateEnum};
    let incident: IncidentResult = serde_json::from_value(serde_json::json!({}))
        .expect("an incident without version-added fields must deserialize");
    assert_eq!(incident.state, IncidentStateEnum::Unknown);
}

#[test]
fn deserializes_document_batch_response_without_inline_allof_fields() {
    use camunda_orchestration_sdk::models::DocumentCreationBatchResponse;
    let batch: DocumentCreationBatchResponse = serde_json::from_value(serde_json::json!({}))
        .expect("inline allOf version-added fields must be defaulted");
    assert!(batch.created_documents.is_empty() && batch.failed_documents.is_empty());
}
