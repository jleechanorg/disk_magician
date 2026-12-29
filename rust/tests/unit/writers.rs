use super::*;

#[test]
fn nul_records_count_unique_writable_inodes_only() {
    let input=b"p123\0cworker\0\nf7\0au\0tREG\0D0x100\0i44\0n/a\0\nf8\0aw\0tREG\0D0x100\0i44\0n/a\0\nf9\0ar\0tREG\0D0x100\0i45\0n/b\0\n";
    let a = opened(input);
    assert_eq!(a.len(), 1);
    assert_eq!(a[&(256, 44)].as_ref().unwrap().0, 123);
    let shared = [
        &input[..],
        b"p456\0cother\0\nf3\0aw\0tREG\0D0x100\0i44\0n/a\0\n",
    ]
    .concat();
    assert!(opened(&shared)[&(256, 44)].is_none());
}

#[test]
fn identity_changes_and_shrink_are_not_growth() {
    let old = BTreeMap::from([(
        "1:2".to_owned(),
        (8, "worker".to_owned(), "start".to_owned(), 4096),
    )]);
    let mut current = old.clone();
    current.get_mut("1:2").unwrap().3 = 8192;
    assert_eq!(growth(&old, &current)[0]["bytes"], 4096);
    assert!(growth(&current, &old).is_empty());
    current.get_mut("1:2").unwrap().2 = "other".into();
    assert!(growth(&old, &current).is_empty());
    assert!(growth(&old, &BTreeMap::new()).is_empty());
}

#[test]
fn closed_new_or_reused_files_make_their_device_uncertain() {
    let a = Snapshot::from([("7:42".into(), (5, "python".into(), "first".into(), 20))]);
    let mut b = a.clone();
    assert!(changed_owners(&a, &b).is_empty());
    b.get_mut("7:42").unwrap().2 = "second".into();
    assert!(changed_owners(&a, &b).contains(&7));
    assert!(changed_owners(&a, &Snapshot::new()).contains(&7));
    assert!(changed_owners(&Snapshot::new(), &b).contains(&7));
}
