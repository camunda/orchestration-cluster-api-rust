# FormResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**tenant_id** | **String** | The tenant ID of the form. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**form_id** | **String** | The user-provided identifier of the form. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**schema** | **String** | The form schema as a JSON document serialized as a string. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**version** | **i64** | The version of the the deployed form. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**form_key** | **models::FormKey** | The assigned key, which acts as a unique identifier for this form. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


