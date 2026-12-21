# DecisionInstanceGetQueryResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**business_id** | Option<**String**> | The business ID of the owning process instance, inherited when the decision instance was evaluated. This is `null` for decision instances created before version 8.10, for standalone decision evaluations, and for decision instances whose owning process instance has no business ID. Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_definition_id** | **String** | The ID of the DMN decision. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_definition_key** | **models::DecisionDefinitionKey** | The key of the decision. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_definition_name** | **String** | The name of the DMN decision. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_definition_type** | [**models::DecisionDefinitionTypeEnum**](DecisionDefinitionTypeEnum.md) |  Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_definition_version** | **i32** | The version of the decision. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_evaluation_instance_key** | **String** | System-generated identifier for a decision evaluation instance. It is composed of the parent decision evaluation key and the 1-based index of the evaluated decision within that evaluation, joined by a hyphen (format: `<decisionEvaluationKey>-<index>`). Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_evaluation_key** | **models::DecisionEvaluationKey** | The key of the decision evaluation where this instance was created. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**element_instance_key** | Option<**models::ElementInstanceKey**> | The key of the element instance this decision instance is linked to. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**evaluation_date** | **chrono::DateTime<chrono::FixedOffset>** | The evaluation date of the decision instance. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**evaluation_failure** | Option<**String**> | The evaluation failure of the decision instance. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_definition_key** | Option<**models::ProcessDefinitionKey**> | The key of the process definition. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the process instance. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**result** | **String** | The result of the decision instance. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**root_decision_definition_key** | **models::DecisionDefinitionKey** | The key of the root decision definition. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**state** | [**models::DecisionInstanceStateEnum**](DecisionInstanceStateEnum.md) |  Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**storage_ordinal** | Option<**i32**> | The storage ordinal this decision instance's data belongs to. This is `null` for data exported before storage ordinals were introduced in version 8.11. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**tenant_id** | **String** | The tenant ID of the decision instance. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**evaluated_inputs** | [**Vec<models::EvaluatedDecisionInputItem>**](EvaluatedDecisionInputItem.md) | The evaluated inputs of the decision instance.  | 
**matched_rules** | [**Vec<models::MatchedDecisionRuleItem>**](MatchedDecisionRuleItem.md) | The matched rules of the decision instance.  | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


