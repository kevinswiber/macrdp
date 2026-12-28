//! Single-surface EGFX output for clients that explicitly disable AVC.
//! One blocking worker per active surface, one replaceable pending capture.
//! Only a frame handed to DRDYNVC becomes the next comparison baseline.

mod body;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Result};
use ironrdp_dvc::encode_dvc_messages;
use ironrdp_egfx::pdu::{CapabilitiesV104Flags, CapabilitiesV107Flags, CapabilitySet, PixelFormat};
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_server::{EgfxServerMessage, GfxServerHandle, ServerEvent};
use ironrdp_svc::ChannelFlags;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

/// Restrict this path to the modern non-AVC sets. In particular, V8/8.1
/// THINCLIENT requires classic RemoteFX in place of Progressive.
pub(super) fn supported(caps: &CapabilitySet) -> bool {
    match caps {
        CapabilitySet::V10_4 { flags }
        | CapabilitySet::V10_5 { flags }
        | CapabilitySet::V10_6 { flags }
        | CapabilitySet::V10_6Err { flags } => flags.contains(CapabilitiesV104Flags::AVC_DISABLED),
        CapabilitySet::V10_7 { flags } => flags.contains(CapabilitiesV107Flags::AVC_DISABLED),
        _ => false,
    }
}

#[derive(Default)]
struct Frame {
    pixels: Vec<u8>,
    repaint: bool,
    pending_since: Option<Instant>,
    latest: Option<Instant>,
    replaced: u32,
    inspected: bool,
    follow_up: bool,
}

#[derive(Default)]
struct Encoder {
    surface: Option<u16>,
    previous: Option<Vec<u8>>,
    // Present only while some copied tiles differ from the latest capture.
    represented: Option<Vec<u8>>,
    generation: u64,
    // Two unmapped surfaces let a single ordered frame save A before
    // restoring B. Keep both source images through a temporary split view.
    saved: Option<Vec<u8>>,
    older: Option<Vec<u8>>,
    saved_id: Option<u16>,
    spare_id: Option<u16>,
    split_view: bool,
    last_redraw: Option<Instant>,
    index: u32,
    next_at: Option<Instant>,
    ack_deadline: Option<Instant>,
    large: bool,
}

// Permit one local edit after a heavy update. The screen comparison runs
// outside both locks and only after the usual bitrate interval. One small
// bounding box can straddle four tiles, so check the extent on both axes.
fn local_edit((w, h): (u16, u16), before: &[u8], after: &[u8]) -> bool {
    let stride = usize::from(w) * 4;
    if w == 0
        || h == 0
        || before.len() != after.len()
        || after.len() > crate::progressive::SMALL_FRAME_BYTES
        || stride.checked_mul(usize::from(h)) != Some(after.len())
    {
        return false;
    }
    let screen = ironrdp_pdu::codecs::rfx::RfxRectangle {
        x: 0,
        y: 0,
        width: w,
        height: h,
    };
    crate::progressive::bounds(stride, before, after, &screen)
        .is_some_and(|r| r.width <= 64 && r.height <= 64)
}

/// A late or missing old ACK must not throttle every future frame. On
/// reliable EGFX, decoding a later frame shows progress past earlier ones.
#[derive(Default)]
struct RecentFrames {
    ids: [Option<(u32, Instant)>; 2],
    tracking: bool,
    slow_until: Option<Instant>,
}

impl RecentFrames {
    fn sent(&mut self, id: u32) {
        self.ids = [self.ids[1], Some((id, Instant::now()))];
    }

    fn acknowledged(&mut self, id: u32, suspended: bool) {
        self.acknowledged_at(id, suspended, Instant::now());
    }

    fn acknowledged_at(&mut self, id: u32, suspended: bool, now: Instant) {
        self.tracking = !suspended;
        let full = self.full();
        if suspended {
            self.slow_until = None;
        }
        for slot in &mut self.ids {
            if let Some((sent, at)) = *slot {
                // Only use an exact sample. A cumulative ACK clears stale
                // slots but tells us little about their individual delays.
                if !suspended && sent == id {
                    let age = now.saturating_duration_since(at);
                    if full && age >= Duration::from_millis(140) {
                        self.slow_until = Some(now + Duration::from_millis(300));
                    } else if age < Duration::from_millis(80) {
                        self.slow_until = None;
                    }
                }
            }
            if suspended || slot.is_some_and(|(sent, _)| id.wrapping_sub(sent) < 1 << 31) {
                *slot = None;
            }
        }
    }

