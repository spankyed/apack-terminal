//! Pure-Rust fuzz harnesses shared between `fuzz/fuzz_targets/*.rs` (libFuzzer) and
//! `tests/fuzz_corpus.rs` (cross-platform deterministic corpus replay on stable Rust).

use std::cell::RefCell;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};

use apack_core::marks::{MarkEffect, MarksMode, MarksTracker};
use apack_core::session::{ReplayRecord, RestoreKeyframe, SessionMachine};
use apack_core::status::parse_osc7501;
use apack_core::time::WallMs;
use apack_core::vt::VtEngine;
use apack_os::image_sources::{Base64, Decoded, Load, PATH_BYTES, Scanner, Source, encoded, rules, shared_memory_name};
use apack_proto::codec::{Reader, Writer};
use apack_proto::frame::{DecodedFrame, FrameDecoder};
use apack_proto::messages::{BrokerMsg, ClientMsg};
use apack_proto::types::{
    CellPos, CellPx, CellSpan, CommandOutcome, CommandRecord, GridSize, MarksKey, ResizePolicy, SessionId,
};
use apack_vt_ghostty::{GhosttyConfig, GhosttyEngine, ImageStore};
use apack_wal::format::{RecordingMeta, SegmentFooter, decode_one_record, encode_framed_record, scan_segment};

/// Fuzzes the v2 binary frame decoder across arbitrary chunk splits and directly exercises
/// both client and broker message decoders on raw payloads, verifying totality and round-trips.
pub fn fuzz_v2_wire(data: &[u8]) {
    let whole = decode_all(data, data.len().max(1));
    let by_one = decode_all(data, 1);
    assert_eq!(whole, by_one);

    if let Ok(frames) = whole {
        for frame in frames {
            if let DecodedFrame::Frame { header, payload } = frame {
                check_client(header.msg_type, &payload);
                check_broker(header.msg_type, &payload);
            }
        }
    }

    // Directly fuzz message decoders without needing a synchronized 4-byte frame length header.
    if data.len() >= 2 {
        let tag = u16::from_le_bytes([data[0], data[1]]);
        let body = &data[2..];
        check_client(tag, body);
        check_broker(tag, body);
    }
}

fn check_client(tag: u16, payload: &[u8]) {
    if let Ok(msg) = ClientMsg::decode(tag, payload) {
        let mut w = apack_proto::codec::Writer::new();
        msg.encode(&mut w);
        let reparsed = ClientMsg::decode(msg.msg_type(), w.as_slice()).expect("encoded ClientMsg must round-trip");
        assert_eq!(reparsed, msg);
    }
}

fn check_broker(tag: u16, payload: &[u8]) {
    if let Ok(msg) = BrokerMsg::decode(tag, payload) {
        let mut w = apack_proto::codec::Writer::new();
        msg.encode(&mut w);
        let reparsed = BrokerMsg::decode(msg.msg_type(), w.as_slice()).expect("encoded BrokerMsg must round-trip");
        assert_eq!(reparsed, msg);
    }
}

fn decode_all(data: &[u8], chunk_size: usize) -> Result<Vec<DecodedFrame>, apack_proto::codec::WireError> {
    let mut dec = FrameDecoder::new();
    let mut out = Vec::new();
    for chunk in data.chunks(chunk_size) {
        let mut rest = chunk;
        while !rest.is_empty() {
            let (used, frame) = dec.step(rest)?;
            assert!(used > 0);
            rest = &rest[used..];
            if let Some(f) = frame {
                out.push(f);
            }
        }
    }
    Ok(out)
}

