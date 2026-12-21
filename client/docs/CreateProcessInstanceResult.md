# CreateProcessInstanceResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**process_definition_id** | **String** | The BPMN process id of the process definition which was used to create the process. instance  | 
**process_definition_version** | **i32** | The version of the process definition which was used to create the process instance.  | 
**tenant_id** | **String** | The tenant id of the created process instance. | 
**variables** | **std::collections::HashMap<String, serde_json::Value>** | The result variables of the process instance. Only filled when the request sets `awaitCompletion` to `true`; otherwise this is an empty object. Use `fetchVariables` to limit which variables are returned.  | 
**process_definition_key** | **models::ProcessDefinitionKey** | The key of the process definition which was used to create the process instance.  | 
**process_instance_key** | **models::ProcessInstanceKey** | The unique identifier of the created process instance; to be used wherever a request needs a process instance key (e.g. CancelProcessInstanceRequest).  | 
**tags** | **HashSet<String>** | List of tags. Tags need to start with a letter; then alphanumerics, `_`, `-`, `:`, or `.`; length ≤ 100. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**business_id** | Option<**String**> | Business id as provided on creation. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_name** | **String** | The name of the process which this instance was created for, as defined in the BPMN. Returns an empty string if no name was defined in the BPMN. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


