//! Restore a Git/LFS tree into one existing empty isolated directory. No fetch,
//! upload, source mutation, eviction, or cleanup. A local copy is not remote durability proof.
use super::{is_pin, real_dir,snapshot_identity,offline_git};
use crate::inventory;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self,File,OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component,Path,PathBuf};
use std::process::{Command,Stdio};

fn git(repo:&Path) -> Command {
    let mut c=offline_git();
    c.arg("--git-dir").arg(repo)
        .env_remove("GIT_INDEX_FILE").env_remove("GIT_WORK_TREE");
    c
}
fn output(mut cmd:Command, description:&str) -> Result<Vec<u8>,String> {
    let out=cmd.output().map_err(|e|format!("{description}: {e}"))?;
    if !out.status.success() { return Err(format!("{description} failed")); }
    Ok(out.stdout)
}
fn git_bytes(repo:&Path,args:&[&str],desc:&str) -> Result<Vec<u8>,String> {
    let mut c=git(repo); c.args(args); output(c,desc)
}
fn text(bytes:Vec<u8>) -> Result<String,String> {
    String::from_utf8(bytes).map_err(|_|"non-UTF8 Git output".into())
}
// Git object lookup by name alone does not guarantee that stored bytes hash to
// that OID. Recompute the typed object hash from the very bytes we will parse;
// do not write objects or use replace refs, filters, lazy fetch, or a worktree.
fn verified_object(repo:&Path,kind:&str,oid:&str)->Result<Vec<u8>,String>{
    if !is_pin(oid){return Err("invalid Git object OID".into());}
    let bytes=git_bytes(repo,&["cat-file",kind,oid],"read pinned Git object")?;
    let mut child=git(repo).args(["hash-object","-t",kind,"--stdin"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().map_err(|e|e.to_string())?;
    let wrote=child.stdin.take().ok_or("missing Git hash input")?.write_all(&bytes);
    let result=child.wait_with_output().map_err(|e|e.to_string())?;
    wrote.map_err(|e|e.to_string())?;
    if !result.status.success()||text(result.stdout)?.trim()!=oid {
        return Err(format!("Git {kind} object content mismatch: {oid}"));
    }
    Ok(bytes)
}

// Parse the hash-verified commit and tree bytes themselves, rather than asking
// ls-tree to reread mutable Git storage after verifying it. Raw SHA-1 tree rows
// carry a mode, one path component, NUL, and the 20-byte child OID.
fn exact_tree(repo:&Path,pin:&str)->Result<Vec<(PathBuf,String,String)>,String>{
    let commit=verified_object(repo,"commit",pin)?;
    let header=commit.split(|&b|b==b'\n').next().ok_or("missing Git commit header")?;
    let root=std::str::from_utf8(header).map_err(|_|"invalid Git commit header")?
        .strip_prefix("tree ").filter(|oid|is_pin(oid)).ok_or("invalid Git commit tree")?;
    let mut pending=vec![(PathBuf::new(),root.to_owned())];
    let mut visited_paths=BTreeSet::new();
    let mut entries=Vec::new();
    while let Some((parent,tree_oid))=pending.pop(){
        if parent.components().count()>128{return Err("Git tree nesting exceeds restore bound".into());}
        let tree=verified_object(repo,"tree",&tree_oid)?;
        if tree.is_empty(){return Err("empty Git directory is unsupported".into());}
        let mut rest=tree.as_slice();
        while !rest.is_empty(){
            let space=rest.iter().position(|&b|b==b' ').ok_or("invalid Git tree mode")?;
            let mode=std::str::from_utf8(&rest[..space]).map_err(|_|"invalid Git tree mode")?;
            let row=&rest[space+1..];
            let nul=row.iter().position(|&b|b==0).ok_or("invalid Git tree name")?;
            let name=std::str::from_utf8(&row[..nul]).map_err(|_|"non-UTF8 Git path")?;
            let name_path=Path::new(name);
            if name.contains('/')||name_path.components().count()!=1||!path_safe(name_path){
                return Err("unsafe Git tree path component".into());
            }
            let rel=parent.join(name_path);
            if !visited_paths.insert(rel.clone()){return Err("duplicate Git tree entry".into());}
            let raw_oid=row.get(nul+1..nul+21).ok_or("truncated Git tree OID")?;
            let oid:String=raw_oid.iter().map(|b|format!("{b:02x}")).collect();
            rest=&row[nul+21..];
            match mode{
                "40000"=>pending.push((rel,oid)),
                "100644"|"100755"=>entries.push((rel,mode.to_owned(),oid)),
                _=>return Err("unsafe/non-regular Git entry".into()),
            }
        }
    }
    entries.sort_by(|a,b|a.0.cmp(&b.0));
    Ok(entries)
}
// Existing symlinks resolve fully, including ancestors. Missing suffixes are
// allowed only below an existing canonical parent and with ordinary names.
fn canonical_storage(path:&Path)->Result<PathBuf,String>{
    match fs::symlink_metadata(path) {
        Ok(_)=>path.canonicalize().map_err(|e|format!("LFS storage alias unresolved: {e}")),
        Err(e) if e.kind()==io::ErrorKind::NotFound=>{
            let name=path.file_name().ok_or("LFS storage has no resolvable parent")?;
            let parent=path.parent().ok_or("LFS storage has no parent")?;
            if !matches!(Path::new(name).components().next(),Some(Component::Normal(_))){return Err("unsafe missing storage suffix".into());}
            Ok(canonical_storage(parent)?.join(name))
        }
        Err(e)=>Err(format!("LFS storage unavailable: {e}"))
    }
}
fn overlap(a:&Path,b:&Path)->bool{a.starts_with(b)||b.starts_with(a)}
fn effective_lfs_storage(repo:&Path)->Result<PathBuf,String>{
    // Git LFS resolves non-absolute lfs.storage relative to the Git repository
    // directory; protect the entire configured base as well as its objects.
    let mut command=git(repo);command.args(["config","--path","--get-all","lfs.storage"]);
    let out=command.output().map_err(|e|e.to_string())?;
    let path=if out.status.success(){
        let raw=text(out.stdout)?;
        let mut lines=raw.lines();
        let value=lines.next().filter(|v|!v.is_empty()).ok_or("empty LFS storage")?;
        if lines.next().is_some(){return Err("ambiguous LFS storage configuration".into());}
        let value=PathBuf::from(value);
        if value.is_absolute(){value}else{repo.join(value)}
    }else if out.status.code()==Some(1) && out.stdout.is_empty() && out.stderr.is_empty(){repo.join("lfs")}
    else{return Err("cannot resolve LFS storage configuration".into());};
    canonical_storage(&path)
}
fn path_safe(path:&Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c|matches!(c,Component::Normal(v) if v != OsStr::new(".git") && v != OsStr::new(".verified")))
}
fn regular(path:&Path) -> Result<fs::Metadata,String> {
    let m=fs::symlink_metadata(path).map_err(|e|format!("missing or unreadable {}: {e}",path.display()))?;
    if !m.is_file() || m.file_type().is_symlink() { return Err(format!("not a regular file: {}",path.display())); }
    Ok(m)
}
fn source_paths(root:&Path,at:&Path,device:u64,paths:&mut BTreeSet<PathBuf>,allow_marker:bool) -> Result<(),String> {
    for entry in fs::read_dir(at).map_err(|e|e.to_string())? {
        let entry=entry.map_err(|e|e.to_string())?;
        let p=entry.path();
        let rel=p.strip_prefix(root).map_err(|_|"source path escaped root")?;
        let m=fs::symlink_metadata(&p).map_err(|e|e.to_string())?;
        if m.dev()!=device { return Err("source crosses filesystem boundary".into()); }
        if allow_marker && rel == Path::new(".verified") {
            regular(&p)?;
            continue;
        }
        if !path_safe(rel) || rel.to_str().is_none() { return Err("unsafe source path".into()); }
        if m.is_dir() && !m.file_type().is_symlink() {
            paths.insert(rel.to_path_buf());
            source_paths(root,&p,device,paths,allow_marker)?;
        } else if m.is_file() && !m.file_type().is_symlink() {
            paths.insert(rel.to_path_buf());
        } else { return Err(format!("unsafe source entry: {}",rel.display())); }
    }
    Ok(())
}
fn read_source_paths(root:&Path,allow_marker:bool) -> Result<BTreeSet<PathBuf>,String> {
    let mut paths=BTreeSet::new();
    source_paths(root,root,fs::symlink_metadata(root).map_err(|e|e.to_string())?.dev(),&mut paths,allow_marker)?;
    Ok(paths)
}

#[derive(Clone,Debug,PartialEq,Eq)]
struct Pointer { oid:String, size:u64 }
fn pointer(bytes:&[u8]) -> Result<Option<Pointer>,String> {
    const HEADER:&str="version https://git-lfs.github.com/spec/v1";
    if !bytes.starts_with(b"version https://git-lfs.github.com/") { return Ok(None); }
    let s=std::str::from_utf8(bytes).map_err(|_|"invalid LFS pointer")?;
    let lines:Vec<_>=s.lines().collect();
    if lines.len()!=3 || lines[0]!=HEADER || s.contains('\r') || !s.ends_with('\n') { return Err("unsupported/malformed LFS pointer".into()); }
    let oid=lines[1].strip_prefix("oid sha256:").ok_or("invalid LFS oid")?;
    if oid.len()!=64 || !oid.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)) {return Err("invalid LFS oid".into());}
    let size=lines[2].strip_prefix("size ").ok_or("invalid LFS size")?.parse().map_err(|_|"invalid LFS size")?;
    Ok(Some(Pointer{oid:oid.to_owned(),size}))
}
fn lfs_hash(repo:&Path,file:&Path) -> Result<Pointer,String> {
    // Git LFS generates the canonical SHA-256/size pointer without changing the file.
    let mut arg=OsString::from("--file="); arg.push(file);
    let mut cmd=git(repo); cmd.args(["lfs","pointer"]).arg(arg);
    pointer(&output(cmd,"git lfs pointer")?)?.ok_or_else(||"missing generated LFS pointer".into())
}
fn ordinary_hash(repo:&Path,file:&Path) -> Result<String,String> {
    let mut cmd=git(repo); cmd.args(["hash-object","--no-filters","--"]).arg(file);
    Ok(text(output(cmd,"git hash-object")?)?.trim().to_owned())
}
fn equal_bytes(a:&Path,b:&Path) -> Result<bool,String> {
    let mut one=File::open(a).map_err(|e|e.to_string())?;
    let mut two=File::open(b).map_err(|e|e.to_string())?;
    let mut x=[0u8;65536];let mut y=[0u8;65536];
    loop {
        // read_exact for each equal-sized chunk after checking length.
        let n=one.read(&mut x).map_err(|e|e.to_string())?;
        if n==0 { return two.read(&mut y[..1]).map(|n|n==0).map_err(|e|e.to_string()); }
        if two.read_exact(&mut y[..n]).is_err() || x[..n]!=y[..n] { return Ok(false); }
    }
}
fn open_new(file:&Path)->Result<File,String>{
    OpenOptions::new().write(true).create_new(true).open(file).map_err(|e|e.to_string())
}
fn copy_blob(repo:&Path,oid:&str,dest:&Path)->Result<u64,String>{
    let mut child=git(repo).args(["cat-file","blob",oid]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e|e.to_string())?;
    let mut stdout=child.stdout.take().ok_or("missing Git stream")?;
    let copied=open_new(dest).and_then(|mut f|io::copy(&mut stdout,&mut f).map_err(|e|e.to_string()));
    drop(stdout);
    let status=child.wait().map_err(|e|e.to_string())?;
    if !status.success(){return Err("Git blob restore failed".into());}
    copied
}
fn copy_lfs(source:&Path,dest:&Path)->Result<u64,String>{
    let mut f=File::open(source).map_err(|e|e.to_string())?;
    io::copy(&mut f,&mut open_new(dest)?).map_err(|e|e.to_string())
}

