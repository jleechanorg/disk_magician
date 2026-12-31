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
    let held = crate::evidence_holds::UpdateLock::try_named(&state, "scratch-clean.lock")
        .unwrap()
        .unwrap();
    assert!(
        crate::evidence_holds::UpdateLock::try_named(&state, "scratch-clean.lock")
            .unwrap()
            .is_none()
    );
    // A parallel fork may keep the open file description alive past Drop.
    let inherited = held.try_clone().unwrap();
    drop(held);
    assert!(
        crate::evidence_holds::UpdateLock::try_named(&state, "scratch-clean.lock")
            .unwrap()
            .is_some()
    );
    drop(inherited);
    std::fs::remove_dir_all(state).unwrap();
}

#[test]
fn scope_change_is_not_a_growth_observation() {
    let old = json!([{"path":"data","device":1,"used_bytes":10}]);
    let current = json!([{"path":"data","device":1,"used_bytes":90,"scope":"apfs_container","container":"A"}]);
    assert_eq!(growth_on(&current[0], &old), None);
    assert!(!same_constraints(&old, &current));
}

#[test]
fn pause_requires_growth_on_the_same_critical_store() {
    let pools = |container, quota, used, allocated| {
        json!([
            {"path":"data","device":1,"free_bytes":100,"scope":"apfs_container","container":"A","percent":container,"used_bytes":used},
            {"path":"scratch","device":2,"free_bytes":100,"scope":"apfs_quota","container":"A","percent":quota,"used_bytes":allocated,"scratch":true}
        ])
    };
    let old = pools(89., 54., 100, 40);
    let check =
        |now: &Value| pressure_target(now.as_array().unwrap(), &old).map(|v| v["path"].clone());
    assert_eq!(check(&pools(90., 55., 110, 50)), Some(json!("data")));
    assert_eq!(check(&pools(80., 90., 100, 50)), Some(json!("scratch")));
    assert_eq!(check(&pools(90., 55., 110, 40)), None);
    assert_eq!(check(&pools(90., 55., 100, 50)), None);
    // High occupancy can coexist with enough room for admitted jobs.
    let mut roomy = pools(95., 55., 110, 50);
    roomy[0]["free_bytes"] = json!(10_u64 << 30);
    assert_eq!(check(&roomy), None);
    roomy[0]["free_bytes"] = json!((10_u64 << 30) - 1);
    assert_eq!(check(&roomy), Some(json!("data")));
    roomy[0]["free_bytes"] = Value::Null;
    assert_eq!(check(&roomy), None);
    let mut other = pools(95., 90., 110, 50);
    other[1]["free_bytes"] = json!(20_u64 << 30);
    assert_eq!(check(&other), Some(json!("data")));
    let mut changed = pools(92., 55., 110, 50);
    changed[0]["container"] = json!("B");
    assert_eq!(check(&changed), None);
    let mut linux = old.clone();
    linux[0] = json!({"path":"/","device":1,"free_bytes":100,"scope":"filesystem","image_inode":44,"image_bytes":12,"used_bytes":100,"percent":88});
    linux[1] = json!({"path":"scratch","device":2,"free_bytes":100,"scope":"filesystem","used_bytes":20,"scratch":true,"percent":55});
    let mut now = linux.clone();
    now[0]["percent"] = json!(90);
    now[0]["used_bytes"] = json!(120);
    now[1]["used_bytes"] = json!(40);
    assert!(pressure_target(now.as_array().unwrap(), &linux).is_none());
    now[0]["image_bytes"] = json!(32);
    assert!(pressure_target(now.as_array().unwrap(), &linux).is_some());
    now[0]["image_inode"] = json!(45);
    assert!(pressure_target(now.as_array().unwrap(), &linux).is_none());
}

#[test]
fn unknown_or_competing_attribution_blocks_a_pause_on_the_affected_device() {
    let mut observed =
        json!({"baseline":false,"incomplete":false,"uncertain_devices":[],"writers":[]});
    assert!(uncontested(&observed, 2, 12));
    observed["uncertain_devices"] = json!([2]);
    assert!(!uncontested(&observed, 2, 12));
    assert!(uncontested(&observed, 1, 12));
    observed["uncertain_devices"] = json!([]);
    observed["writers"] = json!([{"device":"2","bytes":12}]);
    assert!(!uncontested(&observed, 2, 12));
    observed["writers"][0]["bytes"] = json!(11);
    assert!(uncontested(&observed, 2, 12));
    observed["incomplete"] = json!(true);
    assert!(!uncontested(&observed, 2, 12));
    assert!(!uncontested(&Value::Null, 2, 12));
}

#[test]
fn alert_growth_labels_do_not_include_mount_names() {
    assert_eq!(
        pool_label(&json!({"path":"/home/user/private","scratch":true})),
        "Scratch"
    );
    assert_eq!(
        pool_label(&json!({"path":"/private/image","image_inode":33})),
        "backing filesystem"
    );
    assert_eq!(
        pool_label(&json!({"path":"/System/Volumes/Data","scope":"apfs_container"})),
        "APFS container"
    );
}
