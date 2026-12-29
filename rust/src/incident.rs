//! Durable per-host pressure incident state and notification deduplication.
//!
//! `DISKM_INCIDENT_SENDER` selects a JSON-lines subprocess adapter. It receives
//! one request on stdin and returns an acknowledgement on stdout; no shell is
//! involved. Missing routing inventories remain visible as pending records.

use crate::scratch_file_transaction::run_capture;
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_STATE: u64 = 1 << 20;

/// Update the host incident, return delivery outcomes and collection trigger.
/// `sample` accepts percent/free_bytes and optional constraints, owners,
/// surfaces, growth, largest_writers and adapter readiness/results.
pub fn observe(state: &Path, sample: &Value) -> io::Result<Value> {
    let host = safe_id(sample["host"].as_str().unwrap_or("unknown-host"))?;
    let path = state.join("incidents").join(format!("{host}.json"));
    fs::create_dir_all(path.parent().unwrap())?;
    let lock_path = path.with_extension("lock");
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&lock_path)?;
    if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    observe_locked(&path, &host, sample)
}

/// Send one durable, host-local delivery drill through the enrolled text route.
/// A claimed attempt is never repeated, including after ambiguous failure.
pub fn drill() -> io::Result<Value> {
    let state = crate::job_receipt::state_dir(None)?;
    let host = std::process::Command::new("hostname").output()?;
    if !host.status.success() {
        return Err(io::Error::other("hostname unavailable"));
    }
    let host = safe_id(String::from_utf8_lossy(&host.stdout).trim())?;
    let sender = state.join("text-sender");
    let muted = std::env::var_os("HOME")
        .is_some_and(|home| Path::new(&home).join(".disk-usage-alert.silenced").exists());
    drill_with(&state, &host, &sender, muted)
}

fn drill_with(state: &Path, host: &str, sender: &Path, muted: bool) -> io::Result<Value> {
    let id = format!("diskm-drill-20261228-{host}");
    fs::create_dir_all(state)?;
    let path = state.join(format!("{id}.json"));
    let _lock = crate::evidence_holds::UpdateLock::try_named(state, &format!("{id}.lock"))?
        .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "drill already running"))?;
    if let Some(previous) = crate::job_receipt::read_json_if_exists::<Value>(&path, MAX_STATE)? {
        return Ok(previous);
    }
    let claimed = json!({"incident":id,"recipient":"text","severity":"90","state":"pending","reason":"attempt_claimed"});
    crate::preview::write_checkpoint(&path, &claimed)?;
    let mut result = deliver(
        &json!({"drill":true,"muted":if muted {vec!["text"]}else{vec![]}}),
        host,
        &id,
        "90",
        "text",
        sender,
    )?;
    result["incident"] = json!(id);
    result["severity"] = json!("90");
    crate::preview::write_checkpoint(&path, &result)?;
    Ok(result)
}

