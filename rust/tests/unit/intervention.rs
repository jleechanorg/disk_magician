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
