//! A runtime instruction without `type` is a terminate instruction.
//!
//! The spec makes `type` optional on `ProcessInstanceCreationTerminateInstruction` ("an
//! instruction without `type` is treated as `TERMINATE_PROCESS_INSTANCE`") but required on
//! the other runtime instructions. Once the union has more than one member, openapi-generator
//! renders it as an internally tagged enum, which rejects a value without the tag; hook 22
//! (defaulted-discriminators) supplies the default. Written against the request type, so it
//! holds whether the union has one member or several.

use camunda_orchestration_sdk::models::ProcessInstanceCreationInstructionById;

fn roundtrip(instruction: serde_json::Value) -> serde_json::Value {
    let request: ProcessInstanceCreationInstructionById =
        serde_json::from_value(serde_json::json!({
            "processDefinitionId": "order-process",
            "runtimeInstructions": [instruction],
        }))
        .expect("a creation request with this runtime instruction decodes");
    let mut out = serde_json::to_value(&request).expect("it encodes");
    out["runtimeInstructions"][0].take()
}

#[test]
fn an_instruction_without_type_terminates() {
    let out = roundtrip(serde_json::json!({ "afterElementId": "Activity_106kb" }));
    assert_eq!(out["afterElementId"], "Activity_106kb");
    // Encoded as a terminate instruction, if the type is written at all.
    assert!(
        out.get("type")
            .is_none_or(|t| t == "TERMINATE_PROCESS_INSTANCE"),
        "{out}"
    );
}

#[test]
fn a_null_type_terminates_too() {
    let out = roundtrip(serde_json::json!({ "type": null, "afterElementId": "Activity_106kb" }));
    assert_eq!(out["afterElementId"], "Activity_106kb");
}

#[test]
fn an_explicit_terminate_instruction_still_decodes() {
    let out = roundtrip(serde_json::json!({
        "type": "TERMINATE_PROCESS_INSTANCE",
        "afterElementId": "Activity_106kb",
    }));
    assert_eq!(out["afterElementId"], "Activity_106kb");
}
