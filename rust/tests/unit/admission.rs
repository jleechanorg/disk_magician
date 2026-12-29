use super::*;
use serde_json::json;

fn pressure(percent: f64, constraints: &[(u64, u64)]) -> serde_json::Value {
    json!({
        "percent": percent,
        "constraints": constraints.iter().map(|(capacity, used)| json!({
            "capacity_bytes": capacity,
            "used_bytes": used,
        })).collect::<Vec<_>>(),
    })
}

#[test]
fn admission_defers_at_80_only_when_request_reaches_90_on_a_pool() {
    assert!(!projected_critical(
        &pressure(79.99, &[(1000, 790)]),
        0,
        110
    ));
    assert!(!projected_critical(&pressure(80.0, &[(1000, 800)]), 0, 99));
    assert!(projected_critical(&pressure(80.0, &[(1000, 800)]), 0, 100));
    assert!(projected_critical(&pressure(96.0, &[(1000, 960)]), 0, 1));
}

#[test]
fn admission_checks_each_shared_pool_from_one_sample() {
    let sample = pressure(82.0, &[(1000, 820), (2000, 1500)]);
    assert!(!projected_critical(&sample, 0, 79));
    assert!(projected_critical(&sample, 0, 80));
}

#[test]
fn active_budgets_remain_fully_committed_when_samples_may_be_stale() {
    let sample = pressure(80.0, &[(1000, 800)]);
    assert!(projected_critical(&sample, 80, 20));
    assert!(!projected_critical(&sample, 79, 20));
}

#[test]
fn fresh_measurement_credits_current_physical_bytes() {
    assert_eq!(remaining_measurement(1000, Some(600)), 400);
}

#[test]
fn missing_corrupt_or_stale_measurement_keeps_full_commitment() {
    assert_eq!(remaining_measurement(1000, None), 1000);
    assert_eq!(remaining_measurement(1000, Some(1001)), 1000);
}

#[test]
fn fresh_measurement_after_shrink_restores_reservation() {
    assert_eq!(remaining_measurement(1000, Some(900)), 100);
    assert_eq!(remaining_measurement(1000, Some(100)), 900);
}

#[test]
fn concurrent_fresh_reservations_sum_once() {
    let remaining = [
        remaining_measurement(1000, Some(600)),
        remaining_measurement(500, Some(125)),
    ];
    assert_eq!(remaining.into_iter().sum::<u64>(), 775);
}

fn bound_reservation(name: &str) -> (PathBuf, PathBuf, Reservation) {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .canonicalize()
        .unwrap();
    let scratch = base.join(format!(
        "diskm-admission-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let output = scratch.join("runs/job");
    fs::create_dir_all(&output).unwrap();
    fs::write(output.join("data"), [4; 131072]).unwrap();
    let lease = scratch.join("run.lease");
    let mut lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&lease)
        .unwrap();
    writeln!(lock_file, "1000000\n").unwrap();
    lock(lock_file.as_raw_fd(), libc::LOCK_EX).unwrap();
    let ledger_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(scratch.join("ledger.lock"))
        .unwrap();
    let mut reservation = Reservation {
        path: lease.clone(),
        _lock_file: lock_file,
        ledger_lock,
        last_consumed: None,
        last_recorded: Instant::now() - Duration::from_secs(2),
        scratch_root: scratch.clone(),
    };
    reservation.bind_output_root(&output).unwrap();
    (scratch, output, reservation)
}

#[test]
fn bound_lease_remeasures_current_bytes_and_ignores_stale_usage_sidecar() {
    let (scratch, output, _reservation) = bound_reservation("fresh");
    fs::write(scratch.join("run.usage"), "1000000\n900000\n").unwrap();
    let lease = OpenOptions::new()
        .read(true)
        .open(scratch.join("run.lease"))
        .unwrap();
    let (budget, consumed, _) =
        read_record(lease, &scratch.join("run.lease"), Some(&scratch)).unwrap();
    let measured = crate::run_supervisor::measured_physical(&output).unwrap();
    assert_eq!(consumed, Some(measured));
    assert_eq!(
        read_usage(&scratch.join("run.lease"), budget),
        Some(900_000)
    );
    assert!(measured < budget);

    fs::write(output.join("data"), [5; 1024]).unwrap();
    let lease = OpenOptions::new()
        .read(true)
        .open(scratch.join("run.lease"))
        .unwrap();
    let (_, after_shrink, _) =
        read_record(lease, &scratch.join("run.lease"), Some(&scratch)).unwrap();
    let after_shrink = after_shrink.unwrap();
    assert_eq!(
        after_shrink,
        crate::run_supervisor::measured_physical(&output).unwrap()
    );
    assert!(after_shrink < measured);
    fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn missing_or_corrupt_bound_root_uses_full_budget() {
    let (scratch, output, _reservation) = bound_reservation("fallback");
    fs::remove_dir_all(&output).unwrap();
    let lease = OpenOptions::new()
        .read(true)
        .open(scratch.join("run.lease"))
        .unwrap();
    let (budget, consumed, _) =
        read_record(lease, &scratch.join("run.lease"), Some(&scratch)).unwrap();
    assert_eq!(remaining_measurement(budget, consumed), budget);
    fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn corrupt_bound_root_uses_full_budget() {
    let (scratch, _output, _reservation) = bound_reservation("corrupt");
    fs::write(scratch.join("run.lease"), "1000000\n\nnot-json\n").unwrap();
    let lease = OpenOptions::new()
        .read(true)
        .open(scratch.join("run.lease"))
        .unwrap();
    let (budget, consumed, _) =
        read_record(lease, &scratch.join("run.lease"), Some(&scratch)).unwrap();
    assert_eq!(remaining_measurement(budget, consumed), budget);
    fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn separate_backing_free_space_limits_admission_even_below_eighty_percent() {
    let gib = 1 << 30;
    let sample = json!({"percent":70, "free_bytes":3*gib});
    assert!(!projected_critical(
        &pressure(70., &[(10 * gib, 7 * gib)]),
        0,
        4 * gib
    ));
    assert_eq!(remaining_capacity(&sample, 30 * gib, 0), 2 * gib);
    assert_eq!(remaining_capacity(&sample, 30 * gib, gib), gib);
}