fn observe_locked(path: &Path, host: &str, sample: &Value) -> io::Result<Value> {
    let mut saved = read_state(path)?;
    // Host-local text transport must never intercept cmux deliveries.
    let text_sender = path
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("text-sender");
    let delivery = |sample: &Value, host: &str, id: &str, severity: &str, recipient: &str| {
        deliver(sample, host, id, severity, recipient, &text_sender)
    };
    let percent = sample["percent"]
        .as_f64()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "sample.percent is required"))?;
    if !(0.0..=100.0).contains(&percent) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid pressure percent",
        ));
    }
    let previous = saved["last_percent"].as_f64().unwrap_or(percent);
    let high_water = saved["last_stage"].as_u64().unwrap_or(0);
    let stage = if percent >= 90.0 {
        90
    } else if percent >= 80.0 {
        80
    } else if percent >= 70.0 {
        70
    } else {
        0
    };
    let collect = (stage >= 70 && stage > high_water)
        || (percent < 75.0
            && saved["active"].is_object()
            && pools_recovered(&saved["active"], sample));
    let mut actions = Vec::new();
    if previous < 70.0 && percent >= 70.0 {
        actions.push(json!({"kind":"sweep"}));
    }
    let mut active = saved["active"].as_object().cloned();
    let mut pending = Vec::new();
    let mut incident_id = active
        .as_ref()
        .and_then(|a| a.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    if let Some(recovered) = saved["recovered"].as_array_mut() {
        for incident in recovered.iter_mut() {
            if percent >= 75.0 || sample["incomplete"] == true {
                continue;
            }
            let id = incident["id"].as_str().unwrap_or_default().to_owned();
            let old_pending = incident["pending"].as_array().cloned().unwrap_or_default();
            // Recovery retries keep the one-cmux rule: only the pinned surface
            // (or the first recorded cmux recipient for legacy state) remains.
            let legacy_cmux = incident
                .get("critical_surface")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    // Pre-legacy recovery retry state: keep only the first
                    // recorded cmux recipient and drop any extra fan-out rows.
                    old_pending
                        .iter()
                        .filter_map(|item| item["recipient"].as_str())
                        .find(|recipient| recipient.starts_with("cmux:"))
                        .map(str::to_owned)
                });
            let mut still_pending = Vec::new();
            for item in old_pending {
                let Some(recipient) = item["recipient"].as_str() else {
                    continue;
                };
                if recipient.starts_with("cmux:") && legacy_cmux.as_deref() != Some(recipient) {
                    continue;
                }
                let row = delivery(sample, host, &id, "recovery", recipient)?;
                if row["state"] == "pending" {
                    still_pending.push(
                        json!({"recipient":recipient,"severity":"recovery","reason":row["reason"]}),
                    );
                    pending.push(
                        json!({"recipient":recipient,"severity":"recovery","reason":row["reason"]}),
                    );
                }
            }
            incident["pending"] = json!(still_pending);
        }
        recovered.retain(|v| v["pending"].as_array().is_some_and(|p| !p.is_empty()));
    }

    if percent >= 80.0 && active.is_none() && !incident_pools(sample).is_empty() {
        let id = format!("{}-{}", now_id(), host);
        let mut incident = Map::new();
        incident.insert("id".into(), json!(id));
        incident.insert("peak_stage".into(), json!(stage));
        incident.insert("started_at".into(), json!(timestamp()));
        incident.insert("pools".into(), json!(incident_pools(sample)));
        incident.insert("recipients".into(), json!({}));
        active = Some(incident);
        // Persist the idempotency key before the first transport call.
        saved["active"] = json!(active);
        crate::preview::write_checkpoint(path, &saved)?;
        incident_id = Some(id);
    }
    if let Some(ref mut incident) = active {
        let id = incident
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let old_peak = incident
            .get("peak_stage")
            .and_then(Value::as_u64)
            .unwrap_or(80);
        incident.insert("peak_stage".into(), json!(old_peak.max(stage)));
        let pool_list = incident
            .get_mut("pools")
            .and_then(Value::as_array_mut)
            .unwrap();
        for pool in incident_pools(sample) {
            if !pool_list.contains(&json!(pool)) {
                pool_list.push(json!(pool));
            }
        }
        if stage >= 80 {
            let severity = if stage >= 90 { "90" } else { "80" };
            let inventories: &[&str] = if stage >= 90 {
                &["owners", "surfaces"]
            } else {
                &["owners"]
            };
            // One cmux destination per incident. Keep the first chosen cmux
            // surface for the whole incident, including 80 -> 90 escalation,
            // so a focus or inventory change can never add a second surface.
            let incident_cmux = {
                let chosen = incident
                    .get("critical_surface")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        // Prefer an already-delivered cmux destination (an
                        // earlier 80% owner alert or a legacy 90% row) over a
                        // pending one.
                        let existing: Vec<(&String, &Value)> = incident
                            .get("recipients")
                            .and_then(Value::as_object)
                            .into_iter()
                            .flat_map(|m| m.iter())
                            .filter(|(_, row)| {
                                row["recipient"]
                                    .as_str()
                                    .is_some_and(|r| r.starts_with("cmux:"))
                            })
                            .collect();
                        existing
                            .iter()
                            .find(|(_, row)| row["state"] == "delivered")
                            .or_else(|| existing.first())
                            .and_then(|(_, row)| row["recipient"].as_str().map(str::to_owned))
                    })
                    .or_else(|| {
                        if stage >= 90 {
                            recipients(sample, "surfaces")
                                .into_iter()
                                .find(|recipient| recipient.starts_with("cmux:"))
                        } else {
                            None
                        }
                    })
                    .or_else(|| {
                        recipients(sample, "owners")
                            .into_iter()
                            .find(|recipient| recipient.starts_with("cmux:"))
                    });
                if let Some(chosen) = &chosen {
                    if incident.get("critical_surface").and_then(Value::as_str) != Some(chosen) {
                        incident.insert("critical_surface".into(), json!(chosen));
                        // Persist the pin before any dispatch so an interrupted
                        // delivery cannot select a different surface later.
                        let snapshot = Value::Object(incident.clone());
                        saved["active"] = snapshot;
                        crate::preview::write_checkpoint(path, &saved)?;
                    }
                }
                chosen
            };
            let records = incident
                .get_mut("recipients")
                .and_then(Value::as_object_mut)
                .unwrap();
            for inventory in inventories {
                let recipient = format!("inventory:{inventory}");
                if recipients(sample, inventory).is_empty() {
                    let key = format!("{id}:{severity}:{recipient}");
                    let row = json!({"recipient":recipient,"state":"pending","reason":"inventory_missing"});
                    records.insert(key, row);
                    pending.push(json!({"recipient":recipient,"severity":severity,"reason":"inventory_missing"}));
                } else {
                    for row in records
                        .values_mut()
                        .filter(|row| row["recipient"] == recipient && row["state"] == "pending")
                    {
                        row["state"] = json!("resolved");
                        row["reason"] = json!("inventory_available");
                    }
                }
            }
            let mut targets = Vec::new();
            let mut seen = std::collections::BTreeSet::new();
            if stage >= 90 {
                targets.push("text".to_owned());
                seen.insert("text".to_owned());
            }
            for inventory in inventories {
                for recipient in recipients(sample, inventory) {
                    // One cmux destination per incident at every stage. Writer
                    // owner inventories can carry many cmux surfaces; their
                    // non-cmux owners stay reachable.
                    if recipient.starts_with("cmux:")
                        && incident_cmux.as_deref() != Some(recipient.as_str())
                    {
                        continue;
                    }
                    if seen.insert(recipient.clone()) {
                        targets.push(recipient);
                    }
                }
            }
            // Escalation: the pinned cmux destination still gets the critical
            // alert even when it has left the current inventory.
            if severity == "90" {
                if let Some(chosen) = &incident_cmux {
                    if seen.insert(chosen.clone()) {
                        targets.push(chosen.clone());
                    }
                }
            }
            // Growth can stop before the next retry. Keep the original destination.
            // Replay a pending cmux destination only when it is the pinned one;
            // the incident never widens to another surface.
            for (key, row) in records.iter() {
                if row["state"] != "pending" || !key.starts_with(&format!("{id}:{severity}:")) {
                    continue;
                }
                if let Some(recipient) = row["recipient"].as_str() {
                    let blocked_cmux = recipient.starts_with("cmux:")
                        && incident_cmux.as_deref() != Some(recipient);
                    if !recipient.starts_with("inventory:")
                        && !blocked_cmux
                        && seen.insert(recipient.to_owned())
                    {
                        targets.push(recipient.to_owned());
                    }
                }
            }
            for recipient in targets {
                let key = format!("{id}:{severity}:{recipient}");
                if severity == "80"
                    && records
                        .get(&format!("{id}:90:{recipient}"))
                        .is_some_and(|old| old["state"] == "delivered")
                {
                    continue;
                }
                if let Some(old) = records.get(&key) {
                    if old["state"] != "pending" {
                        continue;
                    }
                }
                let row = delivery(sample, host, &id, severity, &recipient)?;
                if row["state"] == "pending" {
                    pending.push(json!({"key":key,"recipient":recipient,"severity":severity,"reason":row["reason"]}));
                }
                records.insert(key, row);
            }
        }
        incident_id = Some(id.clone());
        if percent < 75.0 && pools_recovered(&Value::Object(incident.clone()), sample) {
            // One cmux destination per incident: recovery reaches the pinned
            // cmux surface only. An unpinned legacy incident falls back to the
            // first delivered cmux row it already has. Non-cmux recipients
            // keep the existing path.
            let pinned_cmux = incident
                .get("critical_surface")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    incident
                        .get("recipients")
                        .and_then(Value::as_object)
                        .into_iter()
                        .flat_map(|m| m.values())
                        .filter(|r| r["state"] == "delivered")
                        .filter_map(|r| r["recipient"].as_str())
                        .find(|recipient| recipient.starts_with("cmux:"))
                        .map(str::to_owned)
                });
            let reached: std::collections::BTreeSet<String> = incident
                .get("recipients")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|m| m.values())
                .filter(|r| r["state"] == "delivered")
                .filter_map(|r| r["recipient"].as_str().map(str::to_owned))
                .filter(|recipient| {
                    !recipient.starts_with("cmux:")
                        || pinned_cmux.as_deref() == Some(recipient.as_str())
                })
                .collect();
            let mut recovery = Vec::new();
            let mut recovery_pending = Vec::new();
            for recipient in reached {
                let row = delivery(sample, host, &id, "recovery", &recipient)?;
                if row["state"] == "pending" {
                    let item =
                        json!({"recipient":recipient,"severity":"recovery","reason":row["reason"]});
                    recovery_pending.push(item.clone());
                    pending.push(item);
                }
                recovery.push(row);
            }
            actions.push(json!({"kind":"recovery","incident":id,"deliveries":recovery}));
            if !recovery_pending.is_empty() {
                if let Some(records) = saved["recovered"].as_array_mut() {
                    let mut entry = json!({"id":id,"at":timestamp(),"pending":recovery_pending});
                    if let Some(chosen) = &pinned_cmux {
                        entry["critical_surface"] = json!(chosen);
                    }
                    records.push(entry);
                }
            }
            // Never deliver an expired warning after recovery. Preserve
            // failed alerts for the operator independently of confirmations.
            saved["last_closed"] =
                json!({"id":id,"recipients":incident["recipients"],"closed_at":timestamp()});
            if let Some(chosen) = &pinned_cmux {
                saved["last_closed"]["critical_surface"] = json!(chosen);
            }
            active = None;
            incident_id = None;
        }
    }
    if stage >= 70 && stage > high_water {
        actions.push(json!({"kind":"collect","stage":stage}));
    }
    if !pending.is_empty() {
        actions.push(json!({"kind":"delivery_pending","items":pending}));
    }
    saved["last_percent"] = json!(percent);
    saved["last_stage"] = json!(stage);
    saved["active"] = active.map_or(Value::Null, Value::Object);
    saved["updated_at"] = json!(timestamp());
    crate::preview::write_checkpoint(path, &saved)?;
    Ok(
        json!({"host":host,"incident":incident_id,"percent":percent,"free_bytes":sample["free_bytes"],"collect":collect,"actions":actions,"pending":pending,"state":saved}),
    )
}

