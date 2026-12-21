# TopologyResponse

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**brokers** | Option<[**Vec<models::BrokerInfo>**](BrokerInfo.md)> | A list of brokers that are part of this cluster. | [optional]
**cluster_id** | Option<**String**> | The cluster Id. | [optional]
**cluster_size** | Option<**i32**> | The number of brokers in the cluster. | [optional]
**partitions_count** | Option<**i32**> | The number of partitions are spread across the cluster. | [optional]
**replication_factor** | Option<**i32**> | The configured replication factor for this cluster. | [optional]
**gateway_version** | Option<**String**> | The version of the Zeebe Gateway. | [optional]
**last_completed_change_id** | Option<**String**> | ID of the last completed change | [optional]

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


