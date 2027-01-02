use super::*;
use rustix::fs::{renameat_with, unlinkat, AtFlags, RenameFlags, CWD};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Seek};
use std::os::unix::ffi::OsStrExt;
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

fn ok_bkt(s: &str) -> bool {
    !s.is_empty()
        && s != "wa-test-evidence"
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}

fn hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn holds(u: &Path) -> Result<()> {
    let h = optional(&state().join("evidence-holds.json"), json!({}))?;
    for p in h.as_object().context("holds")?.keys().map(Path::new) {
        ensure!(!u.starts_with(p) && !p.starts_with(u), "KEEP");
    }
    Ok(())
}

fn sealed(f: &File) -> bool {
    // FS_IOC_MEASURE_VERITY: a successful measurement requires an immutable verity inode.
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

fn hash(mut r: impl Read) -> Result<(String, u64)> {
    let mut h = Sha256::new();
    let n = io::copy(&mut r, &mut h)?;
    Ok((format!("{:x}", h.finalize()), n))
}

fn cloud(a: &[&str]) -> Command {
    let mut c = Command::new("/usr/bin/timeout");
    c.args(["-k", "5s", "120s", "gcloud"]).args(a);
    c
}

fn desc(k: &str, u: &str) -> Result<Value> {
    let out = output(&mut cloud(&[
        "storage",
        k,
        "describe",
        u,
        "--raw",
        "--format=json",
    ]))?;
    Ok(serde_json::from_str(&out)?)
}

fn bkt_ok(b: &str) -> Result<Value> {
    let v = desc("buckets", b)?;
    let (i, p) = (&v["iamConfiguration"], &v["retentionPolicy"]);
    let ok = i["publicAccessPrevention"] == "enforced"
        && i["uniformBucketLevelAccess"]["enabled"] == true
        && p["isLocked"] == true
        && p["retentionPeriod"]
            .as_str()
            .context("retention")?
            .parse::<u64>()?
            >= 604800;
    ensure!(ok, "private retention unavailable");
    Ok(p.clone())
}

fn cat_hash(u: &str) -> Result<(String, u64)> {
    let mut c = cloud(&["storage", "cat", u])
        .stdout(Stdio::piped())
        .spawn()?;
    let out = c.stdout.take().context("missing stdout")?;
    let r = hash(out)?;
    ensure!(c.wait()?.success(), "download failed");
    Ok(r)
}

fn stamp(f: &File) -> Result<Value> {
    let m = f.metadata()?;
    Ok(json!([artifact_key(f)?, m.len(), m.modified()?]))
}

fn stat8(m: &fs::Metadata) -> Result<Value> {
    let ns = |s: i64, n: i64| {
        s.checked_mul(1_000_000_000)
            .and_then(|v| v.checked_add(n))
            .context("time")
    };
    Ok(json!([
        m.dev(),
        m.ino(),
        m.mode(),
        m.len(),
        ns(m.mtime(), m.mtime_nsec())?,
        ns(m.ctime(), m.ctime_nsec())?,
        m.nlink(),
        m.uid()
    ]))
}

fn no_writers(t: &Path) -> Result<()> {
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("open_writers_unverifiable: {t:?}");
    #[cfg(target_os = "linux")]
    for e in fs::read_dir("/proc").context("open_writers_unverifiable")? {
        let p = e?.path();
        if !p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        if let Ok(c) = fs::read_link(p.join("cwd")) {
            ensure!(!c.starts_with(t), "open writer");
        }
        for fd in fs::read_dir(p.join("fd")).into_iter().flatten().flatten() {
            if let Ok(l) = fs::read_link(fd.path()) {
                let s = l.to_string_lossy();
                let raw = s.strip_suffix(" (deleted)").unwrap_or(&s);
                ensure!(!Path::new(raw).starts_with(t), "open writer");
            }
        }
    }
    #[cfg(target_os = "linux")]
    Ok(())
}

fn artifact(u: &Path, c: &Value) -> Result<File> {
    ensure!(
        c["kind"] == "build"
            && c["disposable"] == true
            && c["root"] == json!(u)
            && c["identity"] == identity(u)?,
        "undeclared unit"
    );
    holds(u)?;
    let mut it = fs::read_dir(u)?;
    let e = it.next().context("empty")??;
    ensure!(
        e.file_name() == "artifact" && it.next().is_none(),
        "mixed build"
    );
    let f = open(&e.path(), OFlags::RDONLY)?;
    let m = f.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && m.dev() == u.metadata()?.dev(),
        "invalid artifact"
    );
    ensure!(artifact_key(&f)? == c["artifact"], "artifact replaced");
    Ok(f)
}

