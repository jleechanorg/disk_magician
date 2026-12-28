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

pub(crate) fn measure(state: &Path, sample: &mut Value, completed: bool) -> io::Result<()> {
    let path = state.join("pressure-observation.json");
    let old: Value = job_receipt::read_json_if_exists(&path, 1 << 20)?.unwrap_or(Value::Null);
    let now = epoch()?;
    let mut owners = BTreeMap::new();
    let current = match run_admission::live_allocations(&mut owners) {
        Ok(rows) => rows,
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e),
    };
    let mut pools = BTreeMap::new();
    for c in sample["constraints"].as_array().into_iter().flatten() {
        if let (Some(name), Some(bytes)) = (c["path"].as_str(), c["used_bytes"].as_u64()) {
            pools.insert(name.to_owned(), bytes);
        }
    }
    let delta = pools
        .iter()
        .filter_map(|(k, v)| Some(v.saturating_sub(old["pools"][k].as_u64()?)))
        .max()
        .unwrap_or_default();
    let rows = rank(&old["runs"], &current, delta);
    let elapsed = now.saturating_sub(old["at"].as_u64().unwrap_or(now));
    let fresh = elapsed > 0
        && elapsed <= 2 * crate::time_windows::SCRATCH_PRESSURE_INTERVAL.as_secs()
        && !pools.is_empty()
        && old["pools"]
            .as_object()
            .is_some_and(|o| o.len() == pools.len() && pools.keys().all(|p| o.contains_key(p)));
    if fresh {
        sample["owners"] = json!(rows
            .iter()
            .filter_map(|(_, id)| owners.get(id))
            .collect::<std::collections::BTreeSet<_>>());
        sample["growth"] = json!(format!("{delta} bytes over {elapsed}s"));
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
    let selected = rows
        .first()
        .filter(|(amount, id)| {
            completed
                && reliable
                && fresh
                && pct >= 90.
                && !id.is_empty()
                && rows.get(1).is_none_or(|next| next.0 < *amount)
        })
        .map(|(_, id)| id);
    sample["nominated"] = json!(selected);
    preview::write_checkpoint(
        &path,
        &json!({"at":now,"pools":pools,"runs":current,"pause":selected,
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
    if capacity["incomplete"] != false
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
    save(if resume { "resuming" } else { "pausing" })?;
    if unsafe { libc::kill(-pid, if resume { libc::SIGCONT } else { libc::SIGSTOP }) } != 0 {
        return Err(io::Error::last_os_error());
    }
    *owned_stop = pause;
    if group_stopped(pid)? != pause {
        return Err(io::Error::other("unconfirmed pressure action"));
    }
    save(if resume { "resumed" } else { "paused" })
}

fn same_constraints(old: &Value, new: &Value) -> bool {
    old.as_array().is_some_and(|rows| {
        !rows.is_empty()
            && rows.iter().all(|c| {
                new.as_array().is_some_and(|now| {
                    now.iter()
                        .any(|x| x["path"] == c["path"] && x["device"] == c["device"])
                })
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
