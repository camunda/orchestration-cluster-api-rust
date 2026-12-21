//! Servers before the field was emitted (e.g. 8.10.6) omit `processName` from the
//! create-process-instance response; it must still deserialize.
use camunda_orchestration_api_client::models::CreateProcessInstanceResult;

#[test]
fn create_process_instance_result_without_process_name() {
    let body = r#"{"processDefinitionId":"p","processDefinitionVersion":1,"tenantId":"<default>",
        "variables":{},"processDefinitionKey":"1","processInstanceKey":"2","tags":[],"businessId":null}"#;
    let r: CreateProcessInstanceResult = serde_json::from_str(body).expect("deserializes");
    assert_eq!(r.process_name, "");
}

#[test]
fn create_process_instance_result_without_version_added_fields() {
    // Pre-8.8 servers omit `tags`, pre-8.9 omit `businessId`, pre-8.11 omit `processName`.
    let body = r#"{"processDefinitionId":"p","processDefinitionVersion":1,"tenantId":"<default>",
        "variables":{},"processDefinitionKey":"1","processInstanceKey":"2"}"#;
    let r: CreateProcessInstanceResult = serde_json::from_str(body).expect("deserializes");
    assert!(r.tags.is_empty());
    assert!(r.business_id.is_none());
    assert_eq!(r.process_name, "");
}

#[test]
fn omitted_fields_take_neutral_defaults_not_real_values() {
    use camunda_orchestration_api_client::models::{JobListenerEventTypeEnum, UserTaskResult};
    // An omitted user-task priority is the documented default (50), not 0.
    let mut task = serde_json::to_value(UserTaskResult::default()).unwrap();
    task.as_object_mut().unwrap().remove("priority");
    let task: UserTaskResult = serde_json::from_value(task).expect("deserializes");
    assert_eq!(task.priority, 50);

    // An omitted listener event type is UNSPECIFIED, not the first real event.
    let job = serde_json::json!({
        "type": "t", "processDefinitionId": "p", "processDefinitionVersion": 1, "elementId": "e",
        "customHeaders": {}, "worker": "w", "retries": 1, "deadline": 1, "variables": {},
        "tenantId": "<default>", "jobKey": "1", "processInstanceKey": "2",
        "processDefinitionKey": "3", "elementInstanceKey": "4", "kind": "BPMN_ELEMENT"
    });
    let job: camunda_orchestration_api_client::models::ActivatedJobResult =
        serde_json::from_value(job).expect("deserializes");
    assert_eq!(
        job.listener_event_type,
        JobListenerEventTypeEnum::Unspecified
    );
}
