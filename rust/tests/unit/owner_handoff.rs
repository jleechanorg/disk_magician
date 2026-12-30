use super::*;
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

fn setup() -> (PathBuf, PathBuf, PathBuf) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let base = std::env::var_os("OUTPUT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!(
            "owner-handoff-{}-{}-{}",
            std::process::id(),
            seq,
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
fn accepts_private_recovery_for_reviewed_evidence() {
    let (base, root, run) = setup();
    let manifest = base.join("handoff.json");
    let payload = b"approved sanitized bytes";
    let sha = format!("{:x}", Sha256::digest(payload));
    fs::write(run.join("frame.png"), payload).unwrap();
    fs::write(&manifest, serde_json::to_vec(&serde_json::json!({
        "run": run, "run_key": "run-123-456", "owner_clearance": "producer:archive-and-release-sanitized",
        "files": {"frame.png": {"sha256": sha, "recovery": "private"}}
    })).unwrap()).unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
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
fn producer_inventory_is_digest_bound_and_records_only_declared_files() {
    let (base, root, run) = setup();
    fs::write(run.join("one.png"), b"one").unwrap();
    fs::write(run.join("two.png"), b"two").unwrap();
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    let manifest = state.join("handoff.json");
    let digest = create_sanitized_inventory(
        &run,
        &root,
        "run-123-456",
        &[PathBuf::from("one.png"), PathBuf::from("two.png")],
        &manifest,
        &state,
    )
    .unwrap();
    let loaded = Handoff::load(&manifest, &run, &root).unwrap();
    assert_eq!(loaded.digest, digest);
    assert_eq!(loaded.files.len(), 2);
    assert!(loaded.approved(&state));
    assert_eq!(loaded.files[&PathBuf::from("one.png")].recovery, "private");
}

#[test]
fn producer_inventory_rejects_unlisted_extra_files_without_changing_modes() {
    let (base, root, run) = setup();
    fs::write(run.join("one.png"), b"one").unwrap();
    fs::write(run.join("extra.png"), b"extra").unwrap();
    let mode = fs::metadata(run.join("one.png")).unwrap().mode();
    let state = base.join("state");
    fs::create_dir_all(&state).unwrap();
    let manifest = state.join("handoff.json");
    assert!(create_sanitized_inventory(
        &run,
        &root,
        "run-123-456",
        &[PathBuf::from("one.png")],
        &manifest,
        &state
    )
    .is_err());
    assert!(!manifest.exists());
    assert_eq!(fs::metadata(run.join("one.png")).unwrap().mode(), mode);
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

fn make_tar_entry(name: &str, data: &[u8]) -> Vec<u8> {
    let mut hdr = [0u8; 512];
    let nb = name.as_bytes();
    hdr[..nb.len()].copy_from_slice(nb);
    hdr[100..108].copy_from_slice(b"0000644\0");
    hdr[108..116].copy_from_slice(b"0000000\0");
    hdr[116..124].copy_from_slice(b"0000000\0");
    let sz = format!("{:011o}\0", data.len());
    hdr[124..136].copy_from_slice(sz.as_bytes());
    hdr[136..148].copy_from_slice(b"00000000000\0");
    hdr[148..156].copy_from_slice(b"        ");
    hdr[156] = b'0';
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");
    let cksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    let cs = format!("{cksum:06o}\0 ");
    hdr[148..156].copy_from_slice(cs.as_bytes());
    let mut out = hdr.to_vec();
    out.extend_from_slice(data);
    let pad = (512 - (data.len() % 512)) % 512;
    out.extend(std::iter::repeat_n(0u8, pad));
    out
}

#[test]
fn verifies_tar_stream_members_and_rejects_mismatch() {
    let mut tar = make_tar_entry("./sub/a.png", b"alpha");
    tar.extend(make_tar_entry("b.txt", b"beta"));
    tar.extend(std::iter::repeat_n(0u8, 1024));
    let tar_sha = format!("{:x}", Sha256::digest(&tar));
    let a_sha = format!("{:x}", Sha256::digest(b"alpha"));
    let mut req = BTreeMap::new();
    req.insert("sub/a.png".to_string(), (a_sha.clone(), 5));
    let end = Instant::now() + Duration::from_secs(2);
    crate::run_handoff::verify_tar_stream(tar.as_slice(), &tar_sha, &req, end).unwrap();

    // Wrong archive digest rejected.
    assert!(
        crate::run_handoff::verify_tar_stream(tar.as_slice(), &"0".repeat(64), &req, end).is_err()
    );
    // Missing member rejected.
    req.insert("missing.png".to_string(), (a_sha.clone(), 5));
    assert!(crate::run_handoff::verify_tar_stream(tar.as_slice(), &tar_sha, &req, end).is_err());

    // Trailing non-zero data after EOF zero blocks rejected.
    let mut bad_tail = make_tar_entry("sub/a.png", b"alpha");
    bad_tail.extend(std::iter::repeat_n(0u8, 1024));
    bad_tail.push(1u8);
    let bad_tail_sha = format!("{:x}", Sha256::digest(&bad_tail));
    let mut single = BTreeMap::new();
    single.insert("sub/a.png".to_string(), (a_sha.clone(), 5));
    assert!(crate::run_handoff::verify_tar_stream(
        bad_tail.as_slice(),
        &bad_tail_sha,
        &single,
        end
    )
    .is_err());

    // Shadowing symlink entry at same path rejected.
    let mut shadow = make_tar_entry("sub/a.png", b"alpha");
    let mut sym_hdr = make_tar_entry("sub/a.png", b"");
    sym_hdr[156] = b'2';
    shadow.extend(sym_hdr);
    shadow.extend(std::iter::repeat_n(0u8, 1024));
    let shadow_sha = format!("{:x}", Sha256::digest(&shadow));
    assert!(
        crate::run_handoff::verify_tar_stream(shadow.as_slice(), &shadow_sha, &single, end)
            .is_err()
    );
}

#[test]
fn rejects_conflicting_archive_members_and_protected_stores() {
    let (base, root, run) = setup();
    fs::write(run.join("a.bin"), b"one").unwrap();
    fs::write(run.join("b.bin"), b"two").unwrap();
    let manifest = base.join("conflict.json");
    fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({
            "run": run,
            "run_key": "run-conflict-1",
            "owner_clearance": "owner:ack",
            "archives": { "a": { "uri": "gs://private/unsure-archive-20261228/linux/x/a.tar#1", "sha256": "0".repeat(64) } },
            "files": {
                "a.bin": { "sha256": format!("{:x}", Sha256::digest(b"one")), "recovery": "archive:a:dup.bin" },
                "b.bin": { "sha256": format!("{:x}", Sha256::digest(b"two")), "recovery": "archive:a:dup.bin" }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();
    let h = Handoff::load(&manifest, &run, &root).unwrap();
    assert!(h
        .verify(&run, Instant::now() + Duration::from_secs(2), false)
        .is_err());

    // Protected stores and collision_base DB variants remain rejected even for discard.
    for forbidden in [
        ".codex/log/run.jsonl",
        ".claude/projects/a.jsonl",
        "state.db (1)",
        "MEMORY.md (1)",
    ] {
        let mpath = base.join("forbid.json");
        fs::write(
            &mpath,
            serde_json::to_vec(&serde_json::json!({
                "run": run,
                "run_key": "run-forbid-1",
                "owner_clearance": "owner:ack",
                "allow_discard_only": true,
                "files": { forbidden: { "sha256": format!("{:x}", Sha256::digest(b"x")), "recovery": "discard" } }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&mpath, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            Handoff::load(&mpath, &run, &root).is_err(),
            "must reject {forbidden}"
        );
    }

    // Game asset filenames containing "token" are allowed for discard but rejected for GCS upload.
    let tok_sha = format!("{:x}", Sha256::digest(b"png"));
    let tok_discard = base.join("tok-discard.json");
    fs::write(
        &tok_discard,
        serde_json::to_vec(&serde_json::json!({
            "run": run,
            "run_key": "run-tok-1",
            "owner_clearance": "owner:ack",
            "allow_discard_only": true,
            "files": { "assets/brass_tally_token.png": { "sha256": tok_sha, "recovery": "discard" } }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&tok_discard, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Handoff::load(&tok_discard, &run, &root).is_ok());

    let tok_upload = base.join("tok-upload.json");
    fs::write(
        &tok_upload,
        serde_json::to_vec(&serde_json::json!({
            "run": run,
            "run_key": "run-tok-2",
            "owner_clearance": "owner:ack",
            "files": { "assets/brass_tally_token.png": { "sha256": tok_sha, "recovery": "gs://private/unsure-archive-20261228/linux/x/a.png#1" } }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&tok_upload, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Handoff::load(&tok_upload, &run, &root).is_err());

    // .env template files are allowed for discard only; real .env files and GCS uploads remain rejected.
    let env_discard = base.join("env-template-discard.json");
    fs::write(
        &env_discard,
        serde_json::to_vec(&serde_json::json!({
            "run": run,
            "run_key": "run-env-1",
            "owner_clearance": "owner:ack",
            "allow_discard_only": true,
            "files": {
                "repo/.env.example": { "sha256": tok_sha, "recovery": "discard" },
                "repo/.env.sample": { "sha256": tok_sha, "recovery": "discard" },
                "repo/.env.template": { "sha256": tok_sha, "recovery": "discard" }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&env_discard, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Handoff::load(&env_discard, &run, &root).is_ok());

    for bad_env in ["repo/.env", "repo/.env.local", "repo/.env.production"] {
        let mpath = base.join("env-bad.json");
        fs::write(
            &mpath,
            serde_json::to_vec(&serde_json::json!({
                "run": run,
                "run_key": "run-env-bad",
                "owner_clearance": "owner:ack",
                "allow_discard_only": true,
                "files": { bad_env: { "sha256": tok_sha, "recovery": "discard" } }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&mpath, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            Handoff::load(&mpath, &run, &root).is_err(),
            "must reject {bad_env}"
        );
    }

    let env_upload = base.join("env-template-upload.json");
    fs::write(
        &env_upload,
        serde_json::to_vec(&serde_json::json!({
            "run": run,
            "run_key": "run-env-up",
            "owner_clearance": "owner:ack",
            "files": { "repo/.env.example": { "sha256": tok_sha, "recovery": "gs://private/unsure-archive-20261228/mac/x/a.env#1" } }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&env_upload, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Handoff::load(&env_upload, &run, &root).is_err());

    // Declared named FIFOs pass verify(); undeclared or missing FIFOs are rejected.
    let (fbase, froot, frun) = setup();
    fs::write(frun.join("ok.txt"), b"ok").unwrap();
    let fifo_path = frun.join("actions");
    let c_fifo = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let ok_sha = format!("{:x}", Sha256::digest(b"ok"));

    let undeclared = fbase.join("fifo-undeclared.json");
    fs::write(
        &undeclared,
        serde_json::to_vec(&serde_json::json!({
            "run": frun,
            "run_key": "run-fifo-1",
            "owner_clearance": "owner:ack",
            "allow_discard_only": true,
            "files": { "ok.txt": { "sha256": ok_sha, "recovery": "discard" } }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&undeclared, fs::Permissions::from_mode(0o600)).unwrap();
    let h_bad = Handoff::load(&undeclared, &frun, &froot).unwrap();
    assert!(h_bad
        .verify(&frun, Instant::now() + Duration::from_secs(2), false)
        .is_err());

    let declared = fbase.join("fifo-declared.json");
    fs::write(
        &declared,
        serde_json::to_vec(&serde_json::json!({
            "run": frun,
            "run_key": "run-fifo-2",
            "owner_clearance": "owner:ack",
            "allow_discard_only": true,
            "fifos": ["actions"],
            "files": { "ok.txt": { "sha256": ok_sha, "recovery": "discard" } }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&declared, fs::Permissions::from_mode(0o600)).unwrap();
    let h_ok = Handoff::load(&declared, &frun, &froot).unwrap();
    h_ok.verify(&frun, Instant::now() + Duration::from_secs(2), false)
        .unwrap();

    let extra_decl = fbase.join("fifo-extra.json");
    fs::write(
        &extra_decl,
        serde_json::to_vec(&serde_json::json!({
            "run": frun,
            "run_key": "run-fifo-3",
            "owner_clearance": "owner:ack",
            "allow_discard_only": true,
            "fifos": ["actions", "missing_pipe"],
            "files": { "ok.txt": { "sha256": ok_sha, "recovery": "discard" } }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&extra_decl, fs::Permissions::from_mode(0o600)).unwrap();
    let h_extra = Handoff::load(&extra_decl, &frun, &froot).unwrap();
    assert!(h_extra
        .verify(&frun, Instant::now() + Duration::from_secs(2), false)
        .is_err());
}

#[test]
fn accepts_local_recovery_declared_symlink_and_discard_repo_jsonl() {
    let (base, root, run) = setup();
    let backup = base.join("private_backup");
    fs::create_dir_all(&backup).unwrap();
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o700)).unwrap();
    let kept = b"{\"ok\":true}\n";
    let kept_sha = format!("{:x}", Sha256::digest(kept));
    let kept_bak = backup.join("counts.jsonl");
    fs::write(&kept_bak, kept).unwrap();
    fs::set_permissions(&kept_bak, fs::Permissions::from_mode(0o600)).unwrap();

    fs::write(run.join("counts.jsonl"), kept).unwrap();
    fs::create_dir_all(run.join("assets/repository.git")).unwrap();
    let head_bytes = b"ref: refs/heads/main\n";
    let head_sha = format!("{:x}", Sha256::digest(head_bytes));
    fs::write(run.join("assets/repository.git/HEAD"), head_bytes).unwrap();
    std::os::unix::fs::symlink("/outside/assets", run.join("link")).unwrap();

    let manifest = base.join("handoff.json");
    fs::write(
        &manifest,
        serde_json::to_vec(&serde_json::json!({
            "run": run,
            "run_key": "four-sprite-pilot-123",
            "owner_clearance": "308:CLEAR",
            "symlinks": { "link": "/outside/assets" },
            "files": {
                "counts.jsonl": { "sha256": kept_sha, "recovery": format!("local:{}", kept_bak.display()) },
                "assets/repository.git/HEAD": { "sha256": head_sha, "recovery": "discard" }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).unwrap();

    let h = Handoff::load(&manifest, &run, &root).unwrap();
    h.verify(&run, Instant::now() + Duration::from_secs(2), false)
        .unwrap();

    // Mutating backup permission to world-readable fails verification.
    fs::set_permissions(&kept_bak, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(h
        .verify(&run, Instant::now() + Duration::from_secs(2), false)
        .is_err());

    // Secrets / .env remain unconditionally rejected even with local recovery.
    let env_manifest = base.join("env-handoff.json");
    fs::write(
        &env_manifest,
        serde_json::to_vec(&serde_json::json!({
            "run": run,
            "run_key": "four-sprite-pilot-123",
            "owner_clearance": "308:CLEAR",
            "files": {
                ".env": { "sha256": kept_sha, "recovery": "discard" }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&env_manifest, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Handoff::load(&env_manifest, &run, &root).is_err());
}

#[test]
fn allows_discard_only_xcode_build_db_and_node_modules_fixture_env() {
    let (base, root, run) = setup();
    let sha = format!("{:x}", Sha256::digest(b"fixture"));

    // Allowed ONLY for discard in exact Build/Intermediates.noindex/XCBuildData/build.db*
    // and node_modules/.../fixtures/.../.env paths.
    for ok_path in [
        "dd-ipad/Build/Intermediates.noindex/XCBuildData/build.db",
        "dd-ipad/Build/Intermediates.noindex/XCBuildData/build.db-journal",
        "dd-ipad/Build/Intermediates.noindex/XCBuildData/build.db-wal",
        "dd-ipad/Build/Intermediates.noindex/XCBuildData/build.db-shm",
        "app/node_modules/expo-updates/e2e/fixtures/project_files/.env",
        "node_modules/pkg/__fixtures__/case/.env",
        "app/node_modules/react-native/ReactCommon/react/test_utils/ios/Memory/RCTMemoryUtils.h",
    ] {
        let mpath = base.join("ok-artifact.json");
        fs::write(
            &mpath,
            serde_json::to_vec(&serde_json::json!({
                "run": run,
                "run_key": "run-artifact-ok",
                "owner_clearance": "owner:ack",
                "allow_discard_only": true,
                "files": { ok_path: { "sha256": sha, "recovery": "discard" } }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&mpath, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            Handoff::load(&mpath, &run, &root).is_ok(),
            "must allow discard for {ok_path}"
        );

        // Must NEVER allow uploading these to GCS.
        let up_path = base.join("up-artifact.json");
        fs::write(
            &up_path,
            serde_json::to_vec(&serde_json::json!({
                "run": run,
                "run_key": "run-artifact-up",
                "owner_clearance": "owner:ack",
                "files": { ok_path: { "sha256": sha, "recovery": "gs://private/unsure-archive-20261228/mac/x/f#1" } }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&up_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            Handoff::load(&up_path, &run, &root).is_err(),
            "must reject gs:// upload for {ok_path}"
        );
    }

    // Reject spoofed/broader paths even on discard.
    for bad_path in [
        "Build/Intermediates.noindex/XCBuildData/other.db",
        "Build/XCBuildData/build.db",
        "XCBuildData/build.db",
        "evil.db/Build/Intermediates.noindex/XCBuildData/build.db",
        "Build/Intermediates.noindex/XCBuildData/build.db/nested.txt",
        "app/node_modules/pkg/.env",
        "app/fixtures/project_files/.env",
        "fixtures/node_modules/pkg/.env",
        ".env/node_modules/pkg/fixtures/.env",
        "node_modules/pkg/fixtures/.env/child.txt",
        "app/node_modules/pkg/memory",
        "app/node_modules/pkg/Memory/MEMORY.md",
        "app/node_modules/pkg/memory (1)/a.h",
        "memory/node_modules/pkg/a.h",
        "docs/memory/a.h",
    ] {
        let mpath = base.join("bad-artifact.json");
        fs::write(
            &mpath,
            serde_json::to_vec(&serde_json::json!({
                "run": run,
                "run_key": "run-artifact-bad",
                "owner_clearance": "owner:ack",
                "allow_discard_only": true,
                "files": { bad_path: { "sha256": sha, "recovery": "discard" } }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::set_permissions(&mpath, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            Handoff::load(&mpath, &run, &root).is_err(),
            "must reject {bad_path}"
        );
    }

    // Symlinks targeting/named as these paths must remain rejected.
    let sym_path = base.join("sym-artifact.json");
    fs::write(
        &sym_path,
        serde_json::to_vec(&serde_json::json!({
            "run": run,
            "run_key": "run-artifact-sym",
            "owner_clearance": "owner:ack",
            "allow_discard_only": true,
            "symlinks": { "dd/Build/Intermediates.noindex/XCBuildData/build.db": "/tmp/x" },
            "files": { "ok.txt": { "sha256": sha, "recovery": "discard" } }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&sym_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Handoff::load(&sym_path, &run, &root).is_err());
}

#[test]
fn private_empty_file_still_requires_an_exact_digest() {
    let (base, root, run) = setup();
    fs::write(run.join("empty.txt"), b"").unwrap();
    let manifest = base.join("handoff.json");
    create_sanitized_inventory(
        &run,
        &root,
        "run-1",
        &["empty.txt".into()],
        &manifest,
        &base,
    )
    .unwrap();
    let h = Handoff::load(&manifest, &run, &root).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    h.verify(&run, end, false).unwrap();
    assert!(h.verify(&run, end, true).is_err());
    fs::write(run.join("empty.txt"), b"changed").unwrap();
    assert!(h.verify(&run, end, false).is_err());
}
