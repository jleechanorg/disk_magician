use diskm_shadow::incident;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

static SENDER_ENV: Mutex<()> = Mutex::new(());

// Every observer can reach the process-wide adapter, even without owners.
fn temp_state(label: &str) -> (std::sync::MutexGuard<'static, ()>, PathBuf) {
    let guard = SENDER_ENV.lock().unwrap();
    let output = std::env::var_os("OUTPUT_ROOT").map_or_else(std::env::temp_dir, PathBuf::from);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path =
        PathBuf::from(output).join(format!("incident-{label}-{}-{nonce}", std::process::id()));
    fs::create_dir_all(&path).unwrap();
    (guard, path)
}

fn sender(state: &std::path::Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = state.join("text-sender");
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn drill_replay_never_dispatches_twice() {
    let (_guard, home) = temp_state("drill-home");
    let state = home.join("state");
    fs::create_dir_all(&state).unwrap();
    let adapter = sender(
        &state,
        r#"#!/bin/sh
read -r request
echo "$request" >> "$0.requests"
echo '{"status":"delivered","delivery_id":"fixture-1"}'
"#,
    );
    for _ in 0..2 {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_diskm"))
            .arg("alert-drill")
            .env("HOME", &home)
            .env("DISK_MAGICIAN_STATE_DIR", &state)
            .env_remove("DISKM_INCIDENT_SENDER")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let receipt: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["state"], "delivered");
        assert_eq!(receipt["delivery_id"], "fixture-1");
    }
    let requests = fs::read_to_string(adapter.with_extension("requests")).unwrap();
    assert_eq!(requests.lines().count(), 1);
    let request: serde_json::Value =
        serde_json::from_str(requests.lines().next().unwrap()).unwrap();
    assert_eq!(request["destination"], "text");
    assert_eq!(request["severity"], "90");
    assert!(request["message"].as_str().unwrap().contains("Test only"));
}

#[test]
fn unconfirmed_drill_is_not_resent() {
    for reply in [
        "exit 1",
        r#"echo '{"status":"delivered","delivery_id":"  "}'"#,
    ] {
        let (_guard, home) = temp_state("uncertain-drill");
        let adapter = sender(
            &home,
            &format!(
                r#"#!/bin/sh
echo sent >> "$0.requests"
{reply}
"#
            ),
        );
        for _ in 0..2 {
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_diskm"))
                .arg("alert-drill")
                .env("HOME", &home)
                .env("DISK_MAGICIAN_STATE_DIR", &home)
                .env("DISKM_INCIDENT_SENDER", "/does-not-exist")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(75));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()["state"],
                "pending"
            );
        }
        assert_eq!(
            fs::read_to_string(adapter.with_extension("requests")).unwrap(),
            "sent\n"
        );
    }
}

#[test]
fn muted_drill_consumes_one_shot_without_dispatch() {
    let (_guard, home) = temp_state("muted-drill-home");
    let state = home.join("state");
    fs::create_dir_all(&state).unwrap();
    let adapter = sender(&state, "#!/bin/sh\necho sent >> \"$0.requests\"\nexit 92\n");
    fs::write(home.join(".disk-usage-alert.silenced"), b"").unwrap();
    for _ in 0..2 {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_diskm"))
            .arg("alert-drill")
            .env("HOME", &home)
            .env("DISK_MAGICIAN_STATE_DIR", &state)
            .env_remove("DISKM_INCIDENT_SENDER")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(75));
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["state"], "pending");
        assert_eq!(result["reason"], "muted_by_user");
    }
    assert!(!adapter.with_extension("requests").exists());
}

#[test]
fn incident_escalates_once_and_closes_only_below_recovery_boundary() {
    let (_guard, state) = temp_state("escalation");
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
    let (_guard, state) = temp_state("mute");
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
    let (_guard, state) = temp_state("constraint-recovery");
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
    let (_guard, state) = temp_state("adapter");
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
    let (_guard, state) = temp_state("no-owner-inventory");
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
    let (_guard, state) = temp_state("no-pool");
    let result = incident::observe(
        &state,
        &json!({"host":"unknown","percent":82,"constraints":[]}),
    )
    .unwrap();
    assert!(result["incident"].is_null());
    assert!(result["state"]["active"].is_null());
}

