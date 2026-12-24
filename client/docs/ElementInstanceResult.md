# ElementInstanceResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**process_definition_id** | Option<**String**> | The process definition ID associated to this element instance. This field is not present for element instances imported by Operate 8.1 or earlier.  | 
**start_date** | **chrono::DateTime<chrono::FixedOffset>** | Date when element instance started. | 
**end_date** | Option<**chrono::DateTime<chrono::FixedOffset>**> | Date when element instance finished. | 
**element_id** | **String** | The element ID for this element instance. | 
**element_name** | **String** | The element name for this element instance. | 
**r#type** | **Type** | Type of element as defined set of values. `SEQUENCE_FLOW` is deprecated and is never returned, because sequence flows are not element instances. Use `GET /v2/process-instances/{processInstanceKey}/sequence-flows` to get sequence flows. (enum: UNSPECIFIED, PROCESS, SUB_PROCESS, EVENT_SUB_PROCESS, AD_HOC_SUB_PROCESS, AD_HOC_SUB_PROCESS_INNER_INSTANCE, START_EVENT, INTERMEDIATE_CATCH_EVENT, INTERMEDIATE_THROW_EVENT, BOUNDARY_EVENT, END_EVENT, SERVICE_TASK, RECEIVE_TASK, USER_TASK, MANUAL_TASK, TASK, EXCLUSIVE_GATEWAY, INCLUSIVE_GATEWAY, PARALLEL_GATEWAY, EVENT_BASED_GATEWAY, SEQUENCE_FLOW, MULTI_INSTANCE_BODY, CALL_ACTIVITY, BUSINESS_RULE_TASK, SCRIPT_TASK, SEND_TASK, UNKNOWN) | 
**state** | [**models::ElementInstanceStateEnum**](ElementInstanceStateEnum.md) | State of element instance as defined set of values. | 
**has_incident** | **bool** | Shows whether this element instance has an incident. If true also an incidentKey is provided. | 
**tenant_id** | **String** | The tenant ID of the incident. | 
**element_instance_key** | **models::ElementInstanceKey** | The assigned key, which acts as a unique identifier for this element instance. | 
**process_instance_key** | **models::ProcessInstanceKey** | The process instance key associated to this element instance. | 
**root_process_instance_key** | Option<**models::ProcessInstanceKey**> | The key of the root process instance. The root process instance is the top-level ancestor in the process instance hierarchy. This field is only present for data belonging to process instance hierarchies created in version 8.9 or later. Servers before 8.9 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**process_definition_key** | Option<**models::ProcessDefinitionKey**> | The process definition key associated to this element instance. This field is not present for element instances imported by Operate 8.1.7 or earlier.  | 
**incident_key** | Option<**models::IncidentKey**> | Incident key associated with this element instance. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


