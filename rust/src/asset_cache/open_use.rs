//! Bounded read-only lsof probe of the cache tree. Missing permissions, command
//! failure, timeout or truncated output are unknown, never evidence of no use.
use std::io::{self,Read};
use std::path::Path;
use std::process::{Command,Stdio};
use std::thread;
use std::time::{Duration,Instant};

const LIMIT:u64=8*1024*1024;
fn read_capped(pipe:impl Read)->io::Result<Vec<u8>>{
    let mut bytes=Vec::new();
    pipe.take(LIMIT+1).read_to_end(&mut bytes)?;
    if bytes.len() as u64>LIMIT {return Err(io::Error::other("lsof output too large"));}
    Ok(bytes)
}
pub(super) struct Probe {
    pub paths:Vec<String>,
    pub complete:bool,
}

pub(super) fn names(cache:&Path)->Result<Probe,String>{
    let mut child=Command::new("lsof").args(["-nP","-F0n","+D"]).arg(cache)
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e|e.to_string())?;
    let out=child.stdout.take().ok_or("missing lsof stdout")?;
    let err=child.stderr.take().ok_or("missing lsof stderr")?;
    let a=thread::spawn(move||read_capped(out));
    let b=thread::spawn(move||read_capped(err));
    let start=Instant::now();
    let status=loop{
        match child.try_wait(){
            Ok(Some(s))=>break Some(s),
            Ok(None)=>(),
            Err(_)=>{let _=child.kill();let _=child.wait();break None;}
        }
        if start.elapsed()>=Duration::from_secs(30){
            let _=child.kill();let _=child.wait();break None;
        }
        thread::sleep(Duration::from_millis(25));
    };
    let out=a.join().map_err(|_|"lsof output reader failed")?.map_err(|e|e.to_string())?;
    let err=b.join().map_err(|_|"lsof error reader failed")?.map_err(|e|e.to_string())?;
    Ok(classify_output(status.and_then(|s|s.code()),&out,&err))
}

/// Nonzero status or stderr never proves complete coverage, but complete name
/// records still establish positive use. The documented rc=1/empty/no-stderr
/// no-match result is the sole exception; never treat a partial record as clear.
fn classify_output(code:Option<i32>,out:&[u8],err:&[u8])->Probe{
    let mut paths=Vec::new();
    let mut fields=out.split(|&b|b==0).peekable();
    let mut malformed=false;
    while let Some(field)=fields.next(){
        let field=field.strip_prefix(b"\n").unwrap_or(field);
        if fields.peek().is_none()&&!field.is_empty(){malformed=true;break;}
        if let Some(raw)=field.strip_prefix(b"n"){
            match std::str::from_utf8(raw){
                Ok(path) if !path.is_empty()=>paths.push(path.to_owned()),
                _=>malformed=true,
            }
        }
    }
    let complete=err.is_empty()&&!malformed&&
        (code==Some(0)&&!paths.is_empty()||code==Some(1)&&out.is_empty());
    Probe{paths,complete}
}


#[cfg(test)]
mod tests {
    use super::classify_output;

    #[test]
    fn nonzero_probe_keeps_positive_paths_without_claiming_complete_coverage() {
        let result=classify_output(Some(1),b"p12\0\nf3\0n/fixture/cache/open\0\n",b"");
        assert_eq!(result.paths,vec!["/fixture/cache/open"]);
        assert!(!result.complete);
        let missing=classify_output(Some(2),b"",b"");
        assert!(missing.paths.is_empty());
        assert!(!missing.complete);
        let no_names=classify_output(Some(1),b"p12\0\n",b"");
        assert!(no_names.paths.is_empty());
        assert!(!no_names.complete);
    }

    #[test]
    fn partial_stderr_and_truncated_names_keep_only_valid_positive_evidence() {
        let result=classify_output(Some(0),b"p12\0\nf3\0n/fixture/cache/open\0\nf4\0n/partial",b"permission denied");
        assert_eq!(result.paths,vec!["/fixture/cache/open"]);
        assert!(!result.complete);
        let invalid=classify_output(Some(0),b"p12\0\nf3\0n/fixture/cache/open\0\nf4\0n\xff\0\n",b"");
        assert_eq!(invalid.paths,vec!["/fixture/cache/open"]);
        assert!(!invalid.complete);
    }

    #[test]
    fn complete_success_and_documented_empty_no_match_remain_distinct_from_errors() {
        let result=classify_output(Some(0),b"p12\0\nf3\0n/fixture/cache/open\0\n",b"");
        assert_eq!(result.paths,vec!["/fixture/cache/open"]);
        assert!(result.complete);
        let no_match=classify_output(Some(1),b"",b"");
        assert!(no_match.paths.is_empty());
        assert!(no_match.complete);
        assert!(!classify_output(Some(0),b"",b"").complete);
        assert!(!classify_output(None,b"",b"").complete);
    }
}