fn deliver(
    sample: &Value,
    host: &str,
    incident: &str,
    severity: &str,
    recipient: &str,
    text_sender: &Path,
) -> io::Result<Value> {
    let muted = sample["muted"]
        .as_array()
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(recipient)));
    if muted {
        return Ok(json!({"recipient":recipient,"state":"pending","reason":"muted_by_user"}));
    }
    let Some(exe) = std::env::var_os("DISKM_INCIDENT_SENDER")
        .filter(|_| sample["drill"] != true)
        .or_else(|| {
            (recipient == "text" && text_sender.is_file())
                .then(|| text_sender.as_os_str().to_owned())
        })
    else {
        if let Some(surface) = recipient.strip_prefix("cmux:") {
            return Ok(
                notify_surface(sample, host, incident, severity, surface).unwrap_or_else(
                    || json!({"recipient":recipient,"state":"pending","reason":"cmux_unconfirmed"}),
                ),
            );
        }
        return Ok(json!({"recipient":recipient,"state":"pending","reason":"sender_unavailable"}));
    };
    let request = json!({"operation":"deliver_or_reconcile","idempotency_key":format!("{incident}:{severity}:{recipient}"),"host":host,"incident":incident,"severity":severity,"destination":recipient,"message":message(sample, host, severity),"cmux_requirements":{"two_samples_lines":1500,"sample_gap_seconds":[20,30],"never_queue_busy_codex":true}});
    let result = run_capture(
        &mut Command::new(exe),
        Some(format!("{request}\n")),
        crate::time_windows::INCIDENT_SENDER_TIMEOUT,
    );
    let ack: Value = match result {
        Ok((status, bytes, _)) if status.success() && bytes.len() <= 65536 => {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        }
        _ => return Ok(json!({"recipient":recipient,"state":"pending","reason":"sender_failed"})),
    };
    if ack["status"] == "delivered"
        && ack["delivery_id"]
            .as_str()
            .is_some_and(|id| !id.trim().is_empty())
    {
        Ok(
            json!({"recipient":recipient,"state":"delivered","delivery_id":ack["delivery_id"],"picked_up":ack["picked_up"],"owner_report":ack["owner_report"]}),
        )
    } else {
        Ok(
            json!({"recipient":recipient,"state":"pending","reason":ack["reason"].as_str().unwrap_or("unconfirmed_delivery")}),
        )
    }
}

