# JobBatchUpdateRequest

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**filter** | [**models::JobFilter**](JobFilter.md) | The job filter. At least one dimension must be set. A property whose `$in` or `$notIn` list contains `null`, or that has no usable value at all (for example, `{\"$in\": []}`), is rejected with a `400 Bad Request` error rather than being silently ignored. An empty list next to another operator (for example, `{\"$eq\": \"1\", \"$in\": []}`) is accepted and the empty list is ignored.  | 
**changeset** | [**models::JobChangeset**](JobChangeset.md) | The fields to update. At least one field must be non-null. | 
**operation_reference** | Option<**i64**> | A reference key chosen by the user that will be part of all records resulting from this operation. Must be > 0 if provided.  | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


