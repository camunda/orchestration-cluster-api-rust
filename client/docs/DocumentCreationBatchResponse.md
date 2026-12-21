# DocumentCreationBatchResponse

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**failed_documents** | [**Vec<models::DocumentCreationFailureDetail>**](DocumentCreationFailureDetail.md) | Documents that were successfully created. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**created_documents** | [**Vec<models::DocumentReference>**](DocumentReference.md) | Documents that failed creation. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


