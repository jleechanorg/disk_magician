use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

fn setup() -> (PathBuf, PathBuf, PathBuf) {
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!(
            "owner-handoff-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    fs::create_dir_all(base.join("scratch/runs")).unwrap();
    let root = base.join("scratch").canonicalize().unwrap();
    let run = root.join("runs/example");
    fs::create_dir(&run).unwrap();
    let base = base.canonicalize().unwrap();
    (base, root, run)
}

fn write_manifest(path: &Path, run: &Path, entry: &str, content: &[u8]) {
    let sha = format!("{:x}", Sha256::digest(content));
    fs::write(run.join(entry), content).unwrap();
    fs::write(path, serde_json::to_vec(&serde_json::json!({
        "run": run, "run_key": "run-123-456", "owner_clearance": "coord:owner-ack-1",
        "files": { entry: {"sha256": sha, "recovery": "gs://private/unsure-archive-20261228/linux/test/object.tar#7"} }
    })).unwrap()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn accepts_complete_exact_owner_manifest() {
    let (base, root, run) = setup();
    let manifest = base.join("handoff.json");
    write_manifest(&manifest, &run, "render.png", b"png bytes");
    let h = Handoff::load(&manifest, &run, &root).unwrap();
    h.verify(&run, Instant::now() + Duration::from_secs(2), false)
        .unwrap();
}

#[test]
fn rejects_extra_changed_sensitive_and_out_of_tree_files() {
    let (base, root, run) = setup();
    let manifest = base.join("handoff.json");
    write_manifest(&manifest, &run, "render.png", b"png bytes");
    let h = Handoff::load(&manifest, &run, &root).unwrap();
    fs::write(run.join("extra.png"), b"extra").unwrap();
    assert!(h
        .verify(&run, Instant::now() + Duration::from_secs(2), false)
        .is_err());
    fs::remove_file(run.join("extra.png")).unwrap();
    fs::write(run.join("render.png"), b"changed").unwrap();
    assert!(h
        .verify(&run, Instant::now() + Duration::from_secs(2), false)
        .is_err());
    fs::remove_file(run.join("render.png")).unwrap();
    write_manifest(&manifest, &run, "records.jsonl", b"private");
    assert!(Handoff::load(&manifest, &run, &root).is_err());
}

#[test]
fn rejects_manifest_mutation_and_unsafe_placement() {
    let (base, root, run) = setup();
    let manifest = base.join("handoff.json");
    write_manifest(&manifest, &run, "render.png", b"png bytes");
    let h = Handoff::load(&manifest, &run, &root).unwrap();
    fs::write(&manifest, b"{}").unwrap();
    assert!(h
        .verify(&run, Instant::now() + Duration::from_secs(2), false)
        .is_err());
    fs::write(&manifest, b"{}").unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(Handoff::load(&manifest, &run, &root).is_err());
}
