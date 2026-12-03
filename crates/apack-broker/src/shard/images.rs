//! Off-shard Kitty graphics named-source (`t=f` / `t=s`) probing, dispatch, and inline feeding.

use std::sync::Arc;
use std::thread;

use apack_core::session::SessionEffect;
use apack_core::time::WallMs;
use apack_core::vt::{VtEngine, VtEvent};
use apack_os::image_sources::{
    Load, Loaded, QUIET as IMAGE_SOURCE_QUIET, Quiet as ImageQuiet, Refused as ImageRefused, says_unreadable,
};
use apack_proto::types::SessionId;
use apack_vt_ghostty::NamedImageProbe;

use crate::{now_monotonic_ms, now_unix_ms};

use super::{ShardCmd, ShardRunner};

/// How to emit a Kitty graphics refusal if an off-shard named-source read fails or times out.
pub(super) enum ImageRefusal {
    /// Core already emitted a native `EINVAL: invalid data` reply during `Load::asked()` probe.
    Said { reply: String, quiet: ImageQuiet },
    /// Unaskable command (`!askable() && read_unasked()`): feed validated `Load::refusal()` probe to core.
    ByCore(Option<NamedImageProbe>),
}

/// State for the single in-flight off-shard Kitty named-source load on a session.
pub(super) struct PendingImageLoad {
    pub(super) ticket: u64,
    pub(super) refusal: ImageRefusal,
}

impl ShardRunner {
    pub(super) fn dispatch_image_load(
        &mut self,
        session_id: SessionId,
        load: Load,
        refusal: ImageRefusal,
        tail: &[u8],
    ) {
        let (worker, ticket) = {
            let Some(sess) = self.sessions.get_mut(&session_id) else {
                return;
            };
            let Some(worker) = sess.image_worker.as_ref().map(Arc::clone) else {
                return;
            };
            sess.image_ticket = sess.image_ticket.wrapping_add(1);
            let ticket = sess.image_ticket;
            sess.pending_image = Some(PendingImageLoad { ticket, refusal });
            sess.pending_image_tail.extend_from_slice(tail);
            (worker, ticket)
        };

        let mailbox = Arc::clone(&self.mailbox);
        let wake = self.self_wake.clone();
        let spawned = thread::Builder::new().name(format!("apack-img-{}", session_id.get())).spawn(move || {
            let loaded = worker.run(IMAGE_SOURCE_QUIET, move |progress| load.read_with(progress));
            {
                let mut state = mailbox.lock().unwrap_or_else(|e| e.into_inner());
                state.push_back(ShardCmd::ImageSourceLoaded { session_id, ticket, loaded }, None);
                state.woken = true;
            }
            wake.wake();
        });
        if spawned.is_err() {
            // Queue the failure via the mailbox instead of recursing synchronously so thread
            // exhaustion cannot overflow the shard stack on consecutive named-source commands.
            {
                let mut state = self.mailbox.lock().unwrap_or_else(|e| e.into_inner());
                state.push_back(ShardCmd::ImageSourceLoaded { session_id, ticket, loaded: None }, None);
                state.woken = true;
            }
            self.self_wake.wake();
        }
        self.sync_pty_interest(session_id);
    }

    pub(super) fn handle_image_source_loaded(&mut self, session_id: SessionId, ticket: u64, loaded: Option<Loaded>) {
        let now_ms = now_unix_ms();
        let wall = WallMs::from_millis(now_ms);
        let now = now_monotonic_ms();
        let mut effects = Vec::new();
        // The tail's first bytes when they are the String Terminator fed with an image body.
        let mut st = Vec::new();
        let tail = {
            let Some(sess) = self.sessions.get_mut(&session_id) else {
                return;
            };
            if sess.pending_image.as_ref().is_none_or(|p| p.ticket != ticket) {
                return;
            }
            let pending = sess.pending_image.take().expect("checked pending_image");
            let mut tail = std::mem::take(&mut sess.pending_image_tail);
            let body_res = match loaded {
                Some(loaded) => loaded.body(),
                None => Err(ImageRefused::InvalidData),
            };
            match body_res {
                Ok(body) => {
                    let query_bytes = body.query_bytes();
                    let is_query = query_bytes.is_some();
                    if is_query {
                        sess.machine.vt_mut().set_kitty_command_bytes(query_bytes);
                    }
                    super::replay::detach_failed_wal(sess, &self.shared.wal_reaper);
                    // The body leaves the parser inside its APC between pieces, so it is recorded
                    // whole or not at all, with the String Terminator that closes the command
                    // (the tail's first bytes), which is fed with it.
                    sess.begin_whole_wal_batch();
                    let st_len = if is_query { 0 } else { leading_st_len(&tail) };
                    let mut feed = |sess: &mut super::LiveSession, piece: &[u8]| {
                        sess.feed_vt(piece, |machine, _, input| {
                            machine.on_vt_feed_with(now, wall, &mut effects, |vt, evs| vt.feed(input, evs));
                            (input.len(), ())
                        });
                    };
                    for piece in body {
                        // Fed in two at the piece's String Terminator, so the recording sees the
                        // return to ground before the next chunk's APC opens.
                        match split_st_ground_chunk(&piece) {
                            Some((before, after)) => {
                                feed(sess, before);
                                feed(sess, after);
                            }
                            None => feed(sess, &piece),
                        }
                    }
                    feed(sess, &tail[..st_len]);
                    if !sess.flush_wal_output_whole(now_ms) {
                        sess.pending_wal_rollover = true;
                    }
                    if is_query {
                        sess.machine.vt_mut().set_kitty_command_bytes(None);
                    }
                    st = tail.drain(..st_len).collect();
                    if tail.is_empty() {
                        let at_ground = sess.machine.vt().at_ground();
                        super::replay::sync_wal_image_blobs(sess, &self.shared.image_store, &self.shared.wal_reaper);
                        super::replay::maybe_rollover_wal(
                            sess,
                            now_ms,
                            at_ground,
                            &self.shared.engine_abi_hash,
                            &self.shared.image_store,
                            &self.shared.wal_reaper,
                        );
                    }
                }
                Err(why) => match pending.refusal {
                    ImageRefusal::Said { reply, quiet } => {
                        if quiet != ImageQuiet::Failures {
                            let msg = why.reworded(&reply);
                            sess.machine.enqueue_pty_reply(msg.as_bytes(), &mut effects);
                        }
                    }
                    ImageRefusal::ByCore(refusal_probe) => {
                        if let Some(probe) = refusal_probe {
                            feed_probe(sess, &probe, &mut effects, |_| true);
                        }
                    }
                },
            }
            // A refusal's probe is given to the WAL with the tail, which a dispatched load always
            // has: it starts with the command's String Terminator.
            tail
        };

        // Read with the tail, fed with the body: counted and published as output before the rest.
        self.publish_pty_output(session_id, &st);
        self.apply_effects_inner(session_id, effects, false, None);
        if !tail.is_empty() {
            self.ingest_pty_bytes(session_id, &tail);
        }
        self.sync_pty_interest(session_id);
        self.try_reap_session(session_id);
    }
}

