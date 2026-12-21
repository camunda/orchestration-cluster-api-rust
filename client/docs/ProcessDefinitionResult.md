# ProcessDefinitionResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**name** | Option<**String**> | Name of this process definition. | 
**resource_name** | **String** | Resource name for this process definition. | 
**version** | **i32** | Version of this process definition. | 
**version_tag** | Option<**String**> | Version tag of this process definition. | 
**process_definition_id** | **String** | Process definition ID of this process definition. | 
**tenant_id** | **String** | Tenant ID of this process definition. | 
**process_definition_key** | **models::ProcessDefinitionKey** | The key for this process definition. | 
**has_start_form** | **bool** | Indicates whether the start event of the process has an associated Form Key. | 
**state** | **State** | The state of this process definition. `DRAINING` indicates the definition is being deleted but still has active process instances draining before it is removed. `SUSPENDED` indicates no new process instances can be created from this definition; it returns to `ACTIVE` when resumed.  (enum: ACTIVE, DRAINING, DELETED, SUSPENDED) Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


