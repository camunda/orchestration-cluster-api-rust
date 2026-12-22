//! Regression test for issue #161: `ResourceKey` (a `type: string` + `oneOf` of
//! string key types in the spec) was generated as an empty struct, so advanced
//! `resourceKey` filters could not carry a value.

use camunda_orchestration_sdk::models::{ResourceKey, ResourceSearchQuery};
use serde_json::{json, Value};

fn roundtrip(payload: Value) {
    let q: ResourceSearchQuery = serde_json::from_value(payload.clone()).expect("deserializes");
    assert_eq!(serde_json::to_value(&q).unwrap(), payload);
}

#[test]
fn advanced_resource_key_filter_roundtrips() {
    roundtrip(json!({"filter": {"resourceKey": {"$eq": "2251799813685249"}}}));
    roundtrip(json!({"filter": {"resourceKey": {
        "$eq": "2251799813685249", "$in": ["2251799813685249", "2251799813685250"]
    }}}));
}

#[test]
fn resource_key_is_a_string_newtype() {
    let k = ResourceKey::try_new("2251799813685249").unwrap();
    assert_eq!(serde_json::to_value(&k).unwrap(), json!("2251799813685249"));
    assert!(ResourceKey::try_new("abc").is_err());
}
