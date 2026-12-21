# DeploymentProcessResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**process_definition_id** | **String** | The bpmn process ID, as parsed during deployment, together with the version forms a unique identifier for a specific process definition.  | 
**process_definition_version** | **i32** | The assigned process version. | 
**resource_name** | **String** | The resource name from which this process was parsed. | 
**process_name** | Option<**String**> | The name of the process. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**tenant_id** | **String** | The tenant ID of the deployed process. | 
**process_definition_key** | **models::ProcessDefinitionKey** | The assigned key, which acts as a unique identifier for this process. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


