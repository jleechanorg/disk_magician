use super::{outstanding, Reservation};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "diskm-adm-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn written_bytes_reduce_live_run_budget_and_invalid_roots_count_full() {
    let base = TempDir::new("basic");
    let runs = base.0.join("runs");
    let run = runs.join("20261226").join("repo").join("job");
    fs::create_dir_all(&run).unwrap();
    let payload = run.join("out");
    fs::write(&payload, vec![7u8; 1 << 20]).unwrap();
    let dev = fs::symlink_metadata(&runs).unwrap().dev();

    let full = outstanding("5000000\n", &runs, dev).unwrap();
    let attached = outstanding(&format!("5000000\n{}\n", run.display()), &runs, dev).unwrap();
    let no_newline = outstanding(&format!("5000000\n{}", run.display()), &runs, dev).unwrap();
    let outside = outstanding("5000000\n/etc\n", &runs, dev).unwrap();
    let traversal = outstanding(
        &format!(
            "5000000\n{}/20261226/../20261226/repo/job\n",
            runs.display()
        ),
        &runs,
        dev,
    )
    .unwrap();
    let shallow = outstanding(
        &format!("5000000\n{}/20261226/repo\n", runs.display()),
        &runs,
        dev,
    )
    .unwrap();
    let wrong_dev = outstanding(
        &format!("5000000\n{}\n", run.display()),
        &runs,
        dev.wrapping_add(1),
    )
    .unwrap();

    assert_eq!(full, 5_000_000);
    assert_eq!(no_newline, 5_000_000);
    assert_eq!(outside, 5_000_000);
    assert_eq!(traversal, 5_000_000);
    assert_eq!(shallow, 5_000_000);
    assert_eq!(wrong_dev, 5_000_000);
    assert!(attached <= 5_000_000 - (1 << 20), "attached={attached}");
    assert!(outstanding("junk", Path::new("/x"), dev).is_err());
}

#[test]
fn sparse_files_receive_no_unearned_credit_and_hardlinks_count_once() {
    let base = TempDir::new("sparse-hardlink");
    let runs = base.0.join("runs");
    let run = runs.join("20261226").join("repo").join("job");
    fs::create_dir_all(&run).unwrap();
    let dev = fs::symlink_metadata(&runs).unwrap().dev();

    // 10 MiB sparse file with 0 allocated blocks.
    let sparse = run.join("sparse.bin");
    let file = fs::File::create(&sparse).unwrap();
    file.set_len(10 << 20).unwrap();
    drop(file);
    let sparse_credit = outstanding(&format!("20000000\n{}\n", run.display()), &runs, dev).unwrap();
    assert_eq!(
        sparse_credit, 20_000_000,
        "sparse apparent length must not reduce remaining budget"
    );

    // 1 MiB file linked twice must only subtract ~1 MiB, not ~2 MiB.
    let real = run.join("a.bin");
    fs::write(&real, vec![1u8; 1 << 20]).unwrap();
    fs::hard_link(&real, run.join("b.bin")).unwrap();
    let after_link = outstanding(&format!("5000000\n{}\n", run.display()), &runs, dev).unwrap();
    let used = 5_000_000 - after_link;
    assert!(
        (1 << 20) <= used && used < (3 << 19),
        "expected hardlink counted once (~1 MiB), got used={used}"
    );
}

#[test]
fn attach_root_updates_and_truncates_under_ledger_lock() {
    let base = TempDir::new("attach");
    let dir = base.0.join("run-admission");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("job.1.lease");
    let mut lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    use std::io::Write;
    writeln!(lock, "9000000").unwrap();
    let mut reservation = Reservation {
        dir: dir.clone(),
        path: path.clone(),
        lock,
    };
    let long_root = base
        .0
        .join("runs/20261226/repo/very-long-run-directory-name");
    let short_root = base.0.join("runs/20261226/r/j");
    reservation.attach_root(&long_root).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("9000000\n{}\n", long_root.display())
    );
    reservation.attach_root(&short_root).unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("9000000\n{}\n", short_root.display())
    );
}
