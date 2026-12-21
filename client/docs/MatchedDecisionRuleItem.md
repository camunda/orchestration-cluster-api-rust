# MatchedDecisionRuleItem

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**rule_id** | **String** | The ID of the matched rule. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**rule_index** | **i32** | The index of the matched rule. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**evaluated_outputs** | [**Vec<models::EvaluatedDecisionOutputItem>**](EvaluatedDecisionOutputItem.md) | The evaluated decision outputs. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


