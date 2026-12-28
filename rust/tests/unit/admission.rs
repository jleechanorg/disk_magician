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
fn active_commitment_subtracts_measured_consumption() {
    assert_eq!(unconsumed(1000, 350).unwrap(), 650);
    assert_eq!(unconsumed(1000, 0).unwrap(), 1000);
    assert!(unconsumed(1000, 1001).is_err());
    let remaining = unconsumed(1000, 350).unwrap() + unconsumed(500, 125).unwrap();
    assert_eq!(remaining, 1025);
}
