# DeploymentMetadataResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**process_definition** | Option<[**models::DeploymentProcessResult**](DeploymentProcessResult.md)> | Deployed process. | 
**decision_definition** | Option<[**models::DeploymentDecisionResult**](DeploymentDecisionResult.md)> | Deployed decision. | 
**decision_requirements** | Option<[**models::DeploymentDecisionRequirementsResult**](DeploymentDecisionRequirementsResult.md)> | Deployed decision requirement definition. | 
**form** | Option<[**models::DeploymentFormResult**](DeploymentFormResult.md)> | Deployed form. | 
**resource** | Option<[**models::DeploymentResourceResult**](DeploymentResourceResult.md)> | Deployed resource. Servers before 8.7 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