    // A large frame takes hundreds of milliseconds on the iPad. When ACKs
    // are working, prefer actual progress over a guessed link rate. A lost
    // ACK can delay one capture only until its deadline. Never mint credit.
    fn pacing(&self, encoder: &Encoder, now: Instant) -> bool {
        if let (true, Some(until)) = (self.tracking, encoder.ack_deadline) {
            // Backing off must not shorten a slower configured interval
            // while the previous frame is still outstanding.
            return self.ids[1].is_some()
                && now < encoder.next_at.map_or(until, |at| at.max(until));
        }
        encoder.next_at.is_some_and(|at| now < at)
    }

    fn full(&self) -> bool {
        self.ids.iter().all(Option::is_some)
    }
}

#[derive(Default)]
struct Queue {
    recent: RecentFrames,
    // None while the worker owns the encoder. The idle handoff and the
    // last check for a pending frame happen under the same lock.
    idle: Option<Encoder>,
    pending: Option<Frame>,
    // Invalidate an encode already running when capture paused, even if
    // restore raced ahead of its final enqueue.
    generation: u64,
    waiting_for_ack: bool,
}

impl Queue {
    fn can_probe(&self, encoder: &Encoder, outstanding: u32, now: Instant) -> bool {
        encoder.large
            && encoder.generation == self.generation
            && encoder.previous.is_some()
            && outstanding == 1
            && !self.recent.full()
            && self.recent.tracking
            && self.recent.ids[1].is_some()
            && encoder.next_at.is_some_and(|at| now >= at)
            && encoder.ack_deadline.is_some_and(|until| now < until)
            && self
                .pending
                .as_ref()
                .is_some_and(|f| !f.inspected && !f.repaint)
    }

    // A capture or pause can race the comparison. Never overwrite a
    // newer capture or restore pixels discarded by a pause.
    fn finish_probe(&mut self, mut frame: Frame, generation: u64, small: bool) -> Option<Frame> {
        if self.generation != generation || self.pending.is_some() {
            return None;
        }
        if small {
            frame.follow_up = true;
            return Some(frame);
        }
        frame.inspected = true;
        self.pending = Some(frame);
        None
    }
}

struct Session {
    queue: Mutex<Queue>,
    cancelled: AtomicBool,
    dims: (u16, u16),
    motion: bool,
    bitrate: u32,
    handle: GfxServerHandle,
    sender: UnboundedSender<ServerEvent>,
    // ClearCodec numbering belongs to the channel, including across
    // ResetGraphics, resizes, and replacement of this worker.
    refine: Arc<Mutex<crate::refine::Refine>>,
    epoch: Instant,
    runtime: tokio::runtime::Handle,
}

pub(super) struct Output(Arc<Session>);

impl Drop for Output {
    fn drop(&mut self) {
        // Never join under the connection lock. The worker can be waiting
        // for the pipeline mutex held by the on_close/on_ready callback.
        // Serialize cancellation with the final enqueue. IronRDP drains
        // old connection events before the next client starts.
        let _guard = self.0.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.0.cancelled.store(true, Ordering::Release);
    }
}

impl Output {
    pub(super) fn new(
        dims: (u16, u16),
        motion: bool,
        bitrate: u32,
        handle: GfxServerHandle,
        sender: UnboundedSender<ServerEvent>,
        refine: Arc<Mutex<crate::refine::Refine>>,
    ) -> Self {
        if motion {
            tracing::info!(?dims, "Progressive motion enabled");
        }
        Self(Arc::new(Session {
            queue: Mutex::new(Queue {
                idle: Some(Encoder::default()),
                ..Queue::default()
            }),
            cancelled: AtomicBool::new(false),
            dims,
            motion,
            bitrate,
            handle,
            sender,
            refine,
            epoch: Instant::now(),
            runtime: tokio::runtime::Handle::current(),
        }))
    }

