# LicenseResponse

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**valid_license** | **bool** | True if the Camunda license is valid, false if otherwise | 
**license_type** | **String** | Will return the license type property of the Camunda license | 
**is_commercial** | **bool** | Will be false when a license contains a non-commerical=true property Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**expires_at** | Option<**chrono::DateTime<chrono::FixedOffset>**> | The date when the Camunda license expires Servers before 8.8 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


