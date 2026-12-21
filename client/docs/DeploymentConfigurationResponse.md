# DeploymentConfigurationResponse

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**is_multi_tenancy_enabled** | **bool** | Whether multi-tenancy is enabled. | 
**is_tenants_api_enabled** | **bool** | Whether the tenants management API and UI are enabled. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**is_wait_states_enabled** | **bool** | Whether wait-state tracking is enabled. Servers before 8.11 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**max_request_size** | **i64** | The maximum HTTP request size in bytes. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


