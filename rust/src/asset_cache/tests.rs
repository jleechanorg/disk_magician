use super::*;
use std::os::unix::fs::PermissionsExt;

const A:&str="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
struct Fixture {
    root:PathBuf, game:PathBuf, cache:PathBuf, repo:PathBuf,
    holds:PathBuf, evidence:PathBuf, pin:String, time:u64,
}
fn command(root:&Path,args:&[&str])->String{
    let out=Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
    assert!(out.status.success(),"{args:?}: {}",String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}
fn init(root:&Path){
    fs::create_dir(root).unwrap();
    command(root,&["init","-q","-b","main"]);
    command(root,&["config","user.name","Fixture"]);
    command(root,&["config","user.email","fixture@example.invalid"]);
}
fn sealed_version(cache:&Path,pin:&str,contents:&[(&str,&[u8])]){
    let dest=cache.join(pin);
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join(".verified"),format!("{pin}\n")).unwrap();
    for (name,bytes) in contents {fs::write(dest.join(name),bytes).unwrap();}
    for entry in fs::read_dir(&dest).unwrap(){fs::set_permissions(entry.unwrap().path(),fs::Permissions::from_mode(0o444)).unwrap();}
    fs::set_permissions(&dest,fs::Permissions::from_mode(0o555)).unwrap();
    for suffix in [".index",".lfs"]{fs::write(cache.join(format!("{pin}{suffix}")),b"fixture sidecar").unwrap();}
}
impl Fixture {
    fn new()->Self{
        let root=std::env::temp_dir().join(format!("diskm-asset-decision-{}-{}",std::process::id(),SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir(&root).unwrap();
        let root=root.canonicalize().unwrap();
        let game=root.join("game");init(&game);
        let cache=game.join(".git/worldai-assets");fs::create_dir(&cache).unwrap();
        fs::write(cache.join("setup.lock"),b"").unwrap();
        sealed_version(&cache,A,&[("layout.json",b"{}")]);
        fs::write(game.join("worldai-assets.lock"),format!("{A}\n")).unwrap();
        fs::create_dir(game.join(".assets")).unwrap();
        std::os::unix::fs::symlink(cache.join(A),game.join(".assets").join(A)).unwrap();
        std::os::unix::fs::symlink(format!(".assets/{A}"),game.join(".worldai-assets")).unwrap();
        command(&game,&["add","worldai-assets.lock",".worldai-assets"]);
        command(&game,&["commit","-qm","game pin"]);
        command(&game,&["update-ref","refs/remotes/origin/main","HEAD"]);
        let asset=root.join("asset-mirror");init(&asset);
        fs::write(asset.join("layout.json"),b"{}").unwrap();
        fs::write(asset.join("paint"),b"verified fixture").unwrap();
        command(&asset,&["add","."]);command(&asset,&["commit","-qm","asset tree"]);
        let pin=command(&asset,&["rev-parse","HEAD"]);
        sealed_version(&cache,&pin,&[("layout.json",b"{}"),("paint",b"verified fixture")]);
        let holds=root.join("evidence-holds.json");fs::write(&holds,b"{}").unwrap();
        let evidence=root.join("consumers.json");
        let time=now()+AGE_FLOOR+10;
        let result=Self{root,game,cache,repo:asset.join(".git"),holds,evidence,pin,time};
        result.write_evidence(time, true, &[]);
        result
    }
    fn write_evidence(&self,time:u64,complete:bool,open:&[&str]){
        let value=json!({"schema":"asset-consumer-evidence/v1","checked_at_unix_seconds":time,
            "ci":{"complete":complete,"pins":[]},"rollback":{"complete":true,"pins":[]},
            "open_use":{"complete":true,"pins":open}});
        fs::write(&self.evidence,value.to_string()).unwrap();
    }
    fn report(&self)->Value{
        make_report(&self.cache,&self.game,&self.evidence,&self.holds,&[self.root.clone()],self.time).unwrap()
    }
    fn row<'a>(&self,value:&'a Value)->&'a Value{
        value["versions"].as_array().unwrap().iter().find(|r|r["pin"]==self.pin).unwrap()
    }
    fn restore(&self)->Value{
        let dest=self.root.join("restore");fs::create_dir(&dest).unwrap();
        restore::verify(&self.cache,&self.pin,&self.repo,&dest,None).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self){
        // Only these generated fixture trees are sealed; make their dirs writable
        // before removing the fixture. No production cleanup function exists.
        fn unseal(p:&Path){
            if let Ok(m)=fs::symlink_metadata(p){
                if m.is_dir()&&!m.file_type().is_symlink(){
                    let _=fs::set_permissions(p,fs::Permissions::from_mode(0o755));
                    if let Ok(entries)=fs::read_dir(p){for e in entries.flatten(){unseal(&e.path());}}
                }
            }
        }
        unseal(&self.root);let _=fs::remove_dir_all(&self.root);
    }
}
fn reason(row:&Value,want:&str)->bool{
    row["reasons"].as_array().unwrap().iter().any(|r|r==want)
}

