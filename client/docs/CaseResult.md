# CaseResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**case_key** | **models::CaseKey** | The unique key of the case. | 
**process_instance_key** | **models::ProcessInstanceKey** | The key of the process instance the case runs in. | 
**process_definition_id** | **String** | The BPMN process id of the process definition the case belongs to. | 
**tenant_id** | **String** | The tenant ID of the case. | 
**business_id** | Option<**String**> | The business id of the case, or `null` if none was provided. | 
**title** | Option<**String**> | The title of the case, or `null` if it has none. | 
**state** | [**models::CaseStateEnum**](CaseStateEnum.md) | The state of the case. | 
**stages** | [**Vec<models::CaseStageResult>**](CaseStageResult.md) | The stages of the case with their state and the stage graph. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


