# UserTaskSearchQuery

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**page** | Option<[**models::SearchQueryPageRequest**](SearchQueryPageRequest.md)> | Pagination criteria. | [optional]
**sort** | Option<[**Vec<models::UserTaskSearchQuerySortRequest>**](UserTaskSearchQuerySortRequest.md)> | Sort field criteria. | [optional]
**filter** | Option<[**models::UserTaskFilter**](UserTaskFilter.md)> | The user task search filters. | [optional]
**include_variables** | Option<**Vec<String>**> | The names of the variables to return with each user task. It never filters user tasks: every user task that matches the filter is returned, each with the named variables it has, so a user task that has only some or none of them is still returned. An empty array returns an empty `variables` array for every user task. A name repeated in the array still counts toward the limit, and its variable is returned once.  The request is rejected with a 400 `INVALID_ARGUMENT` if it names more than 10 variables or if `page.limit` is greater than 100. An empty array is not limited.  | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


