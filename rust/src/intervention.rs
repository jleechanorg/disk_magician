//! Pressure control belongs to the supervisor that created the child group.
//! The scheduler nominates a run, never an arbitrary numeric process ID.
use crate::{job_receipt, preview, run_admission};
use serde_json::{json, Value};
use std::{collections::BTreeMap, io, path::Path, time::SystemTime};

fn epoch() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs())
}

fn wake_needed(old: f64, new: f64) -> bool {
    [70., 80., 90.]
        .iter()
        .any(|&stage| old < stage && new >= stage)
        || (old >= 75. && new < 75.)
}

// Wake the installed service, which owns the cleanup configuration, credentials
// and single-instance lifecycle. Never run a sweep in a producer's environment.
fn wake_service() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let mut cmd = std::process::Command::new("/usr/bin/systemctl");
    #[cfg(target_os = "linux")]
    cmd.args([
        "--user",
        "start",
        "--no-block",
        "diskm-scratch-reclaim.service",
    ]);
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("/bin/launchctl");
    #[cfg(target_os = "macos")]
    cmd.args([
        "kickstart",
        &format!(
            "gui/{}/com.jleechanorg.disk-magician-scratch-pressure",
            unsafe { libc::geteuid() }
        ),
    ]);
    let (status, _, _) = crate::scratch_file_transaction::run_capture(
        &mut cmd,
        None,
        crate::time_windows::CMUX_PROBE_TIMEOUT,
    )?;
    if !status.success() {
        return Err(io::Error::other("pressure service unavailable"));
    }
    Ok(())
}

pub(crate) fn watch() -> io::Result<()> {
    watch_once(
        &job_receipt::state_dir(None)?,
        epoch()?,
        crate::pressure::sample,
        wake_service,
    )
}

fn watch_once(
    state: &Path,
    now: u64,
    sample: impl FnOnce() -> io::Result<Value>,
    wake: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let Some(_lock) = crate::evidence_holds::UpdateLock::try_named(state, "writer-watch.lock")?
    else {
        return Ok(());
    };
    let path = state.join("writer-watch.json");
    let last: Value = job_receipt::read_json_if_exists(&path, 1 << 20)?.unwrap_or(Value::Null);
    let interval = crate::time_windows::WRITER_SAMPLE_INTERVAL.as_secs();
    if last["at"]
        .as_u64()
        .is_some_and(|at| at <= now && now - at < interval)
    {
        return Ok(());
    }
    let current = sample()?;
    let previous: Value =
        job_receipt::read_json_if_exists(&state.join("pressure-observation.json"), 1 << 20)?
            .unwrap_or(Value::Null);
    let old = if previous["at"].as_u64() > last["at"].as_u64() {
        &previous
    } else {
        &last
    };
    let pools = &current["constraints"];
    let crossing = pools.as_array().is_some_and(|rows| {
        rows.iter().any(|p| {
            let prior = old["pools"]
                .as_array()
                .and_then(|a| a.iter().find(|q| same_pool(p, q)))
                .and_then(|q| q["percent"].as_f64())
                .unwrap_or(0.);
            let pct = p["percent"].as_f64().unwrap_or(0.);
            wake_needed(prior, pct) && (pct > prior || current["incomplete"] == false)
        })
    });
    if crossing {
        wake()?;
    }
    preview::write_checkpoint(&path, &json!({"at":now,"pools":pools}))
}

fn rank(previous: &Value, current: &BTreeMap<String, u64>, growth: u64) -> Vec<(u64, String)> {
    let mut rows: Vec<_> = current
        .iter()
        .filter_map(|(id, size)| {
            let delta = size.saturating_sub(previous[id].as_u64()?);
            (delta > 0).then(|| (delta, id.clone()))
        })
        .collect();
    let residual = rows
        .iter()
        .fold(growth, |left, (size, _)| left.saturating_sub(*size));
    if residual > 0 {
        rows.push((residual, String::new()));
    }
    rows.sort_unstable_by(|a, b| b.cmp(a));
    rows
}

