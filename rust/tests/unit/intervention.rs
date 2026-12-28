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
