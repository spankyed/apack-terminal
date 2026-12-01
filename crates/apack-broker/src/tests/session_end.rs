//! How a session ends, on a real broker: a hang-up (its client went away) spares what outlives a
//! terminal and lists it; a `Kill` gives handlers the grace and then ends the whole tree; a shell
//! that exits by itself takes nothing with it.

use std::time::Instant;

use super::*;

/// Grace configured for these brokers: long enough that a 300 ms `SIGHUP` handler finishes well
/// inside it, short enough to keep the tests quick.
const GRACE: Duration = Duration::from_millis(1_500);

fn start_broker(label: &str) -> (tempfile::TempDir, crate::runtime::BrokerHandle) {
    let tmp = tempdir().unwrap();
    let sock = unique_endpoint(tmp.path(), label);
    let mut cfg = BrokerConfig::for_socket(&sock);
    cfg.shard_count = 1;
    cfg.kill_escalate_after = GRACE;
    let handle = BrokerServer::bind(cfg).unwrap().spawn().unwrap();
    (tmp, handle)
}

fn sh_spec(script: String) -> SpawnSpec {
    let mut spec = echo_command_spec("x", None, None);
    spec.argv = vec![String::from("/bin/sh"), String::from("-c"), script];
    spec
}

/// `true` while `pid` is a process that has not exited (a zombie has).
fn running(pid: i32) -> bool {
    let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

/// Polls `cond` until it holds or `within` passes (a bound on a condition, not a synchronisation).
fn eventually(within: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Reads a PID a job wrote to `path` (written once the job is set up, e.g. after its `setsid()`).
fn read_pid(path: &std::path::Path) -> i32 {
    assert!(eventually(Duration::from_secs(5), || std::fs::read_to_string(path)
        .is_ok_and(|s| s.trim().parse::<i32>().is_ok())));
    std::fs::read_to_string(path).unwrap().trim().parse().unwrap()
}

/// SIGKILLs a test's stray processes whatever the outcome.
struct KillOnDrop(Vec<i32>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        for pid in &self.0 {
            let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

/// Attaches an events stream (stream 1) to `session` on `client`.
fn attach_events(client: &mut BrokerClient<interprocess::local_socket::Stream>, session: SessionId) {
    client
        .attach(
            session,
            NonZeroStreamId::new(1).unwrap(),
            SubFlags::from_bits(SubFlags::EVENTS).unwrap(),
            None,
            0,
            FrameCredit { max_frames: 1, max_bytes: 65_536 },
        )
        .unwrap();
}

/// Reads `client`'s frames until `Exited`, returning its survivors' PIDs.
fn exited_survivors(client: &mut BrokerClient<interprocess::local_socket::Stream>) -> Vec<i32> {
    loop {
        if let BrokerMsg::Exited { survivors, .. } = client.recv_frame().expect("Exited before close").msg {
            return survivors.iter().map(|p| p.pid()).collect();
        }
    }
}

/// A job-control shell whose foreground job needs 300 ms on `SIGHUP` to save its state.
fn handler_script(marker: &std::path::Path) -> String {
    format!(
        "set -m; sh -c \"trap 'sleep 0.3; echo saved > {m}; exit 0' HUP; printf 'JOB_READY\\r\\n'; while :; do sleep 0.05; done\"",
        m = marker.display()
    )
}

/// Audit H4: a job's 300 ms `SIGHUP` handler completes whether the session is hung up (its client
/// went away) or killed, because both verbs give the full grace before any `SIGKILL`.
#[test]
fn audit_h4_a_sighup_handler_completes_under_hang_up_and_kill() {
    let (tmp, mut handle) = start_broker("h4-handler");

    // Kill.
    let kill_marker = tmp.path().join("saved-kill");
    let mut c = BrokerClient::connect(handle.socket_path(), &AuthConfig::None, "killer").unwrap();
    let (s_kill, _) = c.spawn(sh_spec(handler_script(&kill_marker))).unwrap();
    assert_eq!(c.wait(s_kill, WaitCondition::Text(String::from("JOB_READY")), 5_000).unwrap(), WaitOutcome::Met);
    c.kill(s_kill).unwrap();
    assert!(
        eventually(GRACE + Duration::from_secs(2), || kill_marker.exists()),
        "a job's SIGHUP handler must complete when its session is killed"
    );

    // Hang-up: the lease holder that spawned it disconnects.
    let hangup_marker = tmp.path().join("saved-hangup");
    let mut owner = BrokerClient::connect(handle.socket_path(), &AuthConfig::None, "owner").unwrap();
    let _ = owner.acquire_lease(LeaseKind::BrokerImmediate).unwrap();
    let (s_hup, _) = owner.spawn(sh_spec(handler_script(&hangup_marker))).unwrap();
    assert_eq!(owner.wait(s_hup, WaitCondition::Text(String::from("JOB_READY")), 5_000).unwrap(), WaitOutcome::Met);
    drop(owner);
    assert!(
        eventually(GRACE + Duration::from_secs(2), || hangup_marker.exists()),
        "a job's SIGHUP handler must complete when its session is hung up"
    );
    drop(c);
    let _ = handle.shutdown();
}

/// Audit H4: a hang-up spares a `nohup` job and a `setsid` child, as a terminal closing does, and
/// lists both in the session's `Exited`.
#[test]
fn audit_h4_hang_up_spares_nohup_and_setsid_jobs_and_lists_them() {
    let (tmp, mut handle) = start_broker("h4-hangup");
    let nohup_file = tmp.path().join("nohup.pid");
    let setsid_file = tmp.path().join("setsid.pid");
    let script = format!(
        "nohup sleep 30 >/dev/null 2>&1 & echo $! > {n}; \
         perl -e 'use POSIX; POSIX::setsid(); open(F, \">\", $ARGV[0]); print F $$; close F; sleep 30' {s} >/dev/null 2>&1 & \
         printf 'READY\\r\\n'; sleep 30",
        n = nohup_file.display(),
        s = setsid_file.display()
    );
    let mut owner = BrokerClient::connect(handle.socket_path(), &AuthConfig::None, "owner").unwrap();
    let _ = owner.acquire_lease(LeaseKind::BrokerImmediate).unwrap();
    let (session, _) = owner.spawn(sh_spec(script)).unwrap();
    assert_eq!(owner.wait(session, WaitCondition::Text(String::from("READY")), 5_000).unwrap(), WaitOutcome::Met);
    let nohup_pid = read_pid(&nohup_file);
    let setsid_pid = read_pid(&setsid_file);
    let _cleanup = KillOnDrop(vec![nohup_pid, setsid_pid]);
    assert!(eventually(Duration::from_secs(5), || running(nohup_pid) && running(setsid_pid)));

    let mut watcher = BrokerClient::connect(handle.socket_path(), &AuthConfig::None, "watcher").unwrap();
    attach_events(&mut watcher, session);
    drop(owner);
    let survivors = exited_survivors(&mut watcher);
    assert!(survivors.contains(&nohup_pid), "the nohup job must be listed as a survivor: {survivors:?}");
    assert!(survivors.contains(&setsid_pid), "the setsid child must be listed as a survivor: {survivors:?}");
    // Past the grace, nothing comes back for them.
    std::thread::sleep(GRACE + Duration::from_millis(300));
    assert!(running(nohup_pid), "a hang-up must not kill a nohup job");
    assert!(running(setsid_pid), "a hang-up must not kill a setsid child");
    drop(watcher);
    let _ = handle.shutdown();
}

/// Audit H4: `Kill` ends the whole tree, a `nohup` job and a `SIGHUP`-ignoring `setsid` child
/// included, within the grace plus a margin.
#[test]
fn audit_h4_kill_ends_nohup_and_setsid_descendants_within_the_grace() {
    let (tmp, mut handle) = start_broker("h4-kill");
    let nohup_file = tmp.path().join("nohup.pid");
    let setsid_file = tmp.path().join("setsid.pid");
    let script = format!(
        "nohup sleep 30 >/dev/null 2>&1 & echo $! > {n}; \
         perl -e 'use POSIX; POSIX::setsid(); $SIG{{HUP}} = q(IGNORE); open(F, \">\", $ARGV[0]); print F $$; close F; sleep 30' {s} >/dev/null 2>&1 & \
         printf 'READY\\r\\n'; sleep 30",
        n = nohup_file.display(),
        s = setsid_file.display()
    );
    let mut c = BrokerClient::connect(handle.socket_path(), &AuthConfig::None, "killer").unwrap();
    let (session, _) = c.spawn(sh_spec(script)).unwrap();
    assert_eq!(c.wait(session, WaitCondition::Text(String::from("READY")), 5_000).unwrap(), WaitOutcome::Met);
    let nohup_pid = read_pid(&nohup_file);
    let setsid_pid = read_pid(&setsid_file);
    let _cleanup = KillOnDrop(vec![nohup_pid, setsid_pid]);
    assert!(eventually(Duration::from_secs(5), || running(nohup_pid) && running(setsid_pid)));

    let mut watcher = BrokerClient::connect(handle.socket_path(), &AuthConfig::None, "watcher").unwrap();
    attach_events(&mut watcher, session);
    let killed_at = Instant::now();
    c.kill(session).unwrap();
    let survivors = exited_survivors(&mut watcher);
    assert!(survivors.is_empty(), "a kill leaves no survivors to list: {survivors:?}");
    let margin = Duration::from_secs(2);
    assert!(
        eventually((GRACE + margin).saturating_sub(killed_at.elapsed()), || !running(nohup_pid)),
        "Kill must end a nohup job within the grace"
    );
    assert!(
        eventually((GRACE + margin).saturating_sub(killed_at.elapsed()), || !running(setsid_pid)),
        "Kill must end a SIGHUP-ignoring setsid child within the grace"
    );
    drop(watcher);
    drop(c);
    let _ = handle.shutdown();
}

/// A shell that exits by itself ends its session without anything being signalled: a `nohup` job
/// it started keeps running past the grace (the sweep only runs for a session asked to end).
#[test]
fn audit_h4_a_shell_exiting_by_itself_takes_nothing_with_it() {
    let (tmp, mut handle) = start_broker("h4-natural");
    let nohup_file = tmp.path().join("nohup.pid");
    let go_file = tmp.path().join("go");
    let script = format!(
        "nohup sleep 30 >/dev/null 2>&1 & echo $! > {n}; while [ ! -e {g} ]; do sleep 0.05; done; exit 0",
        n = nohup_file.display(),
        g = go_file.display()
    );
    let mut c = BrokerClient::connect(handle.socket_path(), &AuthConfig::None, "natural").unwrap();
    let (session, _) = c.spawn(sh_spec(script)).unwrap();
    let nohup_pid = read_pid(&nohup_file);
    let _cleanup = KillOnDrop(vec![nohup_pid]);
    assert!(eventually(Duration::from_secs(5), || running(nohup_pid)));

    let mut watcher = BrokerClient::connect(handle.socket_path(), &AuthConfig::None, "watcher").unwrap();
    attach_events(&mut watcher, session);
    std::fs::write(&go_file, b"").unwrap();
    assert!(exited_survivors(&mut watcher).is_empty(), "only a hang-up lists survivors");
    std::thread::sleep(GRACE + Duration::from_millis(300));
    assert!(running(nohup_pid), "a shell's own exit must not kill the jobs it left running");
    drop(watcher);
    drop(c);
    let _ = handle.shutdown();
}

/// Audit LOW (shard-thread panic): a panic fails that shard alone. Its sessions are torn down and
/// reported ended, new sessions are placed on other shards, and every command still routed to it
/// is refused instead of left unanswered, until it is shut down.
#[test]
fn audit_low_a_panicking_shard_fails_alone_and_keeps_answering() {
    use apack_core::lease::ConnId;

    let shared = ShardShared {
        image_store: std::sync::Arc::new(std::sync::Mutex::new(apack_vt_ghostty::ImageStore::default())),
        wal_registry: apack_wal::RecordingRegistry::new(),
        wal_reaper: apack_wal::WalReaper::new(),
        wal_config: apack_wal::WalConfig::default(),
        idle_compress_after: Duration::from_secs(60),
        kill_escalate_after: Duration::from_millis(200),
        engine_abi_hash: engine_abi_hash(),
    };
    let (tx, rx) = std::sync::mpsc::channel::<ReactorEvent>();
    let shard = spawn_shard(0, shared, tx, std::sync::Arc::new(|| {})).unwrap();
    let session_id = SessionId::new(1).unwrap();
    let conn = ConnId::new(1).unwrap();
    shard.send(ShardCmd::Spawn {
        session_id,
        conn,
        req_id: RequestId::from_raw(1),
        spec: Box::new(sh_spec(String::from("sleep 10"))),
    });
    let next = |want: &dyn Fn(&ReactorEvent) -> bool| -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Ok(ev) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            if want(&ev) {
                return true;
            }
        }
        false
    };
    assert!(next(&|ev| matches!(ev, ReactorEvent::SessionRegistered { .. })));

    shard.send(ShardCmd::PanicForTest);
    assert!(
        next(&|ev| matches!(ev, ReactorEvent::SessionEnded { session } if *session == session_id)),
        "a failed shard's sessions must be reported ended"
    );
    assert!(
        eventually(Duration::from_secs(1), || shard.session_load() == usize::MAX),
        "a failed shard must not be chosen for new sessions"
    );
    let (healthy, _mailbox) = crate::shard::ShardHandle::dummy_for_test();
    let shards = [shard, healthy];
    assert_eq!(pick_least_loaded_shard(&shards), 1, "new sessions go to a healthy shard");
    let started = Instant::now();
    drop(shards);
    assert!(started.elapsed() < crate::shard::SHARD_JOIN_TIMEOUT, "a failed shard still exits on Shutdown");

    // A second shard, failed before any session, still answers what is routed to it.

    let (tx, rx) = std::sync::mpsc::channel::<ReactorEvent>();
    let shared = ShardShared {
        image_store: std::sync::Arc::new(std::sync::Mutex::new(apack_vt_ghostty::ImageStore::default())),
        wal_registry: apack_wal::RecordingRegistry::new(),
        wal_reaper: apack_wal::WalReaper::new(),
        wal_config: apack_wal::WalConfig::default(),
        idle_compress_after: Duration::from_secs(60),
        kill_escalate_after: Duration::from_millis(200),
        engine_abi_hash: engine_abi_hash(),
    };
    let mut shard = spawn_shard(0, shared, tx, std::sync::Arc::new(|| {})).unwrap();
    shard.send(ShardCmd::PanicForTest);
    shard.send(ShardCmd::Owns {
        session_id,
        conn,
        req_id: RequestId::from_raw(2),
        pid: SignalTarget::new(4242).unwrap(),
    });
    shard.send(ShardCmd::Spawn {
        session_id: SessionId::new(2).unwrap(),
        conn,
        req_id: RequestId::from_raw(3),
        spec: Box::new(sh_spec(String::from("sleep 10"))),
    });
    shard.send(ShardCmd::ListSessions { list_id: 9, conn });
    let mut refused_owns = false;
    let mut refused_spawn = false;
    let mut listed = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(refused_owns && refused_spawn && listed) {
        let Ok(ev) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
            break;
        };
        match ev {
            ReactorEvent::SendMsg { req_id, msg: BrokerMsg::Error { .. }, .. } if req_id == RequestId::from_raw(2) => {
                refused_owns = true;
            }
            ReactorEvent::SpawnOrRewindFailed => refused_spawn = true,
            ReactorEvent::SessionListPart { list_id: 9, sessions, .. } => listed = sessions.is_empty(),
            _ => {}
        }
    }
    assert!(refused_owns && refused_spawn && listed, "a failed shard must refuse what is routed to it");
    let started = Instant::now();
    shard.shutdown();
    assert!(started.elapsed() < crate::shard::SHARD_JOIN_TIMEOUT, "a failed shard still exits on Shutdown");
}

/// Audit LOW (start grace, v1 parity): a client that connected within the start grace but only
/// handshakes after it is not hung up, and an idle `inspect` connection keeps the broker up past
/// the grace; once it leaves with no lifecycle client ever seen, the broker exits.
#[test]
fn audit_low_start_grace_is_judged_on_accept() {
    let tmp = tempdir().unwrap();
    let sock = unique_endpoint(tmp.path(), "grace");
    let mut cfg = BrokerConfig::for_socket(&sock);
    cfg.shard_count = 1;
    cfg.start_grace = Duration::from_millis(300);
    let handle = BrokerServer::bind(cfg).unwrap().spawn().unwrap();

    // An inspect client connects and handshakes within the grace, then idles past it.
    let mut inspect =
        BrokerClient::connect(handle.socket_path(), &AuthConfig::None, apack_core::broker::INSPECT_CLIENT_NAME)
            .unwrap();
    // A second client is accepted within the grace and handshakes only after it.
    let slow = apack_os::transport::connect_local_stream(handle.socket_path()).unwrap();
    std::thread::sleep(Duration::from_millis(700));
    assert!(inspect.list_sessions().is_ok(), "an inspect client mid-use must not be hung up by the start grace");
    let slow = BrokerClient::handshake(slow, &AuthConfig::None, "slow").expect("a client accepted in the grace");
    drop(slow);
    drop(inspect);
    assert!(
        eventually(Duration::from_secs(5), || handle.is_finished()),
        "the broker exits once its last client leaves"
    );
}
