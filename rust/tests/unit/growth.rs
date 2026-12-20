use super::*;
use std::os::unix::fs::symlink;

#[test]
fn observes_real_files_without_a_registered_host_volume() {
    let root = fs::canonicalize(std::env::temp_dir())
        .unwrap()
        .join(format!("growth-unit-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let run = root.join("run");
    let output = run.join("out");
    let pack = root.join("objects/pack");
    fs::create_dir_all(&output).unwrap();
    fs::create_dir_all(&pack).unwrap();
    let metadata = dir(&run).unwrap();
    let id = [metadata.dev(), metadata.ino()];
    let target = pack.join("tmp_pack_1");
    fs::write(&target, [1; 8192]).unwrap();
    fs::hard_link(&target, pack.join("tmp_rev_2")).unwrap();
    symlink(&target, pack.join("tmp_idx_3")).unwrap();
    fs::write(pack.join("pack-ordinary.pack"), [2; 4096]).unwrap();
    let (value, ok) = sample(&run, &output, &pack, id, || true);
    assert!(ok, "{value}");
    assert_eq!(value["placement"], "in_run");
    assert_eq!(value["temp_files"], 1);
    assert_eq!(
        value["allocated_bytes"],
        fs::metadata(target).unwrap().blocks() * 512
    );
    assert_eq!(
        sample(&run, &root, &pack, id, || true).0["placement"],
        "outside_run"
    );
    assert_eq!(sample(&run, &root, &pack, id, || false).0["gap"], "run");
    let alias = root.join("alias");
    symlink(&run, &alias).unwrap();
    assert_eq!(sample(&run, &alias, &pack, id, || true).0["gap"], "output");
    for i in 0..LIMIT {
        fs::write(pack.join(i.to_string()), []).unwrap();
    }
    assert_eq!(sample(&run, &output, &pack, id, || true).0["gap"], "pack");
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn distinguishes_nested_mounts_on_the_same_device() {
    // procfs mounts its own subtrees read-only on containerized hosts.
    let outer = Path::new("/proc");
    for nested in ["/proc/sys", "/proc/bus", "/proc/irq"] {
        let inner = Path::new(nested);
        if inner.is_dir() && dir(inner).unwrap().dev() == dir(outer).unwrap().dev() {
            let mounted = fs::read_to_string("/proc/self/mountinfo")
                .unwrap()
                .lines()
                .any(|line| line.split_whitespace().nth(4) == Some(nested));
            assert_eq!(same_mount(outer, inner).unwrap(), !mounted);
        }
    }
    assert!(!same_mount(Path::new("/"), outer).unwrap());
}
