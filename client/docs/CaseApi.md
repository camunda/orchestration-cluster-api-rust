# \CaseApi

All URIs are relative to *http://localhost:8080/v2*

Method | HTTP request | Description
------------- | ------------- | -------------
[**get_case**](CaseApi.md#get_case) | **GET** /cases/{caseKey} | Get case
[**search_cases**](CaseApi.md#search_cases) | **POST** /cases/search | Search cases



## get_case

> models::CaseResult get_case(case_key)
Get case

Returns the case with its stages and stage graph.

### Parameters


Name | Type | Description  | Required | Notes
------------- | ------------- | ------------- | ------------- | -------------
**case_key** | **CaseKey** | The key of the case to retrieve. | [required] |

### Return type

[**models::CaseResult**](CaseResult.md)

### Authorization

[basicAuth](../README.md#basicAuth), [bearerAuth](../README.md#bearerAuth)

### HTTP request headers

- **Content-Type**: Not defined
- **Accept**: application/json, application/problem+json

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)


## search_cases

> models::CaseSearchQueryResult search_cases(case_search_query)
Search cases

Search for cases based on given criteria. Each case is returned with its stages. 

### Parameters


Name | Type | Description  | Required | Notes
------------- | ------------- | ------------- | ------------- | -------------
**case_search_query** | Option<[**CaseSearchQuery**](CaseSearchQuery.md)> |  |  |

### Return type

[**models::CaseSearchQueryResult**](CaseSearchQueryResult.md)

### Authorization

[basicAuth](../README.md#basicAuth), [bearerAuth](../README.md#bearerAuth)

### HTTP request headers

- **Content-Type**: application/json
- **Accept**: application/json, application/problem+json

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

