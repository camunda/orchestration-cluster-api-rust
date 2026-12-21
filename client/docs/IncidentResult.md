# IncidentResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**process_definition_id** | **String** | The process definition ID associated to this incident. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**error_type** | [**models::IncidentErrorTypeEnum**](IncidentErrorTypeEnum.md) | The type of the incident error. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**error_message** | **String** | Error message which describes the error in more detail. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**element_id** | **String** | The element ID associated to this incident. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**creation_time** | **chrono::DateTime<chrono::FixedOffset>** | The creation time of the incident. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**state** | [**models::IncidentStateEnum**](IncidentStateEnum.md) | The incident state. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**tenant_id** | **String** | The tenant ID of the incident. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**incident_key** | **models::IncidentKey** | The assigned key, which acts as a unique identifier for this incident. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_definition_key** | **models::ProcessDefinitionKey** | The process definition key associated to this incident. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_instance_key** | **models::ProcessInstanceKey** | The process instance key associated to this incident. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**element_instance_key** | **models::ElementInstanceKey** | The element instance key associated to this incident. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**job_key** | Option<**models::JobKey**> | The job key, if exists, associated with this incident. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**storage_ordinal** | Option<**i32**> | The storage ordinal this incident's data belongs to. This is `null` for data exported before storage ordinals were introduced in version 8.11. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


