use super::*;
use rustix::fs::{renameat_with, unlinkat, AtFlags, RenameFlags, CWD};
use sha2::{Digest, Sha256};
use std::process::Stdio;

#[derive(clap::Args)]
pub struct Sweep {
    #[arg(long)]
    root: PathBuf,
    #[arg(long)]
    manifest: Option<PathBuf>,
    #[arg(long)]
    backup_first: bool,
    #[arg(long)]
    max_entries: Option<usize>,
}

fn check_holds(unit: &Path) -> Result<()> {
    let path = state().join("evidence-holds.json");
    let holds = optional(&path, json!({}))?;
    let entries = holds.as_object().context("invalid holds")?;
    for p in entries.keys().map(Path::new) {
        ensure!(!unit.starts_with(p) && !p.starts_with(unit), "KEEP");
    }
    Ok(())
}
fn artifact(unit: &Path, claim: &Value) -> Result<File> {
    ensure!(
        claim["kind"] == "build"
            && claim["disposable"] == true
            && claim["root"] == json!(unit)
            && claim["identity"] == identity(unit)?,
        "undeclared unit"
    );
    check_holds(unit)?;
    let mut entries = fs::read_dir(unit)?;
    let entry = entries.next().context("empty")??;
    let single = entry.file_name() == "artifact" && entries.next().is_none();
    ensure!(single, "mixed build");
    let f = open(&entry.path(), OFlags::RDONLY)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && m.dev() == unit.metadata()?.dev(),
        "invalid artifact"
    );
    ensure!(artifact_key(&f)? == claim["artifact"], "artifact replaced");
    Ok(f)
}
fn stamp(f: &File) -> Result<Value> {
    let m = f.metadata()?;
    Ok(json!([artifact_key(f)?, m.len(), m.modified()?]))
}
fn sealed(f: &File) -> bool {
    // FS_IOC_MEASURE_VERITY: a successful measurement requires an immutable verity inode.
    #[cfg(target_os = "linux")]
    unsafe {
        let mut digest = [0u16; 34];
        digest[1] = 64;
        libc::ioctl(f.as_raw_fd(), 0xc0046686u64 as _, digest.as_mut_ptr()) == 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = f;
        false
    }
}
fn hash(mut input: impl io::Read) -> Result<String> {
    let mut h = Sha256::new();
    io::copy(&mut input, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}
fn recover(f: &File, id: &str, manifest: &Value) -> Result<Value> {
    let config = read(&state().join("recovery.json"))?;
    let name = config["bucket"].as_str().context("missing bucket")?;
    ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._".contains(c))
            && !name.is_empty()
            && name != "wa-test-evidence",
        "invalid recovery bucket"
    );
    let bucket = format!("gs://{name}");
    let cloud = || {
        let mut cmd = Command::new("/usr/bin/timeout");
        cmd.args(["-k", "5s", "120s", "gcloud"]);
        cmd
    };
    let describe = |kind: &str, url: &str| -> Result<Value> {
        let args = ["storage", kind, "describe", url, "--raw", "--format=json"];
        let data = output(cloud().args(args))?;
        Ok(serde_json::from_str(&data)?)
    };
    let b = describe("buckets", &bucket)?;
    let policy = &b["retentionPolicy"];
    let seconds = policy["retentionPeriod"].as_str().context("retention")?;
    ensure!(
        b["iamConfiguration"]["publicAccessPrevention"] == "enforced"
            && b["iamConfiguration"]["uniformBucketLevelAccess"]["enabled"] == true
            && policy["isLocked"] == true
            && seconds.parse::<u64>()? >= 604800,
        "private retention unavailable"
    );
    let url = format!("{bucket}/diskm/{id}");
    if manifest.is_null() {
        let status = cloud()
            .args(["storage", "cp", "--no-clobber", "-", &url])
            .stdin(f.try_clone()?)
            .stdout(Stdio::null())
            .status()?;
        ensure!(status.success(), "upload failed");
    }
    let meta = describe("objects", &url)?;
    let g = meta["generation"].as_str().context("generation")?;
    let generation = g.parse::<u64>()?;
    ensure!(
        manifest.is_null() || manifest["entries"][id]["generation"] == generation,
        "generation mismatch"
    );
    let pinned = format!("{url}#{generation}");
    let mut cat = cloud()
        .args(["storage", "cat", &pinned])
        .stdout(Stdio::piped())
        .spawn()?;
    let remote = hash(cat.stdout.take().unwrap());
    ensure!(cat.wait()?.success(), "download failed");
    use io::Seek;
    let mut local = f;
    local.rewind()?;
    let digest = hash(local)?;
    ensure!(remote? == digest, "recovery mismatch");
    Ok(json!({"uri":pinned,"sha256":digest,"retention":policy}))
}

