# CamundaUserResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**is_anonymous** | **bool** | Whether the caller has no identity. Only an unprotected API answers an anonymous caller; a protected API returns `401` instead. When `true`, `username`, `displayName` and `email` are `null` and the lists are empty. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**username** | Option<**String**> | The username of the user. `null` when `isAnonymous` is `true`. | 
**display_name** | Option<**String**> | The display name of the user. | 
**email** | Option<**String**> | The email of the user. | 
**authorized_components** | **Vec<String>** | The web components the user is authorized to use. When authorizations are disabled for the cluster, this always returns `[\"*\"]`, regardless of the user's actual permissions, since access is not restricted in that case. An anonymous caller of an unprotected API also gets `[\"*\"]`, for the same reason. | 
**tenants** | [**Vec<models::TenantResult>**](TenantResult.md) | The tenants the user is a member of. | 
**groups** | **Vec<String>** | The groups assigned to the user. | 
**roles** | **Vec<String>** | The roles assigned to the user. | 
**sales_plan_type** | Option<**String**> | The plan of the user. | 
**c8_links** | **std::collections::HashMap<String, String>** | The links to the components in the C8 stack. | 
**can_logout** | **bool** | Flag for understanding if the user is able to perform logout. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


