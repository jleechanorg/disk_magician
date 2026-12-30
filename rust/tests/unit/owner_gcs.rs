use super::*;
use serde_json::json;

fn media() -> PrivateMedia {
    serde_json::from_value(json!({
        "bucket":"private", "prefix":"diskm/reviewed-media-7d/linux",
        "retention_days":7, "audience_sha256":"", "reviewed":{}
    }))
    .unwrap()
}

#[test]
fn recovery_uri_requires_generation_and_exact_owner_prefix() {
    assert_eq!(
        recovery_uri(
            "gs://private/unsure-archive-20261228/linux/proof/file.tar#42",
            &media(),
        )
        .unwrap(),
        (
            "private",
            "unsure-archive-20261228/linux/proof/file.tar",
            42,
            true,
        )
    );
    for uri in [
        "gs://private/unsure-archive-20261228/linux/proof/file.tar",
        "gs://private/unsure-archive-20261228/linux/proof/file.tar#0",
        "gs://private/agent-evidence-7d/linux/proof/file.tar#42",
        "gs://private/unsure-archive-20261228/linux/../file.tar#42",
        "https://private/unsure-archive-20261228/linux/proof/file.tar#42",
    ] {
        assert!(recovery_uri(uri, &media()).is_err(), "accepted {uri}");
    }
}

#[test]
fn reviewed_media_uri_matches_the_configured_prefix_and_seven_day_retention() {
    let mut policy = media();
    assert_eq!(
        recovery_uri(
            "gs://private/diskm/reviewed-media-7d/linux/run/file.tar#43",
            &policy
        )
        .unwrap(),
        (
            "private",
            "diskm/reviewed-media-7d/linux/run/file.tar",
            43,
            false,
        )
    );
    for uri in [
        "gs://private/diskm/reviewed-media-7d/linux-other/run/file.tar#43",
        "gs://private/diskm/reviewed-media-7d/windows/run/file.tar#43",
        "gs://private/diskm/reviewed-sessions-60d/linux/run/file.tar#43",
    ] {
        assert!(recovery_uri(uri, &policy).is_err(), "accepted {uri}");
    }

    let uri = "gs://private/diskm/reviewed-media-7d/linux/run/file.tar#43";
    policy.retention_days = 60;
    assert!(recovery_uri(uri, &policy).is_err());
    policy.retention_days = 7;
    policy.durable = true;
    assert!(recovery_uri(uri, &policy).is_err());

    let info = json!({"lifecycle_config":{"rule":[
        {"action":{"type":"Delete"},"condition":{"age":7,"matchesPrefix":["diskm/reviewed-media-7d/"]}},
        {"action":{"type":"Delete"},"condition":{"age":60,"matchesPrefix":["diskm/reviewed-sessions-60d/"]}}
    ]}});
    assert!(private_retention(
        &info,
        "diskm/reviewed-media-7d/linux/run/file.tar",
        false,
        7
    ));
    assert!(!private_retention(
        &info,
        "diskm/reviewed-media-7d/linux/run/file.tar",
        false,
        60
    ));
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
