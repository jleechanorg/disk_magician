use diskm_shadow::incident;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

static SENDER_ENV: Mutex<()> = Mutex::new(());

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
    assert_eq!(
        incident::observe(&state, &sample(71.0)).unwrap()["collect"],
        false
    );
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
    assert_eq!(recovered["state"]["last_closed"]["id"], id);
    assert_eq!(
        recovered["state"]["last_closed"]["recipients"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap()["state"],
        "pending"
    );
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

#[test]
fn configured_adapter_delivers_and_deduplicates_confirmed_delivery() {
    let _guard = SENDER_ENV.lock().unwrap();
    let state = temp_state("adapter");
    let adapter = state.join("fixture-sender");
    fs::write(&adapter, "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture-1\",\"picked_up\":true,\"owner_report\":\"received\"}'\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(&state, &json!({"host":"fixture","percent":80,"free_bytes":7,"owners":["agent-x"],"growth":"20 MiB/20s"})).unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let row = result["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(row["state"], "delivered");
    assert_eq!(row["delivery_id"], "fixture-1");
    assert_eq!(row["picked_up"], true);
}

#[test]
fn missing_owner_inventory_is_visible_and_not_synthesized_as_a_destination() {
    let state = temp_state("no-owner-inventory");
    let result = incident::observe(
        &state,
        &json!({"host":"unknown","percent":80,"free_bytes":4}),
    )
    .unwrap();
    assert_eq!(result["pending"][0]["recipient"], "inventory:owners");
    assert_eq!(result["pending"][0]["reason"], "inventory_missing");
}

#[test]
fn missing_pool_suppresses_pressure_incident() {
    let state = temp_state("no-pool");
    let result = incident::observe(
        &state,
        &json!({"host":"unknown","percent":82,"constraints":[]}),
    )
    .unwrap();
    assert!(result["incident"].is_null());
    assert!(result["state"]["active"].is_null());
}

#[test]
fn routes_targets_only_disk_workspace_surface() {
    let _guard = SENDER_ENV.lock().unwrap();
    use std::os::unix::fs::PermissionsExt;
    let home = temp_state("routes-single-target");
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("cmux");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s' '{\"windows\":[{\"workspaces\":[{\"title\":\"battler\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"AAA\",\"selected\":true}]}]},{\"title\":\"disk\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"DISK\",\"selected\":true,\"focused\":true},{\"type\":\"terminal\",\"id\":\"OTHER\",\"selected\":false}]}]},{\"title\":\"other\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"BBB\"}]}]}]}]}'\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let old_home = std::env::var_os("HOME");
    std::env::set_var("HOME", &home);
    let mut sample = json!({"percent":90.0});
    incident::routes(&mut sample);
    match old_home {
        Some(v) => std::env::set_var("HOME", v),
        None => std::env::remove_var("HOME"),
    }
    let surfaces = sample["surfaces"].as_array().unwrap();
    assert_eq!(surfaces.len(), 1, "single target only: {surfaces:?}");
    assert_eq!(surfaces[0], "cmux:DISK");
}

#[test]
fn pressure_message_leads_with_diskm_cleanup_and_recovery_is_unchanged() {
    let _guard = SENDER_ENV.lock().unwrap();
    use std::os::unix::fs::PermissionsExt;
    let state = temp_state("message-capture");
    let capture = state.join("captured.jsonl");
    let adapter = state.join("fixture-sender");
    fs::write(
        &adapter,
        format!(
            "#!/bin/sh\ncat >> '{}'\nprintf '{{\"status\":\"delivered\",\"delivery_id\":\"fixture-1\",\"picked_up\":true,\"owner_report\":\"received\"}}\n",
            capture.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(
        &state,
        &json!({"host":"fixture","percent":90,"free_bytes":7,"surfaces":["cmux:one"],"growth":"1 GiB/20s"}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let rows: Vec<serde_json::Value> = fs::read_to_string(&capture)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 2, "one surface + text only: {rows:?}");
    for row in &rows {
        let msg = row["message"].as_str().unwrap();
        assert!(
            msg.starts_with("CLEAN DISK NOW"),
            "message must lead with action: {msg}"
        );
        assert!(
            msg.contains("diskm scratch-sweep --expired --clean"),
            "message must name the cleaner: {msg}"
        );
    }
    assert!(result["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .keys()
        .all(|k| k.ends_with("cmux:one") || k.ends_with("text")));
}

#[test]
fn local_text_adapter_only_runs_at_critical_pressure_and_reconciles_once() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = SENDER_ENV.lock().unwrap();
    let state = temp_state("local-text");
    let sender = state.join("text-sender");
    fs::write(
        &sender,
        r#"#!/bin/sh
read -r request
printf '%s\n' "$request" >> "$0.requests"
echo '{"status":"delivered","delivery_id":"proof-1"}'
"#,
    )
    .unwrap();
    fs::set_permissions(&sender, fs::Permissions::from_mode(0o700)).unwrap();
    let sample = |n| json!({"host":"disk-fixture","percent":n,"free_bytes":500});
    incident::observe(&state, &sample(89)).unwrap();
    assert!(!sender.with_extension("requests").exists());
    let r = incident::observe(&state, &sample(90)).unwrap();
    let key = format!("{}:90:text", r["incident"].as_str().unwrap());
    assert_eq!(
        r["state"]["active"]["recipients"][&key]["delivery_id"],
        "proof-1"
    );
    incident::observe(&state, &sample(92)).unwrap();
    let request: serde_json::Value =
        serde_json::from_slice(&fs::read(sender.with_extension("requests")).unwrap()).unwrap();
    assert_eq!(request["destination"], "text");
    assert_eq!(request["idempotency_key"], key);
}