    pub(super) fn acknowledged(&self, id: u32, suspended: bool) {
        let mut queue = self.0.queue.lock().unwrap();
        queue.recent.acknowledged(id, suspended);
        if queue.waiting_for_ack {
            queue.waiting_for_ack = false;
            self.start_pending(&mut queue);
        }
    }

    pub(super) fn pause(&self) {
        let mut queue = self.0.queue.lock().unwrap();
        queue.generation = queue.generation.wrapping_add(1);
        queue.pending = None;
        // Capture retains the last image and submits a full repaint on resume.
        // Keep the existing surface, its frame sequence and any ACK debt.
    }

    fn start_pending(&self, queue: &mut Queue) {
        if queue.waiting_for_ack || queue.pending.is_none() {
            return;
        }
        if let Some(encoder) = queue.idle.take() {
            let session = self.0.clone();
            self.0.runtime.spawn_blocking(move || session.run(encoder));
        }
    }

    pub(super) fn submit(&self, bgra: &[u8], stride: usize, repaint: bool) -> Result<()> {
        let (w, h) = self.0.dims;
        let row = usize::from(w) * 4;
        let rows = usize::from(h);
        ensure!(
            row > 0 && rows > 0 && stride >= row && bgra.len() / stride >= rows,
            "invalid Progressive capture dimensions"
        );
        let mut queue = self.0.queue.lock().unwrap();
        let frame = queue.pending.get_or_insert_with(Frame::default);
        frame.repaint |= repaint;
        let now = Instant::now();
        frame.pending_since.get_or_insert(now);
        if frame.latest.replace(now).is_some() {
            frame.replaced = frame.replaced.saturating_add(1);
        }
        frame.inspected = false;
        frame.pixels.clear();
        frame.pixels.reserve(row * rows);
        if stride == row {
            frame.pixels.extend_from_slice(&bgra[..row * rows]);
        } else {
            for line in bgra.chunks_exact(stride).take(rows) {
                frame.pixels.extend_from_slice(&line[..row]);
            }
        }
        self.start_pending(&mut queue);
        Ok(())
    }
}

// A soft target: give a large redraw time to drain, but don't hold a
// subsequent keystroke for seconds after a large initial frame.
fn spacing(bytes: usize, bitrate: u32) -> Duration {
    Duration::from_secs_f64((bytes as f64 * 8.0 / f64::from(bitrate.max(1))).min(0.2))
}

// For a sustained scroll, sampling after the last ACK limits stale motion
// in the TCP queue. Fast ACKs release the next capture immediately. If an
// ACK goes missing, bound the extra wait to one short interval.
fn ack_wait(bytes: usize, slow_scroll: bool) -> Option<Duration> {
    if bytes >= body::LARGE {
        Some(Duration::from_millis(900))
    } else if slow_scroll && bytes >= 16 * 1024 {
        Some(Duration::from_millis(100))
    } else {
        None
    }
}

fn credit_exhausted(outstanding: u32, backpressure: bool) -> bool {
    outstanding >= 64 || backpressure
}

