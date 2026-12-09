# CaseStageResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**element_id** | **String** | The BPMN element id of the stage. | 
**name** | **String** | The name of the stage, or an empty string if it has none. | 
**start** | **bool** | Whether the case can start with this stage. | 
**alternative** | **bool** | Whether the stage is marked as alternative, that is, off the main path of the case. | 
**state** | [**models::CaseStageStateEnum**](CaseStageStateEnum.md) | The state of the stage. | 
**next_stage_ids** | **Vec<String>** | The element ids of the stages the case can enter directly after this stage. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


