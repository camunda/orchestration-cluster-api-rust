# OwnAuthorizationSearchResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**page** | [**models::SearchQueryPageResponse**](SearchQueryPageResponse.md) |  Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**items** | [**Vec<models::AuthorizationResult>**](AuthorizationResult.md) | The matching authorizations. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**authorizations_enabled** | **bool** | Indicates whether authorization checks are enabled for the physical tenant of the request. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