fn message(sample: &Value, host: &str, severity: &str) -> String {
    if sample["drill"] == true {
        return format!("Disk Magician delivery drill ({host}). Test only. No disk emergency.");
    }
    if severity == "recovery" {
        return format!("{host} disk capacity recovered. {} bytes free. Check outstanding pause records before reporting resumed jobs.",sample["free_bytes"]);
    }
    format!("CLEAN DISK NOW on {host}: run `diskm scratch-sweep --expired` to preview and `diskm scratch-sweep --expired --clean` (or `/diskm`) to reclaim disposable builds and cached outputs. {severity}% pressure, {} bytes free. Release unused leases, preserve work on GitHub and evidence in private GCS, then report bytes and blockers. Growth: {}. Largest writers: {}. Open-file growth (observed): {}.", sample["free_bytes"].as_u64().map_or_else(|| "unknown".into(), |n| n.to_string()), growth(sample), sample["largest_writers"], sample["unmanaged"]["writers"].as_array().map(|v| json!(v.iter().take(3).collect::<Vec<_>>())).unwrap_or(Value::Null))
}
fn growth(sample: &Value) -> String {
    sample["growth"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            sample["growth_bytes"]
                .as_i64()
                .map_or_else(|| "unknown".into(), |n| format!("{n} bytes"))
        })
}
fn recipients(sample: &Value, key: &str) -> Vec<String> {
    sample[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|x| safe_id(x).ok())
        .collect()
}
fn incident_pools(sample: &Value) -> Vec<String> {
    let pools: Vec<String> = sample["constraints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| {
            p["percent"]
                .as_f64()
                .or_else(|| p["percent"].as_u64().map(|x| x as f64))
                .is_some_and(|n| n >= 80.0)
        })
        .filter_map(|p| p["path"].as_str())
        .filter_map(|p| safe_id(p).ok())
        .collect();
    if pools.is_empty() && sample["constraints"].is_null() {
        vec!["host".into()]
    } else {
        pools
    }
}
fn pools_recovered(incident: &Value, sample: &Value) -> bool {
    let Some(pools) = incident["pools"].as_array() else {
        return false;
    };
    if pools.is_empty() || sample["incomplete"] == true {
        return false;
    }
    let Some(constraints) = sample["constraints"].as_array() else {
        return pools.len() == 1 && pools[0] == "host";
    };
    pools.iter().all(|pool| {
        if pool == "host" {
            return false;
        }
        constraints.iter().any(|row| {
            row["path"]
                .as_str()
                .and_then(|p| safe_id(p).ok())
                .as_deref()
                == pool.as_str()
                && row["percent"]
                    .as_f64()
                    .or_else(|| row["percent"].as_u64().map(|x| x as f64))
                    .is_some_and(|n| n < 75.0)
        })
    })
}
fn safe_id(s: &str) -> io::Result<String> {
    if s.is_empty() || s.len() > 200 || s.bytes().any(|b| b == 0 || b.is_ascii_control()) {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid incident identifier",
        ))
    } else {
        Ok(s.replace(['/', '\\'], "_"))
    }
}
fn now_id() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_string()
}
fn timestamp() -> String {
    crate::job_receipt::timestamp(SystemTime::now()).unwrap_or_else(|_| "unknown".into())
}
fn read_state(path: &Path) -> io::Result<Value> {
    Ok(crate::job_receipt::read_json_if_exists(path, MAX_STATE)?
        .unwrap_or_else(|| json!({"schema_version":1,"active":null,"recovered":[]})))
}