impl Session {
    // This guard must outlive the enqueue. Drop and pause take the same lock.
    fn commit_guard(&self, generation: u64) -> Option<std::sync::MutexGuard<'_, Queue>> {
        let queue = self.queue.lock().unwrap();
        (!self.cancelled.load(Ordering::Acquire) && generation == queue.generation).then_some(queue)
    }

    fn run(&self, mut encoder: Encoder) {
        while !self.cancelled.load(Ordering::Acquire) && !self.sender.is_closed() {
            // Take only the newest image after pacing. The pipeline lock
            // precedes the queue lock, as in the ACK callback and send().
            let start = Instant::now();
            let (frame, generation) = loop {
                if self.cancelled.load(Ordering::Acquire) || self.sender.is_closed() {
                    return;
                }
                {
                    let server = self.handle.lock().unwrap();
                    let mut queue = self.queue.lock().unwrap();
                    if queue.pending.is_none() {
                        queue.idle = Some(encoder);
                        return;
                    }
                    let sent = encoder.surface.is_some();
                    let outstanding = server.frames_in_flight();
                    if sent && credit_exhausted(outstanding, server.should_backpressure()) {
                        // Park under both locks so no ACK can be lost between
                        // observing the limit and publishing the idle worker.
                        // Never manufacture credit by deleting a live surface.
                        queue.waiting_for_ack = true;
                        queue.idle = Some(encoder);
                        return;
                    }
                    let wait_for_recent = sent
                        && outstanding >= 2
                        && queue.recent.full()
                        && start.elapsed() < Duration::from_millis(500);
                    if !wait_for_recent && !queue.recent.pacing(&encoder, Instant::now()) {
                        break (queue.pending.take().unwrap(), queue.generation);
                    }
                    if queue.can_probe(&encoder, outstanding, Instant::now()) {
                        let frame = queue.pending.take().unwrap();
                        let generation = queue.generation;
                        drop(queue);
                        drop(server);
                        let small = local_edit(
                            self.dims,
                            encoder.previous.as_deref().unwrap(),
                            &frame.pixels,
                        );
                        let mut queue = self.queue.lock().unwrap();
                        if let Some(frame) = queue.finish_probe(frame, generation, small) {
                            break (frame, generation);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            if let Err(error) = self.send(&mut encoder, frame, generation) {
                warn!(
                    ?error,
                    "EGFX Progressive update failed; repainting on the next capture"
                );
                encoder.previous = None;
                encoder.represented = None;
            }
        }
    }

    fn send(&self, encoder: &mut Encoder, frame: Frame, generation: u64) -> Result<()> {
        let started = Instant::now();
        let (w, h) = self.dims;
        let repaint = frame.repaint || encoder.generation != generation;
        let previous = if repaint {
            None
        } else {
            encoder.previous.as_deref()
        };
        let mut update = if self.motion {
            crate::progressive::encode_update(
                w,
                h,
                &frame.pixels,
                previous,
                encoder.index,
                encoder.surface.map(|surface| crate::progressive::Motion {
                    surface,
                    represented: encoder.represented.as_deref(),
                    saved: encoder.saved_id.zip(encoder.saved.as_deref()),
                    older: encoder.spare_id.zip(encoder.older.as_deref()),
                }),
            )?
        } else {
            crate::progressive::Update {
                bitmap: crate::progressive::encode(w, h, &frame.pixels, previous, encoder.index)?,
                ..Default::default()
            }
        };
        let encode_us = started.elapsed().as_micros() as u64;
        let copies = update.copies.len();
        let mut represented = update.represented.take();
        if update.bitmap.is_none() && copies == 0 {
            return Ok(());
        }
        let recall = update
            .copies
            .first()
            .filter(|copy| copy.source_surface_id != copy.destination_surface_id);
        let restored = recall.is_some();
        let from_older =
            recall.is_some_and(|copy| Some(copy.source_surface_id) == encoder.spare_id);
        let split_view = restored
            && update
                .copies
                .iter()
                .map(|c| {
                    let r = &c.source_rectangle;
                    u64::from(r.right - r.left) * u64::from(r.bottom - r.top)
                })
                .sum::<u64>()
                * 4
                < u64::from(w) * u64::from(h) * 3;
        let mut advances_codec = update.bitmap.is_some();
        let encoded = update.bitmap.as_ref().map_or(0, Vec::len);
        // A saved-view recall can leave small changes inside copied tiles.
        // All copies in this batch share the same offscreen source.
        let recalled = if restored
            && (body::PATCH_MIN..body::LARGE).contains(&encoded)
            && frame.pixels.len() <= crate::progressive::SMALL_FRAME_BYTES
        {
            let source = if from_older {
                &encoder.older
            } else {
                &encoder.saved
            };
            source
                .as_deref()
                .zip(encoder.represented.as_deref().or(previous))
                .map(|(src, old)| {
                    crate::progressive::after_copies(usize::from(w) * 4, old, src, &update.copies)
                })
        } else {
            None
        };
        // Use the regular frame API for the initial surface, small bitmaps,
        // and every frame when motion is disabled.
        let (data, mut prepared) = match encoder.surface {
            Some(surface) if self.motion && (copies > 0 || encoded >= body::PATCH_MIN) => {
                (Vec::new(), Some(body::Body::prepare(surface, update)?))
            }
            _ => (
                update
                    .bitmap
                    .ok_or_else(|| anyhow!("missing Progressive bitmap"))?,
                None,
            ),
        };
        // Cap the extra client surfaces together at 16 MB. Avoid replacing
        // the pre-switch image with a rapid series of transition frames.
        let redraw = prepared.is_some() && copies == 0 && encoded >= body::LARGE;
        let mut clear_seq = None;
        let mut clear_count = 0;
        if encoded >= body::PATCH_MIN {
            if let (Some(surface), Some(body), Some(capture)) =
                (encoder.surface, prepared.as_mut(), previous)
            {
                let seq = self.refine.lock().unwrap().next_seq();
                let reference = encoder.represented.as_deref().unwrap_or(capture);
                let overlay = recalled
                    .as_deref()
                    .or(redraw.then_some(reference))
                    .and_then(|base| {
                        body.prefer_overlay(surface, self.dims, &frame.pixels, base, seq)
                    });
                if let Some((count, next)) = overlay {
                    clear_count = count;
                    represented = next;
                } else if redraw
                    && body.prefer_clear(surface, self.dims, &frame.pixels, reference, seq)
                {
                    clear_count = 1;
                    represented = None;
                } else {
                    clear_count = body.prefer_repairs(surface, self.dims, &frame.pixels, seq);
                }
                if clear_count > 0 {
                    clear_seq = Some(seq);
                    advances_codec = false;
                }
            }
        }
        let save = prepared.is_some()
            && previous.is_some()
            && frame.pixels.len() <= crate::progressive::SMALL_FRAME_BYTES
            // If we already have both views, keep them over a mixed screen.
            && !(restored && encoder.split_view && encoder.older.is_some())
            && (restored
                || (redraw
                    && encoder
                        .last_redraw
                        .is_none_or(|at| at.elapsed() >= Duration::from_millis(250))));
        // No capture, comparison, or wavelet transform under the pipeline
        // lock. A reset cancels the previous worker, even for the same size.
        let mut server = self.handle.lock().unwrap();
        // Drop and pause take this same lock. Once we mutate the pipeline,
        // commit the entire batch (including surface setup) before either
        // can invalidate our output. Never check cancellation after drain.
        let Some(mut queue) = self.commit_guard(generation) else {
            return Ok(());
        };
        if !server.is_ready() {
            return Ok(());
        }
        // Never reserve a sequence for an abandoned capture. The channel
        // has one active sender and the lock order is server, queue, refine.
        let mut clear = clear_seq.map(|seq| (seq, self.refine.lock().unwrap()));
        if let Some((seq, state)) = &clear {
            ensure!(state.next_seq() == *seq, "ClearCodec sequence changed");
        }
        let channel = server
            .channel_id()
            .ok_or_else(|| anyhow!("missing EGFX channel"))?;
        let surface = match encoder.surface {
            Some(id) => id,
            None => {
                server.resize_with_monitors(
                    w,
                    h,
                    vec![Monitor {
                        left: 0,
                        top: 0,
                        right: i32::from(w) - 1,
                        bottom: i32::from(h) - 1,
                        flags: MonitorFlags::PRIMARY,
                    }],
                );
                let id = server
                    .create_surface_with_format(w, h, PixelFormat::XRgb)
                    .ok_or_else(|| anyhow!("creating Progressive surface"))?;
                ensure!(
                    server.map_surface_to_output(id, 0, 0),
                    "mapping Progressive surface"
                );
                encoder.surface = Some(id);
                id
            }
        };
        let mut saved = false;
        if save {
            // A -> B -> C -> A must keep C available for the return.
            // Save into the slot that is NOT the upcoming copy source.
            let spare = if from_older {
                encoder.saved_id
            } else {
                encoder
                    .spare_id
                    .or_else(|| server.create_surface_with_format(w, h, PixelFormat::XRgb))
            };
            if let (Some(spare), Some(body)) = (spare, prepared.as_mut()) {
                body.save_first(surface, spare, w, h)?;
                if !from_older {
                    encoder.spare_id = Some(spare);
                }
                saved = true;
            }
        }
        let bytes = prepared.as_ref().map_or(data.len(), body::Body::bytes);
        let timestamp = self.epoch.elapsed().as_millis() as u32;
        let id = server
            .send_remotefx_progressive_frame(surface, u32::from(surface), data, timestamp)
            .ok_or_else(|| anyhow!("queueing Progressive frame"))?;
        let mut batch = server.drain_output();
        if let Some(body) = prepared {
            body.install(&mut batch)?;
        }
        let messages = encode_dvc_messages(channel, batch, ChannelFlags::SHOW_PROTOCOL)
            .map_err(|e| anyhow!("framing Progressive update: {e}"))?;
        self.sender
            .send(ServerEvent::Egfx(EgfxServerMessage::SendMessages {
                messages,
            }))
            .map_err(|_| anyhow!("EGFX sender closed"))?;
        if let Some((seq, mut state)) = clear.take() {
            state.on_chunk_sent(seq, clear_count);
        }
        if encoder.index == 0 {
            queue.recent = RecentFrames::default();
        }
        queue.recent.sent(id);
        let slow_scroll = copies > 0
            && !restored
            && queue
                .recent
                .slow_until
                .is_some_and(|until| Instant::now() < until);
        drop(queue);
        drop(server);
        debug!(
            id,
            bytes,
            w,
            h,
            encoded,
            copies,
            saved,
            restored,
            resampled = represented.is_some(),
            from_older,
            slow_scroll,
            follow_up = frame.follow_up,
            replaced = frame.replaced,
            pending_us = frame.pending_since.map_or(0, |t| started.saturating_duration_since(t).as_micros() as u64),
            latest_us = frame.latest.map_or(0, |t| started.saturating_duration_since(t).as_micros() as u64),
            encode_us,
            total_us = started.elapsed().as_micros() as u64,
            clear = clear_seq.is_some(),
            clear_seq = ?clear_seq,
            clear_count,
            "EGFX shipped Progressive frame"
        );
        if let Some(s) = crate::stats::global() {
            s.frames_sent.store(u64::from(id), Ordering::Relaxed);
        }
        let queued = Instant::now();
        encoder.next_at = Some(queued + spacing(bytes, self.bitrate));
        encoder.large = self.motion && bytes >= body::LARGE;
        encoder.ack_deadline = if self.motion {
            ack_wait(bytes, slow_scroll).map(|wait| queued + wait)
        } else {
            None
        };
        // Only a successfully queued frame can change the active reference.
        encoder.generation = generation;
        let previous_is_valid = !repaint && encoder.previous.is_some();
        if !previous_is_valid {
            encoder.saved = None;
            encoder.older = None;
            encoder.split_view = false;
            encoder.last_redraw = None;
        } else if saved {
            if !from_older {
                std::mem::swap(&mut encoder.saved_id, &mut encoder.spare_id);
                encoder.older = encoder.saved.take();
            }
            encoder.saved = encoder
                .represented
                .take()
                .or_else(|| encoder.previous.take());
        }
        // Keep a view stable through bursts of transition frames. Measure
        // the quiet gap since the last redraw, including frames we didn't
        // save, so a long animation doesn't periodically evict the view.
        if previous_is_valid && (redraw || restored) {
            encoder.last_redraw = Some(queued);
            encoder.split_view = split_view;
        }
        encoder.previous = Some(frame.pixels);
        encoder.represented = represented;
        if advances_codec {
            encoder.index = encoder.index.wrapping_add(1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_edit_requires_one_bounded_changed_region() {
        let old = vec![0u8; 256 * 256 * 4];
        let mut new = old.clone();
        let small = |pixels: &[u8]| local_edit((256, 256), &old, pixels);
        assert!(!small(&new));
        new[4 * (63 * 256 + 63)] = 1;
        new[4 * (126 * 256 + 126)] = 2;
        assert!(small(&new));
        new[4 * (127 * 256 + 63)] = 3;
        assert!(!small(&new));
        new[4 * (127 * 256 + 63)] = 0;
        new[4 * (63 * 256 + 127)] = 4;
        assert!(!small(&new));
        assert!(!small(&new[4..]));
        assert!(!local_edit((0, 0), &[], &[]));
    }

    #[test]
    fn follow_up_requires_one_large_unacknowledged_frame_and_bitrate_credit() {
        let now = Instant::now();
        let ready = now + Duration::from_millis(130);
        let mut encoder = Encoder {
            next_at: Some(ready),
            ack_deadline: Some(now + Duration::from_millis(900)),
            previous: Some(vec![0; 4]),
            large: true,
            ..Encoder::default()
        };
        let mut queue = Queue {
            pending: Some(Frame::default()),
            ..Queue::default()
        };
        queue.recent.sent(1);
        assert!(!queue.can_probe(&encoder, 1, ready));
        queue.recent.acknowledged(1, false);
        queue.recent.sent(2);
        assert!(!queue.can_probe(&encoder, 1, now));
        assert!(!queue.can_probe(&encoder, 2, ready));
        assert!(!queue.can_probe(&encoder, 1, ready + Duration::from_secs(1)));
        assert!(queue.can_probe(&encoder, 1, ready));
        encoder.large = false;
        assert!(!queue.can_probe(&encoder, 1, ready));
        encoder.large = true;
        queue.pending.as_mut().unwrap().repaint = true;
        assert!(!queue.can_probe(&encoder, 1, ready));
        queue.pending.as_mut().unwrap().repaint = false;
        let frame = queue.pending.take().unwrap();
        assert!(queue.finish_probe(frame, 0, false).is_none());
        assert!(!queue.can_probe(&encoder, 1, ready));
        queue.pending.as_mut().unwrap().inspected = false;
        queue.recent.sent(3);
        assert!(!queue.can_probe(&encoder, 1, ready));
        queue.recent.acknowledged(3, false);
        assert!(!queue.can_probe(&encoder, 1, ready));
    }

    #[test]
    fn probe_never_replaces_a_new_capture_or_revives_a_paused_one() {
        let frame = |v| Frame {
            pixels: vec![v; 4],
            ..Frame::default()
        };
        let mut queue = Queue {
            pending: Some(frame(2)),
            ..Queue::default()
        };
        assert!(queue.finish_probe(frame(1), 0, true).is_none());
        assert!(queue.finish_probe(frame(1), 0, false).is_none());
        assert_eq!(queue.pending.take().unwrap().pixels, [2; 4]);
        queue.generation += 1;
        assert!(queue.finish_probe(frame(2), 0, false).is_none());
        assert!(queue.finish_probe(frame(2), 0, true).is_none());
        assert!(queue.pending.is_none());
        let picked = queue.finish_probe(frame(3), 1, true).unwrap();
        assert!(picked.follow_up);
        assert_eq!(picked.pixels, [3; 4]);
        assert!(queue.pending.is_none());
    }

    #[test]
    fn credit_is_bounded_even_when_ironrdp_has_no_limit() {
        assert!(!credit_exhausted(63, false));
        assert!(credit_exhausted(64, false));
        assert!(credit_exhausted(1, true));
    }

    #[tokio::test]
    async fn parked_worker_keeps_latest_pixels_and_invalidates_old_commits() {
        let server =
            super::super::GraphicsPipelineServer::new(Box::new(super::super::GfxHandler {
                ctx: Arc::new(Mutex::new(None)),
            }));
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let output = Output::new(
            (1, 1),
            false,
            1_000_000,
            Arc::new(Mutex::new(server)),
            sender,
            Arc::default(),
        );
        let session = output.0.clone();
        {
            let mut queue = session.queue.lock().unwrap();
            queue.waiting_for_ack = true;
            queue.idle.as_mut().unwrap().surface = Some(7);
        }
        output.submit(&[1; 4], 4, true).unwrap();
        output.submit(&[2; 4], 4, false).unwrap();
        {
            let guard = session.commit_guard(0).unwrap();
            assert!(session.queue.try_lock().is_err());
            let pending = guard.pending.as_ref().unwrap();
            assert_eq!(pending.pixels, [2; 4]);
            assert_eq!(pending.replaced, 1);
            assert!(pending.latest >= pending.pending_since);
            assert!(pending.repaint);
        }
        output.pause();
        assert!(session.commit_guard(0).is_none());
        output.acknowledged(12, false);
        {
            let guard = session.commit_guard(1).unwrap();
            assert!(!guard.waiting_for_ack);
            assert!(guard.pending.is_none());
            assert_eq!(guard.idle.as_ref().unwrap().surface, Some(7));
        }
        drop(output);
        assert!(session.commit_guard(1).is_none());
    }

    #[test]
    fn missing_old_acks_do_not_throttle_a_restored_desktop() {
        let mut recent = RecentFrames::default();
        recent.sent(u32::MAX - 1);
        recent.sent(u32::MAX);
        assert!(recent.full());
        // After a timeout, send the latest capture. Only that ACK arrives.
        recent.sent(0);
        recent.acknowledged(0, false);
        assert!(!recent.full());
        recent.sent(1);
        assert!(!recent.full());
        recent.sent(2);
        recent.acknowledged(u32::MAX, false);
        assert!(recent.full());
        recent.acknowledged(1, false);
        assert!(!recent.full());
        recent.sent(3);
        assert!(recent.full());
        recent.acknowledged(2, true);
        assert!(!recent.full());
    }

    #[test]
    fn pace_big_updates_but_keep_small_updates_responsive() {
        assert_eq!(spacing(2_000, 2_000_000), Duration::from_millis(8));
        assert_eq!(spacing(1_000_000, 2_000_000), Duration::from_millis(200));
    }

    #[test]
    fn scroll_backoff_requires_two_in_flight_and_recovers() {
        let mut recent = RecentFrames::default();
        let now = Instant::now();
        let late = now + Duration::from_millis(170);
        recent.ids = [None, Some((3, now))];
        recent.acknowledged_at(3, false, late);
        assert!(recent.slow_until.is_none());
        recent.ids = [Some((4, now)), Some((5, late))];
        recent.acknowledged_at(3, false, late);
        assert!(recent.slow_until.is_none());
        recent.acknowledged_at(4, false, late);
        assert_eq!(recent.slow_until, Some(late + Duration::from_millis(300)));
        recent.acknowledged_at(5, false, late + Duration::from_millis(50));
        assert!(recent.slow_until.is_none());
    }

    #[test]
    fn medium_scroll_follows_ack_only_when_available() {
        let now = Instant::now();
        let medium = 32 * 1024;
        assert_eq!(ack_wait(medium, false), None);
        assert_eq!(ack_wait(8 * 1024, true), None);
        assert_eq!(
            ack_wait(body::LARGE, true),
            Some(Duration::from_millis(900))
        );
        let encoder = Encoder {
            next_at: Some(now + spacing(medium, 6_000_000)),
            ack_deadline: Some(now + ack_wait(medium, true).unwrap()),
            ..Encoder::default()
        };
        let mut recent = RecentFrames::default();
        recent.sent(8);
        let after = now + Duration::from_millis(80);
        assert!(!recent.pacing(&encoder, after));
        recent.acknowledged(7, false);
        assert!(recent.pacing(&encoder, after));
        assert!(!recent.pacing(&encoder, now + Duration::from_millis(100)));
        let slower = Encoder {
            next_at: Some(now + spacing(40 * 1024, 2_000_000)),
            ack_deadline: encoder.ack_deadline,
            ..Encoder::default()
        };
        assert!(recent.pacing(&slower, now + Duration::from_millis(150)));
        assert!(!recent.pacing(&slower, now + Duration::from_millis(164)));
        recent.acknowledged(8, false);
        assert!(!recent.pacing(&slower, now));
        assert!(!recent.pacing(&encoder, now));
        recent.sent(9);
        recent.acknowledged(9, true);
        assert!(recent.pacing(&encoder, now));
        assert!(!recent.pacing(&encoder, after));
    }

    #[test]
    fn large_frame_wait_ends_on_ack_suspension_or_timeout() {
        let now = Instant::now();
        let soon = now + Duration::from_millis(200);
        let late = now + Duration::from_millis(900);
        let encoder = Encoder {
            next_at: Some(soon),
            ack_deadline: Some(late),
            ..Encoder::default()
        };
        let mut recent = RecentFrames::default();
        recent.sent(1);
        assert!(!recent.pacing(&encoder, soon)); // ACK support unknown
        recent.acknowledged(1, false);
        recent.sent(2);
        assert!(recent.pacing(&encoder, soon));
        assert!(!recent.pacing(&encoder, late));
        recent.acknowledged(1, false);
        assert!(recent.pacing(&encoder, soon)); // stale ACK
        recent.acknowledged(2, false);
        assert!(!recent.pacing(&encoder, now)); // early ACK
        recent.sent(3);
        recent.acknowledged(3, true);
        assert!(recent.pacing(&encoder, now));
        assert!(!recent.pacing(&encoder, soon));
    }
}