fn parse_parts(en: &Value, u: &Path) -> Result<(Tree, Vec<Value>, bool)> {
    let ps = en["parts"].as_array().context("parts")?;
    ensure!(
        en["source"].as_str().map(Path::new) == Some(u) && !ps.is_empty(),
        "source"
    );
    let (mut exp, mut proofs, mut tar) = (Tree::new(), vec![], None);
    for pt in ps {
        let pr = &pt["proof"];
        let (obj, g) = pr["uri"]
            .as_str()
            .context("uri")?
            .split_once('#')
            .context("gen")?;
        let (bk, k) = obj
            .strip_prefix("gs://")
            .context("gs")?
            .split_once('/')
            .context("key")?;
        ensure!(
            pt["source"].as_str().map(Path::new) == Some(u)
                && ok_bkt(bk)
                && !k.is_empty()
                && g.parse::<u64>()? > 0
                && pr["size"].as_u64().is_some()
                && pr["sha256"].as_str().is_some_and(hex64),
            "bad proof"
        );
        let mut keys = BTreeSet::new();
        for (rel, sp) in pt["members"].as_object().context("members")? {
            ensure!(
                !rel.is_empty()
                    && !rel.contains('\0')
                    && Path::new(rel)
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                "bad path"
            );
            let ty = sp["type"].as_str().context("type")?;
            let t = match ty {
                "0" | "2" | "5" => true,
                "file" | "dir" | "symlink" => false,
                _ => anyhow::bail!("unsupported type"),
            };
            ensure!(tar.replace(t).is_none_or(|p| p == t), "mixed format");
            let no_sha = sp.get("sha256").is_none_or(Value::is_null);
            let no_link = if t {
                sp["link"].as_str() == Some("")
            } else {
                sp["link"].is_null()
            };
            let stat_len = if t { 8 } else { 4 };
            ensure!(
                sp["mode"].as_u64().is_some()
                    && sp["stat"].as_array().is_some_and(
                        |a| a.len() == stat_len && a.iter().all(|v| v.is_i64() || v.is_u64())
                    ),
                "bad stat"
            );
            let valid = match ty {
                "0" | "file" => sp["sha256"].as_str().is_some_and(hex64) && no_link,
                "5" | "dir" => no_sha && no_link,
                _ => no_sha && sp["link"].is_string(),
            };
            ensure!(valid, "bad member");
            ensure!(exp.insert(rel.clone(), sp.clone()).is_none(), "dup");
            keys.insert(rel.as_str());
        }
        match &pr["members"] {
            Value::Number(n) => ensure!(n.as_u64() == Some(keys.len() as u64), "count"),
            Value::Array(a) => {
                let got: BTreeSet<_> = a
                    .iter()
                    .map(|v| v.as_str().context("m"))
                    .collect::<Result<_>>()?;
                ensure!(got == keys && a.len() == keys.len(), "members");
            }
            _ => anyhow::bail!("members"),
        }
        proofs.push(pr.clone());
    }
    if let Some(m) = en.get("members").and_then(Value::as_u64) {
        ensure!(m == exp.len() as u64, "total");
    }
    if let Some(a) = en.get("archives") {
        ensure!(a == &Value::Array(proofs.clone()), "archives");
    }
    Ok((exp, proofs, tar.unwrap_or(false)))
}

fn verify_cloud(proofs: &[Value]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for pr in proofs {
        let uri = pr["uri"].as_str().context("uri")?;
        let (obj, g) = uri.split_once('#').context("gen")?;
        let key = obj.strip_prefix("gs://").context("gs")?;
        let bk = format!("gs://{}", key.split('/').next().unwrap_or_default());
        let (sz, sha) = (
            pr["size"].as_u64().context("size")?,
            pr["sha256"].as_str().context("sha")?,
        );
        if seen.insert(bk.clone()) {
            bkt_ok(&bk)?;
        }
        let meta = desc("objects", obj)?;
        ensure!(
            meta["generation"].as_str().context("gen")?.parse::<u64>()? == g.parse::<u64>()?,
            "gen mismatch"
        );
        if let Some(s) = meta["size"].as_str() {
            ensure!(s.parse::<u64>()? == sz, "size mismatch");
        }
        let (got, n) = cat_hash(uri)?;
        ensure!(n == sz && got == sha, "recovery mismatch");
    }
    Ok(())
}