// A full backing store alone cannot implicate Scratch. Require concurrent
// Scratch growth and, for loop mounts, growth of the verified image itself.
fn pressure_target<'a>(pools: &'a [Value], old: &Value) -> Option<&'a Value> {
    let scratch = pools.iter().find(|p| p["scratch"] == true)?;
    let delta = growth_on(scratch, old)?;
    if delta == 0 {
        return None;
    }
    // Use the same byte floor for nomination and the live pre-signal check.
    let critical = |p: &Value| {
        p["percent"].as_f64().is_some_and(|v| v >= 90.)
            && p["free_bytes"]
                .as_u64()
                .is_some_and(|free| free < crate::run_admission::SAFETY_RESERVE)
    };
    if critical(scratch) {
        return Some(scratch);
    }
    pools.iter().find(|p| {
        if !critical(p) {
            return false;
        }
        let Some(growth) = growth_on(p, old).filter(|n| *n > 0) else {
            return false;
        };
        let attributed = if p["scope"] == "apfs_container"
            && scratch["scope"] == "apfs_quota"
            && p["container"].is_string()
            && p["container"] == scratch["container"]
        {
            delta
        } else {
            let prior = old
                .as_array()
                .and_then(|rows| rows.iter().find(|q| same_pool(p, q)));
            let Some((before, after)) = prior
                .and_then(|q| q["image_bytes"].as_u64())
                .zip(p["image_bytes"].as_u64())
            else {
                return false;
            };
            delta.min(after.saturating_sub(before))
        };
        attributed > growth.saturating_sub(attributed)
    })
}

fn uncontested(external: &Value, device: u64, amount: u64) -> bool {
    external["incomplete"] == false
        && external["baseline"] == false
        && external["uncertain_devices"]
            .as_array()
            .is_some_and(|v| !v.contains(&json!(device)))
        && external["writers"].as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                row["device"]
                    .as_str()
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some_and(|d| {
                        d != device || row["bytes"].as_u64().is_some_and(|bytes| bytes < amount)
                    })
            })
        })
}

pub(crate) fn measure(
    state: &Path,
    sample: &mut Value,
    inventory: &[Value],
    completed: bool,
) -> io::Result<()> {
    let path = state.join("pressure-observation.json");
    let old: Value = job_receipt::read_json_if_exists(&path, 1 << 20)?.unwrap_or(Value::Null);
    let now = epoch()?;
    let mut owners = BTreeMap::new();
    let mut current = match run_admission::live_allocations(&mut owners) {
        Ok(rows) => rows,
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e),
    };
    let measured = sample["constraints"].clone();
    let pools = measured
        .as_array()
        .ok_or_else(|| io::Error::other("missing pressure constraints"))?;
    // Reuse the expiry inventory for live producer leases outside diskm run.
    // These jobs can be attributed and contacted, never signalled by PID.
    if let Some(root) = pools
        .iter()
        .find(|p| p["scratch"] == true)
        .and_then(|p| p["path"].as_str())
        .map(Path::new)
    {
        for unit in inventory {
            let (Some(path), Some(bytes)) =
                (unit["path"].as_str().map(Path::new), unit["bytes"].as_u64())
            else {
                continue;
            };
            if bytes == 0 || !path.starts_with(root.join("runs")) {
                continue;
            }
            let Ok(bundle) = crate::scratch_lease::lookup_bundle_under_root(path, root) else {
                continue;
            };
            if bundle.owner_process_state != crate::scratch_lease::OwnerProcessState::Live
                || bundle.finish.is_some()
            {
                continue;
            }
            let lease = bundle.lease;
            let prefix = format!("run-{}-", lease.owner.pid);
            if current.keys().any(|key| key.starts_with(&prefix)) {
                continue;
            }
            let key = format!("lease-{}-{}", lease.owner.pid, lease.created_epoch_nanos);
            if let Some(surface) = lease
                .creator
                .and_then(|c| c.hints.get("CMUX_SURFACE_ID").cloned())
            {
                owners.insert(key.clone(), format!("cmux:{surface}"));
            }
            current.insert(key, bytes);
        }
    }
    let elapsed = now.saturating_sub(old["at"].as_u64().unwrap_or(now));
    let fresh = elapsed > 0
        && elapsed <= 2 * crate::time_windows::SCRATCH_PRESSURE_INTERVAL.as_secs()
        && same_constraints(&old["pools"], &measured);
    // Managed output belongs to the verified Scratch path. Growth elsewhere
    // warrants escalation but cannot by itself authorize a process stop.
    let scratch = pools.iter().find(|p| p["scratch"] == true);
    let delta = scratch
        .and_then(|s| growth_on(s, &old["pools"]))
        .unwrap_or_default();
    let target = pressure_target(pools, &old["pools"]);
    let affected = target
        .and_then(|p| growth_on(p, &old["pools"]))
        .unwrap_or_default();
    let rows = rank(&old["runs"], &current, delta.max(affected));
    if fresh {
        sample["owners"] = json!(rows
            .iter()
            .filter_map(|(_, id)| owners.get(id))
            .collect::<std::collections::BTreeSet<_>>());
        sample["growth"] = json!(pools
            .iter()
            .filter_map(|p| Some(format!(
                "{}: {} bytes over {elapsed}s",
                pool_label(p),
                growth_on(p, &old["pools"])?
            )))
            .collect::<Vec<_>>()
            .join(", "));
        sample["largest_writers"] = json!(rows
            .iter()
            .take(5)
            .map(
                |(bytes, id)| json!({"bytes":bytes,"run":if id.is_empty(){"unattributed"}else{id}})
            )
            .collect::<Vec<_>>());
    }
    let pct = sample["percent"].as_f64().unwrap_or_default();
    let reliable = sample["incomplete"] == false && !pools.is_empty();
    // Open-file growth is corroborating evidence, never a signal target.
    // Do not add these observations to the already-counted filesystem delta.
    let external = &sample["unmanaged"];
    let selected = rows
        .first()
        .filter(|(amount, id)| {
            completed
                && reliable
                && fresh
                && target.is_some_and(|pool| {
                    [Some(pool), scratch].into_iter().all(|p| {
                        p.and_then(|v| v["device"].as_u64())
                            .is_some_and(|d| uncontested(external, d, *amount))
                    })
                })
                && id.starts_with("run-")
                && rows.get(1).is_none_or(|next| next.0 < *amount)
        })
        .map(|(_, id)| id);
    sample["nominated"] = json!(selected);
    preview::write_checkpoint(
        &path,
        &json!({"at":now,"pools":pools,"runs":current,"pause":selected,"target":target,
        "resume":reliable && pct<75.0,"percent":pct}),
    )
}