/// Fuzzes every v2 WAL on-disk decoder (`meta.apkm`, `SegmentFooter`, individual framed records,
/// and full segment scans with torn tails and zlib keyframe decompression caps).
pub fn fuzz_v2_wal(data: &[u8]) {
    if let Ok(meta) = RecordingMeta::decode(data) {
        let encoded = meta.encode();
        assert_eq!(RecordingMeta::decode(&encoded).expect("meta round-trip"), meta);
    }

    if let Ok(footer) = SegmentFooter::decode(data) {
        let encoded = footer.encode();
        assert_eq!(SegmentFooter::decode(&encoded).expect("footer round-trip"), footer);
    }

    if let Ok((timed, consumed)) = decode_one_record(data) {
        assert!(consumed <= data.len());
        let mut reencoded = Vec::new();
        if encode_framed_record(timed.at_ms, &timed.record, &mut reencoded).is_ok() {
            let (reparsed, re_consumed) = decode_one_record(&reencoded).expect("encoded WAL record must round-trip");
            assert_eq!(re_consumed, reencoded.len());
            assert_eq!(reparsed, timed);
        }
        if let apack_wal::format::WalRecord::Keyframe(mut kf) = timed.record {
            let _ = kf.estimated_memory_bytes();
            // Inject structural violations on a copy so `degrade_to_limits` exercises
            // `sanitize_structural` and prove the degraded keyframe always encodes & round-trips.
            if let Some(first) = kf.visual.primary_rows.first_mut() {
                first.flags = 0xFF;
            }
            let _ = kf.degrade_to_limits(8_192, 4_096);
            let mut deg_buf = Vec::new();
            let degraded_rec = apack_wal::format::WalRecord::Keyframe(kf);
            encode_framed_record(timed.at_ms, &degraded_rec, &mut deg_buf)
                .expect("degraded WAL keyframe must always encode within limits");
            let (deg_decoded, deg_consumed) =
                decode_one_record(&deg_buf).expect("degraded WAL keyframe must round-trip decode");
            assert_eq!(deg_consumed, deg_buf.len());
            assert_eq!(deg_decoded.record, degraded_rec);
        }
    }

    let scan = scan_segment(data);
    assert!(scan.valid_records_end <= data.len());
}

fn new_fuzz_vt(cols: u16, rows: u16, scrollback_lines: usize, image_bytes: usize) -> GhosttyEngine {
    let store = Arc::new(Mutex::new(ImageStore::new(image_bytes)));
    GhosttyEngine::new(GhosttyConfig {
        size: GridSize { cols: NonZeroU16::new(cols).unwrap(), rows: NonZeroU16::new(rows).unwrap() },
        cell_px: CellPx { width: 8, height: 16 },
        scrollback_lines,
        allow_images: true,
        terminfo_name: String::from("xterm-256color"),
        image_store: Some(store),
    })
    .expect("fixed-size GhosttyEngine must construct")
}

/// Grid dimensions spanning narrow (`< 80`), standard (`80`), medium (`120`), and wide (`>= 132`)
/// widths so VT resizes like `DECCOLM` (80/132 cols) are exercised in both shrink and grow paths.
const FUZZ_GRID_SIZES: [(u16, u16); 6] = [(40, 12), (80, 24), (120, 24), (132, 16), (200, 8), (16, 4)];

fn fuzz_grid_at(index: usize) -> GridSize {
    let (cols, rows) = FUZZ_GRID_SIZES[index % FUZZ_GRID_SIZES.len()];
    GridSize { cols: NonZeroU16::new(cols).unwrap(), rows: NonZeroU16::new(rows).unwrap() }
}

