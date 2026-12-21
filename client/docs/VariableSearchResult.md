# VariableSearchResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**name** | **String** | Name of this variable. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**tenant_id** | **String** | Tenant ID of this variable. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**variable_key** | **models::VariableKey** | The key for this variable. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**scope_key** | [**models::ScopeKey**](ScopeKey.md) | The key of the scope where this variable is directly defined. For process-level variables, this is the process instance key. For local variables, this is the key of the specific element instance (task, subprocess, gateway, event, etc.) where the variable is directly defined. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_instance_key** | **models::ProcessInstanceKey** | The key of the process instance of this variable. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**value** | **String** | Value of this variable. Can be truncated. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**is_truncated** | **bool** | Whether the value is truncated or not. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


