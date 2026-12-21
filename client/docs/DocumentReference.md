# DocumentReference

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**camunda_document_type** | **CamundaDocumentType** | Document discriminator. Always set to \"camunda\". (enum: camunda) Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**store_id** | **String** | The ID of the document store. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**document_id** | **String** | The ID of the document. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**content_hash** | Option<**String**> | The hash of the document. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**metadata** | [**models::DocumentMetadataResponse**](DocumentMetadataResponse.md) |  Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