/// Fuzzes the `libghostty-vt` FFI wrapper, PNG decoder, and OSC 7501 parser against hostile byte
/// streams, checking totality, mid-sequence chunk splits, bounded row/text extraction, and resizes.
pub fn fuzz_v2_vt(data: &[u8]) {
    let _ = apack_vt_ghostty::decode_png_rgba(data);
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = parse_osc7501(text);
    }

    let size_idx = usize::from(data.first().copied().unwrap_or(0));
    let (cols, rows) = FUZZ_GRID_SIZES[size_idx % FUZZ_GRID_SIZES.len()];
    let mut vt = new_fuzz_vt(cols, rows, 32, 256 * 1024);
    let mut events = Vec::new();
    // Split once at a data-derived offset so multi-byte CSI/OSC/DCS/UTF-8 sequences cross chunks.
    if data.len() >= 2 {
        let split = usize::from(data[1]) % data.len();
        vt.feed(&data[..split], &mut events);
        vt.feed(&data[split..], &mut events);
    } else {
        vt.feed(data, &mut events);
    }

    let meta = vt.meta();
    let _ = vt.palette_overrides();
    let _ = vt.images();
    let dirty = vt.take_dirty_viewport();
    let row_indices: Vec<u16> = if dirty.full_dirty { (0..meta.size.rows.get()).collect() } else { dirty.dirty_rows };
    let mut extracted = Vec::new();
    vt.extract_viewport_rows(&row_indices, &mut extracted);
    if meta.scrollback_lines > 0 {
        let mut sb_rows = Vec::new();
        let oldest = meta.first_active_line.saturating_sub(meta.scrollback_lines);
        let count = meta.scrollback_lines.min(8) as u32;
        vt.extract_history_rows(oldest, count, apack_proto::MAX_FRAME_PAYLOAD, &mut sb_rows);
        assert!(sb_rows.len() <= count as usize);
    }

    let end_line = meta.first_active_line.saturating_add(u64::from(meta.size.rows.get().saturating_sub(1)));
    let span = CellSpan {
        start: CellPos { line: meta.first_active_line, col: 0 },
        end: CellPos { line: end_line, col: meta.size.cols.get().saturating_sub(1) },
    };
    let _ = vt.text_of(span, 4096);
    let _ = vt.text_of_rect(span, 4096);
    let _ = vt.word_at(CellPos { line: meta.first_active_line, col: 0 }, " ");
    let _ = vt.line_at(meta.first_active_line);
    let mut matches = Vec::new();
    let _ = vt.search_lines(
        meta.first_active_line.saturating_sub(meta.scrollback_lines),
        end_line.saturating_add(1),
        "a",
        false,
        16,
        &mut matches,
    );
    let _ = vt.compress_step(2);
    // Snapshot export only: `restore_snapshot` has a target of its own (`fuzz_v2_snapshot`), which keeps
    // one engine for the whole run rather than building one per input as this target does.
    if data.len() >= 4 && (data[3] & 1) == 1 {
        let _ = vt.export_snapshot(64 * 1024);
    }

    if data.len() >= 3 && (data[2] & 1) == 1 {
        let next_size = fuzz_grid_at(size_idx + 1);
        let _ = vt.resize(next_size, CellPx { width: 8, height: 16 }, &mut events);
        let after_meta = vt.meta();
        let after_dirty = vt.take_dirty_viewport();
        let after_rows: Vec<u16> =
            if after_dirty.full_dirty { (0..after_meta.size.rows.get()).collect() } else { after_dirty.dirty_rows };
        extracted.clear();
        vt.extract_viewport_rows(&after_rows, &mut extracted);
        if after_meta.scrollback_lines > 0 {
            let mut after_sb = Vec::new();
            let oldest = after_meta.first_active_line.saturating_sub(after_meta.scrollback_lines);
            vt.extract_history_rows(
                oldest,
                after_meta.scrollback_lines.min(8) as u32,
                apack_proto::MAX_FRAME_PAYLOAD,
                &mut after_sb,
            );
        }
        let after_end =
            after_meta.first_active_line.saturating_add(u64::from(after_meta.size.rows.get().saturating_sub(1)));
        let after_span = CellSpan {
            start: CellPos { line: after_meta.first_active_line, col: 0 },
            end: CellPos { line: after_end, col: after_meta.size.cols.get().saturating_sub(1) },
        };
        let _ = vt.text_of_rect(after_span, 4096);
    }
}

