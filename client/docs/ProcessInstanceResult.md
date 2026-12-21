# ProcessInstanceResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**process_definition_id** | Option<**String**> | Id of a process definition, from the model. Only ids of process definitions that are deployed are useful. | [optional]
**process_definition_name** | Option<**String**> | The process definition name. | [optional]
**process_definition_version** | Option<**i32**> | The process definition version. | [optional]
**process_definition_version_tag** | Option<**String**> | The process definition version tag. | [optional]
**start_date** | Option<**chrono::DateTime<chrono::FixedOffset>**> | The start time of the process instance. | [optional]
**end_date** | Option<**chrono::DateTime<chrono::FixedOffset>**> | The completion or termination time of the process instance. | [optional]
**state** | Option<[**models::ProcessInstanceStateEnum**](ProcessInstanceStateEnum.md)> |  | [optional]
**suspended_date** | Option<**chrono::DateTime<chrono::FixedOffset>**> | The time this process instance most recently entered the `SUSPENDED` state. This is `null` if the process instance is not currently suspended.  | [optional]
**has_incident** | Option<**bool**> | Whether this process instance has a related incident or not. | [optional]
**tenant_id** | Option<**String**> | The unique identifier of the tenant. | [optional]
**process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of this process instance. | [optional]
**process_definition_key** | Option<**models::ProcessDefinitionKey**> | The process definition key. | [optional]
**parent_process_instance_key** | Option<**models::ProcessInstanceKey**> | The parent process instance key. | [optional]
**parent_element_instance_key** | Option<**models::ElementInstanceKey**> | The parent element instance key. | [optional]
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later.  | [optional]
**tags** | Option<**HashSet<String>**> | List of tags. Tags need to start with a letter; then alphanumerics, `_`, `-`, `:`, or `.`; length ≤ 100. | [optional]
**business_id** | Option<**String**> | The business id associated with this process instance. | [optional]
**storage_ordinal** | Option<**i32**> | The storage ordinal this process instance's data belongs to. This is `null` for data exported before storage ordinals were introduced in version 8.11.  | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


