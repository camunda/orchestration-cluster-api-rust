# SystemConfigurationResponse

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**job_metrics** | [**models::JobMetricsConfigurationResponse**](JobMetricsConfigurationResponse.md) |  | 
**components** | [**models::ComponentsConfigurationResponse**](ComponentsConfigurationResponse.md) |  Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**deployment** | [**models::DeploymentConfigurationResponse**](DeploymentConfigurationResponse.md) |  Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**authentication** | [**models::AuthenticationConfigurationResponse**](AuthenticationConfigurationResponse.md) |  Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**cloud** | [**models::CloudConfigurationResponse**](CloudConfigurationResponse.md) |  Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