/// Fuzzes the Kitty graphics APC scanner (`Scanner`, `Base64`, `rules`) and its integration with
/// `GhosttyEngine::feed_until_apc` without performing any host filesystem or shared-memory I/O.
pub fn fuzz_v2_kitty_apc(data: &[u8]) {
    // 1. Scanner chunk-split invariance: whole-slice scanning must match 1-byte streaming exactly.
    let whole = scan_once(data, data.len().max(1));
    let by_one = scan_once(data, 1);
    assert_eq!(whole, by_one);

    if let Some(load) = whole.1 {
        inspect_load_without_io(load);
    }

    // 2. Direct path-rule and base64 totality + round-trip invariants.
    let _ = rules::refused(data);
    let _ = rules::refused_once_opened(data);
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = rules::split_windows_drive_path(text);
    }
    let _ = shared_memory_name(data);

    let mut b64 = Base64::default();
    for &b in data {
        b64.push(b);
    }
    let _ = b64.finish();

    if data.len() <= PATH_BYTES + 16 {
        let enc = encoded(data);
        let mut dec = Base64::default();
        for &b in &enc {
            dec.push(b);
        }
        match dec.finish() {
            Decoded::Name(out) => {
                assert!(data.len() <= PATH_BYTES);
                assert_eq!(out, data);
            }
            Decoded::TooLong => assert!(data.len() > PATH_BYTES),
            Decoded::Refused => panic!("encoded() output must always decode cleanly"),
        }
    }

    // 3. End-to-end `GhosttyEngine::feed_until_apc` + `Scanner` shard loop (zero host I/O).
    let (cols, rows) = FUZZ_GRID_SIZES[usize::from(data.first().copied().unwrap_or(0)) % FUZZ_GRID_SIZES.len()];
    let mut vt = new_fuzz_vt(cols, rows, 16, 256 * 1024);
    let mut scanner = Scanner::default();
    let mut events = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        if !scanner.reading() {
            let (used, entered_apc) = vt.feed_until_apc(rest, &mut events);
            assert!(used > 0 || entered_apc, "feed_until_apc must make forward progress");
            rest = &rest[used..];
            if entered_apc {
                scanner.begin();
            }
        } else {
            let mut passthrough = Vec::new();
            let (used, maybe_load) = scanner.read(rest, |b| passthrough.extend_from_slice(b));
            assert!(used > 0 || !scanner.reading(), "scanner.read must make forward progress");
            rest = &rest[used..];
            if !passthrough.is_empty() {
                vt.feed(&passthrough, &mut events);
            }
            if let Some(load) = maybe_load {
                let refusal = apack_vt_ghostty::NamedImageProbe::parse(load.refusal())
                    .expect("Load::refusal must always be a valid NamedImageProbe");
                inspect_load_without_io(load);
                vt.feed_named_probe(&refusal, &mut events);
            }
        }
    }
    let meta = vt.meta();
    let row_indices: Vec<u16> = (0..meta.size.rows.get()).collect();
    let mut extracted = Vec::new();
    vt.extract_viewport_rows(&row_indices, &mut extracted);
    let _ = vt.images();
}

fn scan_once(data: &[u8], chunk_size: usize) -> (Vec<u8>, Option<Load>, usize) {
    let mut scanner = Scanner::default();
    scanner.begin();
    let mut passthrough = Vec::new();
    let mut consumed = 0usize;
    for chunk in data.chunks(chunk_size.max(1)) {
        let (used, load) = scanner.read(chunk, |b| passthrough.extend_from_slice(b));
        consumed += used;
        if load.is_some() || !scanner.reading() {
            return (passthrough, load, consumed);
        }
        assert_eq!(used, chunk.len());
    }
    (passthrough, None, consumed)
}

fn inspect_load_without_io(load: Load) {
    let _ = load.quiet();
    let _ = load.askable();
    let _ = load.read_unasked();
    let _ = load.refusal();
    let _ = load.asked();
    let _ = load.within_file_limit(4096);
    let _ = load.range(4096);
    let _ = load.range(0);
    match load.source() {
        Source::File(path) => {
            let _ = rules::refused(path);
            let _ = rules::refused_once_opened(path);
        }
        Source::SharedMemory(name) => {
            assert!(shared_memory_name(name));
        }
        Source::Unreadable => {}
    }
    assert!(load.refuse().body().is_err());
}

/// The most a fuzzed snapshot export may take
const SNAPSHOT_CAP: usize = 64 * 1024;

thread_local! {
    /// The one engine `fuzz_v2_snapshot` restores into, and the snapshot it is reset to between inputs.
    ///
    /// **Kept for the whole run, not built per input.** `restore_snapshot` holds the live and the restored
    /// `Terminal` together until it commits (each with a 400 KiB pool), and under ASan's large-allocation
    /// path an engine built and dropped per input grew RSS by about 940 KiB a call until libFuzzer's 2 GiB
    /// cap killed the run. One engine restored into frees the replaced `Terminal` on every success.
    static SNAPSHOT_VT: RefCell<Option<(GhosttyEngine, Vec<u8>)>> = const { RefCell::new(None) };
}

