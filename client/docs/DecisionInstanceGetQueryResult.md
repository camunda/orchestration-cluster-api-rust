# DecisionInstanceGetQueryResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**business_id** | Option<**String**> | The business ID of the owning process instance, inherited when the decision instance was evaluated. This is `null` for decision instances created before version 8.10, for standalone decision evaluations, and for decision instances whose owning process instance has no business ID.  | [optional]
**decision_definition_id** | Option<**String**> | The ID of the DMN decision. | [optional]
**decision_definition_key** | Option<**models::DecisionDefinitionKey**> | The key of the decision. | [optional]
**decision_definition_name** | Option<**String**> | The name of the DMN decision. | [optional]
**decision_definition_type** | Option<[**models::DecisionDefinitionTypeEnum**](DecisionDefinitionTypeEnum.md)> |  | [optional]
**decision_definition_version** | Option<**i32**> | The version of the decision. | [optional]
**decision_evaluation_instance_key** | Option<**String**> | System-generated identifier for a decision evaluation instance. It is composed of the parent decision evaluation key and the 1-based index of the evaluated decision within that evaluation, joined by a hyphen (format: `<decisionEvaluationKey>-<index>`).  | [optional]
**decision_evaluation_key** | Option<**models::DecisionEvaluationKey**> | The key of the decision evaluation where this instance was created. | [optional]
**element_instance_key** | Option<**models::ElementInstanceKey**> | The key of the element instance this decision instance is linked to. | [optional]
**evaluation_date** | Option<**chrono::DateTime<chrono::FixedOffset>**> | The evaluation date of the decision instance. | [optional]
**evaluation_failure** | Option<**String**> | The evaluation failure of the decision instance. | [optional]
**process_definition_key** | Option<**models::ProcessDefinitionKey**> | The key of the process definition. | [optional]
**process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the process instance. | [optional]
**result** | Option<**String**> | The result of the decision instance. | [optional]
**root_decision_definition_key** | Option<**models::DecisionDefinitionKey**> | The key of the root decision definition. | [optional]
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later.  | [optional]
**state** | Option<[**models::DecisionInstanceStateEnum**](DecisionInstanceStateEnum.md)> |  | [optional]
**storage_ordinal** | Option<**i32**> | The storage ordinal this decision instance's data belongs to. This is `null` for data exported before storage ordinals were introduced in version 8.11.  | [optional]
**tenant_id** | Option<**String**> | The tenant ID of the decision instance. | [optional]
**evaluated_inputs** | [**Vec<models::EvaluatedDecisionInputItem>**](EvaluatedDecisionInputItem.md) | The evaluated inputs of the decision instance.  | 
**matched_rules** | [**Vec<models::MatchedDecisionRuleItem>**](MatchedDecisionRuleItem.md) | The matched rules of the decision instance.  | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


