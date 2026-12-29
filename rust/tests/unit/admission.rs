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
