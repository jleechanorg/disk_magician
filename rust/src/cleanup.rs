use super::*;
use rustix::fs::{renameat_with, unlinkat, AtFlags, RenameFlags, CWD};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::process::Stdio;
type Tree = BTreeMap<String, Value>;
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
    let h = optional(&state().join("evidence-holds.json"), json!({}))?;
    for p in h.as_object().context("holds")?.keys().map(Path::new) {
        ensure!(!unit.starts_with(p) && !p.starts_with(unit), "KEEP");
    }
    Ok(())
}
fn ok_bucket(s: &str) -> bool {
    let ok = |b: u8| b.is_ascii_alphanumeric() || b"-._".contains(&b);
    !s.is_empty() && s != "wa-test-evidence" && s.bytes().all(ok)
}
fn hex64(s: &str) -> bool {
    let ok = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    s.len() == 64 && s.bytes().all(ok)
}
fn sealed(f: &File) -> bool {
    #[cfg(target_os = "linux")]
    unsafe {
        let mut d = [0u16; 34];
        d[1] = 64;
        libc::ioctl(f.as_raw_fd(), 0xc0046686u64 as _, d.as_mut_ptr()) == 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = f;
        false
    }
}
fn hash(mut r: impl Read) -> Result<String> {
    let mut h = Sha256::new();
    io::copy(&mut r, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}
fn stamp(f: &File) -> Result<Value> {
    let m = f.metadata()?;
    Ok(json!([artifact_key(f)?, m.len(), m.modified()?]))
}
fn stage(scratch: &Path, id: &str) -> Result<(PathBuf, File)> {
    let s = directory(&scratch.join(".diskm-retired"))?.join(format!("{id}-{}", now()));
    fs::DirBuilder::new().mode(0o700).create(&s)?;
    let f = File::open(&s)?;
    Ok((s, f))
}
fn no_writers(target: &Path) -> Result<()> {
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("open_writers_unverifiable: {target:?}");
    #[cfg(target_os = "linux")]
    for e in fs::read_dir("/proc").context("open_writers_unverifiable")? {
        let pid = e?.path();
        if pid
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
        {
            if let Ok(c) = fs::read_link(pid.join("cwd")) {
                ensure!(!c.starts_with(target), "open writer");
            }
            for fd in fs::read_dir(pid.join("fd")).into_iter().flatten().flatten() {
                if let Ok(l) = fs::read_link(fd.path()) {
                    let s = l.to_string_lossy();
                    ensure!(
                        !Path::new(s.strip_suffix(" (deleted)").unwrap_or(&s)).starts_with(target),
                        "open writer"
                    );
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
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
    let mut it = fs::read_dir(unit)?;
    let e = it.next().context("empty")??;
    ensure!(
        e.file_name() == "artifact" && it.next().is_none(),
        "mixed build"
    );
    let f = open(&e.path(), OFlags::RDONLY)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file()
            && m.nlink() == 1
            && m.dev() == unit.metadata()?.dev()
            && artifact_key(&f)? == claim["artifact"],
        "invalid artifact"
    );
    Ok(f)
}
fn recover(f: &File, id: &str, manifest: &Value) -> Result<Value> {
    let cfg = read(&state().join("recovery.json"))?;
    let name = cfg["bucket"].as_str().context("missing bucket")?;
    ensure!(ok_bucket(name), "invalid recovery bucket");
    let bucket = format!("gs://{name}");
    let g = |args: &[&str]| {
        let mut c = Command::new("/usr/bin/timeout");
        c.args(["-k", "5s", "120s", "gcloud"]).args(args);
        c
    };
    let desc = |k, u| -> Result<Value> {
        Ok(serde_json::from_str(&output(&mut g(&[
            "storage",
            k,
            "describe",
            u,
            "--raw",
            "--format=json",
        ]))?)?)
    };
    let b = desc("buckets", &bucket)?;
    let (iam, p) = (&b["iamConfiguration"], &b["retentionPolicy"]);
    let sec: u64 = p["retentionPeriod"]
        .as_str()
        .context("retention")?
        .parse()?;
    ensure!(
        iam["publicAccessPrevention"] == "enforced"
            && iam["uniformBucketLevelAccess"]["enabled"] == true
            && p["isLocked"] == true
            && sec >= 604800,
        "private retention unavailable"
    );
    let url = format!("{bucket}/diskm/{id}");
    if manifest.is_null() {
        ensure!(
            g(&["storage", "cp", "--no-clobber", "-", &url])
                .stdin(f.try_clone()?)
                .stdout(Stdio::null())
                .status()?
                .success(),
            "upload failed"
        );
    }
    let gen: u64 = desc("objects", &url)?["generation"]
        .as_str()
        .context("gen")?
        .parse()?;
    ensure!(
        manifest.is_null() || manifest["entries"][id]["generation"] == gen,
        "gen mismatch"
    );
    let pinned = format!("{url}#{gen}");
    let mut cat = g(&["storage", "cat", &pinned])
        .stdout(Stdio::piped())
        .spawn()?;
    let remote = hash(cat.stdout.take().unwrap())?;
    ensure!(cat.wait()?.success(), "download failed");
    let mut local = f;
    local.rewind()?;
    let digest = hash(local)?;
    ensure!(remote == digest, "recovery mismatch");
    Ok(json!({"uri":pinned,"sha256":digest,"retention":p}))
}
fn parse_parts(entry: &Value, unit: &Path) -> Result<(Tree, Vec<Value>)> {
    let parts = entry["parts"].as_array().context("parts")?;
    let u = Some(unit);
    ensure!(
        entry["source"].as_str().map(Path::new) == u && !parts.is_empty(),
        "source/parts"
    );
    let (mut exp, mut proofs) = (Tree::new(), vec![]);
    for part in parts {
        let pr = &part["proof"];
        let (obj, g) = pr["uri"]
            .as_str()
            .context("uri")?
            .split_once('#')
            .context("gen")?;
        let (bkt, k) = obj
            .strip_prefix("gs://")
            .context("gs")?
            .split_once('/')
            .context("key")?;
        ensure!(
            part["source"].as_str().map(Path::new) == u
                && ok_bucket(bkt)
                && !k.is_empty()
                && g.parse::<u64>()? > 0
                && pr["sha256"].as_str().is_some_and(hex64),
            "bad proof"
        );
        let members = part["members"].as_object().context("members")?;
        let (mut keys, mut bytes) = (BTreeSet::new(), 0u64);
        for (rel, sp) in members {
            ensure!(
                !rel.is_empty()
                    && !rel.contains('\0')
                    && Path::new(rel)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                "bad path"
            );
            match sp["type"].as_str().context("type")? {
                "file" => {
                    ensure!(
                        sp["sha256"].as_str().is_some_and(hex64) && sp["link"].is_null(),
                        "bad file"
                    );
                    bytes = bytes.saturating_add(sp["stat"][2].as_u64().context("size")?);
                }
                "dir" => ensure!(sp["sha256"].is_null() && sp["link"].is_null(), "bad dir"),
                "symlink" => ensure!(sp["sha256"].is_null() && sp["link"].is_string(), "bad link"),
                _ => anyhow::bail!("unsupported type"),
            }
            ensure!(exp.insert(rel.clone(), sp.clone()).is_none(), "dup member");
            keys.insert(rel.as_str());
        }
        ensure!(pr["size"].as_u64() == Some(bytes), "size mismatch");
        match &pr["members"] {
            Value::Number(n) => ensure!(n.as_u64() == Some(keys.len() as u64), "member count"),
            Value::Array(a) => {
                let got: BTreeSet<_> = a
                    .iter()
                    .map(|v| v.as_str().context("m"))
                    .collect::<Result<_>>()?;
                ensure!(got == keys && a.len() == keys.len(), "members mismatch");
            }
            _ => anyhow::bail!("missing proof members"),
        }
        proofs.push(pr.clone());
    }
    Ok((exp, proofs))
}
fn walk_exact(root: &Path, dir: &Path, dev: u64, age: u64, out: &mut Tree) -> Result<()> {
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        ensure!(p.file_name() != Some(".git".as_ref()), "git marker");
        let m = fs::symlink_metadata(&p)?;
        ensure!(
            m.dev() == dev && m.modified()?.elapsed()?.as_secs() >= age,
            "boundary/age"
        );
        let rel = p
            .strip_prefix(root)?
            .to_str()
            .context("non-UTF8")?
            .to_owned();
        let (k, l, s) = if m.is_dir() {
            ("dir", Value::Null, Value::Null)
        } else if m.is_symlink() {
            (
                "symlink",
                json!(fs::read_link(&p)?.to_str().context("utf8")?),
                Value::Null,
            )
        } else if m.is_file() {
            ensure!(m.nlink() == 1, "hardlink");
            let f = open(&p, OFlags::RDONLY)?;
            ensure!(sealed(&f), "no immutable write barrier");
            ("file", Value::Null, json!(hash(f)?))
        } else {
            anyhow::bail!("unsupported type");
        };
        let st = [m.dev(), m.ino(), m.len(), m.mtime() as u64];
        out.insert(
            rel,
            json!({"type":k,"mode":m.mode(),"stat":st,"link":l,"sha256":s}),
        );
        if m.is_dir() {
            walk_exact(root, &p, dev, age, out)?;
        }
    }
    Ok(())
}
fn rm_tree(d: &Path) -> Result<()> {
    for e in fs::read_dir(d)? {
        let p = e?.path();
        if fs::symlink_metadata(&p)?.is_dir() {
            rm_tree(&p)?;
        } else {
            fs::remove_file(&p)?;
        }
    }
    Ok(fs::remove_dir(d)?)
}
fn verify_exact(p: &Path, entry: &Value, exp: &Tree, age: u64) -> Result<()> {
    ensure!(identity(p)? == entry["identity"], "identity");
    let m = fs::symlink_metadata(p)?;
    ensure!(m.modified()?.elapsed()?.as_secs() >= age, "age");
    no_writers(p)?;
    let mut live = Tree::new();
    walk_exact(p, p, m.dev(), age, &mut live)?;
    ensure!(&live == exp, "tree mismatch");
    Ok(())
}
fn retire_exact(unit: &Path, scratch: &Path, dir: &Path, entry: &Value) -> Result<Value> {
    let id = unit.file_name().unwrap().to_str().context("non-UTF8")?;
    let age = entry["min_age_secs"].as_u64().unwrap_or(14400);
    ensure!(age >= 14400, "age");
    let (exp, proofs) = parse_parts(entry, unit)?;
    let _holds = lock(&state().join("evidence-holds.lock"), 0)?;
    check_holds(unit)?;
    verify_exact(unit, entry, &exp, age)?;
    let (staging, sf) = stage(scratch, id)?;
    let moved = staging.join("unit");
    let mut tx = json!({"id":id,"unit":unit,"staged":moved,"identity":entry["identity"],"recovery":proofs,"before":free(scratch)?,"state":"intent"});
    let pending = dir.join("pending.json");
    save(&pending, &tx)?;
    renameat_with(CWD, unit, &sf, "unit", RenameFlags::NOREPLACE)?;
    sf.sync_all()?;
    verify_exact(&moved, entry, &exp, age)?;
    tx["state"] = json!("committing");
    save(&pending, &tx)?;
    verify_exact(&moved, entry, &exp, age)?;
    rm_tree(&moved)?;
    sf.sync_all()?;
    fs::remove_dir(staging)?;
    finish(tx, dir, scratch)
}
fn retire(unit: &Path, scratch: &Path, dir: &Path, proof: Option<&Value>) -> Result<Value> {
    let (pending, id) = (
        dir.join("pending.json"),
        unit.file_name().unwrap().to_str().context("non-UTF8")?,
    );
    let claim = read(&state().join("builds").join(id)).context("undeclared")?;
    let f = artifact(unit, &claim)?;
    let age = f.metadata()?.modified()?.elapsed()?;
    ensure!(
        age >= Duration::from_secs(14400) && sealed(&f),
        "age or unsealed"
    );
    let orig = stamp(&f)?;
    let proof = if proof.is_some() || age <= Duration::from_secs(172800) {
        recover(&f, id, proof.unwrap_or(&Value::Null))?
    } else {
        json!("expired_disposable")
    };
    let _holds = lock(&state().join("evidence-holds.lock"), 0)?;
    ensure!(stamp(&artifact(unit, &claim)?)? == orig, "changed");
    let (staging, sf) = stage(scratch, id)?;
    let (moved, dest) = (staging.join("unit"), staging.join("artifact"));
    let mut tx = json!({"id":id,"unit":unit,"staged":dest,"identity":orig,"recovery":proof,"before":free(scratch)?,"state":"intent"});
    save(&pending, &tx)?;
    renameat_with(CWD, unit, &sf, "unit", RenameFlags::NOREPLACE)?;
    ensure!(
        identity(&moved)? == claim["identity"],
        "pending replacement"
    );
    renameat_with(
        &sf,
        "unit/artifact",
        &sf,
        "artifact",
        RenameFlags::NOREPLACE,
    )?;
    sf.sync_all()?;
    let verify = || -> Result<()> {
        let s = File::from(openat(
            &sf,
            "artifact",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        ensure!(
            stamp(&s)? == orig && s.metadata()?.nlink() == 1 && sealed(&s),
            "changed"
        );
        Ok(())
    };
    verify()?;
    unlinkat(&sf, "unit", AtFlags::REMOVEDIR)?;
    sf.sync_all()?;
    tx["state"] = json!("committing");
    save(&pending, &tx)?;
    verify()?;
    unlinkat(&sf, "artifact", AtFlags::empty())?;
    ensure!(f.metadata()?.nlink() == 0, "pending link");
    drop(f);
    sf.sync_all()?;
    fs::remove_dir(staging)?;
    finish(tx, dir, scratch)
}
fn finish(mut tx: Value, dir: &Path, scratch: &Path) -> Result<Value> {
    let id = tx["id"].as_str().context("tx id")?.to_owned();
    let dest = PathBuf::from(tx["staged"].as_str().context("staging path")?);
    ensure!(
        fs::symlink_metadata(&dest).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
        "pending staged {dest:?}"
    );
    let lp = setting(
        "DISK_MAGICIAN_DELETION_LOG",
        ".local/state/disk-magician/deletions.log",
    );
    fs::create_dir_all(lp.parent().context("log path")?)?;
    let mut log = open(&lp, OFlags::RDWR | OFlags::APPEND | OFlags::CREATE)?;
    tx["state"] = json!("removed");
    tx["after"] = json!(free(scratch)?);
    let mut tail = Vec::new();
    log.seek(SeekFrom::Start(log.metadata()?.len().saturating_sub(16384)))?;
    log.read_to_end(&mut tail)?;
    let mark = format!("\ttx={id}");
    if !String::from_utf8_lossy(&tail)
        .lines()
        .any(|l| l.ends_with(&mark))
    {
        let (ts, u) = (now() / 1_000_000_000, tx["unit"].as_str().context("unit")?);
        writeln!(log, "{ts}\tdiskm\tremove_unit\t0\t{u}\t{tx}\ttx={id}")?;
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
        ensure!(
            unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) } == 0,
            "priority"
        );
        let pending = dir.join("pending.json");
        let mut tx = optional(&pending, Value::Null)?;
        if !tx.is_null() {
            let st = tx["staged"].as_str().context("staged")?;
            if tx["state"] != "committing" || fs::symlink_metadata(st).is_ok() {
                renameat_with(
                    CWD,
                    &pending,
                    CWD,
                    dir.join(format!("unresolved-{}.json", now())),
                    RenameFlags::NOREPLACE,
                )?;
                File::open(&dir)?.sync_all()?;
            } else {
                finish(tx.take(), &dir, &scratch)?;
            }
        }
        let manifest = self.manifest.as_deref().map(read).transpose()?;
        ensure!(manifest != Some(Value::Null), "invalid manifest");
        let exact = manifest
            .as_ref()
            .is_some_and(|m| m["schema"] == "exact-directory-v1");
        let proof = manifest
            .as_ref()
            .or(self.backup_first.then_some(&Value::Null));
        let (cursor, key) = (dir.join("cursor.json"), identity(&self.root)?);
        let saved = optional(&cursor, Value::Null)?;
        let next = saved["next"].as_str().filter(|_| saved["root"] == key);
        let mut units: Vec<_> = fs::read_dir(&self.root)?
            .map(|e| Ok(e?.path()))
            .collect::<io::Result<_>>()?;
        units.sort_unstable();
        let (total, mut held, mut retired, mut reasons) = (units.len(), vec![], vec![], json!({}));
        let (mut n, mut partial) = (0, false);
        for unit in units {
            if next.is_some_and(|s| unit.as_path() < Path::new(s)) {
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
            let res = if exact {
                let k = unit.file_name().and_then(|s| s.to_str()).unwrap_or("");
                match manifest.as_ref().and_then(|m| m["entries"].get(k)) {
                    Some(entry) => retire_exact(&unit, &scratch, &dir, entry),
                    None => Err(anyhow::anyhow!("unsupported unit")),
                }
            } else {
                retire(&unit, &scratch, &dir, proof)
            };
            match res {
                Ok(done) => retired.push(done),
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
            save(&cursor, &Value::Null)?;
        }
        println!(
            "{}",
            json!({"result": if partial {"partial"} else {"completed"}, "entries_this_slice":n,"entries_total":total,"workers":1,"held":held,"reasons":reasons,"retired":retired,"pending_recovery":tx,"physical_deletion":!retired.is_empty(),"credited_bytes":0})
        );
        Ok(if partial { 75 } else { 0 })
    }
}