#[test]
fn routes_targets_focused_terminal_across_all_disk_panes() {
    use std::os::unix::fs::PermissionsExt;
    let (_guard, home) = temp_state("routes-single-target");
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("cmux");
    fs::write(
        &fake,
        "#!/bin/sh\nprintf '%s' '{\"windows\":[{\"workspaces\":[{\"title\":\"battler\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"AAA\",\"selected\":true}]}]},{\"title\":\"disk\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"FIRST\",\"selected\":false,\"focused\":false}]},{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"DISK\",\"selected\":true,\"focused\":true},{\"type\":\"terminal\",\"id\":\"OTHER\",\"selected\":false}]}]},{\"title\":\"other\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"BBB\"}]}]}]}]}'\n",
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
fn routes_falls_back_to_selected_then_first_disk_terminal_or_none() {
    use std::os::unix::fs::PermissionsExt;
    let (_guard, home) = temp_state("routes-fallback");
    let bin = home.join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("cmux");
    let run = |payload: &str| {
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf '%s' '{}'\n",
                payload.replace('\'', "'\\''")
            ),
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
        sample
    };
    let selected_only = run("{\"windows\":[{\"workspaces\":[{\"title\":\"disk\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"FIRST\"}]},{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"SEL\",\"selected\":true}]}]}]}]}");
    assert_eq!(selected_only["surfaces"], json!(["cmux:SEL"]));
    let first_only = run("{\"windows\":[{\"workspaces\":[{\"title\":\"disk\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"FIRST\"}]}]}]}]}");
    assert_eq!(first_only["surfaces"], json!(["cmux:FIRST"]));
    let no_disk = run("{\"windows\":[{\"workspaces\":[{\"title\":\"other\",\"panes\":[{\"surfaces\":[{\"type\":\"terminal\",\"id\":\"X\",\"focused\":true}]}]}]}]}");
    assert!(
        no_disk.get("surfaces").is_none(),
        "no disk workspace must not target other workspaces: {no_disk:?}"
    );
}

#[test]
fn pressure_message_leads_with_diskm_cleanup_and_recovery_is_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let (_guard, state) = temp_state("message-capture");
    let capture = state.join("captured.jsonl");
    let adapter = state.join("fixture-sender");
    fs::write(
        &adapter,
        format!(
            "#!/bin/sh\ncat >> '{}'\nprintf '{{\"status\":\"delivered\",\"delivery_id\":\"fixture-1\",\"picked_up\":true,\"owner_report\":\"received\"}}\n'",
            capture.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(
        &state,
        &json!({"host":"fixture","percent":90,"free_bytes":7,"surfaces":["cmux:one"],"growth":"1 GiB/20s","unmanaged":{"writers":["/tmp/large.jsonl"]},"constraints":[{"path":"/disk/a","percent":90}]}),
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
        assert!(
            msg.contains("Open-file growth (observed): [\"/tmp/large.jsonl\"]"),
            "message must retain open-file growth: {msg}"
        );
    }
    let delivered: Vec<_> = result["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .filter(|row| row["state"] == "delivered")
        .map(|row| row["recipient"].as_str().unwrap())
        .collect();
    assert_eq!(
        delivered.len(),
        2,
        "surface + text delivered: {delivered:?}"
    );
    assert!(delivered.contains(&"cmux:one"));
    assert!(delivered.contains(&"text"));
    // Recovery wording is unchanged.
    fs::write(&capture, "").unwrap();
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let recovered = incident::observe(
        &state,
        &json!({"host":"fixture","percent":70,"free_bytes":900,"surfaces":["cmux:one"],"constraints":[{"path":"/disk/a","percent":70}]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert!(recovered["incident"].is_null());
    let recovery_rows: Vec<serde_json::Value> = fs::read_to_string(&capture)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!recovery_rows.is_empty());
    assert!(recovery_rows.iter().all(|row| row["message"]
        .as_str()
        .unwrap()
        .starts_with("fixture disk capacity recovered. 900 bytes free.")));
}

#[test]
fn pending_pinned_cmux_is_replayed_and_never_widened() {
    use std::os::unix::fs::PermissionsExt;
    let (_guard, state) = temp_state("pending-cmux-single");
    let adapter = state.join("fixture-sender");
    fs::write(
        &adapter,
        "#!/bin/sh\nread -r req\nprintf '%s\\n' \"$req\" >> \"$0.requests\"\ncase \"$req\" in *cmux:old*) echo '{\"status\":\"pending\",\"reason\":\"transport_failed\"}';; *) echo '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}';; esac\n",
    )
    .unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let first = incident::observe(
        &state,
        &json!({"host":"pending-host","percent":90,"free_bytes":5,"surfaces":["cmux:old"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    let id = first["incident"].as_str().unwrap().to_owned();
    assert_eq!(
        first["state"]["active"]["recipients"][&format!("{id}:90:cmux:old")]["state"],
        "pending"
    );
    let second = incident::observe(
        &state,
        &json!({"host":"pending-host","percent":90,"free_bytes":4,"surfaces":["cmux:new"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert_eq!(second["incident"], id);
    let records = second["state"]["active"]["recipients"].as_object().unwrap();
    assert!(
        records.contains_key(&format!("{id}:90:cmux:old")),
        "the incident's chosen surface is the only cmux destination: {records:?}"
    );
    assert!(
        !records.contains_key(&format!("{id}:90:cmux:new")),
        "focus change must not add a second surface: {records:?}"
    );
    let requests: Vec<serde_json::Value> = fs::read_to_string(adapter.with_extension("requests"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let cmux_reqs: Vec<&str> = requests
        .iter()
        .filter_map(|r| r["destination"].as_str())
        .filter(|d| d.starts_with("cmux:"))
        .collect();
    assert!(
        !cmux_reqs.is_empty() && cmux_reqs.iter().all(|d| *d == "cmux:old"),
        "the incident keeps its first chosen surface and never fans out: {cmux_reqs:?}"
    );
}

#[test]
fn critical_incident_keeps_its_first_cmux_surface_after_focus_change() {
    let (_guard, state) = temp_state("critical-focus-change");
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let first = incident::observe(
        &state,
        &json!({"host":"focus-host","percent":90,"free_bytes":5,"surfaces":["cmux:A"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    let id = first["incident"].as_str().unwrap().to_owned();
    let second = incident::observe(
        &state,
        &json!({"host":"focus-host","percent":90,"free_bytes":4,"surfaces":["cmux:B"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert_eq!(second["incident"], id);
    let records = second["state"]["active"]["recipients"].as_object().unwrap();
    assert!(records.contains_key(&format!("{id}:90:cmux:A")));
    assert!(
        !records.contains_key(&format!("{id}:90:cmux:B")),
        "focus change must not add a second surface: {records:?}"
    );
}

#[test]
fn legacy_critical_incident_reuses_delivered_cmux_surface_before_selecting() {
    let (_guard, state) = temp_state("legacy-critical-pin");
    fs::create_dir_all(state.join("incidents")).unwrap();
    let legacy = json!({
        "schema_version": 1,
        "last_percent": 90.0,
        "last_stage": 90,
        "active": {
            "id": "legacy-id",
            "peak_stage": 90,
            "pools": ["host"],
            "recipients": {
                "legacy-id:90:cmux:PENDING": {"recipient":"cmux:PENDING","state":"pending","reason":"transport_failed"},
                "legacy-id:90:cmux:B": {"recipient":"cmux:B","state":"delivered","delivery_id":"old"},
                "legacy-id:90:text": {"recipient":"text","state":"delivered","delivery_id":"old"}
            }
        },
        "recovered": []
    });
    fs::write(
        state.join("incidents/legacy-host.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(
        &state,
        &json!({"host":"legacy-host","percent":90,"free_bytes":5,"surfaces":["cmux:C"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert_eq!(result["incident"], "legacy-id");
    let records = result["state"]["active"]["recipients"].as_object().unwrap();
    assert_eq!(result["state"]["active"]["critical_surface"], "cmux:B");
    assert!(
        !records.contains_key("legacy-id:90:cmux:C"),
        "new routed surface must not be added: {records:?}"
    );
    assert_eq!(
        records["legacy-id:90:cmux:PENDING"]["state"], "pending",
        "pending legacy surface must not be retried"
    );
}

#[test]
fn escalation_from_eighty_owner_cmux_reuses_that_surface_at_ninety() {
    let (_guard, state) = temp_state("escalate-cmux-pin");
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let at80 = incident::observe(
        &state,
        &json!({"host":"escalate-host","percent":80,"free_bytes":8,"owners":["cmux:WRITER"]}),
    )
    .unwrap();
    let id = at80["incident"].as_str().unwrap().to_owned();
    let at90 = incident::observe(
        &state,
        &json!({"host":"escalate-host","percent":90,"free_bytes":5,"owners":["cmux:WRITER"],"surfaces":["cmux:OTHER"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert_eq!(at90["incident"], id);
    assert_eq!(at90["state"]["active"]["critical_surface"], "cmux:WRITER");
    let records = at90["state"]["active"]["recipients"].as_object().unwrap();
    assert!(
        !records.contains_key(&format!("{id}:90:cmux:OTHER")),
        "90% must not add a second cmux surface: {records:?}"
    );
}

#[test]
fn eighty_percent_multiple_cmux_owners_deliver_to_one_surface_only() {
    let (_guard, state) = temp_state("eighty-single-cmux");
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(
        &state,
        &json!({"host":"eighty-single","percent":80,"free_bytes":8,"owners":["cmux:A","cmux:B","agent-plain"]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let delivered: Vec<_> = result["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .filter(|row| row["state"] == "delivered")
        .map(|row| row["recipient"].as_str().unwrap())
        .collect();
    assert_eq!(
        delivered.iter().filter(|r| r.starts_with("cmux:")).count(),
        1,
        "one cmux surface only: {delivered:?}"
    );
    assert!(delivered.contains(&"agent-plain"));
}

#[test]
fn escalation_notifies_pinned_surface_even_when_it_leaves_the_inventory() {
    let (_guard, state) = temp_state("escalate-pinned-absent");
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let at80 = incident::observe(
        &state,
        &json!({"host":"escalate-absent","percent":80,"free_bytes":8,"owners":["cmux:WRITER"]}),
    )
    .unwrap();
    let id = at80["incident"].as_str().unwrap().to_owned();
    let at90 = incident::observe(
        &state,
        &json!({"host":"escalate-absent","percent":90,"free_bytes":5,"surfaces":["cmux:OTHER"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert_eq!(at90["incident"], id);
    let records = at90["state"]["active"]["recipients"].as_object().unwrap();
    assert_eq!(
        records[&format!("{id}:90:cmux:WRITER")]["state"],
        "delivered",
        "pinned surface must receive the critical alert: {records:?}"
    );
    assert!(
        !records.contains_key(&format!("{id}:90:cmux:OTHER")),
        "a second cmux surface must not be added: {records:?}"
    );
}

#[test]
fn recovery_reaches_only_the_pinned_cmux_surface_for_legacy_fanout() {
    let (_guard, state) = temp_state("legacy-recovery-pin");
    fs::create_dir_all(state.join("incidents")).unwrap();
    let legacy = json!({
        "schema_version": 1,
        "last_percent": 90.0,
        "last_stage": 90,
        "active": {
            "id": "legacy-recover",
            "peak_stage": 90,
            "pools": ["host"],
            "recipients": {
                "legacy-recover:90:cmux:A": {"recipient":"cmux:A","state":"delivered","delivery_id":"a"},
                "legacy-recover:90:cmux:B": {"recipient":"cmux:B","state":"delivered","delivery_id":"b"},
                "legacy-recover:90:text": {"recipient":"text","state":"delivered","delivery_id":"t"}
            }
        },
        "recovered": []
    });
    fs::write(
        state.join("incidents/recover-host.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"recovered\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(
        &state,
        &json!({"host":"recover-host","percent":70,"free_bytes":900}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert!(result["incident"].is_null());
    let recovered: Vec<_> = result["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == "recovery")
        .flat_map(|a| a["deliveries"].as_array().cloned().unwrap_or_default())
        .map(|d| d["recipient"].as_str().unwrap().to_owned())
        .collect();
    assert!(recovered.contains(&"cmux:A".to_owned()));
    assert!(recovered.contains(&"text".to_owned()));
    assert!(
        !recovered.contains(&"cmux:B".to_owned()),
        "legacy fan-out must not recover to a second cmux surface: {recovered:?}"
    );
}

#[test]
fn legacy_recovery_pending_retry_keeps_only_one_cmux_surface() {
    let (_guard, state) = temp_state("legacy-recovery-pending");
    fs::create_dir_all(state.join("incidents")).unwrap();
    let legacy = json!({
        "schema_version": 1,
        "last_percent": 70.0,
        "last_stage": 70,
        "active": null,
        "recovered": [{
            "id": "legacy-pending-id",
            "at": "2026-12-28T00:00:00Z",
            "pending": [
                {"recipient":"cmux:B","severity":"recovery","reason":"transport_failed"},
                {"recipient":"cmux:A","severity":"recovery","reason":"transport_failed"},
                {"recipient":"text","severity":"recovery","reason":"transport_failed"}
            ]
        }]
    });
    fs::write(
        state.join("incidents/legacy-pending-host.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    let adapter = sender(
        &state,
        "#!/bin/sh\nread -r req\nprintf '%s\\n' \"$req\" >> \"$0.requests\"\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    incident::observe(
        &state,
        &json!({"host":"legacy-pending-host","percent":70,"free_bytes":900}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let requests: Vec<serde_json::Value> = fs::read_to_string(adapter.with_extension("requests"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let cmux: Vec<&str> = requests
        .iter()
        .filter_map(|r| r["destination"].as_str())
        .filter(|d| d.starts_with("cmux:"))
        .collect();
    // Legacy unpinned state keeps only the first recorded cmux recipient.
    assert_eq!(
        cmux,
        ["cmux:B"],
        "one cmux recovery retry only: {requests:?}"
    );
    assert!(requests.iter().any(|r| r["destination"] == "text"));
}

#[test]
fn direct_critical_deduplicates_same_cmux_in_owner_and_surface_inventory() {
    let (_guard, state) = temp_state("direct-dedupe");
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(
        &state,
        &json!({
            "host":"host-dedupe","percent":90,"free_bytes":9,
            "owners":["cmux:surface-a","agent-b"],
            "surfaces":["cmux:surface-a"]
        }),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let delivered: Vec<_> = result["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .filter(|row| row["state"] == "delivered")
        .map(|row| row["recipient"].as_str().unwrap())
        .collect();
    assert_eq!(
        delivered.iter().filter(|r| **r == "cmux:surface-a").count(),
        1,
        "duplicate cmux id across inventories must deliver once: {delivered:?}"
    );
}

#[test]
fn critical_route_uses_cmux_owner_when_no_disk_terminal_exists() {
    let (_guard, state) = temp_state("owner-fallback-cmux");
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(
        &state,
        &json!({"host":"owner-fallback","percent":90,"free_bytes":5,"owners":["cmux:OWNER-ONLY"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let id = result["incident"].as_str().unwrap();
    assert_eq!(
        result["state"]["active"]["recipients"][&format!("{id}:90:cmux:OWNER-ONLY")]["state"],
        "delivered"
    );
}

#[test]
fn critical_surface_is_persisted_before_dispatch() {
    let (_guard, state) = temp_state("pin-before-dispatch");
    let state_file = state.join("incidents/pin-host.json");
    let capture = state.join("saw-pin.txt");
    let adapter = sender(
        &state,
        &format!(
            "#!/bin/sh\ncat >/dev/null\nif grep -q critical_surface '{}'; then echo yes >> '{}'; else echo no >> '{}'; fi\nprintf '{{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}}\n'",
            state_file.display(),
            capture.display(),
            capture.display()
        ),
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    incident::observe(
        &state,
        &json!({"host":"pin-host","percent":90,"free_bytes":5,"surfaces":["cmux:A"],"constraints":[{"path":"/disk/a","percent":90}]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let lines: Vec<String> = fs::read_to_string(&capture)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert!(!lines.is_empty());
    assert!(
        lines.iter().all(|line| line == "yes"),
        "pin must exist before every dispatch: {lines:?}"
    );
}

#[test]
fn direct_critical_jump_notifies_owners_surfaces_and_text_once_per_destination() {
    let (_guard, state) = temp_state("direct-critical");
    let adapter = sender(
        &state,
        "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n",
    );
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let result = incident::observe(
        &state,
        &json!({
            "host":"host-direct","percent":90,"free_bytes":9,
            "owners":["cmux:owner-other","agent-b"],
            "surfaces":["cmux:surface-a","cmux:surface-c"]
        }),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let recipients: std::collections::BTreeSet<_> = result["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .filter(|row| row["state"] == "delivered")
        .map(|row| row["recipient"].as_str().unwrap().to_owned())
        .collect();
    // One cmux destination only at critical stage, plus non-cmux owners and text.
    assert_eq!(
        recipients,
        ["agent-b", "cmux:surface-a", "text"]
            .map(String::from)
            .into()
    );
    assert_eq!(
        result["state"]["active"]["recipients"]
            .as_object()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn newly_affected_owner_is_added_to_an_existing_incident() {
    let (_guard, state) = temp_state("new-owner");
    let adapter = sender(&state, "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"fixture\"}'\n");
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let first = incident::observe(
        &state,
        &json!({"host":"owner-add","percent":80,"free_bytes":5,"owners":["agent-a"]}),
    )
    .unwrap();
    let id = first["incident"].as_str().unwrap();
    let second = incident::observe(
        &state,
        &json!({"host":"owner-add","percent":80,"free_bytes":4,"owners":["agent-a","agent-b"]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert_eq!(second["incident"], id);
    assert!(second["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .any(|row| row["recipient"] == "agent-b"));
}

#[test]
fn missing_owner_and_surface_inventories_stay_visible_at_critical_stage() {
    let (_guard, state) = temp_state("critical-inventory");
    let result = incident::observe(
        &state,
        &json!({"host":"no-routes","percent":90,"free_bytes":2,"muted":["text"]}),
    )
    .unwrap();
    let pending: std::collections::BTreeSet<_> = result["pending"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["recipient"].as_str().map(str::to_owned))
        .collect();
    assert!(pending.contains("inventory:owners"));
    assert!(pending.contains("inventory:surfaces"));
}

#[test]
fn ambiguous_alert_is_retried_with_the_same_reconciliation_key() {
    let (_guard, state) = temp_state("alert-retry");
    let adapter = sender(&state, "#!/bin/sh\nread -r request\nprintf '%s\\n' \"$request\" >> \"$0.requests\"\ncount=$(wc -l < \"$0.requests\")\nif [ \"$count\" -eq 2 ]; then echo '{\"status\":\"pending\",\"reason\":\"ambiguous\"}'; else echo '{\"status\":\"delivered\",\"delivery_id\":\"fixture-reconciled\"}'; fi\n");
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let sample = json!({"host":"retry-host","percent":90,"free_bytes":3,"owners":["agent-a"]});
    let first = incident::observe(&state, &sample).unwrap();
    let key = first["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .find(|row| row["recipient"] == "agent-a")
        .unwrap();
    assert_eq!(key["reason"], "ambiguous");
    let second = incident::observe(&state, &sample).unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let row = second["state"]["active"]["recipients"]
        .as_object()
        .unwrap()
        .values()
        .find(|row| row["recipient"] == "agent-a")
        .unwrap();
    assert_eq!(row["state"], "delivered");
    let requests: Vec<serde_json::Value> = fs::read_to_string(adapter.with_extension("requests"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests[0]["destination"], "text");
    assert_eq!(requests.len(), 3); // owner retried; missing inventory never dispatches
    assert!(requests
        .iter()
        .all(|request| request["operation"] == "deliver_or_reconcile"));
    let owner_keys: Vec<_> = requests
        .iter()
        .filter(|request| request["destination"] == "agent-a")
        .map(|request| request["idempotency_key"].clone())
        .collect();
    assert_eq!(owner_keys.len(), 2);
    assert_eq!(owner_keys[0], owner_keys[1]);
}

#[test]
fn failed_eighty_percent_owner_alert_retries_without_growth_data() {
    let (_guard, state) = temp_state("retry-80-no-growth");
    let adapter = sender(&state, "#!/bin/sh\nread -r request\nprintf '%s\\n' \"$request\" >> \"$0.requests\"\ncount=$(wc -l < \"$0.requests\")\nif [ \"$count\" -eq 1 ]; then echo '{\"status\":\"pending\",\"reason\":\"transport_failed\"}'; else echo '{\"status\":\"delivered\",\"delivery_id\":\"retried-80\"}'; fi\n");
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let first = incident::observe(&state, &json!({"host":"retry-80","percent":80,"free_bytes":8,"owners":["agent-a"],"growth":"8 MiB"})).unwrap();
    assert!(first["pending"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["recipient"] == "agent-a"));
    let second = incident::observe(
        &state,
        &json!({"host":"retry-80","percent":80,"free_bytes":7,"owners":[]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let id = second["incident"].as_str().unwrap();
    assert_eq!(
        second["state"]["active"]["recipients"][&format!("{id}:80:agent-a")]["state"],
        "delivered"
    );
    let requests: Vec<serde_json::Value> = fs::read_to_string(adapter.with_extension("requests"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(requests[1]["message"]
        .as_str()
        .unwrap()
        .contains("Growth: unknown."));
}

#[test]
fn pending_cmux_owner_still_retries_at_eighty_percent_without_growth() {
    let (_guard, state) = temp_state("retry-80-cmux-owner");
    let adapter = sender(&state, "#!/bin/sh\nread -r request\nprintf '%s\\n' \"$request\" >> \"$0.requests\"\ncount=$(wc -l < \"$0.requests\")\nif [ \"$count\" -eq 1 ]; then echo '{\"status\":\"pending\",\"reason\":\"transport_failed\"}'; else echo '{\"status\":\"delivered\",\"delivery_id\":\"retried-cmux\"}'; fi\n");
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let first = incident::observe(
        &state,
        &json!({"host":"retry-cmux","percent":80,"free_bytes":8,"owners":["cmux:surface-z"]}),
    )
    .unwrap();
    assert!(first["pending"]
        .as_array()
        .unwrap()
        .iter()
        .any(|row| row["recipient"] == "cmux:surface-z"));
    let second = incident::observe(
        &state,
        &json!({"host":"retry-cmux","percent":80,"free_bytes":7,"owners":[]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    let id = second["incident"].as_str().unwrap();
    assert_eq!(
        second["state"]["active"]["recipients"][&format!("{id}:80:cmux:surface-z")]["state"],
        "delivered"
    );
}

#[test]
fn pressure_subsiding_does_not_downgrade_an_owner_already_reached_at_ninety() {
    let (_guard, state) = temp_state("no-downgrade");
    let adapter = sender(&state, "#!/bin/sh\ncat >/dev/null\nprintf '{\"status\":\"delivered\",\"delivery_id\":\"reached\"}'\n");
    std::env::set_var("DISKM_INCIDENT_SENDER", &adapter);
    let critical = incident::observe(
        &state,
        &json!({"host":"no-downgrade","percent":90,"free_bytes":4,"owners":["agent-a"]}),
    )
    .unwrap();
    let id = critical["incident"].as_str().unwrap();
    let eased = incident::observe(
        &state,
        &json!({"host":"no-downgrade","percent":85,"free_bytes":8,"owners":["agent-a"]}),
    )
    .unwrap();
    std::env::remove_var("DISKM_INCIDENT_SENDER");
    assert_eq!(eased["incident"], id);
    let records = eased["state"]["active"]["recipients"].as_object().unwrap();
    assert_eq!(records[&format!("{id}:90:agent-a")]["state"], "delivered");
    assert!(!records.contains_key(&format!("{id}:80:agent-a")));
}

#[test]
fn local_text_adapter_only_runs_at_critical_pressure_and_reconciles_once() {
    use std::os::unix::fs::PermissionsExt;
    let (_guard, state) = temp_state("local-text");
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