// A supervisor retains its Child (and therefore PID ownership) until poll
// returns. Never signal processes discovered from old receipts or OS listings.
pub(crate) fn poll(id: &str, pid: u32, current: u64, owned_stop: &mut bool) -> io::Result<()> {
    let state = job_receipt::state_dir(None)?;
    let Some(decision): Option<Value> =
        job_receipt::read_json_if_exists(&state.join("pressure-observation.json"), 1 << 20)?
    else {
        return Ok(());
    };
    let Some(at) = decision["at"].as_u64() else {
        return Ok(());
    };
    let now = epoch()?;
    if at > now || now - at > crate::time_windows::SCRATCH_PRESSURE_INTERVAL.as_secs() {
        return Ok(());
    }
    let owner = std::process::id();
    let record = state
        .join("managed-runs")
        .join(format!("pause-{owner}-{pid}.json"));
    let prior: Option<Value> = job_receipt::read_json_if_exists(&record, 4096)?;
    // A receipt alone cannot authorize a signal. Only the still-live supervisor
    // holding the unreaped child knows that its STOP was successfully sent.
    let resume = *owned_stop && decision["resume"] == true;
    if *owned_stop && was_continued(pid)? {
        *owned_stop = false;
        return preview::write_checkpoint(
            &record,
            &json!({"owner":owner,"child":pid,"id":id,"at":at,"status":"externally_resumed"}),
        );
    }
    if *owned_stop && !resume {
        return Ok(());
    }
    let pause = decision["pause"] == id
        && decision["runs"][id]
            .as_u64()
            .is_some_and(|observed| current > observed)
        && prior
            .as_ref()
            .is_none_or(|p| p["status"] == "resumed" && p["at"].as_u64().unwrap_or_default() < at);
    if !pause && !resume {
        return Ok(());
    }
    let pid = i32::try_from(pid).map_err(io::Error::other)?;
    if pid <= 1 || unsafe { libc::getpgid(pid) } != pid {
        return Err(io::Error::other("owned process group unavailable"));
    }
    let stopped = group_stopped(pid)?;
    if resume && !stopped {
        *owned_stop = false;
        return preview::write_checkpoint(
            &record,
            &json!({"owner":owner,"child":pid,"id":id,"at":at,"status":"resumed"}),
        );
    }
    if stopped != resume {
        return Err(io::Error::other("external stop or resume, reconcile owner"));
    }
    let capacity = crate::pressure::sample()?;
    if !same_constraints(&decision["pools"], &capacity["constraints"])
        || capacity["incomplete"] != false
        || !capacity["percent"]
            .as_f64()
            .is_some_and(|v| if resume { v < 75. } else { v >= 90. })
    {
        return Ok(());
    }
    if resume
        && prior.as_ref().is_none_or(|p| {
            p["id"] != id || !same_constraints(&p["constraints"], &capacity["constraints"])
        })
    {
        return Err(io::Error::other("pressure pools changed, reconcile owner"));
    }
    let save = |status: &str| {
        preview::write_checkpoint(
            &record,
            &json!({"owner":owner,"child":pid,"id":id,"at":at,"status":status,"constraints":capacity["constraints"]}),
        )
    };
    if pause {
        // Drain old continue notifications while the group is still running.
        was_continued(pid as u32)?;
        if !capacity["constraints"].as_array().is_some_and(|rows| {
            pressure_target(rows, &decision["pools"])
                .is_some_and(|p| same_pool(p, &decision["target"]))
        }) {
            return Ok(());
        }
    }
    save(if resume { "resuming" } else { "pausing" })?;
    if group_stopped(pid)? != resume || (resume && was_continued(pid as u32)?) {
        *owned_stop = false;
        return save("owner_reconciliation_required");
    }
    if unsafe { libc::kill(-pid, if resume { libc::SIGCONT } else { libc::SIGSTOP }) } != 0 {
        return Err(io::Error::last_os_error());
    }
    save(confirm_signal(owned_stop, pause, || group_stopped(pid))?)
}

