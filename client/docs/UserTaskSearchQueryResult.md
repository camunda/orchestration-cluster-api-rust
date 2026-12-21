# UserTaskSearchQueryResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**page** | [**models::SearchQueryPageResponse**](SearchQueryPageResponse.md) |  Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**items** | [**Vec<models::UserTaskResult>**](UserTaskResult.md) | The matching user tasks. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


