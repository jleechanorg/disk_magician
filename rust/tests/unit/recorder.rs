use super::*;
use std::os::unix::fs::symlink;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let root = std::env::temp_dir().join(format!(
            "diskm-recorder-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    fn proc_root(&self) -> PathBuf {
        self.0.join("proc")
    }

    fn process(&self, tty: &str) -> (PathBuf, PathBuf) {
        let proc = self.proc_root().join("101");
        let server = self.proc_root().join("200");
        fs::create_dir_all(proc.join("fd")).unwrap();
        fs::create_dir_all(&server).unwrap();
        fs::write(server.join("comm"), "tmux: server\n").unwrap();
        // Linux stat fields after comm start with state, ppid, pgrp, session...
        fs::write(
            proc.join("stat"),
            "101 (asciinema) S 200 200 200 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
        )
        .unwrap();
        let cast = self.0.join("run.cast");
        let mut argv = b"/usr/bin/asciinema\0rec\0".to_vec();
        argv.extend_from_slice(cast.as_os_str().as_bytes());
        argv.extend_from_slice(b"\0--title\0test\0");
        fs::write(proc.join("cmdline"), argv).unwrap();
        fs::write(
            proc.join("environ"),
            b"TMUX=/tmp/tmux-1000/default,200,0\0TMUX_PANE=%3\0",
        )
        .unwrap();
        symlink(tty, proc.join("fd/0")).unwrap();
        fs::write(&cast, b"header").unwrap();
        symlink(&cast, proc.join("fd/17")).unwrap();
        (proc, cast)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn reports_only_owned_casts_in_deferred_paths_when_the_old_pane_is_absent() {
    let fx = Fixture::new();
    let (proc, cast) = fx.process("/dev/pts/9 (deleted)");
    let root = fx.proc_root();
    let p = one(
        &root,
        101,
        &[fx.0.clone()],
        Instant::now() + std::time::Duration::from_secs(5),
        &mut |uid, socket, server, pane| {
            assert_eq!(uid, unsafe { libc::geteuid() });
            assert_eq!(socket, Path::new("/tmp/tmux-1000/default"));
            assert_eq!(server, 200);

            assert_eq!(pane, "%3");
            Some(true)
        },
    );
    assert_eq!(p, Some(cast));
    let active = one(
        &root,
        101,
        &[fx.0.clone()],
        Instant::now() + std::time::Duration::from_secs(5),
        &mut |_, _, _, _| Some(false),
    );
    assert_eq!(active, None);
    assert!(proc.exists());
}

#[test]
fn requires_deleted_tty_existing_open_cast_and_candidate_overlap() {
    let fx = Fixture::new();
    let (proc, cast) = fx.process("/dev/pts/9");
    assert_eq!(
        one(
            &fx.proc_root(),
            101,
            &[fx.0.clone()],
            Instant::now() + std::time::Duration::from_secs(5),
            &mut |_, _, _, _| { Some(true) }
        ),
        None
    );
    fs::remove_file(proc.join("fd/0")).unwrap();
    symlink("/dev/pts/9 (deleted)", proc.join("fd/0")).unwrap();
    assert_eq!(
        one(
            &fx.proc_root(),
            101,
            &[fx.0.join("other")],
            Instant::now() + std::time::Duration::from_secs(5),
            &mut |_, _, _, _| Some(true)
        ),
        None
    );
    fs::remove_file(&cast).unwrap();
    assert_eq!(
        one(
            &fx.proc_root(),
            101,
            &[fx.0.clone()],
            Instant::now() + std::time::Duration::from_secs(5),
            &mut |_, _, _, _| { Some(true) }
        ),
        None
    );
}

#[test]
fn query_failure_and_expired_budget_never_report_orphans() {
    let fx = Fixture::new();
    let (proc, _) = fx.process("/dev/pts/9 (deleted)");
    fs::write(proc.join("fd/2"), b"disappearing descriptor").unwrap();
    let roots = std::slice::from_ref(&fx.0);
    assert!(one(
        &fx.proc_root(),
        101,
        roots,
        Instant::now(),
        &mut |_, _, _, _| Some(true)
    )
    .is_none());
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    assert!(
        one(&fx.proc_root(), 101, roots, deadline, &mut |_, _, _, _| {
            None
        })
        .is_none()
    );
    assert!(
        one(&fx.proc_root(), 101, roots, deadline, &mut |_, _, _, _| {
            Some(true)
        })
        .is_some()
    );
    assert_eq!(
        orphaned(&[serde_json::json!({"path":"/fixture"})], Instant::now()).1,
        "deadline"
    );
}

#[test]
fn empty_malformed_or_replaced_server_is_not_proof_of_absence() {
    for output in ["", "200 %", "201 %3", "200 %3\nbad", "200 ?"] {
        assert!(parse_panes(output, 200).is_none());
    }
    let panes = parse_panes("200 %1\n200 %2\n", 200).unwrap();
    assert!(panes.contains("%2"));
    assert!(!panes.contains("%3"));
}
