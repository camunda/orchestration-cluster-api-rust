# Partition

## Properties

Name | Type | Description | Notes
------------ | ------------- | ------------- | -------------
**partition_id** | **i32** | The unique ID of this partition. Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**role** | **Role** | Describes the Raft role of the broker for a given partition. (enum: leader, follower, inactive) Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**health** | **Health** | Describes the current health of the partition. (enum: healthy, unhealthy, dead) Servers before 8.6 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 
**state** | **State** | Describes the current operational state of the partition within the cluster configuration.  (enum: unknown, joining, active, leaving, recovering, learner) Servers before 8.10 may omit this field; it then deserializes to its default, so the default value does not prove what the server holds. | 

[[Back to Model list]](../README.md#documentation-for-models) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to README]](../README.md)


