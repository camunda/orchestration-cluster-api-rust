# AuthorizationResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**owner_id** | **String** | The ID of the owner of permissions. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**owner_type** | [**models::OwnerTypeEnum**](OwnerTypeEnum.md) |  Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**resource_type** | [**models::ResourceTypeEnum**](ResourceTypeEnum.md) | The type of resource that the permissions relate to. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**resource_id** | Option<**String**> | ID of the resource the permission relates to (mutually exclusive with `resourcePropertyName`). Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**resource_property_name** | Option<**String**> | The name of the resource property the permission relates to (mutually exclusive with `resourceId`). Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**permission_types** | [**Vec<models::PermissionTypeEnum>**](PermissionTypeEnum.md) | Specifies the types of the permissions. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**authorization_key** | **models::AuthorizationKey** | The key of the authorization. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


