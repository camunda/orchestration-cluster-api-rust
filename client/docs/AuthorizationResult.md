# AuthorizationResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**owner_id** | Option<**String**> | The ID of the owner of permissions. | [optional]
**owner_type** | Option<[**models::OwnerTypeEnum**](OwnerTypeEnum.md)> |  | [optional]
**resource_type** | Option<[**models::ResourceTypeEnum**](ResourceTypeEnum.md)> | The type of resource that the permissions relate to. | [optional]
**resource_id** | Option<**String**> | ID of the resource the permission relates to (mutually exclusive with `resourcePropertyName`). | [optional]
**resource_property_name** | Option<**String**> | The name of the resource property the permission relates to (mutually exclusive with `resourceId`). | [optional]
**permission_types** | Option<[**Vec<models::PermissionTypeEnum>**](PermissionTypeEnum.md)> | Specifies the types of the permissions. | [optional]
**authorization_key** | Option<**models::AuthorizationKey**> | The key of the authorization. | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