/// Fuzzes `GhosttyEngine::restore_snapshot` with arbitrary bytes, as a recording directory can hand it.
///
/// Holds it to what it promises: a snapshot it refuses leaves the engine exactly as it was, and one it
/// takes is a terminal whose own snapshot restores to itself (export, restore, export gives the same
/// bytes). Every input starts from the same baseline state, so a failure reproduces from its input alone.
pub fn fuzz_v2_snapshot(data: &[u8]) {
    SNAPSHOT_VT.with_borrow_mut(|slot| {
        let (vt, baseline) = slot.get_or_insert_with(|| {
            let mut vt = new_fuzz_vt(80, 24, 64, 256 * 1024);
            let mut events = Vec::new();
            vt.feed(b"\x1b[1;31mbaseline\x1b[0m\r\n\x1b]8;;https://example.test\x07link\x1b]8;;\x07\r\n", &mut events);
            let baseline = vt.export_snapshot(SNAPSHOT_CAP).expect("the baseline exports");
            (vt, baseline)
        });
        match vt.restore_snapshot(data) {
            Err(_) => {
                let after = vt.export_snapshot(SNAPSHOT_CAP).expect("an untouched engine exports");
                assert!(after == *baseline, "a refused snapshot must leave the engine as it was");
            }
            Ok(()) => {
                let meta = vt.meta();
                let rows: Vec<u16> = (0..meta.size.rows.get()).collect();
                let mut extracted = Vec::new();
                vt.extract_viewport_rows(&rows, &mut extracted);
                assert!(extracted.len() <= rows.len());
                let _ = vt.images();
                let _ = vt.palette_overrides();
                if let Ok(first) = vt.export_snapshot(SNAPSHOT_CAP) {
                    vt.restore_snapshot(&first).expect("a snapshot the engine exported restores");
                    let second = vt.export_snapshot(SNAPSHOT_CAP).expect("a restored snapshot exports again");
                    assert!(first == second, "export, restore, export must give the same snapshot");
                }
                vt.restore_snapshot(baseline).expect("the baseline restores");
            }
        }
    });
}

/// The marks key `fuzz_v2_marks` runs keyed sessions with; seeds carry it so vouched marks are reached
pub const MARKS_FUZZ_KEY: &[u8; 32] = b"0123456789abcdef0123456789abcdef";

/// Fuzzes the shell-marks tracker (`OSC 633` and `OSC 133` bodies, cwd reports, epoch changes, exits,
/// WAL marks checkpoints and keyframe restores) and the restore of a `SessionMachine` from a keyframe and
/// a tail of PTY output, as a recording directory supplies them.
///
/// `data[0]`: bit 0 runs the session keyed, bit 1 picks the keyframe restore over the tracker ops. Every
/// command either side produces must reach a view intact (encode and decode to itself, which holds its
/// ids and timestamps to the wire's u64 range), the ring stays bounded, and an unkeyed tracker never
/// produces a vouched exit.
pub fn fuzz_v2_marks(data: &[u8]) {
    let Some((&flags, rest)) = data.split_first() else { return };
    let key = MarksKey::parse(MARKS_FUZZ_KEY).expect("the fuzz key is a valid marks key");
    let mode = if flags & 1 == 1 { MarksMode::Keyed(key) } else { MarksMode::Claimed };
    if flags & 2 == 0 {
        fuzz_marks_ops(mode, key, rest);
    } else {
        fuzz_marks_restore(mode, rest);
    }
}

fn check_commands(commands: &[CommandRecord]) {
    assert!(commands.len() <= apack_proto::MAX_COMMANDS);
    for record in commands {
        check_command(record);
    }
}

fn check_command(record: &CommandRecord) {
    let msg = BrokerMsg::CommandStarted(Box::new(record.clone()));
    let mut w = Writer::new();
    msg.encode(&mut w);
    let decoded = BrokerMsg::decode(msg.msg_type(), w.as_slice()).expect("a command the broker holds decodes");
    assert!(decoded == msg, "a command must reach a view as the broker holds it: {record:?}");
}

