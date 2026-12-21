# CorrelatedMessageSubscriptionResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**business_id** | Option<**String**> | The business id associated with this correlated message subscription. For a message start event correlation, it is the business id carried by the correlating message that was stamped on the started process instance to enforce its uniqueness. For a catch, boundary, or intermediate event correlation, it is the business id of the subscribing process instance, captured when the subscription was opened. It is `null` when the relevant process instance has no business id. Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**correlation_key** | Option<**String**> | The correlation key of the message. | 
**correlation_time** | **chrono::DateTime<chrono::FixedOffset>** | The time when the message was correlated. | 
**element_id** | **String** | The element ID that received the message. | 
**element_instance_key** | Option<**models::ElementInstanceKey**> | The element instance key that received the message. It is `null` for start event subscriptions.  | 
**message_key** | **models::MessageKey** | The message key. | 
**message_name** | **String** | The name of the message. | 
**partition_id** | **i32** | The partition ID that correlated the message. | 
**process_definition_id** | **String** | The process definition ID associated with this correlated message subscription. | 
**process_definition_key** | Option<**models::ProcessDefinitionKey**> | The process definition key associated with this correlated message subscription. This field is not present for correlations to message subscriptions of a running process instance (catch, boundary and receive task events) written by version 8.8.  | 
**process_instance_key** | **models::ProcessInstanceKey** | The process instance key associated with this correlated message subscription. | 
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**subscription_key** | **models::MessageSubscriptionKey** | The subscription key that received the message. | 
**tenant_id** | **String** | The tenant ID associated with this correlated message subscription. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


