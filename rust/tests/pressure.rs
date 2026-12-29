#[test]
fn capacity_sample_is_measured_and_consistent() {
    let value = diskm_shadow::pressure::sample().expect("capacity sample");
    assert!(value["percent"].as_f64().is_some());
    assert!(value["free_bytes"].as_u64().is_some());
    assert!(value["constraints"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty()));
    let constraints = value["constraints"].as_array().unwrap();
    let has_scratch = constraints.iter().any(|row| row["scratch"] == true);
    if !has_scratch {
        assert_eq!(
            value["incomplete"], true,
            "missing Scratch registration is visible"
        );
    }
    for row in constraints {
        let capacity = row["capacity_bytes"].as_u64().unwrap();
        let free = row["free_bytes"].as_u64().unwrap();
        let used = row["used_bytes"].as_u64().unwrap();
        assert!(free <= capacity);
        assert_eq!(used, capacity - free);
        assert!(row["percent"].as_f64().unwrap() <= 100.0);
    }
}
