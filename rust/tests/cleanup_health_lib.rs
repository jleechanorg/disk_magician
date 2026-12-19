use diskm_shadow::cleanup_health::{health, HealthOptions};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "diskm-health-lib-{name}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn ago(seconds: u64) -> String {
        diskm_shadow::job_receipt::timestamp(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap()
    }

    fn receipt(&self, job: &str, name: &str, outcome: &str, age: u64, post: Value) {
        let dir = self.0.join("receipts").join(job);
        fs::create_dir_all(&dir).unwrap();
        let ended = Self::ago(age);
        let body = json!({
            "schema_version": 1, "id": name, "run_id": name, "job": job,
            "outcome": outcome,
            "reason": if outcome == "success" { Value::Null } else { json!(outcome) },
            "times": {"started_at": ended, "ended_at": ended, "duration_seconds": 1.0},
            "postcondition": post
        });
        fs::write(dir.join(format!("{name}.json")), body.to_string()).unwrap();
    }

    fn options(&self) -> HealthOptions {
        HealthOptions {
            state_dir: Some(self.0.clone()),
            root: None,
            log_dir: None,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn three_partials_raise_streak_and_report_progress_fields() {
    let f = Fixture::new("streak");
    for (name, age) in [("01", 10_800), ("02", 7_200), ("03", 3_600)] {
        f.receipt(
            "scratch_sweep",
            name,
            "partial",
            age,
            json!({
                "clean": true, "freed_bytes": 4096, "removed": 1,
                "report": {"blocked_gib_by_reason": {"kept:fresh": 1.5}, "removed": [["/x", 4096]]}
            }),
        );
    }
    let v = health(&f.options()).unwrap();
    assert_eq!(v["status"], "alert", "{v}");
    assert_eq!(v["jobs"]["scratch_sweep"]["consecutive_partial"], 3);
    assert_eq!(v["jobs"]["scratch_sweep"]["last_outcome"], "partial");
    assert_eq!(v["jobs"]["scratch_sweep"]["freed_bytes"], 4096);
    assert_eq!(
        v["jobs"]["scratch_sweep"]["blocked_gib_by_reason"]["kept:fresh"],
        1.5
    );
}

#[test]
fn newer_malformed_receipt_does_not_hide_prior_failure_streak() {
    let f = Fixture::new("malformed");
    for (name, age) in [("01", 10_800), ("02", 7_200), ("03", 3_600)] {
        f.receipt(
            "scratch_sweep",
            name,
            "partial",
            age,
            json!({"freed_bytes": 0, "removed": 0}),
        );
    }
    let dir = f.0.join("receipts/scratch_sweep");
    fs::write(dir.join("04-malformed.json"), b"{broken").unwrap();
    let v = health(&f.options()).unwrap();
    assert_eq!(v["status"], "alert", "{v}");
    assert_eq!(v["jobs"]["scratch_sweep"]["last_outcome"], "unknown");
    assert_eq!(v["jobs"]["scratch_sweep"]["consecutive_partial"], 3);
    assert!(
        v["jobs"]["scratch_sweep"]["unreadable_receipts"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[test]
fn absent_and_empty_receipt_roots_are_degraded() {
    let f = Fixture::new("absent");
    let absent = health(&f.options()).unwrap();
    assert_eq!(absent["status"], "degraded");
    assert_eq!(absent["receipts_observation"], "absent");
    fs::create_dir_all(f.0.join("receipts")).unwrap();
    let empty = health(&f.options()).unwrap();
    assert_eq!(empty["status"], "degraded");
    assert_eq!(empty["receipts_observation"], "empty");
}

#[test]
fn receipt_order_uses_timestamp_instead_of_filename() {
    let f = Fixture::new("ordering");
    f.receipt(
        "scratch_sweep",
        "zzz",
        "success",
        120,
        json!({"freed_bytes": 10}),
    );
    f.receipt(
        "scratch_sweep",
        "aaa",
        "partial",
        60,
        json!({"freed_bytes": 20}),
    );
    let v = health(&f.options()).unwrap();
    assert_eq!(v["jobs"]["scratch_sweep"]["last_outcome"], "partial");
    assert_eq!(v["jobs"]["scratch_sweep"]["freed_bytes"], 20);
}

#[test]
fn stale_receipt_wrong_schema_and_future_timestamp_are_reported() {
    let f = Fixture::new("stale");
    f.receipt("scratch_sweep", "old", "success", 25 * 60 * 60, json!({}));
    let v = health(&f.options()).unwrap();
    assert_eq!(v["jobs"]["scratch_sweep"]["stale_receipt"], true);
    assert!(v["alerts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a == "stale_receipt:scratch_sweep"));

    let g = Fixture::new("wrong-schema");
    let dir = g.0.join("receipts/scratch_sweep");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("bad.json"),
        json!({"run_id":"bad", "outcome":false, "times":{"ended_at":Fixture::ago(30)}}).to_string(),
    )
    .unwrap();
    let future =
        diskm_shadow::job_receipt::timestamp(SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
    fs::write(
        dir.join("future.json"),
        json!({"run_id":"future", "outcome":"success", "times":{"ended_at":future}}).to_string(),
    )
    .unwrap();
    let v = health(&g.options()).unwrap();
    assert_eq!(v["jobs"]["scratch_sweep"]["last_outcome"], "unknown");
    assert_eq!(v["jobs"]["scratch_sweep"]["unreadable_receipts"], 2);
}

#[test]
fn oversized_receipt_is_isolated_from_other_job() {
    let f = Fixture::new("oversized");
    f.receipt(
        "scratch_sweep",
        "ok",
        "success",
        60,
        json!({"freed_bytes": 123}),
    );
    let dir = f.0.join("receipts/scratch_sweep");
    fs::write(dir.join("oversized.json"), vec![b'x'; (1 << 20) + 1]).unwrap();
    let v = health(&f.options()).unwrap();
    assert_eq!(v["jobs"]["scratch_sweep"]["last_outcome"], "unknown");
    assert!(
        v["jobs"]["scratch_sweep"]["unreadable_receipts"]
            .as_u64()
            .unwrap()
            > 0
    );
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_job_names_are_encoded_without_collisions() {
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::new("non-utf8");
    let receipts = f.0.join("receipts");
    fs::create_dir_all(&receipts).unwrap();
    fs::create_dir_all(receipts.join(std::ffi::OsStr::from_bytes(b"bad-\xff"))).unwrap();
    fs::create_dir_all(receipts.join("bytes:bad-ff")).unwrap();
    let v = health(&f.options()).unwrap();
    let jobs = v["jobs"].as_object().unwrap();
    assert!(jobs.contains_key("bytes:6261642dff"));
    assert!(jobs.contains_key("name:bytes:bad-ff"));
}
