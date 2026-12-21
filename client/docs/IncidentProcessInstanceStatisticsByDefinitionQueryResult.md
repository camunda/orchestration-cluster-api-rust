# IncidentProcessInstanceStatisticsByDefinitionQueryResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**page** | [**models::SearchQueryPageResponse**](SearchQueryPageResponse.md) |  Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**items** | [**Vec<models::IncidentProcessInstanceStatisticsByDefinitionResult>**](IncidentProcessInstanceStatisticsByDefinitionResult.md) | Statistics of active process instances with incidents, grouped by process definition for the specified error hash code.  | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


