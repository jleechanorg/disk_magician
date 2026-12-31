use super::*;
const GIB: u64 = 1 << 30;

#[test]
fn host_only_even_when_scratch_comes_first() {
    for host in ["/", "/System/Volumes/Data"] {
        let sample = json!({"percent":60,"constraints":[
            {"path":"/some/Scratch","df_available_bytes":11*GIB},
            {"path":host,"df_available_bytes":180*GIB,"free_bytes":230*GIB}]});
        let free = host_available(&sample, host);
        assert_eq!(free, Some(180 * GIB));
        assert!(pressure_due(&sample, free));
        assert_eq!(
            goal_report(free, Some(181 * GIB)),
            json!({
            "target_bytes":214748364800_u64,"before_bytes":193273528320_u64,
            "after_bytes":194347270144_u64,"deficit_bytes":20401094656_u64,"net_bytes":1073741824})
        );
        assert!(!pressure_due(&sample, Some(200 * GIB)));
        assert!(pressure_due(&sample, Some(200 * GIB - 1)));
    }
}
#[test]
fn incomplete_capacity_and_negative_growth() {
    let s = json!({"percent":69.9,"constraints":[{"path":"/scratch","df_available_bytes":1}]});
    assert_eq!(host_available(&s, "/"), None);
    assert!(!pressure_due(&s, None));
    assert!(pressure_due(&json!({"percent":70}), Some(250 * GIB)));
    assert!(goal_report(Some(4), None)["deficit_bytes"].is_null());
    assert!(goal_report(None, Some(1))["net_bytes"].is_null());
    assert_eq!(goal_report(Some(8), Some(2))["net_bytes"], -6);
    assert_eq!(goal_report(None, Some(201 * GIB))["deficit_bytes"], 0);
}
#[test]
fn timer_scope_excludes_manual_and_targeted_work() {
    let mut o = Options {
        clean: true,
        expired: true,
        ..Default::default()
    };
    for trigger in ["timer", "scratch-expired-timer", "scratch-pressure-timer"] {
        assert!(timer_scope(&o, trigger));
    }
    assert!(!timer_scope(&o, "native"));
    o.expired = false;
    assert!(!timer_scope(&o, "scratch-expired-timer"));
    assert!(timer_scope(&o, "scratch-pressure-timer"));
    o.clean = false;
    assert!(!timer_scope(&o, "timer"));
    o.clean = true;
    o.system_tmp = true;
    assert!(!timer_scope(&o, "timer"));
    o.system_tmp = false;
    o.outputs = true;
    assert!(!timer_scope(&o, "timer"));
    o.outputs = false;
    o.paths.push("/one".into());
    assert!(!timer_scope(&o, "timer"));
}

#[test]
fn mac_pressure_reserves_extra_scans_for_the_capacity_floor() {
    let floor = crate::run_admission::SAFETY_RESERVE;
    assert!(emergency_scan(&json!({"free_bytes":floor})));
    assert!(emergency_scan(&json!({"free_bytes":0})));
    assert!(!emergency_scan(&json!({"percent":93,"free_bytes":floor+1})));
    assert!(!emergency_scan(&json!({"incomplete":true})));
}