#[test]
fn whole_version_decision_rechecks_every_hold_and_never_releases_live_store(){
    let f=Fixture::new();
    let proof=f.restore();
    let before=f.report();
    assert_eq!(before["incomplete"],false,"{}",before);
    assert_eq!(before["live_release_allowed"],false);
    assert_eq!(f.row(&before)["live_release_allowed"],false);
    let candidate=cfg!(target_os="linux");
    if candidate {
        assert_eq!(fixture_decision(&before,&before,&proof,&f.pin),"restored_fixture_candidate");
    }else{
        assert!(reason(f.row(&before),"shared_extent_measurement_unavailable"),"macOS extent sharing unproven");
        assert_ne!(fixture_decision(&before,&before,&proof,&f.pin),"restored_fixture_candidate");
    }
    let check_hold=|fresh:&Value|assert_ne!(fixture_decision(&before,fresh,&proof,&f.pin),"restored_fixture_candidate");
    // A pin arriving after the initial report blocks the fresh decision.
    fs::write(f.game.join("worldai-assets.lock"),format!("{}\n",f.pin)).unwrap();
    let outer=f.game.join(".worldai-assets");
    let inner=f.game.join(".assets").join(&f.pin);
    fs::remove_file(&outer).unwrap();
    std::os::unix::fs::symlink(f.cache.join(&f.pin),&inner).unwrap();
    std::os::unix::fs::symlink(format!(".assets/{}",f.pin),&outer).unwrap();
    let fresh=f.report();
    assert_eq!(fresh["incomplete"],false,"{fresh}");
    assert!(reason(f.row(&fresh),"referenced"));check_hold(&fresh);
    fs::write(f.game.join("worldai-assets.lock"),format!("{A}\n")).unwrap();
    fs::remove_file(&outer).unwrap();fs::remove_file(&inner).unwrap();
    std::os::unix::fs::symlink(format!(".assets/{A}"),&outer).unwrap();

    // A producer's actual exclusive flock and staging dir are both protected.
    let hold=fs::OpenOptions::new().write(true).open(f.cache.join("setup.lock")).unwrap();
    assert_eq!(unsafe{flock(hold.as_raw_fd(),2|4)},0);
    let fresh=f.report();assert_eq!(fresh["setup_active"],true);check_hold(&fresh);
    drop(hold);
    let stage=f.cache.join(format!(".{}.partial",f.pin));fs::create_dir(&stage).unwrap();
    let fresh=f.report();assert!(reason(f.row(&fresh),"setup_in_progress_or_partial"));check_hold(&fresh);
    fs::remove_dir(&stage).unwrap();

    // Both an incomplete scan root and absent external evidence preserve the version.
    let fresh=make_report(&f.cache,&f.game,&f.evidence,&f.holds,&[f.root.clone(),f.root.join("missing")],f.time).unwrap();
    assert_eq!(fresh["incomplete"],true);check_hold(&fresh);
    f.write_evidence(f.time,false,&[]);let fresh=f.report();assert_eq!(fresh["incomplete"],true);check_hold(&fresh);
    f.write_evidence(f.time,true,&[]);

    // Hard-link sharing is observable even if a file has zero allocated blocks.
    let duplicate=f.root.join("shared-paint");
    fs::hard_link(f.cache.join(&f.pin).join("paint"),&duplicate).unwrap();
    let fresh=f.report();assert!(reason(f.row(&fresh),"shared_hardlinks"));check_hold(&fresh);
    fs::remove_file(duplicate).unwrap();

    let keep=f.cache.join(&f.pin).join("paint");
    fs::write(&f.holds,json!({(keep.to_str().unwrap()):"manual:fixture"}).to_string()).unwrap();
    let fresh=f.report();assert!(reason(f.row(&fresh),"keep"));check_hold(&fresh);
    fs::write(&f.holds,b"{}").unwrap();

    let actual=now();f.write_evidence(actual,true,&[]);
    let fresh=make_report(&f.cache,&f.game,&f.evidence,&f.holds,&[f.root.clone()],actual).unwrap();
    assert!(reason(f.row(&fresh),"younger_than_four_hours_or_unknown"));check_hold(&fresh);
    f.write_evidence(f.time,true,&[]);

    // A live open descriptor must survive even when external metadata says no open use.
    let opened=File::open(f.cache.join(&f.pin).join("paint")).unwrap();
    let fresh=f.report();
    assert!(f.row(&fresh)["references"].as_array().unwrap().iter().any(|r|r["kind"]=="local_open_use"));
    check_hold(&fresh);drop(opened);

    // Only the isolated generated Linux fixture may exercise the simulated whole-version move.
    // macOS intentionally withholds eligibility until clone-extent coverage exists.
    if candidate {
        let fresh=f.report();
        assert_eq!(fixture_decision(&before,&fresh,&proof,&f.pin),"restored_fixture_candidate","{fresh}");
        let archived=f.root.join("archived-fixture");
        let generated=f.cache.join(&f.pin);
        // This is test-only setup for the next report, not an archive actuator:
        // Linux updates a moved directory's '..' across parents, which needs
        // write permission on the generated sealed directory for a non-root user.
        // Preserve the completed read-only decision, exact bytes and sealed mode.
        let original_mode=fs::metadata(&generated).unwrap().permissions().mode()&0o7777;
        assert_eq!(original_mode,0o555);
        let original_files:Vec<_>=[".verified","layout.json","paint"].into_iter().map(|name|
            (name,fs::read(generated.join(name)).unwrap(),fs::metadata(generated.join(name)).unwrap().permissions().mode())
        ).collect();
        fs::set_permissions(&generated,fs::Permissions::from_mode(original_mode|0o200)).unwrap();
        fs::rename(&generated,&archived).unwrap();
        fs::set_permissions(&archived,fs::Permissions::from_mode(original_mode)).unwrap();
        assert_eq!(fs::metadata(&archived).unwrap().permissions().mode()&0o7777,original_mode);
        assert!(!generated.exists());
        assert_eq!(fs::read_dir(&archived).unwrap().count(),original_files.len());
        for (name,bytes,mode) in original_files {
            assert_eq!(fs::read(archived.join(name)).unwrap(),bytes);
            assert_eq!(fs::metadata(archived.join(name)).unwrap().permissions().mode(),mode);
        }
        assert_eq!(fs::read(archived.join("paint")).unwrap(),fs::read(f.root.join("restore/paint")).unwrap());
        assert!(f.cache.join(format!("{}.index",f.pin)).is_file());
        assert!(f.cache.join(format!("{}.lfs",f.pin)).is_file());
        assert!(f.cache.join(A).is_dir()&&f.repo.is_dir());
        let second=f.report();
        assert_eq!(fixture_decision(&before,&second,&proof,&f.pin),"already_absent");
        assert!(archived.is_dir());
    }
}

#[test]
fn recheck_cannot_drop_scan_root_or_change_input_sources(){
    let f=Fixture::new();
    let before=f.report();let proof=f.restore();
    let extra=f.root.join("unregistered");fs::create_dir(&extra).unwrap();
    fs::write(extra.join("worldai-assets.lock"),format!("{}\n",f.pin)).unwrap();
    fs::create_dir(extra.join(".assets")).unwrap();
    std::os::unix::fs::symlink(f.cache.join(&f.pin),extra.join(".assets").join(&f.pin)).unwrap();
    std::os::unix::fs::symlink(format!(".assets/{}",f.pin),extra.join(".worldai-assets")).unwrap();
    let narrowed=make_report(&f.cache,&f.game,&f.evidence,&f.holds,&[f.game.clone()],f.time).unwrap();
    assert_eq!(fixture_decision(&before,&narrowed,&proof,&f.pin),"hold_coverage_changed");
    let alternate=f.root.join("alternate-holds");fs::write(&alternate,b"{}").unwrap();
    let changed=make_report(&f.cache,&f.game,&f.evidence,&alternate,&[f.root.clone()],f.time).unwrap();
    assert_eq!(fixture_decision(&before,&changed,&proof,&f.pin),"hold_coverage_changed");
}