// Use cmux's notification inbox. Never inject text or keystrokes into a terminal.
fn cmux(args: &[&str]) -> Option<Value> {
    let tool = std::path::PathBuf::from(std::env::var_os("HOME")?).join(".local/bin/cmux");
    let (status, bytes, _) = run_capture(
        Command::new(tool)
            .args(args)
            .args(["--json", "--id-format", "both"]),
        None,
        crate::time_windows::CMUX_PROBE_TIMEOUT,
    )
    .ok()?;
    status
        .success()
        .then(|| serde_json::from_slice(&bytes).ok())
        .flatten()
}

pub fn routes(sample: &mut Value) {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return;
    };
    if home.join(".disk-usage-alert.silenced").exists() {
        sample["muted"] = json!(["text"]);
    }
    if sample["percent"].as_f64().unwrap_or_default() < 90.0 {
        return;
    }
    if let Some(tree) = cmux(&["tree", "--all"]) {
        // One target only: the disk workspace's focused terminal, then its
        // selected terminal, then its first terminal. Search every pane
        // before falling back; never fan out to all terminal surfaces.
        let terminals: Vec<&Value> = tree["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|window| window["workspaces"].as_array().into_iter().flatten())
            .filter(|workspace| workspace["title"].as_str() == Some("disk"))
            .flat_map(|workspace| workspace["panes"].as_array().into_iter().flatten())
            .flat_map(|pane| pane["surfaces"].as_array().into_iter().flatten())
            .filter(|surface| surface["type"] == "terminal")
            .collect();
        let chosen = terminals
            .iter()
            .find(|surface| surface["focused"] == true)
            .or_else(|| terminals.iter().find(|surface| surface["selected"] == true))
            .or_else(|| terminals.first());
        if let Some(target) = chosen.and_then(|surface| surface["id"].as_str()) {
            sample["surfaces"] = json!([format!("cmux:{target}")]);
        }
    }
}

fn notify_surface(
    sample: &Value,
    host: &str,
    incident: &str,
    severity: &str,
    surface: &str,
) -> Option<Value> {
    let key = format!("diskm {incident} {severity}");
    let lookup = || {
        let entries = cmux(&["list-notifications"])?;
        let row = entries
            .as_array()?
            .iter()
            .find(|r| r["surface_id"] == surface && r["subtitle"] == key)?;
        Some(
            json!({"recipient":format!("cmux:{surface}"),"state":"delivered","delivery_id":row["id"].as_str()?,"picked_up":null}),
        )
    };
    if let Some(row) = lookup() {
        return Some(row);
    }
    let body = message(sample, host, severity);
    cmux(&[
        "notify",
        "--surface",
        surface,
        "--desktop",
        "false",
        "--title",
        "Disk Magician",
        "--subtitle",
        &key,
        "--body",
        &body,
    ])?;
    lookup()
}
