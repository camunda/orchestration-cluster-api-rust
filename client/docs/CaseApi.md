# \CaseApi

All URIs are relative to *http://localhost:8080/v2*

Method | HTTP request | Description
------------- | ------------- | -------------
[**search_cases**](CaseApi.md#search_cases) | **POST** /cases/search | Search cases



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