// The signal succeeded. A process-table failure or a delayed transition
// must not erase the supervisor's authority to undo its own stop.
fn confirm_signal(
    owned_stop: &mut bool,
    pause: bool,
    probe: impl FnOnce() -> io::Result<bool>,
) -> io::Result<&'static str> {
    *owned_stop = pause;
    Ok(if probe()? != pause {
        "owner_reconciliation_required"
    } else if pause {
        "paused"
    } else {
        "resumed"
    })
}

fn pool_label(pool: &Value) -> &'static str {
    if pool["scratch"] == true {
        "Scratch"
    } else if pool["scope"] == "apfs_container" {
        "APFS container"
    } else if pool["image_inode"].is_number() {
        "backing filesystem"
    } else {
        "host filesystem"
    }
}

fn same_pool(a: &Value, b: &Value) -> bool {
    ["path", "device", "scope", "container", "image_inode"]
        .iter()
        .all(|k| a[*k] == b[*k])
}

fn growth_on(row: &Value, previous: &Value) -> Option<u64> {
    let old = previous.as_array()?.iter().find(|p| same_pool(p, row))?;
    Some(
        row["used_bytes"]
            .as_u64()?
            .saturating_sub(old["used_bytes"].as_u64()?),
    )
}

fn was_continued(pid: u32) -> io::Result<bool> {
    // Do not consume exit status. Child::try_wait owns that transition.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WCONTINUED | libc::WNOHANG,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info.si_signo != 0)
}

fn same_constraints(old: &Value, new: &Value) -> bool {
    old.as_array().is_some_and(|rows| {
        !rows.is_empty()
            && rows.iter().all(|c| {
                new.as_array()
                    .is_some_and(|now| now.iter().any(|x| same_pool(x, c)))
            })
    })
}

fn group_stopped(pid: i32) -> io::Result<bool> {
    let ps = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,pgid=,stat="])
        .output()?;
    if !ps.status.success() {
        return Err(io::Error::other("process state unavailable"));
    }
    let mut leader = false;
    let mut state = None;
    for line in String::from_utf8_lossy(&ps.stdout).lines() {
        let mut f = line.split_whitespace();
        let process = f.next().and_then(|n| n.parse().ok());
        if f.next().and_then(|n| n.parse().ok()) != Some(pid) {
            continue;
        }
        leader |= process == Some(pid);
        let flags = f
            .next()
            .ok_or_else(|| io::Error::other("missing process state"))?;
        let stopped = flags.starts_with('T');
        if flags.contains('+')
            || flags.starts_with('Z')
            || state.replace(stopped).is_some_and(|old| old != stopped)
        {
            return Err(io::Error::other("ambiguous process group"));
        }
    }
    state
        .filter(|_| leader)
        .ok_or_else(|| io::Error::other("leader unavailable"))
}
#[cfg(test)]
#[path = "../tests/unit/intervention.rs"]
mod tests;
