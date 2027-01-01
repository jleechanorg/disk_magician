use super::capacity;
#[test]
fn reserve_workers_and_enforce_idle_boundaries() {
    assert!(!capacity(9.99, 8, 1, false));
    assert!(capacity(10.0, 8, 1, false));
    assert!(capacity(24.99, 8, 2, false));
    assert!(!capacity(24.99, 8, 3, false));
    assert!(!capacity(24.99, 8, 2, true));
    assert!(capacity(25.0, 8, 3, true));
    assert!(!capacity(99.0, 2, 3, false));
}
