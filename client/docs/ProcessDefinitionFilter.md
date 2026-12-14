# ProcessDefinitionFilter

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**name** | Option<[**models::StringFilterProperty**](StringFilterProperty.md)> | Name of this process definition. | [optional]
**resource_name** | Option<**String**> | Resource name of this process definition. | [optional]
**version** | Option<**i32**> | Version of this process definition. | [optional]
**version_tag** | Option<**String**> | Version tag of this process definition. | [optional]
**process_definition_id** | Option<[**models::StringFilterProperty**](StringFilterProperty.md)> | Process definition ID of this process definition. | [optional]
**tenant_id** | Option<**String**> | Tenant ID of this process definition. | [optional]
**process_definition_key** | Option<**models::ProcessDefinitionKey**> | The key for this process definition. | [optional]
**has_start_form** | Option<**bool**> | Indicates whether the start event of the process has an associated Form Key. | [optional]
**state** | Option<**State**> | Filter by the process definition's state. When not set, process definitions in any state are returned. Set to `ACTIVE` to exclude draining, deleted, and suspended definitions (recommended for most use cases). Set to `DRAINING` to return only definitions that are being deleted but still have active process instances draining. Set to `DELETED` to return only definitions that have been deleted but are still retained in secondary storage. Set to `SUSPENDED` to return only definitions that are suspended: no new process instances can be created from them.  (enum: ACTIVE, DRAINING, DELETED, SUSPENDED) | [optional]
**is_latest_version** | Option<**bool**> | Whether to only return the latest version of each process definition. When using this filter, pagination functionality is limited, you can only paginate forward using `after` and `limit`. The response contains no `startCursor` in the `page`, and requests ignore the `from` and `before` in the `page`. When using this filter, sorting is limited to `processDefinitionId` and `tenantId` fields only.  | [optional]
**dollar_or** | Option<[**Vec<models::ProcessDefinitionFilterFields>**](ProcessDefinitionFilterFields.md)> | Defines a list of alternative filter groups combined using OR logic. Each object in the array is evaluated independently, and the filter matches if any one of them is satisfied. Each group must contain at least one field.  Top-level fields and the `$or` clause are combined using AND logic, meaning (top-level filters) AND (any of the `$or` filters) must match.  When used together with `isLatestVersion`, the filters are applied first and the latest version is then picked among the matching process definitions. <br> <em>Example:</em>  ```json {   \"isLatestVersion\": true,   \"$or\": [     { \"processDefinitionId\": { \"$like\": \"*invoice*\" } },     { \"name\": { \"$like\": \"*invoice*\" } }   ] } ``` This matches process definitions whose <code>processDefinitionId</code> or <code>name</code> contains <em>invoice</em>.  | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