/// Returns the byte length of a leading APC String Terminator (`\x1b\\` or C1 `\x9c`) at the
/// start of `bytes`, or `0` if none is present.
pub(crate) fn leading_st_len(bytes: &[u8]) -> usize {
    if bytes.starts_with(b"\x1b\\") {
        2
    } else if bytes.starts_with(b"\x9c") {
        1
    } else {
        0
    }
}

/// Splits a resolved Kitty chunk right after its `\x1b\\` String Terminator so the WAL writer
/// observes the return-to-ground transition before opening the next inline APC chunk.
pub(crate) fn split_st_ground_chunk(piece: &[u8]) -> Option<(&[u8], &[u8])> {
    let st_pos = piece.windows(2).position(|w| w == b"\x1b\\")?;
    Some(piece.split_at(st_pos + 2))
}

/// Determines whether a non-`EINVAL: invalid data` reply from a `Load::asked()` probe should be
/// forwarded to the PTY according to the original command's `q=` quietness level.
pub(crate) fn should_forward_probe_reply(reply: &str, quiet: ImageQuiet) -> bool {
    match quiet {
        ImageQuiet::No => true,
        ImageQuiet::Ok => !reply.ends_with(";OK\x1b\\"),
        ImageQuiet::Failures => false,
    }
}

/// Feeds `probe` to the session's VT engine (through [`super::LiveSession::feed_vt`], so it is
/// recorded as it is fed), queueing as PTY replies the device responses `forward` accepts and
/// returning the first one.
fn feed_probe(
    sess: &mut super::LiveSession,
    probe: &NamedImageProbe,
    effects: &mut Vec<SessionEffect>,
    mut forward: impl FnMut(&str) -> bool,
) -> Option<String> {
    let (_, events) = sess.feed_vt(probe.as_bytes(), |machine, _, input| {
        let mut events = Vec::new();
        machine.vt_mut().feed_named_probe(probe, &mut events);
        (input.len(), events)
    });
    let mut first = None;
    for ev in events {
        if let VtEvent::DeviceResponse(resp) = ev {
            let text = String::from_utf8_lossy(&resp).into_owned();
            if forward(&text) {
                sess.machine.enqueue_pty_reply(&resp, effects);
            }
            first.get_or_insert(text);
        }
    }
    first
}

/// Probes a named Kitty graphics command against `libghostty-vt` with NUL payload (`AA==`) and
/// returns `Some(ImageRefusal)` when the command should be dispatched to the off-shard `Worker`.
/// The probe is fed like any output ([`feed_probe`]), so the recording holds it.
pub(super) fn probe_named_image_load(
    sess: &mut super::LiveSession,
    load: &Load,
    effects: &mut Vec<SessionEffect>,
) -> Option<ImageRefusal> {
    if load.askable() {
        let probe = NamedImageProbe::parse(load.asked())?;
        // The asked probe's reply is forwarded (or not) below, once it is known what it says.
        let reply = feed_probe(sess, &probe, effects, |_| false)?;
        if says_unreadable(&reply) {
            Some(ImageRefusal::Said { reply, quiet: load.quiet() })
        } else {
            if should_forward_probe_reply(&reply, load.quiet()) {
                sess.machine.enqueue_pty_reply(reply.as_bytes(), effects);
            }
            None
        }
    } else if load.read_unasked() {
        Some(ImageRefusal::ByCore(NamedImageProbe::parse(load.refusal())))
    } else {
        if let Some(probe) = NamedImageProbe::parse(load.refusal()) {
            feed_probe(sess, &probe, effects, |_| true);
        }
        None
    }
}
