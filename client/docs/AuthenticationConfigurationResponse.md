# AuthenticationConfigurationResponse

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**can_logout** | **bool** | Whether users can log out (false for SaaS deployments). | 
**is_login_delegated** | **bool** | Whether login is delegated to an external identity provider. | 
**is_camunda_groups_enabled** | **bool** | Whether Camunda manages group membership locally, as opposed to delegating it to the identity provider via a groups claim. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


