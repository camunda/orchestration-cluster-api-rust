# DecisionDefinitionResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**decision_definition_id** | **String** | The DMN ID of the decision definition. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_definition_key** | **models::DecisionDefinitionKey** | The assigned key, which acts as a unique identifier for this decision definition. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_requirements_id** | **String** | the DMN ID of the decision requirements graph that the decision definition is part of. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_requirements_key** | **models::DecisionRequirementsKey** | The assigned key of the decision requirements graph that the decision definition is part of. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_requirements_name** | **String** | The DMN name of the decision requirements that the decision definition is part of. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**decision_requirements_version** | **i32** | The assigned version of the decision requirements that the decision definition is part of. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**name** | **String** | The DMN name of the decision definition. Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**tenant_id** | **String** | The tenant ID of the decision definition. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**version** | **i32** | The assigned version of the decision definition. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


