//! What a flooding PTY or a flooding client may cost everyone else: memory between a shard and the
//! Control Reactor, and turns of a shard's thread.

use super::*;

#[cfg(unix)]
fn test_shard_shared() -> ShardShared {
    ShardShared {
        image_store: std::sync::Arc::new(std::sync::Mutex::new(apack_vt_ghostty::ImageStore::default())),
        wal_registry: apack_wal::RecordingRegistry::new(),
        wal_reaper: apack_wal::WalReaper::new(),
        wal_config: apack_wal::WalConfig::default(),
        idle_compress_after: Duration::from_secs(60),
        kill_escalate_after: Duration::from_millis(200),
        engine_abi_hash: engine_abi_hash(),
    }
}

/// Bytes a shard -> reactor event holds against the PTY in-flight credit (0 for events that hold none).
#[cfg(unix)]
fn credit_bytes(ev: &ReactorEvent) -> usize {
    match ev {
        ReactorEvent::PushEvent { credit, .. } | ReactorEvent::PublishRawOutput { credit, .. } => credit.bytes(),
        _ => 0,
    }
}

/// Runs `script` in a session on a real shard whose "reactor" (this test) never drains what the
/// shard sends it, with `subscribers` streams attached, and returns the PTY-driven bytes that piled
/// up in the channel (stopping once the shard goes quiet, after a 3 s window, or past 64 MiB), the
/// number of events, and whether events resumed after the test released them.
///
/// The window is not a synchronisation stand-in: a shard that bounds what is in flight never holds
/// more than its bound however long it runs, so a longer window cannot make the bound fail.
#[cfg(unix)]
fn flood_into_a_reactor_that_never_drains(script: &str, flags: u8, subscribers: u32) -> (usize, usize, bool) {
    use apack_core::lease::ConnId;
    use apack_core::session::StreamAttachmentId;

    let (tx, rx) = std::sync::mpsc::channel::<ReactorEvent>();
    let mut shard = spawn_shard(0, test_shard_shared(), tx, std::sync::Arc::new(|| {})).unwrap();
    let session_id = SessionId::new(1).unwrap();
    let conn = ConnId::new(1).unwrap();
    let mut spec = echo_command_spec("x", None, None);
    spec.argv = vec![String::from("/bin/sh"), String::from("-c"), String::from(script)];
    shard.send(ShardCmd::Spawn { session_id, conn, req_id: RequestId::from_raw(1), spec: Box::new(spec) });
    for n in 1..=subscribers {
        shard.send(ShardCmd::Attach {
            session_id,
            conn,
            req_id: RequestId::from_raw(1 + n),
            stream_id: NonZeroStreamId::new(n).unwrap(),
            attachment_id: StreamAttachmentId::new(u64::from(n)).unwrap(),
            flags: SubFlags::from_bits(flags).unwrap(),
            initial_viewport: None,
        });
    }

    const GIVE_UP_BYTES: usize = 64 * 1024 * 1024;
    let window_end = std::time::Instant::now() + Duration::from_secs(3);
    let mut held = Vec::new();
    let mut held_bytes = 0usize;
    let mut held_events = 0usize;
    loop {
        let left = window_end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || held_bytes > GIVE_UP_BYTES {
            break;
        }
        let Ok(ev) = rx.recv_timeout(left.min(Duration::from_secs(1))) else {
            break;
        };
        held_bytes += credit_bytes(&ev);
        held_events += 1;
        held.push(ev);
    }
    // Releasing them is what the reactor does as it drains: the session must resume.
    drop(held);
    let resume_end = std::time::Instant::now() + Duration::from_secs(5);
    let mut resumed = false;
    while let Ok(ev) = rx.recv_timeout(resume_end.saturating_duration_since(std::time::Instant::now())) {
        if credit_bytes(&ev) != 0 {
            resumed = true;
            break;
        }
    }
    shard.shutdown();
    eprintln!("flood held {held_bytes} bytes in {held_events} events; resumed: {resumed}");
    (held_bytes, held_events, resumed)
}

/// Streams attached to the flooding session: every push event is raised once per subscriber.
#[cfg(unix)]
const SUBSCRIBERS: u32 = 64;

/// Most PTY-driven bytes a session may have in flight: its high-water mark plus what one PTY read
/// (at most `64 KiB`) can raise after crossing it. A feed sends at most one (coalesced) title of at
/// most `4 KiB` per subscriber, so one read raises at most `SUBSCRIBERS * ~4 KiB`.
#[cfg(unix)]
const PTY_INFLIGHT_BOUND: usize =
    crate::shard::PTY_INFLIGHT_SESSION_HIGH_WATER + SUBSCRIBERS as usize * (apack_core::MAX_EVENT_STRING_BYTES + 64);

/// Audit B1 (`audit_pty_event_flood_reactor_queue_growth`): push events a PTY raises are bounded
/// in flight between the shard and the reactor, like raw output, whatever the reactor's pace.
#[cfg(unix)]
#[test]
fn audit_b1_pty_event_flood_is_bounded_in_flight_to_the_reactor() {
    // Titles are coalesced to one per feed, but a feed still raises one per subscriber: only the
    // in-flight credit bounds them.
    let title_flood = r#"t=$(printf '%0200d' 0); i=0; while :; do i=$((i+1)); printf '\033]0;%s%d\007' "$t" $i; done"#;
    let (bytes, events, resumed) = flood_into_a_reactor_that_never_drains(title_flood, SubFlags::EVENTS, SUBSCRIBERS);
    assert!(events > 1_000, "the flood must have produced events ({events})");
    assert!(
        bytes <= PTY_INFLIGHT_BOUND,
        "{bytes} bytes of push events piled up in flight to a reactor that never drained (bound {PTY_INFLIGHT_BOUND})"
    );
    assert!(resumed, "the session must resume once the reactor drains");

    // Raw output and events share the one credit.
    let (bytes, _, resumed) =
        flood_into_a_reactor_that_never_drains(title_flood, SubFlags::EVENTS | SubFlags::RAW_OUTPUT, SUBSCRIBERS);
    assert!(bytes <= PTY_INFLIGHT_BOUND, "{bytes} bytes of raw output and events piled up in flight");
    assert!(resumed, "the session must resume once the reactor drains");

    // The audit's own flood: OSC 9 notifications, rate-limited in the session.
    let (bytes, _, _) =
        flood_into_a_reactor_that_never_drains(r#"yes "$(printf '\033]9;x\007')""#, SubFlags::EVENTS, SUBSCRIBERS);
    assert!(bytes <= PTY_INFLIGHT_BOUND, "{bytes} bytes of notifications piled up in flight");
}
