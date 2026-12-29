use super::*;
#[test]
fn growth_counts_unknown_bytes_and_rejects_new_or_shrinking_runs() {
    let old = json!({"a":4,"b":20,"c":4});
    let now = BTreeMap::from([
        ("a".into(), 12),
        ("b".into(), 18),
        ("c".into(), 8),
        ("new".into(), 90),
    ]);
    assert_eq!(
        rank(&old, &now, 13),
        vec![(8, "a".into()), (4, "c".into()), (1, "".into())]
    );
    assert_eq!(rank(&old, &now, 21)[0], (9, "".into()));
}

#[test]
fn missing_or_changed_mount_does_not_authorize_resume() {
    let pools = json!([{"path":"/","device":1},{"path":"/scratch","device":2}]);
    assert!(same_constraints(&pools, &pools));
    assert!(!same_constraints(&pools, &json!([{"path":"/","device":1}])));
    assert!(!same_constraints(
        &pools,
        &json!([{"path":"/","device":1},{"path":"/scratch","device":3}])
    ));
}

#[test]
fn scratch_growth_does_not_inherit_other_volume_activity() {
    let scratch = json!({"path":"scratch","device":2,"used_bytes":55});
    let old = json!([{"path":"data","device":1,"used_bytes":0},{"path":"scratch","device":2,"used_bytes":55}]);
    assert_eq!(growth_on(&scratch, &old), Some(0));
    let replaced = json!({"path":"scratch","device":3,"used_bytes":150});
    assert_eq!(growth_on(&replaced, &old), None);
    assert_eq!(
        rank(
            &json!({"run-1-101":2}),
            &BTreeMap::from([("run-1-102".into(), 18)]),
            16
        ),
        vec![(16, String::new())]
    );
}

#[test]
fn successful_stop_survives_delayed_or_failed_observation() {
    for observation in [Ok(false), Err(io::Error::other("mixed states"))] {
        let mut owned = false;
        let status = confirm_signal(&mut owned, true, || observation);
        assert_ne!(status.ok(), Some("paused"));
        assert!(owned);
        assert_eq!(
            confirm_signal(&mut owned, false, || Ok(false)).unwrap(),
            "resumed"
        );
        assert!(!owned);
    }
}

#[test]
fn wake_scheduler_on_escalation_or_strict_recovery() {
    for (old, new, expected) in [
        (69.9, 70., true),
        (70., 79.9, false),
        (79., 80., true),
        (80., 90., true),
        (69., 95., true),
        (95., 96., false),
        (90., 75., false),
        (75., 74.99, true),
        (74., 73., false),
    ] {
        assert_eq!(wake_needed(old, new), expected);
    }
}

#[test]
fn writer_crossings_wake_one_service_even_when_another_pool_is_already_hot() {
    use std::cell::Cell;
    let state = std::env::var_os("OUTPUT_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!("writer-watch-{}", std::process::id()));
    let count = Cell::new(0);
    let tick = |at, pct| {
        watch_once(
            &state,
            at,
            || {
                Ok(json!({"incomplete":false,"constraints":[
        {"device":1,"path":"/","percent":91.0},{"device":2,"path":"/scratch","percent":pct}]}))
            },
            || {
                count.set(count.get() + 1);
                Ok(())
            },
        )
        .unwrap()
    };
    tick(100, 60.);
    watch_once(
        &state,
        101,
        || panic!("duplicate sample"),
        || panic!("duplicate wake"),
    )
    .unwrap();
    tick(130, 80.);
    tick(160, 80.);
    tick(190, 90.);
    tick(220, 75.);
    assert_eq!(count.get(), 3);
    tick(250, 74.99);
    assert_eq!(count.get(), 4);
    let held = crate::scratch_sweep::try_lock(&state, "scratch-clean.lock")
        .unwrap()
        .unwrap();
    assert!(crate::scratch_sweep::try_lock(&state, "scratch-clean.lock")
        .unwrap()
        .is_none());
    drop(held);
    std::fs::remove_dir_all(state).unwrap();
}

#[test]
fn scope_change_is_not_a_growth_observation() {
    let old = json!([{"path":"data","device":1,"used_bytes":10}]);
    let current = json!([{"path":"data","device":1,"used_bytes":90,"scope":"apfs_container","container":"A"}]);
    assert_eq!(growth_on(&current[0], &old), None);
    assert!(!same_constraints(&old, &current));
}
