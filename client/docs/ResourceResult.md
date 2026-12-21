# ResourceResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**resource_name** | **String** | The resource name from which this resource was parsed. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**version** | **i32** | The assigned resource version. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**version_tag** | Option<**String**> | The version tag of this resource. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**resource_id** | **String** | The resource ID of this resource. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**tenant_id** | **String** | The tenant ID of this resource. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**resource_key** | [**models::ResourceKey**](ResourceKey.md) | The unique key of this resource. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