fn verify_exact(p: &Path, en: &Value, exp: &Tree, age: u64, tar: bool, staged: bool) -> Result<()> {
    identity(p)?;
    let m = fs::symlink_metadata(p)?;
    let id_ok = match en["identity"].as_array().map(Vec::len) {
        Some(2) => json!([m.dev(), m.ino()]) == en["identity"],
        Some(8) => {
            let live = stat8(&m)?;
            if staged {
                // Renaming the unit directory into staging updates its own ctime (..).
                live.as_array()
                    .zip(en["identity"].as_array())
                    .is_some_and(|(a, b)| {
                        a.len() == 8
                            && b.len() == 8
                            && a.iter()
                                .zip(b)
                                .enumerate()
                                .all(|(i, (x, y))| i == 5 || x == y)
                    })
            } else {
                live == en["identity"]
            }
        }
        _ => anyhow::bail!("identity"),
    };
    ensure!(
        id_ok && m.modified()?.elapsed()?.as_secs() >= age,
        "identity/age"
    );
    no_writers(p)?;
    fn walk(r: &Path, d: &Path, dev: u64, age: u64, tar: bool, out: &mut Tree) -> Result<()> {
        for e in fs::read_dir(d)? {
            let p = e?.path();
            ensure!(p.file_name() != Some(".git".as_ref()), "git marker");
            let m = fs::symlink_metadata(&p)?;
            ensure!(
                m.dev() == dev && m.modified()?.elapsed()?.as_secs() >= age,
                "boundary/age"
            );
            let rel = p.strip_prefix(r)?.to_str().context("utf8")?.to_owned();
            let (k, l, s) = if m.is_dir() {
                (
                    if tar { "5" } else { "dir" },
                    if tar { json!("") } else { Value::Null },
                    None,
                )
            } else if m.is_symlink() {
                (
                    if tar { "2" } else { "symlink" },
                    json!(fs::read_link(&p)?.to_str().context("utf8")?),
                    None,
                )
            } else if m.is_file() {
                ensure!(m.nlink() == 1, "hardlink");
                let f = open(&p, OFlags::RDONLY)?;
                ensure!(sealed(&f), "no immutable write barrier");
                (
                    if tar { "0" } else { "file" },
                    if tar { json!("") } else { Value::Null },
                    Some(hash(f)?.0),
                )
            } else {
                anyhow::bail!("unsupported type");
            };
            let st = if tar {
                stat8(&m)?
            } else {
                json!([m.dev(), m.ino(), m.len(), m.mtime() as u64])
            };
            let mode = if tar { m.mode() & 0o7777 } else { m.mode() };
            let mut v = json!({"type": k, "mode": mode, "stat": st, "link": l});
            if let Some(h) = s {
                v["sha256"] = json!(h);
            } else if !tar {
                v["sha256"] = Value::Null;
            }
            out.insert(rel, v);
            if m.is_dir() {
                walk(r, &p, dev, age, tar, out)?;
            }
        }
        Ok(())
    }
    let mut live = Tree::new();
    walk(p, p, m.dev(), age, tar, &mut live)?;
    ensure!(&live == exp, "tree mismatch");
    Ok(())
}

fn exact_tx_id(name: &str, u: &Path, dev: u64, ino: u64) -> String {
    let mut h = Sha256::new();
    h.update(u.as_os_str().as_bytes());
    h.update(b"\0");
    h.update(dev.to_le_bytes());
    h.update(ino.to_le_bytes());
    let dig = format!("{:x}", h.finalize());
    let short: String = name.chars().take(48).collect();
    format!("{short}-{}", &dig[..16])
}

