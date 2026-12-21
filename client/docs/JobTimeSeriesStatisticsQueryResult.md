# JobTimeSeriesStatisticsQueryResult

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**page** | [**models::SearchQueryPageResponse**](SearchQueryPageResponse.md) |  Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**items** | [**Vec<models::JobTimeSeriesStatisticsItem>**](JobTimeSeriesStatisticsItem.md) | The list of time-bucketed statistics items, ordered ascending by time. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


