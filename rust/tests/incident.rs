use diskm_shadow::incident;
use serde_json::json;
use std::fs;
use std::path::PathBuf;

fn temp_state(label: &str) -> PathBuf {
    let output = std::env::var_os("OUTPUT_ROOT").map_or_else(std::env::temp_dir, PathBuf::from);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path =
        PathBuf::from(output).join(format!("incident-{label}-{}-{nonce}", std::process::id()));
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn incident_escalates_once_and_closes_only_below_recovery_boundary() {
    let state = temp_state("escalation");
    let sample = |percent| json!({"host":"host-a","percent":percent,"free_bytes":200,"owners":["agent-a"],"surfaces":["cmux:agent-a"],"muted":["agent-a","cmux:agent-a","text"]});
    assert_eq!(
        incident::observe(&state, &sample(69.0)).unwrap()["collect"],
        false
    );
    let at_70 = incident::observe(&state, &sample(70.0)).unwrap();
    assert_eq!(at_70["collect"], true);
    assert_eq!(at_70["actions"][0]["kind"], "sweep");
    let at_80 = incident::observe(&state, &sample(80.0)).unwrap();
    let id = at_80["incident"].as_str().unwrap().to_owned();
    assert_eq!(at_80["collect"], true);
    assert_eq!(
        at_80["state"]["active"]["recipients"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    let repeated = incident::observe(&state, &sample(81.0)).unwrap();
    assert_eq!(repeated["incident"], id);
    assert_eq!(
        repeated["state"]["active"]["recipients"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        incident::observe(&state, &sample(75.0)).unwrap()["incident"],
        id
    );
    let recovered = incident::observe(&state, &sample(74.99)).unwrap();
    assert!(recovered["incident"].is_null());
    assert_eq!(recovered["state"]["active"], serde_json::Value::Null);
    assert_eq!(recovered["collect"], true);
}

#[test]
fn muted_delivery_remains_visible_as_pending_without_changing_mute() {
    let state = temp_state("mute");
    let result = incident::observe(
        &state,
        &json!({
            "host":"host-b","percent":80,"free_bytes":12,"owners":["agent-b"],"muted":["agent-b"]
        }),
    )
    .unwrap();
    assert_eq!(result["pending"][0]["reason"], "muted_by_user");
    let status = result["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()["state"]
        .clone();
    assert_eq!(status, "pending");
}

#[test]
fn recovery_waits_for_every_incident_constraint_to_be_observed() {
    let state = temp_state("constraint-recovery");
    let result = incident::observe(
        &state,
        &json!({"host":"host-c","percent":82,"free_bytes":10,"owners":["agent-c"],"muted":["agent-c"],"constraints":[{"path":"/disk/a","percent":82}]}),
    ).unwrap();
    let id = result["incident"].clone();
    let missing = incident::observe(
        &state,
        &json!({"host":"host-c","percent":70,"free_bytes":20,"constraints":[{"path":"/disk/b","percent":70}]}),
    ).unwrap();
    assert_eq!(missing["incident"], id);
    let recovered = incident::observe(
        &state,
        &json!({"host":"host-c","percent":70,"free_bytes":20,"constraints":[{"path":"/disk/a","percent":70}]}),
    ).unwrap();
    assert!(recovered["incident"].is_null());
}
