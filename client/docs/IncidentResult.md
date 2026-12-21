# IncidentResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**process_definition_id** | Option<**String**> | The process definition ID associated to this incident. | [optional]
**error_type** | Option<[**models::IncidentErrorTypeEnum**](IncidentErrorTypeEnum.md)> | The type of the incident error. | [optional]
**error_message** | Option<**String**> | Error message which describes the error in more detail. | [optional]
**element_id** | Option<**String**> | The element ID associated to this incident. | [optional]
**creation_time** | Option<**chrono::DateTime<chrono::FixedOffset>**> | The creation time of the incident. | [optional]
**state** | Option<[**models::IncidentStateEnum**](IncidentStateEnum.md)> | The incident state. | [optional]
**tenant_id** | Option<**String**> | The tenant ID of the incident. | [optional]
**incident_key** | Option<**models::IncidentKey**> | The assigned key, which acts as a unique identifier for this incident. | [optional]
**process_definition_key** | Option<**models::ProcessDefinitionKey**> | The process definition key associated to this incident. | [optional]
**process_instance_key** | Option<**models::ProcessInstanceKey**> | The process instance key associated to this incident. | [optional]
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later.  | [optional]
**element_instance_key** | Option<**models::ElementInstanceKey**> | The element instance key associated to this incident. | [optional]
**job_key** | Option<**models::JobKey**> | The job key, if exists, associated with this incident. | [optional]
**storage_ordinal** | Option<**i32**> | The storage ordinal this incident's data belongs to. This is `null` for data exported before storage ordinals were introduced in version 8.11.  | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