/// `[op][len][payload; len]...` applied to one tracker.
fn fuzz_marks_ops(mode: MarksMode, key: MarksKey, mut ops: &[u8]) {
    let mut tracker = MarksTracker::new(mode);
    let mut effects = Vec::new();
    let mut now = 1_700_000_000_000u64;
    while let [op, len, tail @ ..] = ops {
        let (payload, next) = tail.split_at(usize::from(*len).min(tail.len()));
        ops = next;
        let text = String::from_utf8_lossy(payload);
        let line = u64::from(*op) * 3;
        // Mostly forward in small steps, and now and then far ahead, as a hostile recording's stamps can be
        now =
            if op & 0x80 == 0 { now.saturating_add(u64::from(*len)) } else { now.saturating_mul(u64::from(*len) + 2) };
        let wall = WallMs::from_millis(now);
        let as_u64 = || {
            let mut bytes = [0u8; 8];
            let n = payload.len().min(8);
            bytes[..n].copy_from_slice(&payload[..n]);
            u64::from_le_bytes(bytes)
        };
        match op % 8 {
            0 => tracker.on_osc633(&text, line, wall, &mut effects),
            1 => tracker.on_osc133(&text, line, wall, &mut effects),
            2 => {
                let _ = tracker.on_cwd(&text);
            }
            3 => tracker.on_epoch_change(),
            4 => tracker.on_session_exit(wall, &mut effects),
            5 => tracker
                .apply_wal_marks(if payload.first().is_some_and(|b| b & 1 == 1) { Some(key) } else { None }, as_u64()),
            6 => {
                let restored_mode = tracker.mode();
                let (last_seq, active, refused) = (tracker.last_seq(), tracker.active_vouched_seq(), tracker.refused());
                let cwd = tracker.last_cwd().map(str::to_owned);
                tracker.restore_from_keyframe(restored_mode, last_seq, active, refused, cwd, tracker.commands());
            }
            _ => tracker.prepare_for_live_after_restore(mode, wall),
        }
        for effect in effects.drain(..) {
            match effect {
                MarkEffect::CommandStarted(record) | MarkEffect::CommandFinished(record) => {
                    check_command(&record);
                    if !matches!(tracker.mode(), MarksMode::Keyed(_)) {
                        assert!(
                            !matches!(record.outcome, CommandOutcome::Exited(_)),
                            "an unkeyed session never vouches for an exit: {record:?}"
                        );
                    }
                }
                MarkEffect::PromptArrived | MarkEffect::CwdChanged(_) => {}
            }
        }
        check_commands(&tracker.commands());
    }
}

/// A keyframe's marks state and command ring, decoded as a recording holds them, restored into a
/// `SessionMachine` with the rest of the input replayed after it as PTY output.
fn fuzz_marks_restore(mode: MarksMode, data: &[u8]) {
    let mut r = Reader::new(data);
    let marks_last_seq = r.var_u64().unwrap_or(0);
    let marks_active_vouched_seq = r.opt(Reader::var_u64).unwrap_or(None);
    let marks_refused = r.var_u64().unwrap_or(0);
    let commands = r.vec_bounded(apack_proto::MAX_COMMANDS, "commands", CommandRecord::decode).unwrap_or_default();
    let output = &data[data.len() - r.remaining()..];
    let split = output.first().map_or(0, |&b| usize::from(b) % (output.len() + 1));
    let (first, second) = output.split_at(split);
    let keyframe = RestoreKeyframe {
        cell_px: CellPx { width: 8, height: 16 },
        marks_mode: mode,
        marks_last_seq,
        marks_active_vouched_seq,
        marks_refused,
        last_cwd: None,
        commands,
    };
    let tail = [
        ReplayRecord::Output { at_ms: WallMs::from_millis(1_700_000_000_000), bytes: first },
        ReplayRecord::Output { at_ms: WallMs::from_millis(u64::MAX), bytes: second },
    ];
    // The simulator's VT, which reports OSC 633/133 bodies as the real one does: this target is about the
    // marks and the restore, and an FFI engine per input only grew ASan's RSS (`fuzz_v2_vt` covers it)
    let vt = apack_sim::mock_vt::MockVt::new(
        GridSize { cols: NonZeroU16::new(40).unwrap(), rows: NonZeroU16::new(12).unwrap() },
        16,
    );
    let machine = SessionMachine::from_replay(
        SessionId::new(1).expect("1 is a session id"),
        vt,
        ResizePolicy::LatestActive,
        keyframe,
        &tail,
    );
    check_commands(&machine.commands());
}
