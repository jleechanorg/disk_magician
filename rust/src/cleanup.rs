use super::*;
use sha2::{Digest, Sha256};
use std::process::Stdio;

#[derive(clap::Args)]
pub struct Sweep {
    #[arg(long)]
    root: PathBuf,
    #[arg(long)]
    manifest: Option<PathBuf>,
    #[arg(long)]
    max_entries: Option<usize>,
}

fn check_holds(unit: &Path) -> Result<()> {
    let path = state().join("evidence-holds.json");
    if path.try_exists()? {
        let holds = read(&path)?;
        for p in holds.as_object().context("invalid holds")?.keys() {
            ensure!(
                !unit.starts_with(p) && !Path::new(p).starts_with(unit),
                "KEEP"
            );
        }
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
    ensure!(
        entry.file_name() == "artifact" && entries.next().is_none(),
        "mixed build"
    );
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(entry.path())?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && m.dev() == unit.metadata()?.dev(),
        "invalid artifact"
    );
    Ok(f)
}
fn stamp(f: &File) -> Result<Value> {
    let m = f.metadata()?;
    Ok(json!([
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    ]))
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
    let name = config["bucket"]
        .as_str()
        .context("private bucket required")?;
    ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._".contains(c))
            && name != "wa-test-evidence",
        "invalid recovery bucket"
    );
    let bucket = format!("gs://{name}");
    let describe = |kind: &str, url: &str| -> Result<Value> {
        let data = output(Command::new("gcloud").args([
            "storage",
            kind,
            "describe",
            url,
            "--raw",
            "--format=json",
        ]))?;
        Ok(serde_json::from_str(&data)?)
    };
    let b = describe("buckets", &bucket)?;
    let policy = &b["retentionPolicy"];
    ensure!(
        b["iamConfiguration"]["publicAccessPrevention"] == "enforced"
            && policy["isLocked"] == true
            && policy["retentionPeriod"]
                .as_str()
                .context("retention")?
                .parse::<u64>()?
                >= 604800,
        "private retention unavailable"
    );
    let url = format!("{bucket}/diskm/{id}");
    if manifest.is_null() {
        let status = Command::new("gcloud")
            .args(["storage", "cp", "--if-generation-match=0", "-", &url])
            .stdin(f.try_clone()?)
            .stdout(Stdio::null())
            .status()?;
        ensure!(status.success(), "upload failed");
    }
    let meta = describe("objects", &url)?;
    let generation = meta["generation"]
        .as_str()
        .context("generation")?
        .parse::<u64>()?;
    ensure!(
        manifest.is_null() || manifest["entries"][id]["generation"] == generation,
        "generation mismatch"
    );
    let pinned = format!("{url}#{generation}");
    let mut cat = Command::new("gcloud")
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

fn retire(unit: &Path, scratch: &Path, dir: &Path, manifest: &Value) -> Result<Value> {
    let id = unit.file_name().unwrap().to_str().context("non-UTF8")?;
    let claim = read(&state().join("builds").join(id)).context("undeclared")?;
    let f = artifact(unit, &claim)?;
    let age = f.metadata()?.modified()?.elapsed()?;
    ensure!(age >= Duration::from_secs(14400), "under four hours");
    let original = stamp(&f)?;
    ensure!(sealed(&f), "no immutable write barrier");
    let proof = if age <= Duration::from_secs(172800) {
        recover(&f, id, manifest)?
    } else {
        json!("expired_disposable")
    };
    let _holds = lock(&state().join("evidence-holds.lock"), 0)?;
    ensure!(stamp(&artifact(unit, &claim)?)? == original, "changed");
    let staging = directory(&scratch.join(".diskm-retired"))?;
    let dest = staging.join(id);
    ensure!(
        fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
        "pending"
    );
    let before = free(scratch)?;
    let journal = dir.join(format!("tx-{id}"));
    let mut tx = json!({"id":id,"unit":unit,"staged":dest,"identity":original,
        "recovery":proof,"before":before,"state":"intent"});
    save(&journal, &tx)?;
    fs::rename(unit.join("artifact"), &dest)?;
    File::open(&staging)?.sync_all()?;
    let staged = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&dest)?;
    ensure!(
        stamp(&staged)? == original
            && staged.metadata()?.nlink() == 1
            && sealed(&staged)
            && identity(unit)? == claim["identity"]
            && fs::read_dir(unit)?.next().is_none(),
        "pending changed unit"
    );
    let log = setting(
        "DISK_MAGICIAN_DELETION_LOG",
        if cfg!(target_os = "macos") {
            "Library/Logs/disk-magician-deletions.log"
        } else {
            ".local/state/disk-magician/deletions.log"
        },
    );
    fs::create_dir_all(log.parent().context("log path")?)?;
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(log)?;
    fs::remove_dir(unit)?;
    fs::remove_file(&dest)?;
    drop((f, staged));
    ensure!(!dest.try_exists()?, "pending verification");
    tx["state"] = json!("removed");
    tx["after"] = json!(free(scratch)?);
    writeln!(
        log,
        "{}\tdiskm\tremove_unit\t0\t{}\t{tx}",
        now() / 1_000_000_000,
        unit.display()
    )?;
    log.sync_all()?;
    save(&journal, &tx)?;
    Ok(tx)
}
impl Sweep {
    pub fn execute(&self) -> Result<u8> {
        let scratch = scratch()?;
        ensure!(
            self.root == scratch.join("runs") && self.root.canonicalize()? == self.root,
            "expected Scratch/runs"
        );
        let limit = self.max_entries.unwrap_or(128);
        ensure!(limit > 0, "empty slice");
        let dir = directory(&state().join("cleanup"))?;
        let _worker = lock(&dir.join("worker.lock"), libc::LOCK_NB)?;
        ensure!(
            unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 15) } == 0,
            "priority"
        );
        let manifest = self
            .manifest
            .as_deref()
            .map(read)
            .transpose()?
            .unwrap_or(Value::Null);
        let cursor = dir.join("cursor.json");
        let key = identity(&self.root)?;
        let mut next = Value::Null;
        if cursor.try_exists()? {
            let saved = read(&cursor)?;
            if saved["root"] == key {
                next = saved["next"].clone()
            }
        }
        let (mut held, mut retired, mut reasons) = (Vec::new(), Vec::new(), json!({}));
        let mut n = 0;
        let mut partial = false;
        for entry in fs::read_dir(&self.root)? {
            let unit = entry?.path();
            if !next.is_null() && next != json!(unit) {
                continue;
            }
            next = Value::Null;
            if n > 0 && n % limit == 0 {
                save(&cursor, &json!({"root":key,"next":unit}))?;
                if self.max_entries.is_some() {
                    partial = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            match retire(&unit, &scratch, &dir, &manifest) {
                Ok(tx) => retired.push(tx),
                Err(e) => {
                    reasons[unit.to_str().context("non-UTF8")?] = json!(e.to_string());
                    held.push(unit);
                }
            }
            n += 1;
        }
        if !partial {
            save(&cursor, &Value::Null)?
        }
        ensure!(next.is_null(), "frontier changed; restart required");
        let result = if partial { "partial" } else { "completed" };
        let report = json!({"result":result,"entries_this_slice":n,"entries_total":n,
            "workers":1,"held":held,"reasons":reasons,"retired":retired,
            "physical_deletion":!retired.is_empty(),"credited_bytes":0});
        println!("{report}");
        Ok(if partial { 75 } else { 0 })
    }
}