pub(super) fn verify(cache:&Path,pin:&str,repo:&Path,dest:&Path,lfs_root:Option<&Path>)->Result<Value,String>{
    if !is_pin(pin) {return Err("exact 40-character commit required".into());}
    let cache=real_dir(cache).map_err(|e|e.to_string())?;
    let source=real_dir(&cache.join(pin)).map_err(|e|e.to_string())?;
    if source!=cache.join(pin) {return Err("source path alias".into());}
    let before_facts=inventory::measure(&source).map_err(|e|e.to_string())?;
    if before_facts.incomplete||before_facts.unsafe_entries{return Err("source inventory incomplete".into());}
    let before=snapshot_identity(&fs::symlink_metadata(&source).map_err(|e|e.to_string())?,Some(&before_facts));
    let repo=real_dir(repo).map_err(|e|e.to_string())?;
    let dest=real_dir(dest).map_err(|e|e.to_string())?;
    let dm=fs::symlink_metadata(&dest).map_err(|e|e.to_string())?;
    if dm.uid()!=unsafe{super::geteuid()} || dm.mode()&0o022!=0 {
        return Err("isolated destination must be owned by caller and not writable by group/others".into());
    }
    if dest.starts_with(&cache)||dest.starts_with(&repo)||cache.starts_with(&dest)||repo.starts_with(&dest){
        return Err("restore destination must be separate from source and Git/LFS store".into());
    }
    if fs::read_dir(&dest).map_err(|e|e.to_string())?.next().is_some(){return Err("restore destination must be empty".into());}
    let common=text(git_bytes(&repo,&["rev-parse","--path-format=absolute","--git-common-dir"],"common Git store")?)?;
    let common=real_dir(Path::new(common.trim_end_matches('\n'))).map_err(|e|e.to_string())?;
    if common!=repo{return Err("private restore Git directory cannot be a linked worktree".into());}
    if overlap(&dest,&common){return Err("destination overlaps common Git store".into());}
    let effective=effective_lfs_storage(&common)?;
    let default=canonical_storage(&common.join("lfs"))?;
    let configured_objects=canonical_storage(&effective.join("objects"))?;
    let default_objects=canonical_storage(&default.join("objects"))?;
    let explicit_lfs=lfs_root.map(canonical_storage).transpose()?;
    // Protect configured and default storage, even when an explicit fixture
    // object root is used or when this snapshot contains no LFS entries.
    for storage in [&effective,&default,&configured_objects,&default_objects].into_iter().chain(explicit_lfs.iter()){
        if overlap(&dest,storage){return Err("destination overlaps LFS storage".into());}
    }
    if let Some(root)=&explicit_lfs{real_dir(root).map_err(|e|e.to_string())?;}
    let objects=explicit_lfs.unwrap_or(configured_objects);
    let marker=source.join(".verified");
    regular(&marker)?;
    if fs::read_to_string(marker).map_err(|e|e.to_string())?!=format!("{pin}\n"){return Err("source marker does not match exact pin".into());}
    let commit=text(git_bytes(&repo,&["rev-parse","--verify",&format!("{pin}^{{commit}}")],"exact commit")?)?;
    if commit.trim()!=pin {return Err("Git commit mismatch".into());}
    let entries=exact_tree(&repo,pin)?;
    let expected:BTreeSet<_>=entries.iter().map(|(path,_,_)|path.clone()).collect();
    // Git does not track empty directories; any unlisted directory is also a mismatch.
    let mut exact_paths=expected.clone();
    for path in &expected {
        for parent in path.ancestors().skip(1).filter(|p|!p.as_os_str().is_empty()) {
            exact_paths.insert(parent.to_path_buf());
        }
    }
    if !expected.contains(Path::new("layout.json")) || read_source_paths(&source,true)?!=exact_paths {
        return Err("source path manifest differs from exact Git tree".into());
    }
    let mut files=Vec::new();
    let mut bytes=0u64;
    for (rel,mode,oid) in entries {
        let from=source.join(&rel);
        let to=dest.join(&rel);
        let m=regular(&from)?;
        if (m.mode()&0o111!=0)!=(mode=="100755"){return Err("source executable mode differs from Git".into());}
        let size:u64=text(git_bytes(&repo,&["cat-file","-s",&oid],"Git blob size")?)?.trim().parse().map_err(|_|"invalid Git size")?;
        let lfs=if size<=1024 {
            let blob=verified_object(&repo,"blob",&oid)?;
            if blob.len() as u64!=size{return Err("Git pointer/blob size changed".into());}
            pointer(&blob)?
        }else{None};
        let parent=to.parent().ok_or("destination path")?;
        fs::create_dir_all(parent).map_err(|e|e.to_string())?;
        if parent.canonicalize().map_err(|e|e.to_string())? != parent {
            return Err("destination parent alias".into());
        }
        let actual=if let Some(ref p)=lfs {
            let object=objects.join(&p.oid[..2]).join(&p.oid[2..4]).join(&p.oid);
            let om=regular(&object)?;
            // Do not follow a symlinked object or storage-parent escape.
            let object_real=object.canonicalize().map_err(|e|e.to_string())?;
            let root_real=real_dir(&objects).map_err(|e|e.to_string())?;
            if object_real!=root_real.join(&p.oid[..2]).join(&p.oid[2..4]).join(&p.oid)
                || om.len()!=p.size || lfs_hash(&repo,&object)?!=*p || m.len()!=p.size || lfs_hash(&repo,&from)?!=*p{
                return Err(format!("LFS payload missing/corrupt: {}",rel.display()));
            }
            let n=copy_lfs(&object,&to)?;
            if n!=p.size || lfs_hash(&repo,&to)?!=*p {return Err("restored LFS hash/size mismatch".into());}
            n
        }else{
            if m.len()!=size || ordinary_hash(&repo,&from)?!=oid {return Err(format!("source Git blob mismatch: {}",rel.display()));}
            let n=copy_blob(&repo,&oid,&to)?;
            if n!=size || ordinary_hash(&repo,&to)?!=oid {return Err("restored Git hash/size mismatch".into());}
            n
        };
        if !equal_bytes(&from,&to)? {return Err("restored bytes differ from exact source".into());}
        fs::set_permissions(&to,fs::Permissions::from_mode(if mode=="100755"{0o555}else{0o444})).map_err(|e|e.to_string())?;
        bytes=bytes.checked_add(actual).ok_or("manifest size overflow")?;
        files.push(json!({"path":rel,"size":actual,"git_blob_oid":oid,"mode":mode,
            "lfs_sha256":lfs.map(|p|p.oid)}));
    }
    if read_source_paths(&source,true)?!=exact_paths || read_source_paths(&dest,false)?!=exact_paths {
        return Err("source or restored manifest changed".into());
    }
    let after_facts=inventory::measure(&source).map_err(|e|e.to_string())?;
    let after=snapshot_identity(&fs::symlink_metadata(&source).map_err(|e|e.to_string())?,Some(&after_facts));
    if after_facts.incomplete||after_facts.unsafe_entries||before!=after{return Err("source identity changed during restore".into());}
    Ok(json!({"schema":"asset-cache-restore-proof/v1","pin":pin,"verified":true,"source":source,
        "destination":dest,"local_repository":repo,"total_bytes":bytes,"files":files,"source_identity":after,
        "durable_private_remote_verified":false,"live_release_allowed":false}))
}

pub(super) fn run(args:Vec<OsString>)->Result<(),String>{
    if !(4..=5).contains(&args.len()) {return Err("asset-cache-restore-check CACHE PIN PRIVATE_GIT_DIR EMPTY_DEST [PRIVATE_LFS_OBJECT_ROOT]".into());}
    let pin=args[1].to_str().ok_or("invalid pin")?;
    let result=verify(Path::new(&args[0]),pin,Path::new(&args[2]),Path::new(&args[3]),args.get(4).map(Path::new))?;
    println!("{}",serde_json::to_string_pretty(&result).map_err(|e|e.to_string())?);
    Ok(())
}
