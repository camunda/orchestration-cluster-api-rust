# CaseFilter

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**case_key** | Option<[**models::CaseKeyFilterProperty**](CaseKeyFilterProperty.md)> | The unique key of the case. | [optional]
**process_instance_key** | Option<[**models::ProcessInstanceKeyFilterProperty**](ProcessInstanceKeyFilterProperty.md)> | The key of the process instance the case runs in. | [optional]
**process_definition_id** | Option<[**models::ProcessDefinitionIdFilterProperty**](ProcessDefinitionIdFilterProperty.md)> | The BPMN process id of the process definition the case belongs to. | [optional]
**tenant_id** | Option<[**models::StringFilterProperty**](StringFilterProperty.md)> | The tenant ID of the case. | [optional]
**business_id** | Option<[**models::StringFilterProperty**](StringFilterProperty.md)> | The business id of the case. | [optional]
**title** | Option<[**models::StringFilterProperty**](StringFilterProperty.md)> | The title of the case. | [optional]
**state** | Option<[**models::CaseStateFilterProperty**](CaseStateFilterProperty.md)> | The state of the case. | [optional]
**stages** | Option<[**Vec<models::CaseStageFilter>**](CaseStageFilter.md)> | Filters cases by their stages. A case matches an entry when at least one of its stages matches all properties of that entry. The case must match all entries. At most 10 entries are allowed; a request with more is rejected with a 400 `INVALID_ARGUMENT`.  | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


