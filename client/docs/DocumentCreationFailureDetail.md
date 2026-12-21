# DocumentCreationFailureDetail

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**file_name** | **String** | The name of the file that failed to upload. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**status** | **i32** | The HTTP status code of the failure. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**title** | **String** | A short, human-readable summary of the problem type. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**detail** | **String** | A human-readable explanation specific to this occurrence of the problem. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


