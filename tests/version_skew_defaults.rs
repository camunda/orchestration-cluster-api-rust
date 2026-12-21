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

#[test]
fn a_response_field_unknown_to_this_spec_still_deserializes() {
    // A newer server may send a field this SDK's spec does not know yet; it must be ignored,
    // not fail the decode.
    use camunda_orchestration_sdk::models::CreateProcessInstanceResult;
    let result: CreateProcessInstanceResult = serde_json::from_value(serde_json::json!({
        "processDefinitionId": "order",
        "processDefinitionVersion": 1,
        "tenantId": "<default>",
        "variables": {},
        "processDefinitionKey": "2251799813685249",
        "processInstanceKey": "2251799813685250",
        "aFieldFromAFutureServer": {"nested": [1, 2, 3]}
    }))
    .expect("an unknown response field must not fail deserialization");
    assert_eq!(result.process_name, "");
}

#[test]
fn untagged_request_union_keeps_its_variant_selection() {
    use camunda_orchestration_sdk::models::ProcessInstanceCreationInstruction as I;
    let decode = |v: serde_json::Value| serde_json::from_value::<I>(v).expect("decodes");
    assert!(matches!(
        decode(serde_json::json!({"processDefinitionId": "order"})),
        I::ProcessInstanceCreationInstructionById(_)
    ));
    assert!(matches!(
        decode(serde_json::json!({"processDefinitionKey": "2251799813685249"})),
        I::ProcessInstanceCreationInstructionByKey(_)
    ));
    assert!(matches!(
        decode(serde_json::json!({
            "processDefinitionId": "order",
            "processDefinitionVersionTag": "v1"
        })),
        I::ProcessInstanceCreationInstructionByVersionTag(_)
    ));
}

#[test]
fn deserializes_process_results_without_process_name() {
    // `processName` is required from 8.11; earlier servers omit it.
    let created = serde_json::json!({
        "processDefinitionId": "order-process",
        "processDefinitionVersion": 1,
        "tenantId": "<default>",
        "variables": {},
        "processDefinitionKey": "2251799813685249",
        "processInstanceKey": "2251799813685251",
        "tags": [],
        "businessId": null
    });
    let created: camunda_orchestration_sdk::models::CreateProcessInstanceResult =
        serde_json::from_value(created)
            .expect("a create-instance response without `processName` must deserialize");
    assert_eq!(
        created.process_name, "",
        "absent processName reads as no name"
    );

    let deployed = serde_json::json!({
        "processDefinitionId": "order-process",
        "processDefinitionVersion": 1,
        "resourceName": "order-process.bpmn",
        "tenantId": "<default>",
        "processDefinitionKey": "2251799813685249"
    });
    let deployed: camunda_orchestration_sdk::models::DeploymentProcessResult =
        serde_json::from_value(deployed)
            .expect("a deployment response without `processName` must deserialize");
    assert_eq!(deployed.process_name, None);
}
