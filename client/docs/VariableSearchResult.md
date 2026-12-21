# VariableSearchResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**name** | Option<**String**> | Name of this variable. | [optional]
**tenant_id** | Option<**String**> | Tenant ID of this variable. | [optional]
**variable_key** | Option<**models::VariableKey**> | The key for this variable. | [optional]
**scope_key** | Option<[**models::ScopeKey**](ScopeKey.md)> | The key of the scope where this variable is directly defined. For process-level variables, this is the process instance key. For local variables, this is the key of the specific element instance (task, subprocess, gateway, event, etc.) where the variable is directly defined.  | [optional]
**process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the process instance of this variable. | [optional]
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later.  | [optional]
**value** | Option<**String**> | Value of this variable. Can be truncated. | [optional]
**is_truncated** | Option<**bool**> | Whether the value is truncated or not. | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


