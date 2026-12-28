use super::*;
#[test]
fn stalled_directory_does_not_block_siblings() {
    let (release, wait) = mpsc::channel();
    let result = bounded_call(
        Some(Instant::now() + Duration::from_millis(100)),
        move || {
            let _ = wait.recv_timeout(Duration::from_secs(5));
            Ok(())
        },
    );
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert_eq!(bounded_call(None, || Ok(17)).unwrap(), 17);
    let _ = release.send(());
}
