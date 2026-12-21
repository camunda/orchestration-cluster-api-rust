# ClusterVariableSearchResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**name** | **String** | The name of the cluster variable. Unique within its scope (global or tenant-specific). | 
**scope** | [**models::ClusterVariableScopeEnum**](ClusterVariableScopeEnum.md) |  | 
**tenant_id** | Option<**String**> | Only provided if the cluster variable scope is TENANT. Null for global scope variables. | 
**metadata** | [**std::collections::HashMap<String, models::CreateClusterVariableRequestMetadataValue>**](CreateClusterVariableRequestMetadataValue.md) | A generic key-value metadata bag attached to the cluster variable. Values are strings or numbers. Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**kind** | [**models::ClusterVariableKindEnum**](ClusterVariableKindEnum.md) |  Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**value** | **String** | Value of this cluster variable. Can be truncated. | 
**is_truncated** | **bool** | Whether the value is truncated or not. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


