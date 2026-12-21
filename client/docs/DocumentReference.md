# DocumentReference

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**camunda_document_type** | Option<**CamundaDocumentType**> | Document discriminator. Always set to \"camunda\". (enum: camunda) | [optional]
**store_id** | Option<**String**> | The ID of the document store. | [optional]
**document_id** | Option<**String**> | The ID of the document. | [optional]
**content_hash** | Option<**String**> | The hash of the document. | [optional]
**metadata** | Option<[**models::DocumentMetadataResponse**](DocumentMetadataResponse.md)> |  | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


