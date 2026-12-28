# ProcessInstanceModificationBatchOperationRequest

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**filter** | [**models::ProcessInstanceFilter**](ProcessInstanceFilter.md) | The process instance filter. At least one property must be set. A property whose `$in` or `$notIn` list contains `null`, or that has no usable value at all (for example, `{\"$in\": []}`), is rejected with a `400 Bad Request` error rather than being silently ignored. An empty list next to another operator (for example, `{\"$eq\": \"1\", \"$in\": []}`) is accepted and the empty list is ignored. This also applies to the properties of each `$or` branch and to the `value` of each `variables` entry.  | 
**move_instructions** | [**Vec<models::ProcessInstanceModificationMoveBatchOperationInstruction>**](ProcessInstanceModificationMoveBatchOperationInstruction.md) | Instructions for moving tokens between elements. | 
**operation_reference** | Option<**i64**> | A reference key chosen by the user that will be part of all records resulting from this operation. Must be > 0 if provided.  | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


