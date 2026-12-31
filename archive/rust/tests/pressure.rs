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

#[cfg(target_os = "macos")]
#[test]
fn registered_apfs_pressure_separates_shared_container_from_scratch_quota() {
    let value = diskm_shadow::pressure::sample().unwrap();
    if value["incomplete"] == true {
        return;
    }
    let rows = value["constraints"].as_array().unwrap();
    let physical = rows
        .iter()
        .find(|r| r["scope"] == "apfs_container")
        .unwrap();
    let quota = rows.iter().find(|r| r["scope"] == "apfs_quota").unwrap();
    assert_eq!(physical["scratch"], false);
    assert_eq!(quota["scratch"], true);
    assert_eq!(physical["container"], quota["container"]);
    assert!(physical["container"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));
    assert_eq!(
        value["free_bytes"].as_u64().unwrap(),
        rows.iter()
            .map(|v| v["free_bytes"].as_u64().unwrap())
            .min()
            .unwrap()
    );
    eprintln!("APFS measured pools: {rows:?}");
}