fn retire(
    u: &Path,
    sc: &Path,
    dir: &Path,
    proof: Option<&Value>,
    exact: Option<&Value>,
) -> Result<Value> {
    let pending = dir.join("pending.json");
    let base = u
        .file_name()
        .context("unit name")?
        .to_str()
        .context("utf8")?;
    let (_lk, id, idv, rec, hf, cl, ex) = if let Some(en) = exact {
        let age = match en.get("min_age_secs") {
            None | Some(Value::Null) => 14400,
            Some(v) => v.as_u64().context("min_age_secs")?,
        };
        ensure!(age >= 14400, "age");
        let (exp, ps, tar) = parse_parts(en, u)?;
        holds(u)?;
        verify_exact(u, en, &exp, age, tar, false)?;
        verify_cloud(&ps)?;
        let lk = lock(&state().join("evidence-holds.lock"), 0)?;
        holds(u)?;
        verify_exact(u, en, &exp, age, tar, false)?;
        let m = fs::symlink_metadata(u)?;
        let tx_id = exact_tx_id(base, u, m.dev(), m.ino());
        (
            lk,
            tx_id,
            en["identity"].clone(),
            json!(ps),
            None,
            Value::Null,
            Some((en, exp, age, tar)),
        )
    } else {
        let c = read(&state().join("builds").join(base)).context("undeclared")?;
        let f = artifact(u, &c)?;
        let age = f.metadata()?.modified()?.elapsed()?;
        ensure!(age >= Duration::from_secs(14400), "under four hours");
        ensure!(sealed(&f), "no immutable write barrier");
        let o = stamp(&f)?;
        let mf = proof.unwrap_or(&Value::Null);
        let r = if proof.is_some() || age <= Duration::from_secs(172800) {
            let name = read(&state().join("recovery.json"))?["bucket"]
                .as_str()
                .context("bucket")?
                .to_owned();
            ensure!(ok_bkt(&name), "invalid recovery bucket");
            let (bkt, url) = (format!("gs://{name}"), format!("gs://{name}/diskm/{base}"));
            let pol = bkt_ok(&bkt)?;
            if mf.is_null() {
                let status = cloud(&["storage", "cp", "--no-clobber", "-", &url])
                    .stdin(f.try_clone()?)
                    .stdout(Stdio::null())
                    .status()?;
                ensure!(status.success(), "upload failed");
            }
            let gen: u64 = desc("objects", &url)?["generation"]
                .as_str()
                .context("gen")?
                .parse()?;
            ensure!(
                mf.is_null() || mf["entries"][base]["generation"] == gen,
                "gen mismatch"
            );
            let pin = format!("{url}#{gen}");
            let (rem, _) = cat_hash(&pin)?;
            (&f).rewind()?;
            let dig = hash(&f)?.0;
            ensure!(rem == dig, "recovery mismatch");
            json!({"uri": pin, "sha256": dig, "retention": pol})
        } else {
            json!("expired_disposable")
        };
        let lk = lock(&state().join("evidence-holds.lock"), 0)?;
        ensure!(stamp(&artifact(u, &c)?)? == o, "changed");
        (lk, base.to_owned(), o, r, Some(f), c, None)
    };
    let stg = directory(&sc.join(".diskm-retired"))?.join(format!("{id}-{}", now()));
    fs::DirBuilder::new().mode(0o700).create(&stg)?;
    let moved = stg.join("unit");
    let dest = stg.join(if ex.is_some() { "unit" } else { "artifact" });
    let mut tx = json!({
        "id": id,
        "unit": u,
        "staged": dest,
        "identity": idv,
        "recovery": rec,
        "before": free(sc)?,
        "state": "intent"
    });
    save(&pending, &tx)?;
    let sf = File::open(&stg)?;
    renameat_with(CWD, u, &sf, "unit", RenameFlags::NOREPLACE)?;
    sf.sync_all()?;
    if let Some((en, exp, age, tar)) = ex {
        verify_exact(&moved, en, &exp, age, tar, true)?;
        tx["state"] = json!("committing");
        save(&pending, &tx)?;
        verify_exact(&moved, en, &exp, age, tar, true)?;
        fs::remove_dir_all(&moved)?;
    } else {
        ensure!(identity(&moved)? == cl["identity"], "pending replacement");
        renameat_with(
            &sf,
            "unit/artifact",
            &sf,
            "artifact",
            RenameFlags::NOREPLACE,
        )?;
        sf.sync_all()?;
        let ok = || -> Result<()> {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK;
            let s = File::from(openat(&sf, "artifact", flags, Mode::empty())?);
            ensure!(
                stamp(&s)? == idv && s.metadata()?.nlink() == 1 && sealed(&s),
                "changed"
            );
            Ok(())
        };
        ok()?;
        unlinkat(&sf, "unit", AtFlags::REMOVEDIR)?;
        sf.sync_all()?;
        tx["state"] = json!("committing");
        save(&pending, &tx)?;
        ok()?;
        unlinkat(&sf, "artifact", AtFlags::empty())?;
        ensure!(
            hf.context("artifact handle")?.metadata()?.nlink() == 0,
            "pending link"
        );
    }
    sf.sync_all()?;
    fs::remove_dir(stg)?;
    finish(tx, dir, sc)
}

