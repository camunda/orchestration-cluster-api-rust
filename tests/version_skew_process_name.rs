//! Servers before the field was emitted (e.g. 8.10.6) omit `processName` from the
//! create-process-instance response; it must still deserialize. Every property in
//! `x-properties-added-in-version` generates as `Option<T>` (scripts/version_added.py).
use camunda_orchestration_api_client::models::CreateProcessInstanceResult;

#[test]
fn create_process_instance_result_without_process_name() {
    let body = r#"{"processDefinitionId":"p","processDefinitionVersion":1,"tenantId":"<default>",
        "variables":{},"processDefinitionKey":"1","processInstanceKey":"2","tags":[],"businessId":null}"#;
    let r: CreateProcessInstanceResult = serde_json::from_str(body).expect("deserializes");
    assert_eq!(r.process_name, None);
}

#[test]
fn create_process_instance_result_without_version_added_fields() {
    // Pre-8.8 servers omit `tags`, pre-8.9 omit `businessId`, pre-8.11 omit `processName`.
    let body = r#"{"processDefinitionId":"p","processDefinitionVersion":1,"tenantId":"<default>",
        "variables":{},"processDefinitionKey":"1","processInstanceKey":"2"}"#;
    let r: CreateProcessInstanceResult = serde_json::from_str(body).expect("deserializes");
    assert!(r.tags.is_none());
    assert!(r.business_id.is_none());
    assert_eq!(r.process_name, None);
}