fn retire(unit: &Path, scratch: &Path, dir: &Path, proof: Option<&Value>) -> Result<Value> {
    let pending = dir.join("pending.json");
    let id = unit.file_name().unwrap().to_str().context("non-UTF8")?;
    let claim = read(&state().join("builds").join(id)).context("undeclared")?;
    let f = artifact(unit, &claim)?;
    let age = f.metadata()?.modified()?.elapsed()?;
    ensure!(age >= Duration::from_secs(14400), "under four hours");
    let original = stamp(&f)?;
    ensure!(sealed(&f), "no immutable write barrier");
    let proof = if proof.is_some() || age <= Duration::from_secs(172800) {
        recover(&f, id, proof.unwrap_or(&Value::Null))?
    } else {
        json!("expired_disposable")
    };
    let _holds = lock(&state().join("evidence-holds.lock"), 0)?;
    ensure!(stamp(&artifact(unit, &claim)?)? == original, "changed");
    let staging = directory(&scratch.join(".diskm-retired"))?.join(format!("{id}-{}", now()));
    fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let moved = staging.join("unit");
    let dest = staging.join("artifact");
    let before = free(scratch)?;
    let mut tx = json!({"id":id,"unit":unit,"staged":dest,"identity":original,
        "recovery":proof,"before":before,"state":"intent"});
    save(&pending, &tx)?;
    let stage = File::open(&staging)?;
    renameat_with(CWD, unit, &stage, "unit", RenameFlags::NOREPLACE)?;
    ensure!(
        identity(&moved)? == claim["identity"],
        "pending replacement"
    );
    let flag = RenameFlags::NOREPLACE;
    renameat_with(&stage, "unit/artifact", &stage, "artifact", flag)?;
    stage.sync_all()?;
    let verify = || -> Result<()> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let staged = File::from(openat(&stage, "artifact", flags, Mode::empty())?);
        ensure!(
            stamp(&staged)? == original && staged.metadata()?.nlink() == 1 && sealed(&staged),
            "pending changed unit"
        );
        Ok(())
    };
    verify()?;
    unlinkat(&stage, "unit", AtFlags::REMOVEDIR)?;
    stage.sync_all()?;
    tx["state"] = json!("committing");
    save(&pending, &tx)?;
    verify()?;
    unlinkat(&stage, "artifact", AtFlags::empty())?;
    ensure!(f.metadata()?.nlink() == 0, "pending link");
    drop(f);
    stage.sync_all()?;
    fs::remove_dir(staging)?;
    finish(tx, dir, scratch)
}
fn finish(mut tx: Value, dir: &Path, scratch: &Path) -> Result<Value> {
    let id = tx["id"].as_str().context("transaction id")?.to_owned();
    let dest = PathBuf::from(tx["staged"].as_str().context("staging path")?);
    ensure!(
        fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
        "pending staged unit {dest:?}"
    );
    // Only fs-verity volumes have a supported commit path.
    let log = setting(
        "DISK_MAGICIAN_DELETION_LOG",
        ".local/state/disk-magician/deletions.log",
    );
    fs::create_dir_all(log.parent().context("log path")?)?;
    let mut log = open(&log, OFlags::RDWR | OFlags::APPEND | OFlags::CREATE)?;
    tx["state"] = json!("removed");
    tx["after"] = json!(free(scratch)?);
    let unit = tx["unit"].as_str().context("unit")?;
    use std::io::{Read, Seek, SeekFrom};
    let mut tail = Vec::new();
    log.seek(SeekFrom::Start(log.metadata()?.len().saturating_sub(16384)))?;
    log.read_to_end(&mut tail)?;
    let tail = String::from_utf8_lossy(&tail);
    if !tail.lines().any(|l| l.ends_with(&format!("\ttx={id}"))) {
        writeln!(
            log,
            "{}\tdiskm\tremove_unit\t0\t{unit}\t{tx}\ttx={id}",
            now() / 1_000_000_000
        )?;
    }
    log.sync_all()?;
    save(&dir.join(format!("tx-{id}")), &tx)?;
    save(&dir.join("pending.json"), &Value::Null)?;
    Ok(tx)
}
impl Sweep {
    pub fn execute(&self) -> Result<u8> {
        let (scratch, _) = scratch()?;
        ensure!(
            self.root == scratch.join("runs-v2")
                && self.root.canonicalize()? == self.root
                && private(&self.root.metadata()?),
            "expected Scratch/runs-v2"
        );
        let limit = self.max_entries.unwrap_or(128);
        ensure!(limit > 0, "empty slice");
        let dir = directory(&state().join("cleanup"))?;
        let _worker = lock(&state().join("traversal.lock"), libc::LOCK_NB)?;
        let priority = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
        ensure!(priority == 0, "priority");
        let pending = dir.join("pending.json");
        let mut tx = optional(&pending, Value::Null)?;
        if !tx.is_null() {
            let staged = tx["staged"].as_str().context("staging path")?;
            if tx["state"] != "committing" || fs::symlink_metadata(staged).is_ok() {
                let record = dir.join(format!("unresolved-{}.json", now()));
                renameat_with(CWD, &pending, CWD, record, RenameFlags::NOREPLACE)?;
                File::open(&dir)?.sync_all()?;
            } else {
                finish(tx.take(), &dir, &scratch)?;
            }
        }
        let manifest = self.manifest.as_deref().map(read).transpose()?;
        ensure!(manifest != Some(Value::Null), "invalid manifest");
        let proof = manifest
            .as_ref()
            .or(self.backup_first.then_some(&Value::Null));
        let cursor = dir.join("cursor.json");
        let key = identity(&self.root)?;
        let saved = optional(&cursor, Value::Null)?;
        let next = saved["next"].as_str().filter(|_| saved["root"] == key);
        let mut units = fs::read_dir(&self.root)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<io::Result<Vec<_>>>()?;
        units.sort_unstable();
        let total = units.len();
        let (mut held, mut retired, mut reasons) = (Vec::new(), Vec::new(), json!({}));
        let mut n = 0;
        let mut partial = false;
        for unit in units {
            if next.is_some_and(|start| unit.as_path() < Path::new(start)) {
                continue;
            }
            if n > 0 && n % limit == 0 {
                save(&cursor, &json!({"root":key,"next":unit}))?;
                if self.max_entries.is_some() {
                    partial = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            n += 1;
            match retire(&unit, &scratch, &dir, proof) {
                Ok(tx) => retired.push(tx),
                Err(e) => {
                    reasons[unit.to_str().context("non-UTF8")?] = json!(e.to_string());
                    let failed = optional(&pending, Value::Null)?;
                    if !failed.is_null() {
                        tx = failed;
                        partial = true;
                        break;
                    }
                    held.push(unit);
                }
            }
        }
        if !partial {
            save(&cursor, &Value::Null)?
        }
        let result = if partial { "partial" } else { "completed" };
        let report = json!({"result":result,"entries_this_slice":n,"entries_total":total,
            "workers":1,"held":held,"reasons":reasons,"retired":retired,
            "pending_recovery":tx,
            "physical_deletion":!retired.is_empty(),"credited_bytes":0});
        println!("{report}");
        Ok(if partial { 75 } else { 0 })
    }
}
