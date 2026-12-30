use super::*;
use serde_json::json;

const GIB: u64 = 1 << 30;

#[test]
fn high_occupancy_alone_does_not_veto_a_fitting_job() {
    let mac = json!({"percent":90.2,"free_bytes":90*GIB});
    assert_eq!(remaining_capacity(&mac, 75 * GIB, GIB), 64 * GIB);
    let linux = json!({"percent":89.4,"free_bytes":20*GIB});
    assert_eq!(remaining_capacity(&linux, 20 * GIB, 2 * GIB), 8 * GIB);
}

#[test]
fn reservations_and_the_full_request_must_leave_ten_gib() {
    let sample = json!({"free_bytes":12*GIB});
    let budget = GIB;
    assert_eq!(remaining_capacity(&sample, 20 * GIB, GIB), budget);
    assert!(remaining_capacity(&sample, 20 * GIB, GIB + 1) < budget);
    assert_eq!(remaining_capacity(&sample, 10 * GIB, 0), 0);
    assert_eq!(remaining_capacity(&sample, 20 * GIB, u64::MAX), 0);
    assert_eq!(remaining_capacity(&json!({}), 20 * GIB, 0), 0);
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
    let measured = crate::run_supervisor::measured_physical(&output, None).unwrap();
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
        crate::run_supervisor::measured_physical(&output, None).unwrap()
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
    let sample = json!({"percent":70, "free_bytes":13*GIB});
    assert_eq!(remaining_capacity(&sample, 30 * GIB, 0), 3 * GIB);
    assert_eq!(remaining_capacity(&sample, 30 * GIB, GIB), 2 * GIB);
    assert_eq!(remaining_capacity(&sample, 11 * GIB, GIB), 0);
}

#[test]
fn battler_review_fits_below_host_goal_without_waiving_reservations() {
    let sample = json!({"percent":95,"free_bytes":12*GIB});
    let available = remaining_capacity(&sample, 12 * GIB, GIB);
    assert_eq!(available, GIB);
    assert!(4_600_000 <= available);
    assert!(GIB + 1 > available);
}

#[test]
fn split_budget_remeasures_both_roots_and_rejects_replacements() {
    let (scratch, output, mut reservation) = bound_reservation("split");
    let build = output.with_file_name("compiler");
    fs::create_dir(&build).unwrap();
    let artifact = build.join("binary");
    fs::write(&artifact, [7; 65536]).unwrap();
    reservation.bind_output_root(&build).unwrap();
    let consumed = || {
        let path = scratch.join("run.lease");
        read_record(File::open(&path).unwrap(), &path, Some(&scratch))
            .unwrap()
            .1
    };
    let expected = crate::run_supervisor::measured_physical(&output, None).unwrap()
        + fs::metadata(&artifact).unwrap().blocks() * 512;
    assert_eq!(consumed(), Some(expected));
    fs::rename(&build, scratch.join("old")).unwrap();
    fs::create_dir(&build).unwrap();
    assert_eq!(consumed(), None);
    fs::remove_dir_all(scratch).unwrap();
}