fn finish(mut tx: Value, dir: &Path, sc: &Path) -> Result<Value> {
    let id = tx["id"].as_str().context("tx id")?.to_owned();
    let dst = PathBuf::from(tx["staged"].as_str().context("staged")?);
    ensure!(
        fs::symlink_metadata(&dst).is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
        "pending staged {dst:?}"
    );
    let lp = setting(
        "DISK_MAGICIAN_DELETION_LOG",
        ".local/state/disk-magician/deletions.log",
    );
    fs::create_dir_all(lp.parent().context("log path")?)?;
    let mut log = open(&lp, OFlags::RDWR | OFlags::APPEND | OFlags::CREATE)?;
    tx["state"] = json!("removed");
    tx["after"] = json!(free(sc)?);
    let mark = format!("\ttx={id}");
    log.rewind()?;
    let mut seen = false;
    for l in BufReader::new(&log).lines() {
        seen |= l?.ends_with(&mark);
    }
    if !seen {
        let unit = tx["unit"].as_str().context("unit")?;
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
        let (sc, _) = scratch()?;
        let mf = self.manifest.as_deref().map(read).transpose()?;
        ensure!(mf != Some(Value::Null), "invalid manifest");
        let exact = mf
            .as_ref()
            .is_some_and(|m| m["schema"] == "exact-directory-v1");
        let rm = self.root.metadata()?;
        let retired_dir = sc.join(".diskm-retired");
        let ok = self.root.canonicalize()? == self.root
            && rm.is_dir()
            && if self.root == sc.join("runs-v2") {
                private(&rm)
            } else {
                exact
                    && self.root != sc
                    && self.root.starts_with(&sc)
                    && !self.root.starts_with(&retired_dir)
                    && rm.dev() == sc.metadata()?.dev()
                    && rm.uid() == unsafe { libc::geteuid() }
            };
        ensure!(ok, "expected Scratch/runs-v2");
        let limit = self.max_entries.unwrap_or(128);
        ensure!(limit > 0, "empty slice");
        let dir = directory(&state().join("cleanup"))?;
        let _w = lock(&state().join("traversal.lock"), libc::LOCK_NB)?;
        ensure!(
            unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) } == 0,
            "priority"
        );
        let (pending, cursor, key) = (
            dir.join("pending.json"),
            dir.join("cursor.json"),
            identity(&self.root)?,
        );
        let mut tx = optional(&pending, Value::Null)?;
        if !tx.is_null() {
            let st = tx["staged"].as_str().context("staged")?;
            if tx["state"] != "committing" || fs::symlink_metadata(st).is_ok() {
                let record = dir.join(format!("unresolved-{}.json", now()));
                renameat_with(CWD, &pending, CWD, record, RenameFlags::NOREPLACE)?;
                File::open(&dir)?.sync_all()?;
            } else {
                finish(tx.take(), &dir, &sc)?;
            }
        }
        let proof = mf.as_ref().or(self.backup_first.then_some(&Value::Null));
        let saved = optional(&cursor, Value::Null)?;
        let next = saved["next"].as_str().filter(|_| saved["root"] == key);
        let mut units: Vec<_> = fs::read_dir(&self.root)?
            .map(|e| Ok(e?.path()))
            .collect::<io::Result<_>>()?;
        units.sort_unstable();
        let (total, mut held, mut retired, mut reasons, mut n, mut partial) =
            (units.len(), vec![], vec![], json!({}), 0, false);
        for u in units {
            if next.is_some_and(|s| u.as_path() < Path::new(s)) {
                continue;
            }
            if n > 0 && n % limit == 0 {
                save(&cursor, &json!({"root": key, "next": u}))?;
                if self.max_entries.is_some() {
                    partial = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            n += 1;
            let res = if exact {
                let k = u.file_name().and_then(|s| s.to_str()).unwrap_or("");
                mf.as_ref()
                    .and_then(|m| m["entries"].get(k))
                    .context("unsupported unit")
                    .and_then(|e| retire(&u, &sc, &dir, proof, Some(e)))
            } else {
                retire(&u, &sc, &dir, proof, None)
            };
            match res {
                Ok(d) => retired.push(d),
                Err(e) => {
                    reasons[u.to_str().context("utf8")?] = json!(e.to_string());
                    let f = optional(&pending, Value::Null)?;
                    if !f.is_null() {
                        tx = f;
                        partial = true;
                        break;
                    }
                    held.push(u);
                }
            }
        }
        if !partial {
            save(&cursor, &Value::Null)?;
        }
        let result = if partial { "partial" } else { "completed" };
        let report = json!({
            "result": result,
            "entries_this_slice": n,
            "entries_total": total,
            "workers": 1,
            "held": held,
            "reasons": reasons,
            "retired": retired,
            "pending_recovery": tx,
            "physical_deletion": !retired.is_empty(),
            "credited_bytes": 0
        });
        println!("{report}");
        Ok(if partial { 75 } else { 0 })
    }
}
