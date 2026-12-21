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
