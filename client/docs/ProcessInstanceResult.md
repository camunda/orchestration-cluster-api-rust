# ProcessInstanceResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**process_definition_id** | **String** | Id of a process definition, from the model. Only ids of process definitions that are deployed are useful. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_definition_name** | Option<**String**> | The process definition name. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_definition_version** | **i32** | The process definition version. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_definition_version_tag** | Option<**String**> | The process definition version tag. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**start_date** | **chrono::DateTime<chrono::FixedOffset>** | The start time of the process instance. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**end_date** | Option<**chrono::DateTime<chrono::FixedOffset>**> | The completion or termination time of the process instance. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**state** | [**models::ProcessInstanceStateEnum**](ProcessInstanceStateEnum.md) |  Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**suspended_date** | Option<**chrono::DateTime<chrono::FixedOffset>**> | The time this process instance most recently entered the `SUSPENDED` state. This is `null` if the process instance is not currently suspended. Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**has_incident** | **bool** | Whether this process instance has a related incident or not. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**tenant_id** | **String** | The unique identifier of the tenant. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_instance_key** | **models::ProcessInstanceKey** | The key of this process instance. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_definition_key** | **models::ProcessDefinitionKey** | The process definition key. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**parent_process_instance_key** | Option<**models::ProcessInstanceKey**> | The parent process instance key. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**parent_element_instance_key** | Option<**models::ElementInstanceKey**> | The parent element instance key. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**tags** | **HashSet<String>** | List of tags. Tags need to start with a letter; then alphanumerics, `_`, `-`, `:`, or `.`; length ≤ 100. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**business_id** | Option<**String**> | The business id associated with this process instance. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**storage_ordinal** | Option<**i32**> | The storage ordinal this process instance's data belongs to. This is `null` for data exported before storage ordinals were introduced in version 8.11. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


