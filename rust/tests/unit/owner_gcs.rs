use super::*;
use serde_json::json;

#[test]
fn recovery_uri_requires_generation_and_exact_owner_prefix() {
    assert_eq!(
        recovery_uri("gs://private/unsure-archive-20261228/linux/proof/file.tar#42").unwrap(),
        (
            "private",
            "unsure-archive-20261228/linux/proof/file.tar",
            42
        )
    );
    for uri in [
        "gs://private/unsure-archive-20261228/linux/proof/file.tar",
        "gs://private/unsure-archive-20261228/linux/proof/file.tar#0",
        "gs://private/agent-evidence-7d/linux/proof/file.tar#42",
        "gs://private/unsure-archive-20261228/linux/../file.tar#42",
        "https://private/unsure-archive-20261228/linux/proof/file.tar#42",
    ] {
        assert!(recovery_uri(uri).is_err(), "accepted {uri}");
    }
}

#[test]
fn durable_owner_prefix_rejects_overlapping_delete_rules_only() {
    let info = json!({"lifecycle_config":{"rule":[
        {"action":{"type":"Delete"},"condition":{"age":7,"matchesPrefix":["diskm/reviewed-media-7d/"]}},
        {"action":{"type":"Delete"},"condition":{"age":60,"matchesPrefix":["diskm/reviewed-sessions-60d/"]}}
    ]}});
    assert!(private_retention(
        &info,
        "unsure-archive-20261228/linux/proof/file.tar",
        true,
        60
    ));
    assert!(!private_retention(
        &info,
        "unsure-archive-20261228/linux/proof/file.tar",
        false,
        60
    ));
    let global = json!({"lifecycle_config":{"rule":[
        {"action":{"type":"Delete"},"condition":{"age":365}}
    ]}});
    assert!(!private_retention(
        &global,
        "unsure-archive-20261228/linux/proof/file.tar",
        true,
        60
    ));
    let overlapping = json!({"lifecycle_config":{"rule":[
        {"action":{"type":"Delete"},"condition":{"age":60,"matchesPrefix":["unsure-archive-20261228/"]}}
    ]}});
    assert!(!private_retention(
        &overlapping,
        "unsure-archive-20261228/linux/proof/file.tar",
        true,
        60
    ));
}
