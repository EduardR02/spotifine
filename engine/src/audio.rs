//! Lazy, immediate-pause cpal output for librespot.
//!
//! First playback opens the native stream; pause stops it while retaining the
//! callback cursor, queued packets, WSOLA overlap, and resampler history.
//! Processing runs before the ring at the device rate; native opening and ring
//! backpressure are deadline-bounded so dead devices cannot wedge playback.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use librespot_playback::audio_backend::{Sink, SinkError, SinkResult};
use librespot_playback::config::AudioFormat;
use librespot_playback::convert::Converter;
use librespot_playback::decoder::{AudioPacket, AudioPacketPosition};
use librespot_playback::player::DecoderTransition;
use librespot_playback::{NUM_CHANNELS, SAMPLE_RATE};
use crate::types::{AudioOutputDevice, TrackEdit};
use tokio::sync::mpsc;

use renderer_dsp::resample::Resampler;
use renderer_dsp::time_stretch::{AudioPipeline, PipelineConfig};
use crate::spotify_listening::Consumption;

static LISTENING: Mutex<Option<(u64, Arc<Consumption>)>> = Mutex::new(None);

/// Rebinds listening attribution for newly queued packets (already buffered
/// packets retain their original segment).
pub fn set_listening_counter(revision: u64, counter: Option<Arc<Consumption>>) {
    *LISTENING.lock().unwrap_or_else(PoisonError::into_inner) =
        counter.map(|counter| (revision, counter));
}

struct Live {
    output: OutputControl,
    ring: Arc<SampleRing>,
    processing: Mutex<AudioProcessing>,
}

/// Claimed at first `start` (never at construction) and released conditionally
/// on `Drop` so overlapping replacement sinks cannot clobber the active one.
static LIVE: Mutex<Weak<Live>> = Mutex::new(Weak::new());
/// Cached gain read once per device callback, including replacement output.
static SINK_GAIN: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static CUSTOMIZATION_REVISION: AtomicU64 = AtomicU64::new(0);
static COMMITTED_REVISION: AtomicU64 = AtomicU64::new(0);
static CUSTOMIZATION_SPEED: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static CUSTOMIZATION: Mutex<Customization> = Mutex::new(Customization {
    config: None,
    discontinuous: false,
});
static AUDIO_SIGNAL_SENDER: Mutex<Option<mpsc::UnboundedSender<AudioSignal>>> = Mutex::new(None);
/// Optional pinned local OS audio output device name (`None` = System default).
static SELECTED_OUTPUT_DEVICE: Mutex<Option<String>> = Mutex::new(None);
/// Fast lock-free flag mirroring `SELECTED_OUTPUT_DEVICE.is_some()` for OS notification callbacks.
static PINNED_OUTPUT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Stable name of the OS endpoint most recently opened by `create_stream`.
static LAST_OPENED_OUTPUT_KEY: Mutex<Option<String>> = Mutex::new(None);

pub fn normalize_output_device(device: Option<String>) -> Option<String> {
    device.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Updates the pinned local OS output device preference (`None` = System default).
/// Returns whether the normalized preference changed.
pub fn set_selected_output_device(device: Option<String>) -> bool {
    let normalized = normalize_output_device(device);
    let mut slot = SELECTED_OUTPUT_DEVICE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if *slot == normalized {
        return false;
    }
    PINNED_OUTPUT_ACTIVE.store(normalized.is_some(), Ordering::Release);
    *slot = normalized;
    true
}

pub fn selected_output_device() -> Option<String> {
    SELECTED_OUTPUT_DEVICE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Zero-lock check for OS audio topology callbacks; `false` under System default.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn has_selected_output_device() -> bool {
    PINNED_OUTPUT_ACTIVE.load(Ordering::Acquire)
}

pub fn last_opened_output_key() -> Option<String> {
    LAST_OPENED_OUTPUT_KEY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn device_name(device: &cpal::Device) -> Option<String> {
    device
        .name()
        .ok()
        .and_then(|name| normalize_output_device(Some(name)))
}

fn collect_output_devices(
    default_name: Option<String>,
    names: impl IntoIterator<Item = String>,
) -> Vec<AudioOutputDevice> {
    let default_name = normalize_output_device(default_name);
    let mut devices: Vec<AudioOutputDevice> = Vec::new();
    let mut push = |raw: String, is_default: bool| {
        let Some(name) = normalize_output_device(Some(raw)) else {
            return;
        };
        if let Some(existing) = devices.iter_mut().find(|d| d.id == name) {
            existing.is_default |= is_default;
        } else {
            devices.push(AudioOutputDevice {
                id: name.clone(),
                name,
                is_default,
            });
        }
    };
    for raw in names {
        let is_default = default_name
            .as_deref()
            .is_some_and(|def| raw.trim() == def);
        push(raw, is_default);
    }
    if let Some(def) = default_name {
        push(def, true);
    }
    devices.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    devices
}

fn resolve_output_key_from(
    selected: Option<&str>,
    default_name: Option<String>,
    available: &[String],
) -> Option<String> {
    let target = selected
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(target) = target {
        if available.iter().any(|name| name.trim() == target) {
            return Some(target.to_owned());
        }
    }
    normalize_output_device(default_name)
}

/// On-demand enumeration of local OS audio output devices (never opens any stream).
pub fn list_audio_output_devices() -> Result<Vec<AudioOutputDevice>, String> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|d| device_name(&d));
    let iter = host
        .output_devices()
        .map_err(|error| format!("could not list audio output devices: {error}"))?;
    let names = iter.filter_map(|device| device_name(&device));
    Ok(collect_output_devices(default_name, names))
}

/// Resolves the currently active OS output endpoint key for `selected` (`None` = System default).
/// Falls back to the system default endpoint name when a pinned device is unavailable.
pub fn resolve_active_output_key(selected: Option<&str>) -> Option<String> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|d| device_name(&d));
    let target = selected
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(target) = target else {
        return default_name;
    };
    let available: Vec<String> = host
        .output_devices()
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|device| device_name(&device))
        .collect();
    resolve_output_key_from(Some(target), default_name, &available)
}

fn host_has_output_device(host: &cpal::Host) -> bool {
    if host.default_output_device().is_some() {
        return true;
    }
    let Some(target) = selected_output_device() else {
        return false;
    };
    host.output_devices()
        .ok()
        .into_iter()
        .flatten()
        .any(|device| device_name(&device).as_deref() == Some(target.as_str()))
}

fn live() -> Option<Arc<Live>> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner).upgrade()
}

fn claim_live(live: &Arc<Live>) {
    *LIVE.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(live);
}

fn release_live(live: &Arc<Live>) {
    let mut slot = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    if slot.ptr_eq(&Arc::downgrade(live)) {
        *slot = Weak::new();
    }
}

#[derive(Clone, Copy, Debug)]
pub enum AudioSignal {
    /// Delivered at the first frame using the new rate, after old-rate queued audio.
    SpeedBoundary {
        speed: f32,
        revision: u64,
        at: Instant,
    },
    LoopBoundary {
        position_ms: u32,
        revision: u64,
    },
    /// First decoded packet arrived for `revision` (proves audio key & decode succeeded).
    Output {
        revision: u64,
    },
    /// Native callbacks are running for `revision` (reported by producer thread).
    OutputReady { revision: u64 },
    /// Native open/stream error; observable even without a subsequent write.
    OutputFailed { revision: u64, blocked: bool },
    /// Ring write timed out after [`WRITE_DRAIN_TIMEOUT`].
    OutputStalled {
        revision: u64,
    },
    /// Decoder handed the sink an unplayable packet.
    DecodeFailed {
        revision: u64,
    },
}

/// Sends a signal from the player thread or device error callback (never the RT callback).
fn signal(signal: AudioSignal) {
    let sender = AUDIO_SIGNAL_SENDER
        .lock()
        .expect("audio signal sender should not be poisoned");
    if let Some(sender) = sender.as_ref() {
        let _ = sender.send(signal);
    }
}

struct Customization {
    config: Option<PipelineConfig>,
    /// Sticky until consumed so a natural boundary after a seek still resets filter state.
    discontinuous: bool,
}

pub fn install_signal_sender(sender: mpsc::UnboundedSender<AudioSignal>) {
    *AUDIO_SIGNAL_SENDER
        .lock()
        .expect("audio signal sender should not be poisoned") = Some(sender);
}

/// Stages a discontinuous customization for its owning decoder command.
pub fn configure_customization_at_loop_pass(
    edit: Option<TrackEdit>,
    speed: f32,
    position_ms: u32,
    loop_pass: u32,
) -> u64 {
    set_customization(edit, speed, position_ms, true, loop_pass)
}

/// Stages a gapless track while retaining outgoing audio and filter history.
pub fn configure_customization_after_natural_boundary(
    edit: Option<TrackEdit>,
    speed: f32,
    position_ms: u32,
) -> u64 {
    set_customization(edit, speed, position_ms, false, 1)
}

/// Changes rate without clearing the ring, resetting edits, or seeking.
pub fn set_customization_speed(speed: f32) {
    let mut customization = CUSTOMIZATION
        .lock()
        .expect("audio customization should not be poisoned");
    let config = customization.config.get_or_insert(PipelineConfig {
        edit: None,
        speed,
        position_ms: 0,
        loop_pass: 1,
    });
    config.speed = speed;
    CUSTOMIZATION_SPEED.store(speed.to_bits(), Ordering::Release);
}

fn set_customization(
    edit: Option<TrackEdit>,
    speed: f32,
    position_ms: u32,
    discontinuous: bool,
    loop_pass: u32,
) -> u64 {
    let config = PipelineConfig {
        edit,
        speed,
        position_ms,
        loop_pass: loop_pass.max(1),
    };
    let active = config.active();
    let mut customization = CUSTOMIZATION
        .lock()
        .expect("audio customization should not be poisoned");
    customization.config = active.then_some(config);
    CUSTOMIZATION_SPEED.store(speed.to_bits(), Ordering::Release);
    customization.discontinuous |= discontinuous;
    let revision = CUSTOMIZATION_REVISION
        .fetch_add(1, Ordering::Release)
        .wrapping_add(1);
    drop(customization);

    if discontinuous {
        if let Some(live) = live() {
            let user_paused = live.ring.clear();
            live.output.discard_if_paused(user_paused);
        }
    }

    revision
}

/// Fences the incumbent decoder and mutes its output before a paced load waits.
pub(super) fn retire_decoder() -> u64 {
    let revision = {
        let _customization = CUSTOMIZATION.lock().expect("audio customization should not be poisoned");
        CUSTOMIZATION_REVISION.fetch_add(1, Ordering::Release).wrapping_add(1)
    };
    pause_output();
    revision
}

/// Binds the staged revision to a command handled on the decoder thread.
pub fn decoder_transition(revision: u64) -> DecoderTransition {
    DecoderTransition {
        revision,
        commit: Box::new(move || {
            let customization = CUSTOMIZATION.lock().expect("audio customization should not be poisoned");
            if CUSTOMIZATION_REVISION.load(Ordering::Acquire) != revision {
                return false;
            }
            COMMITTED_REVISION.store(revision, Ordering::Release);
            if let Some(live) = live() {
                live.output.status.revision.store(revision, Ordering::Release);
                live.output.status.ready.store(false, Ordering::Release);
            }
            drop(customization);
            true
        }),
        is_current: Box::new(move || current_decoder_revision(revision)),
    }
}

fn current_decoder_revision(revision: u64) -> bool {
    CUSTOMIZATION_REVISION.load(Ordering::Acquire) == revision
        && COMMITTED_REVISION.load(Ordering::Acquire) == revision
}

pub fn customization_revision() -> u64 {
    CUSTOMIZATION_REVISION.load(Ordering::Acquire)
}

pub fn customization_pending(revision: u64) -> bool {
    CUSTOMIZATION_REVISION.load(Ordering::Acquire) == revision
        && COMMITTED_REVISION.load(Ordering::Acquire) != revision
}

fn flush_live_tail(
    stall_message: &str,
    fill: impl FnOnce(&mut AudioProcessing, &mut Vec<f32>),
) -> Result<(), String> {
    let Some(live) = live() else { return Ok(()); };
    let mut queued = live.ring.take_recycled();
    let timing = {
        let mut processing = live.processing.lock().unwrap_or_else(PoisonError::into_inner);
        fill(&mut processing, &mut queued);
        (processing.pipeline_revision, processing.speed, processing.output_rate)
    };
    if queued.is_empty() {
        live.ring.recycle_from_producer(queued);
        return Ok(());
    }
    live.ring
        .push_timed_at_generation(
            live.ring.generation.load(Ordering::Acquire),
            queued,
            None,
            0,
            WRITE_DRAIN_TIMEOUT,
            Some(timing),
        )
        .map_err(|()| stall_message.to_owned())
}

/// Flushes the delayed WSOLA overlap region at decoder EOF without resetting the queue.
pub fn finish_natural_boundary() -> Result<(), String> {
    flush_live_tail(
        "audio output stalled while flushing the natural EOF tail",
        |processing, queued| {
            let mut tail = Vec::new();
            if let Some(pipeline) = &mut processing.pipeline {
                pipeline.finish(&mut tail);
            }
            match &mut processing.resampler {
                Some(resampler) => resampler.process(&tail, queued),
                None => queued.extend_from_slice(&tail),
            }
        },
    )
}

/// Flushes the rational resampler only at queue EOF, never between gapless tracks.
pub fn finish_output_tail() -> Result<(), String> {
    flush_live_tail(
        "audio output stalled while flushing the resampler tail",
        |processing, queued| {
            if let Some(resampler) = &mut processing.resampler {
                resampler.finish(queued);
            }
        },
    )
}

#[derive(Debug)]
pub enum OutputError {
    NoDeviceAvailable,
    Other(String),
}

impl fmt::Display for OutputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDeviceAvailable => formatter.write_str("no output device is present"),
            Self::Other(text) => formatter.write_str(text),
        }
    }
}

/// Max wait for ring space before declaring output stalled.
const WRITE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Decoded-audio write-ahead budget (ms) at the device rate.
const WRITE_AHEAD_MS: usize = 150;

fn write_ahead_samples(rate: u32) -> usize {
    rate as usize * NUM_CHANNELS as usize * WRITE_AHEAD_MS / 1000
}

/// Bounded packet ring between the player thread and the real-time audio callback.
struct SampleRing {
    capacity: AtomicUsize,
    state: Mutex<RingState>,
    space_freed: Condvar,
    /// Bumped on `clear()` so `LiveSource` drops its in-flight packet.
    generation: AtomicU64,
    retaining_pause: AtomicBool,
    #[cfg(test)]
    empty_pops: AtomicU64,
}

#[derive(Default)]
struct RingPacket {
    samples: Vec<f32>,
    /// Nonzero on the packet that ends a loop pass. The callback acknowledges
    /// it once played through; see [`RingState::marker`].
    boundary_id: u64,
    timing: Option<PacketTiming>,
    listening: Option<ListeningPacket>,
}

struct ListeningPacket {
    counter: Arc<Consumption>,
    frames: usize,
    rate: u32,
    speed: f32,
}

impl ListeningPacket {
    fn flush(&mut self) {
        self.counter.record(std::mem::take(&mut self.frames), self.rate, self.speed);
    }
}

impl Drop for ListeningPacket {
    fn drop(&mut self) {
        self.flush();
        self.counter.pending_packets.fetch_sub(1, Ordering::Release);
    }
}

/// A queued loop marker the engine has not been told about yet.
#[derive(Clone, Copy)]
struct LoopMarker {
    boundary_id: u64,
    position_ms: u32,
    /// The customization revision that produced the marker. A packet can
    /// outlive a seek/track change, so reading the current global revision at
    /// delivery time would incorrectly retag stale audio as current.
    revision: u64,
}

#[derive(Clone, Copy)]
struct PacketTiming {
    revision: u64,
    start_ms: f64,
    duration_ms: f64,
    speed: f32,
}

#[derive(Clone, Copy)]
struct AudibleClock {
    timing: PacketTiming,
    at: Instant,
}

const RECYCLE_POOL_CAPACITY: usize = 64;
const MAX_RECYCLED_CAPACITY: usize = 65_536;

struct RingState {
    packets: VecDeque<RingPacket>,
    /// Pre-allocated buffer return pool so the RT callback never frees heap memory.
    recycled: Vec<Vec<f32>>,
    queued_samples: usize,
    next_boundary_id: u64,
    consumed_boundary_id: u64,
    /// Queued loop marker reported by the producer once the callback consumes it.
    marker: Option<LoopMarker>,
    /// Speed change reached by the callback, reported on the producer's next push.
    speed_boundary: Option<AudioSignal>,
    timeline_revision: u64,
    timeline_ms: f64,
    audible: Option<AudibleClock>,
    paused_elapsed_ms: Option<f64>,
}

impl SampleRing {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(SampleRing {
            capacity: AtomicUsize::new(capacity),
            state: Mutex::new(RingState {
                packets: VecDeque::with_capacity(64),
                recycled: Vec::with_capacity(RECYCLE_POOL_CAPACITY),
                queued_samples: 0,
                next_boundary_id: 0,
                consumed_boundary_id: 0,
                marker: None,
                speed_boundary: None,
                timeline_revision: 0,
                timeline_ms: 0.0,
                audible: None,
                paused_elapsed_ms: None,
            }),
            space_freed: Condvar::new(),
            generation: AtomicU64::new(0),
            retaining_pause: AtomicBool::new(false),
            #[cfg(test)]
            empty_pops: AtomicU64::new(0),
        })
    }

    /// Takes a recycled `Vec<f32>` buffer from the pool (or an empty one on
    /// cold start), trimming excess/oversized buffers on the producer thread so
    /// the RT callback's pool always has headroom.
    fn take_recycled(&self) -> Vec<f32> {
        let mut state = self.lock();
        let mut dropped = Vec::new();
        let mut chosen = Vec::new();
        while let Some(mut candidate) = state.recycled.pop() {
            candidate.clear();
            if candidate.capacity() <= MAX_RECYCLED_CAPACITY {
                chosen = candidate;
                break;
            }
            dropped.push(candidate);
        }
        while state.recycled.len() > RECYCLE_POOL_CAPACITY / 2 {
            if let Some(extra) = state.recycled.pop() {
                dropped.push(extra);
            }
        }
        drop(state);
        drop(dropped);
        chosen
    }

    /// Returns an unused producer-side buffer back to the pool if space allows.
    fn recycle_from_producer(&self, mut buffer: Vec<f32>) {
        if buffer.capacity() == 0 || buffer.capacity() > MAX_RECYCLED_CAPACITY {
            return;
        }
        buffer.clear();
        let mut state = self.lock();
        if state.recycled.len() < RECYCLE_POOL_CAPACITY / 2 {
            state.recycled.push(buffer);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push_timed_at_generation(
        &self,
        generation: u64,
        samples: Vec<f32>,
        loop_to_ms: Option<u32>,
        loop_revision: u64,
        timeout: Duration,
        timing: Option<(u64, f32, u32)>,
    ) -> Result<(), ()> {
        let deadline = Instant::now() + timeout;
        // Resolve the listening counter BEFORE taking `SampleRing.state` so the
        // `LISTENING` lock is never nested inside the ring lock shared with the
        // real-time audio callback.
        let listening_counter = timing.and_then(|(revision, _, _)| {
            if samples.is_empty() {
                return None;
            }
            let binding = LISTENING.lock().unwrap_or_else(PoisonError::into_inner);
            let (_, counter) = binding.as_ref().filter(|(bound, _)| *bound == revision)?;
            Some(Arc::clone(counter))
        });
        let mut state = self.lock();
        if self.generation.load(Ordering::Acquire) != generation {
            return Ok(());
        }
        while state.queued_samples >= self.capacity.load(Ordering::Relaxed)
            && !self.retaining_pause.load(Ordering::Acquire)
        {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(());
            };
            let (guard, _) = self
                .space_freed
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
            if self.generation.load(Ordering::Acquire) != generation {
                return Ok(());
            }
        }
        let boundary_id = if let Some(position_ms) = loop_to_ms {
            state.next_boundary_id = state.next_boundary_id.wrapping_add(1);
            let boundary_id = state.next_boundary_id;
            state.marker = Some(LoopMarker { boundary_id, position_ms, revision: loop_revision });
            boundary_id
        } else {
            0
        };
        let listening = listening_counter.and_then(|counter| {
            let (_, speed, rate) = timing?;
            counter.pending_packets.fetch_add(1, Ordering::Relaxed);
            Some(ListeningPacket { counter, frames: 0, rate, speed })
        });
        let timing = timing.filter(|_| !samples.is_empty()).map(|(revision, speed, rate)| {
            if state.timeline_revision != revision {
                state.timeline_revision = revision;
                state.timeline_ms = 0.0;
            }
            let duration_ms = samples.len() as f64 * 1_000.0
                / (f64::from(rate) * f64::from(NUM_CHANNELS));
            let timing = PacketTiming {
                revision,
                start_ms: state.timeline_ms,
                duration_ms,
                speed,
            };
            state.timeline_ms += duration_ms * f64::from(speed);
            timing
        });
        state.queued_samples += samples.len();
        state.packets.push_back(RingPacket {
            samples,
            boundary_id,
            timing,
            listening,
        });
        self.settle(state, deadline)
    }

    /// Reports callback-reached speed/loop boundaries and holds the producer
    /// until an outstanding loop marker is heard (released by pause or clear).
    fn settle<'a>(
        &'a self,
        mut state: std::sync::MutexGuard<'a, RingState>,
        deadline: Instant,
    ) -> Result<(), ()> {
        loop {
            let speed = state.speed_boundary.take();
            let reached = state.marker
                .filter(|marker| state.consumed_boundary_id >= marker.boundary_id);
            if reached.is_some() {
                state.marker = None;
            }
            let hold = state.marker.is_some() && !self.retaining_pause.load(Ordering::Acquire);
            if speed.is_some() || reached.is_some() {
                drop(state);
                if let Some(speed) = speed {
                    signal(speed);
                }
                if let Some(marker) = reached {
                    signal(AudioSignal::LoopBoundary {
                        position_ms: marker.position_ms,
                        revision: marker.revision,
                    });
                }
                if !hold {
                    return Ok(());
                }
                state = self.lock();
                continue;
            }
            if !hold {
                return Ok(());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(());
            };
            let (guard, _) = self
                .space_freed
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = guard;
        }
    }

    /// Takes the next packet, or `None` when the producer has fallen behind,
    /// returning the consumer's finished `Vec<f32>` buffer to the recycle pool
    /// so the real-time audio callback never frees heap memory.
    fn pop_recycling(&self, mut returned: Vec<f32>) -> Option<RingPacket> {
        let mut state = self.lock();
        if returned.capacity() > 0 && state.recycled.len() < state.recycled.capacity() {
            returned.clear();
            state.recycled.push(returned);
        }
        let Some(packet) = state.packets.pop_front() else {
            #[cfg(test)]
            self.empty_pops.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        state.queued_samples -= packet.samples.len();
        if let Some(timing) = packet.timing {
            let previous = state.audible;
            let at = Instant::now();
            state.audible = Some(AudibleClock { timing, at });
            if state.paused_elapsed_ms.is_some() {
                state.paused_elapsed_ms = Some(0.0);
            }
            if previous.is_none_or(|previous| previous.timing.revision != timing.revision
                || previous.timing.speed != timing.speed)
            {
                state.speed_boundary = Some(AudioSignal::SpeedBoundary {
                    speed: timing.speed,
                    revision: timing.revision,
                    at,
                });
            }
        }
        drop(state);
        self.space_freed.notify_one();
        Some(packet)
    }

    fn acknowledge_boundary(&self, boundary_id: u64) {
        if boundary_id == 0 {
            return;
        }
        let mut state = self.lock();
        state.consumed_boundary_id = state.consumed_boundary_id.max(boundary_id);
        drop(state);
        self.space_freed.notify_all();
    }

    fn audible_elapsed_ms(&self, revision: u64) -> Option<f64> {
        self.audible_elapsed_at(revision, Instant::now())
    }

    /// Wall time until everything handed to this ring has been heard: the rest
    /// of the packet the device is playing plus every packet queued behind it.
    /// `None` once it has all played.
    fn tail_remaining_at(&self, now: Instant) -> Option<Duration> {
        let state = self.lock();
        let playing = state.audible.map_or(0.0, |clock| {
            (clock.timing.duration_ms
                - now.saturating_duration_since(clock.at).as_secs_f64() * 1_000.0)
                .max(0.0)
        });
        let queued: f64 = state.packets.iter()
            .filter_map(|packet| packet.timing)
            .map(|timing| timing.duration_ms)
            .sum();
        let remaining = playing + queued;
        (remaining > 0.0).then(|| Duration::from_secs_f64(remaining / 1_000.0))
    }

    fn audible_elapsed_at(&self, revision: u64, at: Instant) -> Option<f64> {
        let state = self.lock();
        let Some(clock) = state.audible.filter(|clock| clock.timing.revision == revision) else {
            // Before the first callback, queued audio is still at its initial
            // source offset; a decoder-head event is not audible progress.
            return state.packets.iter().find_map(|packet|
                packet.timing.filter(|timing| timing.revision == revision)
                    .map(|timing| timing.start_ms));
        };
        Some(clock.timing.start_ms
            + state.paused_elapsed_ms.unwrap_or_else(||
                (at.saturating_duration_since(clock.at).as_secs_f64() * 1_000.0)
                    .min(clock.timing.duration_ms)) * f64::from(clock.timing.speed))
    }

    fn pause_at(&self, at: Instant) {
        let mut state = self.lock();
        if state.paused_elapsed_ms.is_none() {
            state.paused_elapsed_ms = Some(state.audible.map_or(0.0, |clock|
                (at.saturating_duration_since(clock.at).as_secs_f64() * 1_000.0)
                    .min(clock.timing.duration_ms)));
        }
        self.retaining_pause.store(true, Ordering::Release);
        drop(state);
        // A producer may be inside write() when pause arrives. Admit that one
        // in-flight packet so librespot can poll the pause command instead of
        // waiting on a device we have deliberately stopped.
        self.space_freed.notify_all();
    }

    fn resume_at(&self, at: Instant) {
        let mut state = self.lock();
        if let Some(elapsed) = state.paused_elapsed_ms.take() {
            if let Some(clock) = &mut state.audible {
                clock.at = at - Duration::from_secs_f64(elapsed / 1_000.0);
            }
        }
        self.retaining_pause.store(false, Ordering::Release);
    }

    fn stop_processing(&self, processing: &Mutex<AudioProcessing>) {
        if !self.retaining_pause.load(Ordering::Acquire) {
            self.clear();
            processing.lock().unwrap_or_else(PoisonError::into_inner).reset();
        }
    }

    /// Drops every queued packet and tells [`LiveSource`] to drop the one it
    /// holds. Non-blocking: this is what makes `stop()` instant. Returns
    /// whether this ended a user pause's retention.
    fn clear(&self) -> bool {
        let mut guard = self.lock();
        let state = &mut *guard;
        let mut dropped = Vec::new();
        for mut packet in state.packets.drain(..) {
            let mut buffer = std::mem::take(&mut packet.samples);
            if buffer.capacity() > 0
                && buffer.capacity() <= MAX_RECYCLED_CAPACITY
                && state.recycled.len() < RECYCLE_POOL_CAPACITY / 2
            {
                buffer.clear();
                state.recycled.push(buffer);
            } else if buffer.capacity() > 0 {
                dropped.push(buffer);
            }
        }
        state.queued_samples = 0;
        state.consumed_boundary_id = state.next_boundary_id;
        state.marker = None;
        state.speed_boundary = None;
        state.audible = None;
        state.paused_elapsed_ms = None;
        let retained = self.retaining_pause.swap(false, Ordering::AcqRel);
        state.timeline_ms = 0.0;
        state.timeline_revision = 0;
        self.generation.fetch_add(1, Ordering::Release);
        drop(guard);
        drop(dropped);
        self.space_freed.notify_all();
        retained
    }
}

/// Source-time elapsed on the packet currently feeding the device.
pub fn audible_elapsed_ms(revision: u64) -> Option<f64> {
    live()?.ring.audible_elapsed_ms(revision)
}

/// Wall time remaining for queued/audible audio, or `None` once drained.
pub fn output_tail_remaining() -> Option<Duration> {
    live()?.ring.tail_remaining_at(Instant::now())
}

pub fn audible_speed(revision: u64) -> Option<f32> {
    let live = live()?;
    let state = live.ring.lock();
    state.audible.filter(|clock| clock.timing.revision == revision)
        .map(|clock| clock.timing.speed)
        .or_else(|| state.packets.iter().find_map(|packet|
            packet.timing.filter(|timing| timing.revision == revision)
                .map(|timing| timing.speed)))
}

/// Pauses output while retaining the audible packet, queued audio, and processing lookahead.
pub fn pause_output() {
    if let Some(live) = live() {
        live.output.pause();
        live.ring.pause_at(Instant::now());
    }
}

/// Callback proof remains valid after pause, even if no later write reports it.
pub fn output_is_ready(revision: u64) -> bool {
    live().is_some_and(|live| {
        live.output.status.revision.load(Ordering::Acquire) == revision
            && live.output.status.ready.load(Ordering::Acquire)
            && !live.output.status.failed.load(Ordering::Acquire)
    })
}

/// Returns whether the live `OutputSink` holds an open or opening native stream.
pub fn live_output_stream_open() -> Option<bool> {
    let live = live()?;
    let open = live.output.stream.lock().unwrap_or_else(PoisonError::into_inner).is_some()
        || live.output.pending.lock().unwrap_or_else(PoisonError::into_inner).is_some();
    Some(open)
}

/// Anti-pop micro-fade duration on play/resume and pause (~4 ms removes DC-step
/// clicks while feeling instantaneous).
const ANTI_POP_MS: u32 = 4;
/// Silence emitted after fade-out reaches zero so the OS ring buffer (e.g.
/// Windows WASAPI shared mode, ~20–30 ms) drains to pure zeros before
/// `stream.pause()` freezes it — preventing a stale-buffer ripple/pop on resume.
const SILENT_FLUSH_MS: u32 = 35;
const PAUSE_FLUSH_LIMIT: Duration = Duration::from_millis(85);

const PLAY_STATE_STOPPED: u64 = 0;
const PLAY_STATE_PLAYING: u64 = 1;
const PLAY_STATE_FADING_OUT: u64 = 2;
const PLAY_STATE_MASK: u64 = 0b11;

#[inline]
fn pack_play_state(epoch: u64, state: u64) -> u64 {
    (epoch << 2) | (state & PLAY_STATE_MASK)
}

#[inline]
fn unpack_play_state(word: u64) -> (u64, u64) {
    (word >> 2, word & PLAY_STATE_MASK)
}

fn anti_pop_frames(sample_rate: u32) -> usize {
    ((sample_rate as usize).saturating_mul(ANTI_POP_MS as usize) / 1000).clamp(128, 512)
}

fn silent_flush_frames(sample_rate: u32) -> usize {
    ((sample_rate as usize).saturating_mul(SILENT_FLUSH_MS as usize) / 1000).clamp(1024, 4096)
}

/// Packet cursor owned by the native callback; survives stream pause.
struct LiveSource {
    ring: Arc<SampleRing>,
    generation: u64,
    packet: RingPacket,
    pos: usize,
    fade_frames: usize,
    flush_frames: usize,
    silent_frames: usize,
    envelope: f32,
}

impl LiveSource {
    #[cfg(test)]
    fn new(ring: Arc<SampleRing>) -> Self {
        Self::with_fade(ring, 0, 0)
    }

    fn with_fade(ring: Arc<SampleRing>, fade_frames: usize, flush_frames: usize) -> Self {
        let generation = ring.generation.load(Ordering::Acquire);
        LiveSource {
            ring,
            generation,
            packet: RingPacket::default(),
            pos: 0,
            fade_frames,
            flush_frames,
            silent_frames: 0,
            envelope: if fade_frames > 0 { 0.0 } else { 1.0 },
        }
    }

    #[inline]
    fn reset_envelope(&mut self) {
        if self.fade_frames > 0 {
            self.envelope = 0.0;
        }
        self.silent_frames = 0;
    }

    #[inline]
    fn discard_current_packet(&mut self, generation: u64) {
        self.generation = generation;
        // Advance to end so the next pop recycles the Vec without RT frees.
        self.packet.boundary_id = 0;
        self.packet.timing = None;
        self.packet.listening = None;
        self.pos = self.packet.samples.len();
    }

    #[cfg(test)]
    fn render<T: cpal::Sample + cpal::FromSample<f32>>(
        &mut self,
        data: &mut [T],
        channels: usize,
        running: bool,
        gain: f32,
    ) {
        self.render_with_fade(data, channels, running, false, gain);
    }

    fn render_with_fade<T: cpal::Sample + cpal::FromSample<f32>>(
        &mut self,
        data: &mut [T],
        channels: usize,
        running: bool,
        fading_out: bool,
        gain: f32,
    ) -> bool {
        if !running && !fading_out {
            if self.fade_frames > 0 {
                self.envelope = 0.0;
            }
            self.silent_frames = 0;
            data.fill(T::EQUILIBRIUM);
            return false;
        }
        if running {
            self.silent_frames = 0;
        }
        if channels == 0 || data.is_empty() {
            return fading_out && self.envelope <= 0.0 && self.silent_frames >= self.flush_frames;
        }
        let total_frames = data.len() / channels;
        if fading_out && (self.fade_frames == 0 || self.envelope <= 0.0) {
            self.envelope = 0.0;
            data.fill(T::EQUILIBRIUM);
            self.silent_frames = self.silent_frames.saturating_add(total_frames);
            return self.silent_frames >= self.flush_frames;
        }
        let usable = total_frames * channels;
        let mut out = &mut data[..usable];

        let mut generation = self.ring.generation.load(Ordering::Acquire);
        if generation != self.generation {
            self.discard_current_packet(generation);
        }

        let fade_step = if self.fade_frames > 0 {
            1.0 / (self.fade_frames as f32)
        } else {
            0.0
        };
        let mut faded_out = false;

        while !out.is_empty() {
            while self.pos == self.packet.samples.len() {
                self.packet.listening = None;
                self.ring
                    .acknowledge_boundary(std::mem::take(&mut self.packet.boundary_id));
                let returned = std::mem::take(&mut self.packet.samples);
                match self.ring.pop_recycling(returned) {
                    Some(packet) => {
                        self.packet = packet;
                        self.pos = 0;
                        generation = self.ring.generation.load(Ordering::Acquire);
                        if generation != self.generation {
                            self.discard_current_packet(generation);
                        }
                    }
                    None => {
                        self.pos = 0;
                        out.fill(T::EQUILIBRIUM);
                        if fading_out {
                            self.envelope = 0.0;
                            self.silent_frames = self.silent_frames.saturating_add(out.len() / channels);
                            return self.silent_frames >= self.flush_frames;
                        }
                        return false;
                    }
                }
            }

            let avail_frames = (self.packet.samples.len() - self.pos) / NUM_CHANNELS as usize;
            if avail_frames == 0 {
                self.pos = self.packet.samples.len();
                continue;
            }
            let out_frames = out.len() / channels;
            let frames = avail_frames.min(out_frames);
            let src = &self.packet.samples[self.pos..self.pos + frames * NUM_CHANNELS as usize];
            let (dst, rest) = out.split_at_mut(frames * channels);

            let steady = self.fade_frames == 0 || (!fading_out && self.envelope >= 1.0);
            let mut consumed_frames = frames;
            if steady {
                if channels == NUM_CHANNELS as usize {
                    for (d, &s) in dst.iter_mut().zip(src.iter()) {
                        *d = T::from_sample(s * gain);
                    }
                } else if channels == 1 {
                    for (d, pair) in dst.iter_mut().zip(src.chunks_exact(NUM_CHANNELS as usize)) {
                        *d = T::from_sample((pair[0] * gain + pair[1] * gain) * 0.5);
                    }
                } else {
                    for (frame, pair) in dst
                        .chunks_exact_mut(channels)
                        .zip(src.chunks_exact(NUM_CHANNELS as usize))
                    {
                        frame[0] = T::from_sample(pair[0] * gain);
                        frame[1] = T::from_sample(pair[1] * gain);
                        frame[2..].fill(T::EQUILIBRIUM);
                    }
                }
            } else {
                for (frame_idx, (frame, pair)) in dst
                    .chunks_exact_mut(channels)
                    .zip(src.chunks_exact(NUM_CHANNELS as usize))
                    .enumerate()
                {
                    self.envelope = if fading_out {
                        (self.envelope - fade_step).max(0.0)
                    } else {
                        (self.envelope + fade_step).min(1.0)
                    };
                    let g = gain * self.envelope;
                    if channels == NUM_CHANNELS as usize {
                        frame[0] = T::from_sample(pair[0] * g);
                        frame[1] = T::from_sample(pair[1] * g);
                    } else if channels == 1 {
                        frame[0] = T::from_sample((pair[0] * g + pair[1] * g) * 0.5);
                    } else {
                        frame[0] = T::from_sample(pair[0] * g);
                        frame[1] = T::from_sample(pair[1] * g);
                        frame[2..].fill(T::EQUILIBRIUM);
                    }
                    if fading_out && self.envelope <= 0.0 {
                        consumed_frames = frame_idx + 1;
                        let tail_start = consumed_frames * channels;
                        if tail_start < dst.len() {
                            dst[tail_start..].fill(T::EQUILIBRIUM);
                        }
                        rest.fill(T::EQUILIBRIUM);
                        let silent_tail = (dst.len() - tail_start + rest.len()) / channels;
                        self.silent_frames = self.silent_frames.saturating_add(silent_tail);
                        faded_out = true;
                        break;
                    }
                }
            }

            self.pos += consumed_frames * NUM_CHANNELS as usize;
            if let Some(listening) = self.packet.listening.as_mut() {
                listening.frames += consumed_frames;
            }
            if faded_out {
                break;
            }
            out = rest;
        }

        if let Some(listening) = self.packet.listening.as_mut() {
            listening.flush();
        }
        if self.pos == self.packet.samples.len() {
            self.packet.listening = None;
        }
        faded_out && self.silent_frames >= self.flush_frames
    }
}

#[derive(Default)]
struct OutputStatus {
    /// Packs `(epoch << 2) | state` so pause-flush CAS transitions are ABA-free.
    play_state: AtomicU64,
    fade_done: AtomicBool,
    reset_fade: AtomicBool,
    failed: AtomicBool,
    revision: AtomicU64,
    attempt: AtomicU64,
    /// Set by the native callback once it runs for the current revision.
    ready: AtomicBool,
    failure_gate: Mutex<()>,
    #[cfg(test)]
    callbacks: AtomicU64,
}

impl OutputStatus {
    #[inline]
    fn state(&self) -> u64 {
        self.play_state.load(Ordering::Acquire) & PLAY_STATE_MASK
    }

    #[inline]
    fn is_running(&self) -> bool {
        self.state() == PLAY_STATE_PLAYING
    }

    /// Atomically transitions to `next_state` with a fresh epoch and returns the previous state.
    fn transition(&self, next_state: u64) -> u64 {
        let mut cur = self.play_state.load(Ordering::Acquire);
        loop {
            let (epoch, prev_state) = unpack_play_state(cur);
            let next = pack_play_state(epoch.wrapping_add(1), next_state);
            match self.play_state.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return prev_state,
                Err(actual) => cur = actual,
            }
        }
    }

    fn fail(&self, blocked: bool) {
        self.fail_at_attempt(self.attempt.load(Ordering::Acquire), blocked);
    }

    fn fail_at_attempt(&self, attempt: u64, blocked: bool) {
        let _guard = self.failure_gate.lock().unwrap_or_else(PoisonError::into_inner);
        if self.attempt.load(Ordering::Acquire) != attempt {
            return;
        }
        self.transition(PLAY_STATE_STOPPED);
        if !self.failed.swap(true, Ordering::AcqRel) {
            signal(AudioSignal::OutputFailed {
                revision: self.revision.load(Ordering::Acquire),
                blocked,
            });
        }
    }

    fn begin_attempt(&self) -> u64 {
        let _guard = self.failure_gate.lock().unwrap_or_else(PoisonError::into_inner);
        self.failed.store(false, Ordering::Release);
        self.attempt.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    fn abandon_attempt(&self) {
        let _guard = self.failure_gate.lock().unwrap_or_else(PoisonError::into_inner);
        self.attempt.fetch_add(1, Ordering::AcqRel);
    }
}

struct OutputStream(cpal::Stream);

#[cfg(target_os = "macos")]
// SAFETY: cpal 0.16's CoreAudio Stream omits Send on its disconnect closure,
// though all captured state is Send/mutex-guarded and AudioUnit is Send.
unsafe impl Send for OutputStream {}

type NativeOutput = (OutputStream, cpal::SupportedStreamConfig);
type PendingOpen = std::sync::mpsc::Sender<Result<NativeOutput, OutputError>>;

#[derive(Default)]
struct OutputControl {
    stream: Arc<Mutex<Option<OutputStream>>>,
    status: Arc<OutputStatus>,
    error: Arc<Mutex<Option<String>>>,
    pending: Mutex<Option<PendingOpen>>,
}

impl OutputControl {
    fn fail(&self, error: impl fmt::Display) {
        *self.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error.to_string());
        self.status.fail(false);
    }

    fn cancel_open(sender: PendingOpen) {
        let _ = sender.send(Err(OutputError::Other("audio opening cancelled".to_owned())));
    }

    fn cancel_pending_open(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.status.is_running() {
            if let Some(sender) = pending.take() {
                Self::cancel_open(sender);
            }
        }
    }

    fn open_stream(
        &self,
        open: impl FnOnce() -> Result<NativeOutput, OutputError> + Send + 'static,
        timeout: Duration,
    ) -> Option<NativeOutput> {
        let opened = open_with_deadline(open, timeout, |sender| {
            // Either pause takes the registered sender, or registration sees
            // its already-published intent and cancels without opening.
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if self.status.is_running() {
                *pending = Some(sender);
            } else {
                Self::cancel_open(sender);
            }
        });
        self.pending.lock().unwrap_or_else(PoisonError::into_inner).take();
        match opened {
            Ok(output) => Some(output),
            Err((error, blocked)) => {
                self.status.abandon_attempt();
                if self.status.is_running() {
                    *self.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                    self.status.fail(blocked);
                }
                None
            }
        }
    }

    /// Non-blocking pause: transitions immediately to `FADING_OUT` so the RT
    /// callback ramps to zero over ~4 ms and flushes the OS ring buffer with
    /// silence asynchronously before suspending the native stream.
    fn pause(&self) {
        // Publish non-playing before waking an opener so it cannot mistake
        // intentional cancellation for a device failure.
        let mut cur = self.status.play_state.load(Ordering::Acquire);
        loop {
            let (epoch, state) = unpack_play_state(cur);
            if state == PLAY_STATE_FADING_OUT {
                return;
            }
            if state != PLAY_STATE_PLAYING {
                self.cancel_pending_open();
                let mut stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(output) = stream.as_ref() {
                    if let Err(error) = output.0.pause() {
                        self.fail(error);
                        stream.take();
                    }
                }
                return;
            }
            let fading_word = pack_play_state(epoch.wrapping_add(1), PLAY_STATE_FADING_OUT);
            match self.status.play_state.compare_exchange_weak(
                cur,
                fading_word,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    self.cancel_pending_open();
                    let has_stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner).is_some();
                    if !has_stream {
                        let stopped_word = pack_play_state(epoch.wrapping_add(2), PLAY_STATE_STOPPED);
                        let _ = self.status.play_state.compare_exchange(
                            fading_word,
                            stopped_word,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        return;
                    }
                    self.status.fade_done.store(false, Ordering::Release);
                    let stream_weak = Arc::downgrade(&self.stream);
                    let error_weak = Arc::downgrade(&self.error);
                    let status = Arc::clone(&self.status);
                    let spawned = std::thread::Builder::new()
                        .name("audio-pause-flush".to_owned())
                        .spawn(move || {
                            let deadline = Instant::now() + PAUSE_FLUSH_LIMIT;
                            while status.play_state.load(Ordering::Acquire) == fading_word
                                && !status.fade_done.load(Ordering::Acquire)
                                && Instant::now() < deadline
                            {
                                std::thread::sleep(Duration::from_millis(4));
                            }
                            if status.play_state.load(Ordering::Acquire) != fading_word {
                                return;
                            }
                            let Some(stream_arc) = stream_weak.upgrade() else { return; };
                            let mut stream = stream_arc.lock().unwrap_or_else(PoisonError::into_inner);
                            let stopped_word = pack_play_state(epoch.wrapping_add(2), PLAY_STATE_STOPPED);
                            if status
                                .play_state
                                .compare_exchange(
                                    fading_word,
                                    stopped_word,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                )
                                .is_ok()
                            {
                                status.reset_fade.store(true, Ordering::Release);
                                if let Some(output) = stream.as_ref() {
                                    if let Err(error) = output.0.pause() {
                                        if let Some(err_arc) = error_weak.upgrade() {
                                            *err_arc.lock().unwrap_or_else(PoisonError::into_inner) =
                                                Some(error.to_string());
                                        }
                                        status.fail(false);
                                        stream.take();
                                    }
                                }
                            }
                        });
                    if spawned.is_err() {
                        let mut stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
                        let stopped_word = pack_play_state(epoch.wrapping_add(2), PLAY_STATE_STOPPED);
                        if self
                            .status
                            .play_state
                            .compare_exchange(
                                fading_word,
                                stopped_word,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                        {
                            self.status.reset_fade.store(true, Ordering::Release);
                            if let Some(output) = stream.as_ref() {
                                if let Err(error) = output.0.pause() {
                                    self.fail(error);
                                    stream.take();
                                }
                            }
                        }
                    }
                    return;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Immediate synchronous stop for non-retaining stops and sink teardown (`Drop`).
    fn pause_immediate(&self) {
        self.status.transition(PLAY_STATE_STOPPED);
        self.cancel_pending_open();
        self.status.reset_fade.store(true, Ordering::Release);
        let mut stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(output) = stream.as_ref() {
            if let Err(error) = output.0.pause() {
                self.fail(error);
                stream.take();
            }
        }
    }

    /// Reopening the device during playback costs an audible gap, so only
    /// discontinuities during a user pause drop the stream.
    fn discard_if_paused(&self, user_paused: bool) {
        let mut stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        if user_paused && !self.status.is_running() {
            self.status.transition(PLAY_STATE_STOPPED);
            stream.take();
        }
    }
}

struct AudioProcessing {
    resampler: Option<Resampler>,
    pipeline_revision: u64,
    pipeline: Option<AudioPipeline>,
    speed: f32,
    output_rate: u32,
}

impl AudioProcessing {
    fn synchronize_pipeline(&mut self, revision: u64) -> bool {
        if self.pipeline_revision == revision {
            return current_decoder_revision(revision);
        }
        let (config, discontinuous) = {
            let mut customization = CUSTOMIZATION
                .lock()
                .expect("audio customization should not be poisoned");
            if !current_decoder_revision(revision) {
                return false;
            }
            let config = customization.config.clone();
            let discontinuous = std::mem::take(&mut customization.discontinuous);
            (config, discontinuous)
        };
        self.pipeline = config.as_ref().map(AudioPipeline::new);
        self.speed = config.as_ref().map_or(1.0, |config| config.speed);
        self.pipeline_revision = revision;
        if discontinuous {
            if let Some(resampler) = &mut self.resampler {
                resampler.reset();
            }
        }
        true
    }

    fn synchronize_speed(&mut self, pending: &mut Vec<f32>) -> Option<f32> {
        let speed = f32::from_bits(CUSTOMIZATION_SPEED.load(Ordering::Acquire));
        if self.speed == speed {
            return None;
        }
        if let Some(pipeline) = &mut self.pipeline {
            pipeline.set_speed(speed, pending);
        } else if speed != 1.0 {
            let mut pipeline = AudioPipeline::new(&PipelineConfig {
                edit: None,
                speed: 1.0,
                position_ms: 0,
                loop_pass: 1,
            });
            pipeline.set_speed(speed, pending);
            self.pipeline = Some(pipeline);
        }
        if speed == 1.0 && self.pipeline.as_ref().is_some_and(AudioPipeline::is_passthrough) {
            self.pipeline = None;
        }
        self.speed = speed;
        Some(speed)
    }

    /// Shared by the real sink and device-free audio regression tests. Exact
    /// 1x/no edit returns the caller's (recycled) buffer untouched; processed
    /// packets swap with the staging buffer so steady-state playback neither
    /// allocates nor copies the rendered samples a second time.
    fn render_packet(
        &mut self,
        mut samples: Vec<f32>,
        source_frame: u64,
        pipeline_scratch: &mut Vec<f32>,
        resampler_scratch: &mut Vec<f32>,
    ) -> (Vec<f32>, Option<u32>) {
        if self.pipeline.is_none() && self.resampler.is_none() {
            return (samples, None);
        }
        pipeline_scratch.clear();
        resampler_scratch.clear();
        let (use_resampler, loop_to) = {
            let (filtered, loop_to) = match &mut self.pipeline {
                Some(pipeline) => {
                    let loop_to = pipeline.process(source_frame, &samples, pipeline_scratch);
                    (&pipeline_scratch[..], loop_to)
                }
                None => (&samples[..], None),
            };
            match &mut self.resampler {
                Some(resampler) => {
                    resampler.process(filtered, resampler_scratch);
                    // An intentional loop jump resets the filter on the next
                    // revision. Emit its lookahead before the audible marker;
                    // ordinary gapless packets keep their rational phase/history.
                    if loop_to.is_some() {
                        resampler.finish(resampler_scratch);
                    }
                    (true, loop_to)
                }
                None => (false, loop_to),
            }
        };
        if use_resampler {
            std::mem::swap(&mut samples, resampler_scratch);
        } else {
            std::mem::swap(&mut samples, pipeline_scratch);
        }
        (samples, loop_to)
    }

    fn reset(&mut self) {
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
        if let Some(pipeline) = &mut self.pipeline {
            pipeline.reset_buffers();
        }
    }
}

pub struct OutputSink {
    host: cpal::HostId,
    format: AudioFormat,
    live: Arc<Live>,
    output_rate: u32,
    pipeline_scratch: Vec<f32>,
    resampler_scratch: Vec<f32>,
    signalled_revision: Option<u64>,
    ready_revision: Option<u64>,
    /// Unprocessed decoded packets retained if pause cancels native opening.
    deferred: VecDeque<(u64, AudioPacketPosition, AudioPacket)>,
}

/// Maps librespot's 0..=65535 volume to `Cubic(60)` gain `(0.1 + 0.9 * norm)^3`,
/// with explicit 0 -> 0.0 mute and MAX -> 1.0 unity endpoints.
fn volume_to_gain(volume: u16) -> f32 {
    if volume == 0 {
        return 0.0;
    }
    if volume == u16::MAX {
        return 1.0;
    }

    let normalized = f64::from(volume) / f64::from(u16::MAX);
    let gain = (0.1 + 0.9 * normalized).powi(3);
    if gain.is_finite() {
        gain.clamp(0.0, 1.0) as f32
    } else {
        0.0
    }
}

/// Gain changes apply to retained and queued samples on the next callback.
pub fn set_sink_volume(volume: u16) {
    SINK_GAIN.store(volume_to_gain(volume).to_bits(), Ordering::Release);
}

/// Prefers native 44.1 kHz, then device default rate, preferring requested format.
fn select_output_config(
    device: &cpal::Device,
    sample_format: cpal::SampleFormat,
    default_config: &cpal::SupportedStreamConfig,
) -> Result<cpal::SupportedStreamConfig, OutputError> {
    let stereo: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_output_configs()
        .map_err(|e| OutputError::Other(format!("output device configurations could not be listed: {e}")))?
        .filter(|c| c.channels() == NUM_CHANNELS as cpal::ChannelCount)
        .collect();

    let at_rate = |rate: cpal::SampleRate, want_format: bool| {
        stereo
            .iter()
            .filter(|c| !want_format || c.sample_format() == sample_format)
            .find_map(|c| c.clone().try_with_sample_rate(rate))
    };

    let native = cpal::SampleRate(SAMPLE_RATE);
    let device_rate = default_config.sample_rate();

    Ok(at_rate(native, true)
        .or_else(|| at_rate(native, false))
        .or_else(|| at_rate(device_rate, true))
        .or_else(|| at_rate(device_rate, false))
        .unwrap_or_else(|| default_config.clone()))
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    ring: Arc<SampleRing>,
    status: Arc<OutputStatus>,
    attempt: u64,
) -> Result<cpal::Stream, OutputError>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = config.channels() as usize;
    let rate = config.sample_rate().0;
    let mut source = LiveSource::with_fade(ring, anti_pop_frames(rate), silent_flush_frames(rate));
    let errors = Arc::clone(&status);
    device
        .build_output_stream(
            &config.config(),
            move |data: &mut [T], _| {
                #[cfg(test)]
                status.callbacks.fetch_add(1, Ordering::Relaxed);
                let same_attempt = status.attempt.load(Ordering::Acquire) == attempt;
                let state = if same_attempt {
                    status.state()
                } else {
                    PLAY_STATE_STOPPED
                };
                let running = state == PLAY_STATE_PLAYING;
                let fading_out = state == PLAY_STATE_FADING_OUT;
                if running && status.reset_fade.load(Ordering::Acquire)
                    && status.reset_fade.swap(false, Ordering::AcqRel)
                {
                    source.reset_envelope();
                }
                if running && !status.ready.load(Ordering::Relaxed) {
                    status.ready.store(true, Ordering::Release);
                }
                let finished_flush = source.render_with_fade(
                    data,
                    channels,
                    running,
                    fading_out,
                    f32::from_bits(SINK_GAIN.load(Ordering::Acquire)),
                );
                if fading_out && finished_flush {
                    status.fade_done.store(true, Ordering::Release);
                }
            },
            move |error| {
                eprintln!("audio output failed: {error}");
                errors.fail_at_attempt(attempt, false);
            },
            None,
        )
        .map_err(|e| OutputError::Other(format!("output device could not be opened: {e}")))
}

fn build_stream_on_device(
    device: &cpal::Device,
    format: AudioFormat,
    ring: &Arc<SampleRing>,
    status: &Arc<OutputStatus>,
    attempt: u64,
) -> Result<(OutputStream, cpal::SupportedStreamConfig), OutputError> {
    let requested = match format {
        AudioFormat::F64 => cpal::SampleFormat::F64,
        AudioFormat::F32 => cpal::SampleFormat::F32,
        AudioFormat::S32 => cpal::SampleFormat::I32,
        AudioFormat::S24 | AudioFormat::S24_3 => cpal::SampleFormat::I24,
        AudioFormat::S16 => cpal::SampleFormat::I16,
    };
    let default = device
        .default_output_config()
        .map_err(|e| OutputError::Other(format!("output device configuration failed: {e}")))?;
    let preferred = select_output_config(device, requested, &default)?;
    let build = |config: &cpal::SupportedStreamConfig| {
        macro_rules! build {
            ($sample:ty) => { build_stream::<$sample>(device, config, Arc::clone(ring), Arc::clone(status), attempt) };
        }
        match config.sample_format() {
            cpal::SampleFormat::I8 => build!(i8),
            cpal::SampleFormat::I16 => build!(i16),
            cpal::SampleFormat::I24 => build!(cpal::I24),
            cpal::SampleFormat::I32 => build!(i32),
            cpal::SampleFormat::I64 => build!(i64),
            cpal::SampleFormat::U8 => build!(u8),
            cpal::SampleFormat::U16 => build!(u16),
            cpal::SampleFormat::U32 => build!(u32),
            cpal::SampleFormat::U64 => build!(u64),
            cpal::SampleFormat::F32 => build!(f32),
            cpal::SampleFormat::F64 => build!(f64),
            other => Err(OutputError::Other(format!("unsupported output sample format: {other}"))),
        }
    };
    match build(&preferred) {
        Ok(stream) => Ok((OutputStream(stream), preferred)),
        Err(_) if preferred != default => Ok((OutputStream(build(&default)?), default)),
        Err(error) => Err(error),
    }
}

fn find_output_device_by_name(host: &cpal::Host, target: &str) -> Option<cpal::Device> {
    host.output_devices()
        .ok()?
        .find(|device| device_name(device).as_deref() == Some(target))
}

fn create_stream(
    host: &cpal::Host,
    format: AudioFormat,
    ring: &Arc<SampleRing>,
    status: &Arc<OutputStatus>,
    attempt: u64,
) -> Result<(OutputStream, cpal::SupportedStreamConfig), OutputError> {
    let selected = selected_output_device();
    if let Some(target) = selected.as_deref() {
        if let Some(pinned) = find_output_device_by_name(host, target) {
            match build_stream_on_device(&pinned, format, ring, status, attempt) {
                Ok(opened) => {
                    *LAST_OPENED_OUTPUT_KEY
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(target.to_owned());
                    return Ok(opened);
                }
                Err(error) => {
                    eprintln!("audio output: pinned device {target:?} failed ({error}); falling back to system default");
                }
            }
        } else {
            eprintln!("audio output: pinned device {target:?} unavailable; falling back to system default");
        }
    }
    let device = host.default_output_device().ok_or(OutputError::NoDeviceAvailable)?;
    let opened_key = device_name(&device);
    let opened = build_stream_on_device(&device, format, ring, status, attempt)?;
    *LAST_OPENED_OUTPUT_KEY
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = opened_key;
    Ok(opened)
}

/// Runs native opening on a detached worker so a wedged driver cannot block the player thread.
fn open_with_deadline<T: Send + 'static>(
    open: impl FnOnce() -> Result<T, OutputError> + Send + 'static,
    timeout: Duration,
    on_pending: impl FnOnce(std::sync::mpsc::Sender<Result<T, OutputError>>),
) -> Result<T, (String, bool)> {
    let (sender, receiver) = std::sync::mpsc::channel();
    on_pending(sender.clone());
    if let Ok(result) = receiver.try_recv() {
        return result.map_err(|error| (error.to_string(), false));
    }
    std::thread::Builder::new().name("audio-output-open".to_owned())
        .spawn(move || { let _ = sender.send(open()); })
        .map_err(|error| (format!("audio open worker failed: {error}"), false))?;
    match receiver.recv_timeout(timeout) {
        Ok(result) => result.map_err(|error| (error.to_string(), false)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) =>
            Err(("audio output device did not answer while opening".to_owned(), true)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) =>
            Err(("audio output worker terminated while opening".to_owned(), false)),
    }
}

pub type SinkOpener = Arc<dyn Fn(AudioFormat) -> Result<Box<dyn Sink>, OutputError> + Send + Sync>;

pub fn default_sink_opener() -> SinkOpener {
    Arc::new(|format| {
        let host = cpal::default_host();
        if !host_has_output_device(&host) {
            return Err(OutputError::NoDeviceAvailable);
        }
        Ok(Box::new(open(host, format)))
    })
}

pub type DevicePresence = Arc<dyn Fn() -> bool + Send + Sync>;

pub fn default_device_presence() -> DevicePresence {
    Arc::new(|| host_has_output_device(&cpal::default_host()))
}

/// Placeholder sink handed to librespot when device setup already failed.
pub struct SilentSink;

impl Sink for SilentSink {
    fn write(&mut self, _position: AudioPacketPosition, _packet: AudioPacket, _converter: &mut Converter) -> SinkResult<()> {
        Ok(())
    }
}

/// Constructs an unstarted sink. No device or stream is opened until `start`.
pub fn open(host: cpal::Host, format: AudioFormat) -> OutputSink {
    OutputSink {
        host: host.id(),
        format,
        live: Arc::new(Live {
            output: OutputControl::default(),
            ring: SampleRing::new(write_ahead_samples(SAMPLE_RATE)),
            processing: Mutex::new(AudioProcessing {
                resampler: None,
                pipeline_revision: CUSTOMIZATION_REVISION.load(Ordering::Acquire).wrapping_sub(1),
                pipeline: None,
                speed: 1.0,
                output_rate: SAMPLE_RATE,
            }),
        }),
        output_rate: SAMPLE_RATE,
        pipeline_scratch: Vec::new(),
        resampler_scratch: Vec::new(),
        signalled_revision: None,
        ready_revision: None,
        deferred: VecDeque::new(),
    }
}

impl Drop for OutputSink {
    fn drop(&mut self) {
        self.live.output.pause_immediate();
        self.live.output.stream.lock().unwrap_or_else(PoisonError::into_inner).take();
        release_live(&self.live);
    }
}

impl Sink for OutputSink {
    fn start(&mut self) -> SinkResult<()> {
        let revision = {
            // Either retirement sees this claimed sink and can pause it, or
            // retirement wins and this decoder must never open the device.
            let _customization = CUSTOMIZATION.lock().expect("audio customization should not be poisoned");
            let revision = COMMITTED_REVISION.load(Ordering::Acquire);
            if !current_decoder_revision(revision) {
                return Ok(());
            }
            self.live.output.status.revision.store(revision, Ordering::Release);
            self.live.output.status.fade_done.store(false, Ordering::Release);
            let prev = self.live.output.status.transition(PLAY_STATE_PLAYING);
            if prev == PLAY_STATE_STOPPED {
                self.live.output.status.reset_fade.store(true, Ordering::Release);
            }
            self.live.output.status.ready.store(false, Ordering::Release);
            claim_live(&self.live);
            revision
        };
        let needs_open = self.live.output.stream.lock().unwrap_or_else(PoisonError::into_inner).is_none();
        if needs_open {
            let attempt = self.live.output.status.begin_attempt();
            let host = self.host;
            let format = self.format;
            let ring = Arc::clone(&self.live.ring);
            let status = Arc::clone(&self.live.output.status);
            let opened = self.live.output.open_stream(move || {
                let host = cpal::host_from_id(host)
                    .map_err(|error| OutputError::Other(error.to_string()))?;
                create_stream(&host, format, &ring, &status, attempt)
            }, crate::auth::AUDIO_START_TIMEOUT);
            let Some((stream, config)) = opened else { return Ok(()); };
            let mut native = self.live.output.stream.lock().unwrap_or_else(PoisonError::into_inner);
            if !self.live.output.status.is_running()
                || self.live.output.status.attempt.load(Ordering::Acquire) != attempt
                || !current_decoder_revision(revision)
            {
                return Ok(());
            }
            self.output_rate = config.sample_rate().0;
            self.live.ring.capacity.store(write_ahead_samples(self.output_rate), Ordering::Relaxed);
            let mut processing = self.live.processing.lock().unwrap_or_else(PoisonError::into_inner);
            processing.output_rate = self.output_rate;
            processing.resampler = Resampler::new(SAMPLE_RATE, self.output_rate, NUM_CHANNELS as u16);
            eprintln!("audio output: {} Hz, {} channels, {:?}", self.output_rate, config.channels(), config.sample_format());
            *native = Some(stream);
            *self.live.output.error.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        let stream = self.live.output.stream.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.live.output.status.is_running() {
            return Ok(());
        }
        self.live.ring.resume_at(Instant::now());
        if let Some(stream) = stream.as_ref() {
            if let Err(error) = stream.0.play() {
                self.live.output.fail(format_args!("output device playback failed: {error}"));
            }
        }
        drop(stream);
        if !self.live.output.status.failed.load(Ordering::Acquire)
            && self.live.ring.settle(self.live.ring.lock(), Instant::now() + WRITE_DRAIN_TIMEOUT).is_err()
        {
            signal(AudioSignal::OutputStalled { revision });
        }
        let _ = self.drain_deferred();
        Ok(())
    }

    fn stop(&mut self) -> SinkResult<()> {
        let retaining = self.live.ring.retaining_pause.load(Ordering::Acquire);
        if retaining {
            self.live.output.pause();
        } else {
            self.live.output.pause_immediate();
        }
        self.live.ring.stop_processing(&self.live.processing);
        if !retaining {
            self.deferred.clear();
        }
        Ok(())
    }

    fn take_buffer(&mut self) -> Vec<f32> {
        self.live.ring.take_recycled()
    }

    fn write(&mut self, position: AudioPacketPosition, packet: AudioPacket, _converter: &mut Converter) -> SinkResult<()> {
        let revision = position.revision;
        if !current_decoder_revision(revision) {
            if let AudioPacket::Samples(samples) = packet {
                self.live.ring.recycle_from_producer(samples);
            }
            return Ok(());
        }
        let ring_generation = self.live.ring.generation.load(Ordering::Acquire);
        let unplayable = |message: String| {
            signal(AudioSignal::DecodeFailed { revision });
            SinkError::OnWrite(message)
        };
        let samples = packet.samples().map_err(|error| unplayable(error.to_string()))?;

        if !samples.len().is_multiple_of(NUM_CHANNELS as usize) {
            return Err(unplayable(format!(
                "decoder produced a partial frame: {} samples is not a multiple of {NUM_CHANNELS}",
                samples.len()
            )));
        }

        if self.live.output.status.failed.load(Ordering::Acquire) {
            signal(AudioSignal::OutputStalled { revision });
            let error = self.live.output.error.lock().unwrap_or_else(PoisonError::into_inner)
                .clone().unwrap_or_else(|| "audio output device failed".to_owned());
            return Err(SinkError::OnWrite(error));
        }
        if !self.live.output.status.is_running()
            && self.live.output.stream.lock().unwrap_or_else(PoisonError::into_inner).is_none()
        {
            self.deferred.push_back((ring_generation, position, packet));
            return Ok(());
        }
        if self.signalled_revision != Some(revision) {
            self.signalled_revision = Some(revision);
            signal(AudioSignal::Output { revision });
        }
        if self.ready_revision != Some(revision)
            && self.live.output.status.ready.load(Ordering::Acquire)
        {
            self.ready_revision = Some(revision);
            signal(AudioSignal::OutputReady { revision });
        }
        let samples_f32 = packet
            .into_samples()
            .expect("packet validated as Samples above");

        let live = Arc::clone(&self.live);
        let mut processing = live.processing.lock().unwrap_or_else(PoisonError::into_inner);
        if !processing.synchronize_pipeline(revision) {
            drop(processing);
            self.live.ring.recycle_from_producer(samples_f32);
            return Ok(());
        }
        self.pipeline_scratch.clear();
        if let Some(speed) = processing.synchronize_speed(&mut self.pipeline_scratch) {
            self.resampler_scratch.clear();
            match &mut processing.resampler {
                Some(resampler) => {
                    resampler.process(&self.pipeline_scratch, &mut self.resampler_scratch);
                }
                None => std::mem::swap(&mut self.pipeline_scratch, &mut self.resampler_scratch),
            }
            if !self.resampler_scratch.is_empty() {
                let mut tail = self.live.ring.take_recycled();
                std::mem::swap(&mut tail, &mut self.resampler_scratch);
                drop(processing);
                self.queue(ring_generation, revision, tail, None, speed)?;
                processing = live.processing.lock().unwrap_or_else(PoisonError::into_inner);
            }
        }

        let (queued, loop_to_ms) = processing.render_packet(
            samples_f32, position.source_frame, &mut self.pipeline_scratch, &mut self.resampler_scratch,
        );
        let speed = processing.speed;
        drop(processing);

        if queued.is_empty() && loop_to_ms.is_none() {
            self.live.ring.recycle_from_producer(queued);
            return Ok(());
        }

        self.queue(ring_generation, revision, queued, loop_to_ms, speed)
    }
}

impl OutputSink {
    fn drain_deferred(&mut self) -> SinkResult<()> {
        for _ in 0..self.deferred.len() {
            if !self.live.output.status.is_running() {
                break;
            }
            let Some((generation, position, packet)) = self.deferred.pop_front() else { break; };
            if generation != self.live.ring.generation.load(Ordering::Acquire) {
                continue;
            }
            let remaining = self.deferred.len();
            self.write(position, packet, &mut Converter::new(None))?;
            if self.deferred.len() > remaining {
                self.deferred.rotate_right(1);
                break;
            }
        }
        Ok(())
    }

    fn queue(
        &mut self,
        ring_generation: u64,
        revision: u64,
        samples: Vec<f32>,
        loop_to_ms: Option<u32>,
        speed: f32,
    ) -> SinkResult<()> {
        let queued = self.live.ring.push_timed_at_generation(
            ring_generation,
            samples,
            loop_to_ms,
            loop_to_ms.map_or(0, |_| revision),
            WRITE_DRAIN_TIMEOUT,
            Some((revision, speed, self.output_rate)),
        );
        if queued.is_err() {
            signal(AudioSignal::OutputStalled { revision });
            return Err(SinkError::OnWrite(
                "audio output stalled: device is not draining".to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT_RATE: u32 = 48_000;
    const TEST_RING_CAPACITY: usize =
        OUT_RATE as usize * NUM_CHANNELS as usize * WRITE_AHEAD_MS / 1000;

    fn test_ring() -> Arc<SampleRing> {
        SampleRing::new(TEST_RING_CAPACITY)
    }

    fn test_live(ring: Arc<SampleRing>, processing: AudioProcessing) -> Arc<Live> {
        Arc::new(Live {
            output: OutputControl::default(),
            ring,
            processing: Mutex::new(processing),
        })
    }

    fn default_processing() -> AudioProcessing {
        AudioProcessing {
            resampler: None,
            pipeline_revision: CUSTOMIZATION_REVISION.load(Ordering::Acquire),
            pipeline: None,
            speed: 1.0,
            output_rate: SAMPLE_RATE,
        }
    }

    fn packet(samples: usize) -> Vec<f32> {
        vec![1.0; samples]
    }

    fn push(ring: &SampleRing, samples: Vec<f32>, timeout: Duration) -> Result<(), ()> {
        push_marked(ring, samples, None, 0, timeout)
    }

    fn push_marked(
        ring: &SampleRing,
        samples: Vec<f32>,
        loop_to_ms: Option<u32>,
        loop_revision: u64,
        timeout: Duration,
    ) -> Result<(), ()> {
        let generation = ring.generation.load(Ordering::Acquire);
        ring.push_timed_at_generation(generation, samples, loop_to_ms, loop_revision, timeout, None)
    }

    fn queued_samples(ring: &SampleRing) -> usize {
        ring.lock().queued_samples
    }

    fn listening_packet(ring: &SampleRing, counter: &Arc<Consumption>, frames: usize, speed: f32) {
        push(ring, packet(frames * NUM_CHANNELS as usize), Duration::from_millis(50)).unwrap();
        counter.pending_packets.fetch_add(1, Ordering::Relaxed);
        ring.lock().packets.back_mut().unwrap().listening = Some(ListeningPacket {
            counter: Arc::clone(counter), frames: 0, rate: OUT_RATE, speed,
        });
    }

    #[test]
    fn listening_counts_only_consumed_frames_and_preserves_track_identity() {
        let ring = test_ring();
        let counter = Consumption::new();
        listening_packet(&ring, &counter, 480, 2.0);
        let mut source = LiveSource::new(Arc::clone(&ring));
        let mut output = vec![0.0_f32; 240 * 2];
        assert_eq!(counter.durations(), (Duration::ZERO, Duration::ZERO));
        source.render(&mut output, 2, false, 1.0);
        assert_eq!(counter.durations(), (Duration::ZERO, Duration::ZERO));
        source.render(&mut output, 2, true, 1.0);
        assert_eq!(counter.durations(), (Duration::from_millis(5), Duration::from_millis(10)));
        source.render(&mut output, 2, false, 1.0);
        source.render(&mut output, 2, true, 1.0);
        assert_eq!(counter.pending_packets.load(Ordering::Acquire), 0);
        source.render(&mut output, 2, true, 1.0);
        assert_eq!(counter.durations(), (Duration::from_millis(10), Duration::from_millis(20)));

        // Final packet exhausted mid-callback flushes and releases before underrun.
        let mid = Consumption::new();
        listening_packet(&ring, &mid, 240, 2.0);
        let mut wide = vec![-1.0_f32; 480 * 2];
        source.render(&mut wide, 2, true, 1.0);
        assert!(wide[..240 * 2].iter().all(|s| *s == 1.0));
        assert!(wide[240 * 2..].iter().all(|s| *s == 0.0));
        assert_eq!(mid.durations(), (Duration::from_millis(5), Duration::from_millis(10)));
        assert_eq!(mid.pending_packets.load(Ordering::Acquire), 0);
        source.render(&mut wide, 2, true, 1.0);
        assert_eq!(mid.durations(), (Duration::from_millis(5), Duration::from_millis(10)));

        // Natural tail keeps outgoing identity when next track is already queued.
        let outgoing = Consumption::new();
        let incoming = Consumption::new();
        listening_packet(&ring, &outgoing, 240, 1.0);
        listening_packet(&ring, &incoming, 480, 0.5);
        source.render(&mut wide, 2, true, 1.0);
        assert_eq!(outgoing.durations().0, Duration::from_millis(5));
        assert_eq!(outgoing.pending_packets.load(Ordering::Acquire), 0);
        assert_eq!(incoming.durations(), (Duration::from_millis(5), Duration::from_micros(2500)));
        assert_eq!(incoming.pending_packets.load(Ordering::Acquire), 1);
    }

    #[test]
    fn listening_seek_pause_cancel_and_stream_drop_release_receipts() {
        let ring = test_ring();
        let counter = Consumption::new();
        listening_packet(&ring, &counter, 480, 1.0);
        let mut source = LiveSource::new(Arc::clone(&ring));
        let mut output = vec![0.0_f32; 240 * 2];
        source.render(&mut output, 2, true, 1.0);
        ring.clear();
        source.render(&mut output, 2, true, 1.0);
        assert_eq!(counter.durations().0, Duration::from_millis(5));
        assert_eq!(counter.pending_packets.load(Ordering::Acquire), 0);
        listening_packet(&ring, &counter, 480, 1.0);
        source.render(&mut output, 2, true, 1.0);
        counter.cancel();
        source.render(&mut output, 2, true, 1.0);
        assert_eq!(counter.durations().0, Duration::from_millis(10));

        // Paused seek and stream drop release receipts without counting discarded PCM.
        let paused = Consumption::new();
        listening_packet(&ring, &paused, 480, 2.0);
        listening_packet(&ring, &paused, 480, 2.0);
        source.render(&mut output, 2, true, 1.0);
        ring.pause_at(Instant::now());
        source.render(&mut output, 2, false, 1.0);
        assert_eq!(paused.pending_packets.load(Ordering::Acquire), 2);
        assert_eq!(paused.durations(), (Duration::from_millis(5), Duration::from_millis(10)));
        ring.clear();
        assert_eq!(paused.pending_packets.load(Ordering::Acquire), 1);
        drop(source);
        assert_eq!(paused.pending_packets.load(Ordering::Acquire), 0);
        assert_eq!(paused.durations(), (Duration::from_millis(5), Duration::from_millis(10)));
    }

    fn configured(edit: Option<TrackEdit>, speed: f32, position_ms: u32, pass: u32) -> u64 {
        let revision = configure_customization_at_loop_pass(edit, speed, position_ms, pass);
        (decoder_transition(revision).commit)();
        revision
    }

    fn configured_natural(edit: Option<TrackEdit>, speed: f32, position_ms: u32) -> u64 {
        let revision = configure_customization_after_natural_boundary(edit, speed, position_ms);
        (decoder_transition(revision).commit)();
        revision
    }

    fn packet_position(source_frame: u64) -> AudioPacketPosition {
        AudioPacketPosition {
            source_frame,
            position_ms: (source_frame * 1_000 / u64::from(SAMPLE_RATE)) as u32,
            revision: COMMITTED_REVISION.load(Ordering::Acquire),
            skipped: false,
        }
    }

    #[test]
    fn an_inflight_decoder_read_cannot_consume_or_report_a_staged_target() {
        use crate::types::TimeRange;

        let _guard = customization_guard();
        let old_revision = configured(None, 1.0, 0, 1);
        let (signals, mut receiver) = mpsc::unbounded_channel();
        install_signal_sender(signals);
        let mut sink = open(cpal::default_host(), AudioFormat::F32);
        claim_live(&sink.live);
        let (entered, reading) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (transition_tx, transition_rx) = std::sync::mpsc::channel::<DecoderTransition>();
        let worker = std::thread::spawn(move || {
            entered.send(()).unwrap();
            blocked.recv().unwrap();
            let position = AudioPacketPosition {
                position_ms: 0, source_frame: 0, revision: old_revision, skipped: false,
            };
            sink.write(position.clone(), AudioPacket::Samples(vec![0.25; 882]), &mut Converter::new(None)).unwrap();
            sink.write(position, AudioPacket::Raw(vec![1]), &mut Converter::new(None)).unwrap();
            assert!(sink.deferred.is_empty(), "stale reads must not survive as deferred audio");
            assert_eq!(sink.signalled_revision, None);
            assert!(sink.live.processing.lock().unwrap_or_else(PoisonError::into_inner).pipeline.is_none());
            let transition = transition_rx.recv().unwrap();
            assert!((transition.commit)());
            sink.live.output.status.play_state.store(PLAY_STATE_PLAYING, Ordering::Release);
            sink.write(AudioPacketPosition {
                position_ms: 100, source_frame: 4_410, revision: transition.revision, skipped: false,
            }, AudioPacket::Samples(vec![0.75; 2_646]), &mut Converter::new(None)).unwrap();
            assert_eq!(queued_samples(&sink.live.ring), 882,
                "only the target's final 10 ms survives its 20 ms cut");
            sink
        });
        reading.recv_timeout(Duration::from_secs(1)).unwrap();
        let target = configure_customization_at_loop_pass(Some(TrackEdit {
            cuts: vec![TimeRange { start_ms: 100, end_ms: 120 }], loop_range: None,
        }), 1.0, 100, 1);
        let transition = decoder_transition(target);
        release.send(()).unwrap();
        transition_tx.send(transition).unwrap();
        let sink = worker.join().unwrap();
        assert!(matches!(receiver.try_recv(), Ok(AudioSignal::Output { revision }) if revision == target));
        assert!(receiver.try_recv().is_err(), "old PCM and malformed data emit no target proof/failure");
        drop(sink);
    }

    #[test]
    fn superseded_transitions_cannot_commit_and_the_latest_transition_can() {
        let _guard = customization_guard();
        let old = configure_customization_at_loop_pass(None, 1.0, 100, 1);
        let old_transition = decoder_transition(old);
        assert!(!(old_transition.is_current)());
        let latest = configure_customization_at_loop_pass(None, 2.0, 200, 1);
        assert!(!(old_transition.commit)());
        assert!(!(old_transition.is_current)());
        assert!(customization_pending(latest));
        let latest_transition = decoder_transition(latest);
        assert!(!(latest_transition.is_current)());
        assert!((latest_transition.commit)());
        assert!((latest_transition.is_current)());
        assert!(current_decoder_revision(latest));
        assert!(!customization_pending(latest));
        let replacement = configure_customization_at_loop_pass(None, 1.0, 300, 1);
        assert!(!(latest_transition.is_current)());
        assert!((decoder_transition(replacement).commit)());
        assert!(!customization_pending(replacement));
    }

    #[test]
    fn retired_decoder_cannot_open_an_unclaimed_device_or_leave_pcm_for_resume() {
        let _guard = customization_guard();
        let old = configured(None, 1.0, 0, 1);
        let mut sink = open(cpal::default_host(), AudioFormat::F32);
        let position = packet_position(0);

        assert_ne!(retire_decoder(), old);
        sink.start().unwrap(); // The incumbent load completes before the player sees Pause.
        sink.write(position, AudioPacket::Samples(vec![0.25; 882]), &mut Converter::new(None)).unwrap();

        assert!(live().is_none(), "a retired decoder must not claim or open the device");
        assert!(sink.deferred.is_empty(), "retired PCM must not survive until a future resume");
    }

    #[test]
    fn native_open_timeout_does_not_join_a_blocked_driver_and_drops_late_output() {
        struct LateOutput(std::sync::mpsc::Sender<()>);
        impl Drop for LateOutput {
            fn drop(&mut self) { let _ = self.0.send(()); }
        }
        let (release, blocked) = std::sync::mpsc::channel();
        let (dropped, observed) = std::sync::mpsc::channel();
        let started = Instant::now();
        let result = open_with_deadline(move || {
            blocked.recv().unwrap();
            Ok(LateOutput(dropped))
        }, Duration::from_millis(20), |_| {});
        assert!(matches!(result, Err((_, true))), "a driver deadline is a blocked-device failure");
        assert!(started.elapsed() < Duration::from_secs(1), "timeout must not join the driver");
        release.send(()).unwrap();
        observed.recv_timeout(Duration::from_secs(1)).expect("late output must be dropped");
    }

    #[test]
    fn pause_cancels_open_wait_before_the_driver_returns() {
        let (release, blocked) = std::sync::mpsc::channel();
        let (result, observed) = std::sync::mpsc::channel();
        let (pending, cancellation) = std::sync::mpsc::channel();
        let (started, opening) = std::sync::mpsc::channel();
        let player = std::thread::spawn(move || {
            let opened = open_with_deadline(move || {
                started.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(42u32)
            }, Duration::from_secs(10), |sender| pending.send(sender).unwrap());
            result.send(opened).unwrap();
        });
        let cancellation = cancellation.recv().unwrap();
        opening.recv_timeout(Duration::from_secs(1)).expect("native worker entered opening");
        cancellation.send(Err(OutputError::Other("cancelled".to_owned()))).unwrap();
        assert_eq!(observed.recv_timeout(Duration::from_secs(1)).unwrap(),
            Err(("cancelled".to_owned(), false)));
        player.join().unwrap();
        release.send(()).unwrap();
    }

    #[test]
    fn native_pause_cancels_open_on_either_side_of_registration_without_reporting_failure() {
        let pauses: [fn(&OutputControl); 2] = [OutputControl::pause, OutputControl::pause_immediate];
        for pause in pauses {
            for pause_first in [false, true] {
                let output = OutputControl::default();
                output.status.transition(PLAY_STATE_PLAYING);
                if pause_first {
                    pause(&output);
                }

                let (started, opening) = std::sync::mpsc::channel();
                let (release, blocked) = std::sync::mpsc::channel();
                let (result, observed) = std::sync::mpsc::channel();
                std::thread::scope(|scope| {
                    let output = &output;
                    scope.spawn(move || {
                        let opened = output.open_stream(move || {
                            started.send(()).unwrap();
                            let _ = blocked.recv();
                            Err(OutputError::Other("late driver failure".to_owned()))
                        }, Duration::from_secs(2));
                        result.send((opened.is_some(), output.status.failed.load(Ordering::Acquire))).unwrap();
                    });
                    if !pause_first {
                        opening.recv_timeout(Duration::from_secs(1)).expect("native opening began");
                        let pending = output.pending.lock().unwrap();
                        let pauser = scope.spawn(|| pause(output));
                        let deadline = Instant::now() + Duration::from_secs(1);
                        while output.status.is_running() && Instant::now() < deadline {
                            std::thread::yield_now();
                        }
                        let published = !output.status.is_running();
                        drop(pending);
                        pauser.join().unwrap();
                        assert!(published, "pause intent must be visible before touching the pending sender");
                    }
                    assert_eq!(observed.recv_timeout(Duration::from_secs(1)).unwrap(), (false, false));
                    if pause_first {
                        assert_eq!(opening.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected),
                            "late registration must not start a driver open");
                    }
                    let _ = release.send(());
                });
            }
        }
    }

    #[test]
    fn cancelled_open_retains_raw_audio_for_the_resumed_device_rate_and_seek_discards_it() {
        let _guard = customization_guard();
        configured(None, 1.0, 0, 1);
        let mut sink = open(cpal::default_host(), AudioFormat::F32);
        let samples: Vec<f32> = (0..1024).map(|n| ((n as f64 / 64.0).sin() * 0.25) as f32).collect();
        sink.live.ring.pause_at(Instant::now());
        for (index, chunk) in samples.chunks(512).enumerate() {
            sink.write(packet_position(index as u64 * 256), AudioPacket::Samples(chunk.to_vec()), &mut Converter::new(None)).unwrap();
        }
        sink.stop().unwrap();
        sink.output_rate = OUT_RATE;
        {
            let mut processing = sink.live.processing.lock().unwrap_or_else(PoisonError::into_inner);
            processing.output_rate = OUT_RATE;
            processing.resampler = Resampler::new(SAMPLE_RATE, OUT_RATE, NUM_CHANNELS as u16);
        }
        sink.live.output.status.play_state.store(PLAY_STATE_PLAYING, Ordering::Release);
        sink.live.ring.resume_at(Instant::now());
        sink.drain_deferred().unwrap();
        let mut expected = Vec::new();
        Resampler::new(SAMPLE_RATE, OUT_RATE, NUM_CHANNELS as u16).unwrap()
            .process(&samples, &mut expected);
        let mut source = LiveSource::new(Arc::clone(&sink.live.ring));
        let mut rendered = vec![0.0f32; expected.len()];
        source.render(&mut rendered, NUM_CHANNELS as usize, true, 1.0);
        assert_eq!(rendered, expected, "retained packets must use the resumed rate without drops/repeats");
        sink.live.output.status.play_state.store(PLAY_STATE_STOPPED, Ordering::Release);
        sink.live.ring.pause_at(Instant::now());
        sink.write(packet_position(0), AudioPacket::Samples(samples), &mut Converter::new(None)).unwrap();
        sink.live.ring.clear();
        sink.live.output.status.play_state.store(PLAY_STATE_PLAYING, Ordering::Release);
        sink.drain_deferred().unwrap();
        let mut silence = [1.0f32; 8];
        source.render(&mut silence, NUM_CHANNELS as usize, true, 1.0);
        assert_eq!(silence, [0.0; 8], "seek invalidates retained decoded and consumer audio");
    }

    #[test]
    fn native_failure_is_revision_owned_and_sent_once_without_a_decoder_write() {
        let _guard = customization_guard();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        install_signal_sender(sender);
        let status = OutputStatus::default();
        status.revision.store(u64::MAX - 1, Ordering::Release);
        status.attempt.store(42, Ordering::Release);
        status.fail_at_attempt(41, true);
        status.fail(false);
        status.fail(false);
        let mut failures = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            if let AudioSignal::OutputFailed { revision, blocked } = event {
                failures.push((revision, blocked));
            }
        }
        assert_eq!(failures, [(u64::MAX - 1, false)]);
        *AUDIO_SIGNAL_SENDER.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[test]
    fn ring_backpressure_pop_and_stale_generation() {
        let ring = test_ring();
        while queued_samples(&ring) < TEST_RING_CAPACITY {
            push(&ring, packet(512), Duration::from_millis(50)).expect("space is available");
        }
        let started = Instant::now();
        assert!(push(&ring, packet(512), Duration::from_millis(50)).is_err());
        assert!(started.elapsed() < Duration::from_secs(1));

        let popped = ring.pop_recycling(Vec::new()).expect("a packet is queued");
        assert_eq!(popped.samples.len(), 512);
        push(&ring, packet(512), Duration::from_millis(50)).expect("popping made room");

        let stale_gen = ring.generation.load(Ordering::Acquire);
        ring.clear();
        ring.push_timed_at_generation(stale_gen, packet(8), None, 0, Duration::from_millis(50), None)
            .unwrap();
        assert_eq!(queued_samples(&ring), 0);
    }

    #[test]
    fn clear_drops_queued_audio_and_the_packet_in_flight() {
        let ring = test_ring();
        push(&ring, packet(8), Duration::from_millis(50)).unwrap();
        push(&ring, packet(8), Duration::from_millis(50)).unwrap();

        let mut source = LiveSource::new(ring.clone());
        let mut first = [0.0f32; 2];
        source.render(&mut first, 2, true, 1.0);
        assert_eq!(first, [1.0, 1.0]);

        ring.clear();
        assert_eq!(queued_samples(&ring), 0, "queued packets are dropped");
        let mut tail = [1.0f32; 16];
        source.render(&mut tail, 2, true, 1.0);
        assert!(tail.iter().all(|s| *s == 0.0), "in-flight packet must stop immediately: {tail:?}");
    }

    #[test]
    fn an_empty_callback_checks_the_ring_once_and_resumes_on_a_left_frame() {
        for channels in [1, 2, 6] {
            let ring = test_ring();
            let mut source = LiveSource::new(Arc::clone(&ring));
            let mut buffer = vec![1.0f32; 480 * channels];
            source.render(&mut buffer, channels, true, 1.0);
            assert!(buffer.iter().all(|sample| *sample == 0.0));
            assert_eq!(ring.empty_pops.load(Ordering::Relaxed), 1);

            push(&ring, vec![0.2, 0.6], Duration::from_millis(50)).unwrap();
            source.render(&mut buffer, channels, true, 1.0);
            if channels == 1 {
                assert_eq!(buffer[0], 0.4);
            } else {
                assert_eq!(&buffer[..2], &[0.2, 0.6]);
            }
            assert!(buffer[channels..].iter().all(|sample| *sample == 0.0));
            assert_eq!(ring.empty_pops.load(Ordering::Relaxed), 2);

            push(&ring, vec![0.3, 0.7, 0.4, 0.8], Duration::from_millis(50)).unwrap();
            let mut first = vec![0.0f32; channels];
            source.render(&mut first, channels, true, 1.0);
            ring.clear();
            push(&ring, vec![0.5, 0.9], Duration::from_millis(50)).unwrap();
            source.render(&mut first, channels, true, 1.0);
            if channels == 1 {
                assert_eq!(first[0], 0.7);
            } else {
                assert_eq!(&first[..2], &[0.5, 0.9]);
            }
        }
    }

    #[test]
    fn device_rendering_is_transparent_at_the_device_rate() {
        const BLOCK_FRAMES: usize = 480;
        const SECONDS: usize = 2;
        let ring = test_ring();
        let mut source = LiveSource::new(ring.clone());
        let mut resampler =
            Resampler::new(SAMPLE_RATE, OUT_RATE, NUM_CHANNELS as u16).expect("rates differ");

        let sizes = [256usize, 2048, 1152, 2048, 256, 1024, 2048, 512];
        let total_samples = SECONDS * SAMPLE_RATE as usize * NUM_CHANNELS as usize;
        let mut phase = 0usize;
        let mut source_sample = || {
            phase += 1;
            (phase % 1024) as f32 / 1024.0 - 0.5
        };

        let (mut fed_samples, mut next_size, mut frame, mut queued_total) = (0, 0, 0, 0);
        let (mut rendered_values, mut expected_values) = (Vec::new(), Vec::new());
        let (mut first, mut last) = (None, None);
        let (mut silent_blocks, mut interior_silent_frames) = (0, 0);
        let mut block = [0.0f32; BLOCK_FRAMES * NUM_CHANNELS as usize];

        loop {
            while fed_samples < total_samples && queued_samples(&ring) < TEST_RING_CAPACITY {
                let n = sizes[next_size % sizes.len()].min(total_samples - fed_samples);
                next_size += 1;
                let input: Vec<f32> = (0..n).map(|_| source_sample()).collect();
                let mut resampled = Vec::new();
                resampler.process(&input, &mut resampled);
                fed_samples += n;
                if resampled.is_empty() {
                    continue;
                }
                queued_total += resampled.len();
                expected_values.extend_from_slice(&resampled);
                push(&ring, resampled, Duration::from_millis(50)).unwrap();
            }
            let mut block_had_audio = false;
            source.render(&mut block, NUM_CHANNELS as usize, true, 1.0);
            for stereo in block.chunks_exact(NUM_CHANNELS as usize) {
                let [left, right] = [stereo[0], stereo[1]];
                if left != 0.0 || right != 0.0 {
                    first.get_or_insert(frame);
                    last = Some(frame);
                    block_had_audio = true;
                    rendered_values.push(left);
                    rendered_values.push(right);
                } else if first.is_some() {
                    interior_silent_frames += 1;
                }
                frame += 1;
            }
            silent_blocks = if block_had_audio { 0 } else { silent_blocks + 1 };
            if fed_samples == total_samples && silent_blocks >= 4 {
                break;
            }
        }
        interior_silent_frames -= frame - 1 - last.expect("audio was rendered");

        let rendered = last.expect("audio was rendered") - first.expect("audio was rendered") + 1;
        let ideal = (total_samples / NUM_CHANNELS as usize) * OUT_RATE as usize / SAMPLE_RATE as usize;
        assert_eq!(interior_silent_frames, 0);
        assert_eq!(rendered * NUM_CHANNELS as usize, queued_total);
        assert_eq!(rendered_values, expected_values);
        assert!(ideal - rendered <= 64, "produced {rendered} frames vs ideal {ideal}");
    }

    #[test]
    fn paused_callbacks_preserve_the_cursor_and_queued_audio() {
        let ring = test_ring();
        push(&ring, vec![0.1, -0.1, 0.2, -0.2, 0.3, -0.3], Duration::from_millis(50)).unwrap();
        push(&ring, vec![0.4, -0.4], Duration::from_millis(50)).unwrap();
        let mut source = LiveSource::new(ring.clone());
        let mut frame = [0.0f32; 2];
        source.render(&mut frame, 2, true, 1.0);
        assert_eq!(frame, [0.1, -0.1]);
        for _ in 0..8 {
            source.render(&mut frame, 2, false, 1.0);
            assert_eq!(frame, [0.0; 2]);
        }
        let mut resumed = [0.0f32; 6];
        source.render(&mut resumed, 2, true, 1.0);
        assert_eq!(resumed, [0.2, -0.2, 0.3, -0.3, 0.4, -0.4]);
    }

    #[test]
    fn device_channel_layout_and_gain_do_not_shift_stereo_frames() {
        let ring = test_ring();
        push(&ring, vec![0.2, 0.6, -0.4, -0.8, 0.5, -0.5], Duration::from_millis(50)).unwrap();
        let mut source = LiveSource::new(ring);
        let mut mono = [0.0f32; 1];
        source.render(&mut mono, 1, true, 0.5);
        assert!((mono[0] - 0.2).abs() < f32::EPSILON);
        let mut surround = [1.0f32; 6];
        source.render(&mut surround, 6, true, 0.5);
        assert_eq!(surround, [-0.2, -0.4, 0.0, 0.0, 0.0, 0.0]);
        let mut stereo = [0i16; 2];
        source.render(&mut stereo, 2, true, 1.0);
        assert_eq!(stereo, [16384, -16384]);
    }

    #[test]
    fn device_failure_surfaces_on_write_without_fallible_stop() {
        let _guard = customization_guard();
        configured(None, 1.0, 0, 1);
        let mut sink = open(cpal::default_host(), AudioFormat::F32);
        sink.live.output.fail("device disappeared");
        sink.stop().expect("librespot stop must remain infallible");
        let error = sink.write(packet_position(0), AudioPacket::Samples(vec![0.25, -0.25]), &mut Converter::new(None)).unwrap_err();
        assert!(matches!(error, SinkError::OnWrite(message) if message == "device disappeared"));
    }

    #[test]
    #[ignore = "requires a default output device"]
    fn native_stream_lifecycle_pause_seek_and_drain() {
        let _guard = customization_guard();
        let revision = configured(None, 1.0, 0, 1);
        let mut sink = open(cpal::default_host(), AudioFormat::F32);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(sink.live.output.status.callbacks.load(Ordering::Relaxed), 0);
        sink.start().unwrap();
        assert!(!sink.live.output.status.failed.load(Ordering::Acquire));
        let tenth = sink.output_rate as usize / 10 * NUM_CHANNELS as usize;
        sink.queue(sink.live.ring.generation.load(Ordering::Acquire), revision, vec![0.0; 2 * tenth], None, 1.0).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(sink.live.output.status.callbacks.load(Ordering::Relaxed) > 0);
        let retained_attempt = sink.live.output.status.attempt.load(Ordering::Acquire);

        // Ordinary pause stops callbacks and resumes on the same native stream.
        pause_output();
        sink.stop().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let paused = sink.live.output.status.callbacks.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(sink.live.output.status.callbacks.load(Ordering::Relaxed), paused);
        sink.start().unwrap();
        assert_eq!(sink.live.output.status.attempt.load(Ordering::Acquire), retained_attempt);

        // Quick playing seeks keep the native stream.
        configured(None, 1.0, 30_000, 1);
        sink.stop().unwrap();
        let seek = configured(None, 1.0, 40_000, 1);
        sink.start().unwrap();
        assert_eq!(sink.live.output.status.attempt.load(Ordering::Acquire), retained_attempt);

        // Paused seek reopens output on resume.
        pause_output();
        sink.stop().unwrap();
        let paused_seek = configured(None, 1.0, 5_000, 1);
        sink.start().unwrap();
        assert!(sink.live.output.status.attempt.load(Ordering::Acquire) > retained_attempt);
        sink.queue(sink.live.ring.generation.load(Ordering::Acquire), paused_seek.max(seek), vec![0.0; tenth], None, 1.0).unwrap();
        finish_natural_boundary().unwrap();
        finish_output_tail().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while output_tail_remaining().is_some() {
            assert!(Instant::now() < deadline, "the queued tail must drain");
            std::thread::sleep(Duration::from_millis(10));
        }
        sink.stop().unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let stopped = sink.live.output.status.callbacks.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(sink.live.output.status.callbacks.load(Ordering::Relaxed), stopped);
    }

    #[test]
    fn the_tail_is_the_audible_remainder_plus_the_queue() {
        let ring = test_ring();
        let generation = ring.generation.load(Ordering::Acquire);
        let frames = OUT_RATE as usize / 10;
        for _ in 0..2 {
            ring.push_timed_at_generation(generation, packet(frames * NUM_CHANNELS as usize),
                None, 0, Duration::from_millis(50), Some((3, 1.0, OUT_RATE))).unwrap();
        }
        let remaining_ms = |at| ring.tail_remaining_at(at).map(|tail| tail.as_secs_f64() * 1_000.0);
        let close = |actual: Option<f64>, expected: f64| {
            actual.is_some_and(|actual| (actual - expected).abs() < 0.01)
        };
        let at = Instant::now();
        assert!(close(remaining_ms(at), 200.0));
        let playing = ring.lock().packets.pop_front().unwrap();
        ring.lock().audible = Some(AudibleClock { timing: playing.timing.unwrap(), at });
        assert!(close(remaining_ms(at + Duration::from_millis(40)), 160.0));
        ring.lock().packets.clear();
        assert!(close(remaining_ms(at + Duration::from_millis(60)), 40.0));
        assert_eq!(remaining_ms(at + Duration::from_millis(100)), None);
    }

    static CUSTOMIZATION_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn customization_guard() -> std::sync::MutexGuard<'static, ()> {
        CUSTOMIZATION_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    #[test]
    fn live_pipeline_follows_audible_sink_and_ignores_unstarted_sinks() {
        let _guard = customization_guard();
        let old = test_live(test_ring(), default_processing());
        claim_live(&old);

        // Replacement claims first, incumbent drops after.
        let new = test_live(test_ring(), default_processing());
        claim_live(&new);
        release_live(&old);
        assert!(live().is_some_and(|l| Arc::ptr_eq(&l, &new)));

        // Unstarted discarded sink does not deregister the playing one.
        let discarded = test_live(test_ring(), default_processing());
        release_live(&discarded);
        assert!(live().is_some_and(|l| Arc::ptr_eq(&l, &new)));

        // Incumbent drops first, replacement claims after.
        let newest = test_live(test_ring(), default_processing());
        release_live(&new);
        assert!(live().is_none());
        claim_live(&newest);
        assert!(live().is_some_and(|l| Arc::ptr_eq(&l, &newest)));
        release_live(&newest);
        assert!(live().is_none());
    }

    #[test]
    fn exact_one_customization_preserves_pcm_bits_and_emits_no_loop() {
        let _guard = customization_guard();
        let revision = configured(Some(TrackEdit::default()), 1.0, 0, 1);
        let mut processing = AudioProcessing {
            resampler: None,
            pipeline_revision: revision.wrapping_sub(1),
            pipeline: None,
            speed: 1.0,
            output_rate: SAMPLE_RATE,
        };
        processing.synchronize_pipeline(revision);
        let samples = vec![0.0, -0.0, f32::MIN_POSITIVE, -0.125, 0.75, -1.0];
        let bits: Vec<_> = samples.iter().map(|sample| sample.to_bits()).collect();
        let (output, loop_to) = processing.render_packet(samples, 0, &mut Vec::new(), &mut Vec::new());
        assert_eq!(output.iter().map(|sample| sample.to_bits()).collect::<Vec<_>>(), bits);
        assert_eq!(loop_to, None);
    }

    #[test]
    fn resampled_loop_emits_the_complete_pass_before_its_audible_marker() {
        let _guard = customization_guard();
        let revision = 37;
        let config = PipelineConfig {
            edit: Some(TrackEdit {
                cuts: Vec::new(),
                loop_range: Some(crate::types::LoopRange {
                    start_ms: 0, end_ms: 100, play_count: 2,
                }),
            }),
            speed: 1.0, position_ms: 0, loop_pass: 1,
        };
        let mut processing = AudioProcessing {
            resampler: Resampler::new(SAMPLE_RATE, OUT_RATE, NUM_CHANNELS as u16),
            pipeline_revision: revision, pipeline: Some(AudioPipeline::new(&config)),
            speed: 1.0, output_rate: OUT_RATE,
        };
        let samples = vec![0.25; 4_410 * NUM_CHANNELS as usize];
        let mut reference = Resampler::new(SAMPLE_RATE, OUT_RATE, NUM_CHANNELS as u16).unwrap();
        let mut expected = Vec::new();
        reference.process(&samples, &mut expected);
        reference.finish(&mut expected);
        let (output, marker) = processing.render_packet(samples, 0, &mut Vec::new(), &mut Vec::new());
        assert_eq!(output.len(), 4_800 * NUM_CHANNELS as usize);
        assert_eq!(output, expected);
        assert_eq!(marker, Some(0));
        let ring = test_ring();
        let producer_ring = Arc::clone(&ring);
        let producer = std::thread::spawn(move || {
            push_marked(&producer_ring, output, marker, revision, Duration::from_secs(1)).unwrap();
        });
        while ring.lock().next_boundary_id == 0 {
            std::thread::yield_now();
        }
        let mut source = LiveSource::new(Arc::clone(&ring));
        let mut frame = [0.0f32; 2];
        for want in expected.chunks_exact(2) {
            source.render(&mut frame, 2, true, 1.0);
            assert_eq!(&frame, want);
            assert_eq!(ring.lock().consumed_boundary_id, 0, "loop marker preceded the resampler tail");
        }
        source.render(&mut frame, 2, true, 1.0);
        assert_eq!(ring.lock().consumed_boundary_id, 1);
        producer.join().unwrap();
    }

    #[test]
    fn ordinary_gapless_tracks_keep_resampler_history_and_rational_phase() {
        let _guard = customization_guard();
        let samples: Vec<_> = (0..6_617 * NUM_CHANNELS as usize)
            .map(|index| (index as f32 * 0.03).sin()).collect();
        let mut reference = Resampler::new(SAMPLE_RATE, OUT_RATE, NUM_CHANNELS as u16).unwrap();
        let mut expected = Vec::new();
        reference.process(&samples, &mut expected);
        reference.finish(&mut expected);
        let split = 4_411 * NUM_CHANNELS as usize;
        for _ in 0..100 {
            let revision = configured(None, 1.0, 0, 1);
            let mut processing = AudioProcessing {
                resampler: Resampler::new(SAMPLE_RATE, OUT_RATE, NUM_CHANNELS as u16),
                pipeline_revision: revision.wrapping_sub(1), pipeline: None,
                speed: 1.0, output_rate: OUT_RATE,
            };
            processing.synchronize_pipeline(revision);
            let (mut ps, mut rs) = (Vec::new(), Vec::new());
            let (mut output, marker) = processing.render_packet(samples[..split].to_vec(), 0, &mut ps, &mut rs);
            assert_eq!(marker, None);
            let natural = configured_natural(None, 1.0, 0);
            processing.synchronize_pipeline(natural);
            if natural != revision.wrapping_add(1) || customization_revision() != natural {
                continue;
            }
            let (tail, marker) = processing.render_packet(samples[split..].to_vec(), 0, &mut ps, &mut rs);
            assert_eq!(marker, None);
            output.extend(tail);
            processing.resampler.as_mut().unwrap().finish(&mut output);
            assert_eq!(output, expected);
            return;
        }
        panic!("every run was interleaved with another customization");
    }

    #[test]
    fn queued_audio_keeps_old_rate_until_the_new_packet_is_audible() {
        let ring = test_ring();
        let revision = 19;
        let generation = ring.generation.load(Ordering::Acquire);
        let frames = OUT_RATE as usize / 10;
        for speed in [1.0, 4.0] {
            ring.push_timed_at_generation(generation, packet(frames * NUM_CHANNELS as usize),
                None, 0, Duration::from_millis(50), Some((revision, speed, OUT_RATE))).unwrap();
        }
        let first = ring.lock().packets.pop_front().unwrap();
        let second = ring.lock().packets.pop_front().unwrap();
        let at = Instant::now();
        ring.lock().audible = Some(AudibleClock { timing: first.timing.unwrap(), at });
        assert_eq!(ring.audible_elapsed_at(revision, at + Duration::from_millis(50)), Some(50.0));
        assert_eq!(ring.audible_elapsed_at(revision, at + Duration::from_millis(150)), Some(100.0));
        ring.lock().audible = Some(AudibleClock {
            timing: second.timing.unwrap(), at: at + Duration::from_millis(100),
        });
        assert_eq!(ring.audible_elapsed_at(revision, at + Duration::from_millis(100)), Some(100.0));
        assert_eq!(ring.audible_elapsed_at(revision, at + Duration::from_millis(150)), Some(300.0));
        assert_eq!(ring.audible_elapsed_at(revision, at + Duration::from_millis(250)), Some(500.0));
        assert_eq!(ring.audible_elapsed_at(revision + 1, at), None);
        ring.clear();
        assert_eq!(ring.audible_elapsed_at(revision, at), None);
    }

    #[test]
    fn pause_retains_inflight_audio_and_freezes_source_time_until_resume() {
        let ring = test_ring();
        push(&ring, vec![1.0, -1.0, 2.0, -2.0, 3.0, -3.0], Duration::from_millis(50)).unwrap();
        push(&ring, vec![4.0, -4.0], Duration::from_millis(50)).unwrap();
        let mut source = LiveSource::new(ring.clone());
        let mut first_frame = [0.0f32; 2];
        source.render(&mut first_frame, 2, true, 1.0);
        assert_eq!(first_frame, [1.0, -1.0]);
        let at = Instant::now();
        let revision = 31;
        ring.lock().audible = Some(AudibleClock {
            timing: PacketTiming { revision, start_ms: 13_000.0, duration_ms: 100.0, speed: 1.0 },
            at,
        });
        let processing = Mutex::new(AudioProcessing {
            resampler: None, pipeline_revision: revision,
            pipeline: Some(AudioPipeline::new(&PipelineConfig {
                edit: None, speed: 4.0, position_ms: 0, loop_pass: 1,
            })),
            speed: 4.0, output_rate: SAMPLE_RATE,
        });
        let (mut ps, mut rs) = (Vec::new(), Vec::new());
        let prefix = SAMPLE_RATE as usize / 50;
        let suffix = SAMPLE_RATE as usize * 2 / 25;
        let (first, _) = processing.lock().unwrap_or_else(PoisonError::into_inner)
            .render_packet(vec![0.25; prefix * NUM_CHANNELS as usize], 0, &mut ps, &mut rs);
        ring.pause_at(at + Duration::from_millis(50));
        ring.stop_processing(&processing);
        assert_eq!(ring.audible_elapsed_at(revision, at + Duration::from_secs(5)), Some(13_050.0));
        ring.resume_at(at + Duration::from_secs(5));
        assert_eq!(ring.audible_elapsed_at(revision, at + Duration::from_secs(5)), Some(13_050.0));
        assert_eq!(ring.audible_elapsed_at(revision,
            at + Duration::from_secs(5) + Duration::from_millis(25)), Some(13_075.0));
        let mut resumed = [0.0f32; 6];
        source.render(&mut resumed, 2, true, 1.0);
        assert_eq!(resumed, [2.0, -2.0, 3.0, -3.0, 4.0, -4.0]);
        let (last, _) = processing.lock().unwrap_or_else(PoisonError::into_inner)
            .render_packet(vec![0.25; suffix * NUM_CHANNELS as usize], 0, &mut ps, &mut rs);
        let mut tail = Vec::new();
        processing.lock().unwrap_or_else(PoisonError::into_inner)
            .pipeline.as_mut().unwrap().finish(&mut tail);
        assert_eq!((first.len() + last.len() + tail.len()) / NUM_CHANNELS as usize,
            ((prefix + suffix) as f64 / 4.0).round() as usize);
        ring.clear();
        assert_eq!(ring.audible_elapsed_at(revision, at), None);
    }

    #[test]
    fn pause_releases_a_capacity_wait_without_losing_the_inflight_packet() {
        let ring = SampleRing::new(2);
        push(&ring, vec![1.0, -1.0], Duration::from_millis(50)).unwrap();
        let producer = ring.clone();
        let (done, result) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            done.send(push(&producer, vec![2.0, -2.0], Duration::from_secs(1))).unwrap();
        });
        ring.pause_at(Instant::now());
        assert_eq!(result.recv_timeout(Duration::from_secs(1)).unwrap(), Ok(()));
        writer.join().unwrap();
        assert_eq!(ring.pop_recycling(Vec::new()).unwrap().samples, vec![1.0, -1.0]);
        assert_eq!(ring.pop_recycling(Vec::new()).unwrap().samples, vec![2.0, -2.0]);
        assert!(ring.clear(), "a discontinuity reports the user pause it ends");
        assert!(!ring.clear(), "and nothing once it has ended");
    }

    #[test]
    fn natural_and_discontinuous_boundaries_have_distinct_queue_semantics() {
        let _guard = customization_guard();
        let live_state = test_live(test_ring(), default_processing());
        claim_live(&live_state);

        push(&live_state.ring, packet(1024), Duration::from_millis(50)).unwrap();
        configured_natural(None, 1.0, 0);
        assert_eq!(queued_samples(&live_state.ring), 1024);

        configured(None, 1.25, 0, 1);
        assert_eq!(queued_samples(&live_state.ring), 0);
    }

    #[test]
    fn natural_eof_flushes_wsola_tail_into_the_live_queue() {
        let _guard = customization_guard();
        let speed = 0.5;
        let frames = SAMPLE_RATE as usize * 37 / 1_000;
        let mut pipeline = AudioPipeline::new(&PipelineConfig {
            edit: None, speed, position_ms: 0, loop_pass: 1,
        });
        let input = vec![0.25; frames * NUM_CHANNELS as usize];
        let mut already_emitted = Vec::new();
        pipeline.process(0, &input, &mut already_emitted);
        let live_state = test_live(
            test_ring(),
            AudioProcessing {
                resampler: None,
                pipeline_revision: CUSTOMIZATION_REVISION.load(Ordering::Acquire),
                pipeline: Some(pipeline),
                speed,
                output_rate: SAMPLE_RATE,
            },
        );
        claim_live(&live_state);

        finish_natural_boundary().expect("the output queue has room");
        let expected_total =
            (frames as f64 / speed as f64).round() as usize * NUM_CHANNELS as usize;
        assert_eq!(queued_samples(&live_state.ring), expected_total - already_emitted.len());
    }

    #[test]
    fn empty_loop_marker_blocks_decoder_until_audible_without_panicking() {
        let _guard = customization_guard();
        let ring = test_ring();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        install_signal_sender(sender);
        let producer_ring = Arc::clone(&ring);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            push_marked(&producer_ring, Vec::new(), Some(4_200), 0, Duration::from_secs(1)).unwrap();
            done_tx.send(()).unwrap();
        });
        assert!(done_rx.recv_timeout(Duration::from_millis(20)).is_err());
        while ring.lock().next_boundary_id == 0 {
            std::thread::yield_now();
        }

        let mut source = LiveSource::new(Arc::clone(&ring));
        let mut out = [1.0f32; 2];
        source.render(&mut out, 2, true, 1.0);
        assert_eq!(out, [0.0, 0.0]);
        done_rx.recv_timeout(Duration::from_millis(100)).expect("audible boundary releases decoder");
        producer.join().unwrap();
        assert!(matches!(
            receiver.try_recv(),
            Ok(AudioSignal::LoopBoundary { position_ms: 4_200, revision: 0 })
        ));
    }

    #[test]
    fn a_marker_outstanding_across_a_pause_is_reported_once_heard() {
        let _guard = customization_guard();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        install_signal_sender(sender);
        let mut boundaries = move || {
            let mut found = Vec::new();
            while let Ok(signal) = receiver.try_recv() {
                if let AudioSignal::LoopBoundary { position_ms, revision: 0xA11CE } = signal {
                    found.push(position_ms);
                }
            }
            found
        };
        let ring = test_ring();
        let producer_ring = Arc::clone(&ring);
        let producer = std::thread::spawn(move || {
            push_marked(&producer_ring, packet(4), Some(900), 0xA11CE, Duration::from_secs(1)).unwrap();
        });
        while ring.lock().next_boundary_id == 0 {
            std::thread::yield_now();
        }
        ring.pause_at(Instant::now());
        producer.join().unwrap();
        assert!(boundaries().is_empty(), "nothing has heard the marker yet");

        ring.resume_at(Instant::now());
        let mut source = LiveSource::new(Arc::clone(&ring));
        let mut out = [0.0f32; 6];
        source.render(&mut out, 2, true, 1.0);
        assert!(boundaries().is_empty(), "the callback itself sends nothing");
        ring.settle(ring.lock(), Instant::now() + Duration::from_secs(1)).unwrap();
        assert_eq!(boundaries(), [900]);
        ring.settle(ring.lock(), Instant::now() + Duration::from_secs(1)).unwrap();
        assert!(boundaries().is_empty(), "a marker is reported once");
        *AUDIO_SIGNAL_SENDER.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[test]
    fn volume_to_gain_matches_cubic_curve_and_is_monotonic() {
        use librespot_playback::config::VolumeCtrl;
        use librespot_playback::mixer::{Mixer, MixerConfig, softmixer::SoftMixer};
        let mixer = SoftMixer::open(MixerConfig {
            volume_ctrl: VolumeCtrl::Cubic(60.0),
            ..MixerConfig::default()
        }).unwrap();
        assert_eq!(volume_to_gain(0), 0.0);
        assert_eq!(volume_to_gain(u16::MAX), 1.0);
        for volume in [0u16, 1, 655, 6553, 16384, 32768, 49151, 58982, u16::MAX] {
            mixer.set_volume(volume);
            let expected = mixer.get_soft_volume().attenuation_factor() as f32;
            assert!((volume_to_gain(volume) - expected).abs() <= 1e-6);
        }
        let mut previous = volume_to_gain(0);
        for volume in 1u16..=u16::MAX {
            let gain = volume_to_gain(volume);
            assert!(gain.is_finite() && (0.0..=1.0).contains(&gain) && gain >= previous);
            previous = gain;
        }
    }

    #[test]
    fn consumed_packet_buffers_recycle_back_to_the_producer_without_rt_frees() {
        let ring = test_ring();
        let mut source = LiveSource::new(Arc::clone(&ring));
        let first = vec![0.25_f32; 64];
        let first_ptr = first.as_ptr();
        let second = vec![0.5_f32; 64];
        let second_ptr = second.as_ptr();

        push(&ring, first, Duration::from_millis(50)).unwrap();
        push(&ring, second, Duration::from_millis(50)).unwrap();

        let mut out = vec![0.0_f32; 64];
        source.render(&mut out, 2, true, 1.0);
        source.render(&mut out, 2, true, 1.0);
        let mut tail = vec![0.0_f32; 2];
        source.render(&mut tail, 2, true, 1.0);

        let recycled_a = ring.take_recycled();
        let recycled_b = ring.take_recycled();
        let ptrs = [recycled_a.as_ptr(), recycled_b.as_ptr()];
        assert!(ptrs.contains(&first_ptr), "first packet buffer must be recycled");
        assert!(ptrs.contains(&second_ptr), "second packet buffer must be recycled");
    }

    #[test]
    fn anti_pop_fade_ramps_smoothly_and_flushes_silence_before_pause_completes() {
        let ring = test_ring();
        push(&ring, vec![1.0_f32; 256], Duration::from_millis(50)).unwrap();
        // 4-frame fade + 6-frame silent flush tail.
        let mut source = LiveSource::with_fade(Arc::clone(&ring), 4, 6);

        // Fade-in over 4 frames (8 stereo samples): 0.25, 0.5, 0.75, 1.0, then steady 1.0.
        let mut out = [0.0_f32; 12];
        assert!(!source.render_with_fade(&mut out, 2, true, false, 1.0));
        assert!((out[0] - 0.25).abs() < 1e-6);
        assert!((out[2] - 0.50).abs() < 1e-6);
        assert!((out[4] - 0.75).abs() < 1e-6);
        assert!((out[6] - 1.00).abs() < 1e-6);
        assert!((out[8] - 1.00).abs() < 1e-6);

        // Fade-out over 4 frames + 2 trailing silent frames (2 < 6 flush frames -> not done yet).
        let mut fade_out = [9.0_f32; 12];
        assert!(!source.render_with_fade(&mut fade_out, 2, false, true, 1.0));
        assert!((fade_out[0] - 0.75).abs() < 1e-6);
        assert!((fade_out[2] - 0.50).abs() < 1e-6);
        assert!((fade_out[4] - 0.25).abs() < 1e-6);
        assert_eq!(fade_out[6], 0.0);
        assert_eq!(fade_out[8], 0.0);
        assert_eq!(fade_out[10], 0.0);

        // Next callback writes 4 more silent frames (2 + 4 >= 6) -> flush done!
        let mut flush = [9.0_f32; 8];
        assert!(source.render_with_fade(&mut flush, 2, false, true, 1.0));
        assert_eq!(flush, [0.0_f32; 8]);

        // Resume after flush resets silent counter and ramps cleanly from 0 again.
        let mut resume = [0.0_f32; 4];
        assert!(!source.render_with_fade(&mut resume, 2, true, false, 1.0));
        assert!((resume[0] - 0.25).abs() < 1e-6);
        assert!((resume[2] - 0.50).abs() < 1e-6);
    }

    #[test]
    fn output_device_enumeration_deduplicates_marks_default_and_sorts_stably() {
        let devices = collect_output_devices(
            Some("  Speakers (Realtek)  ".to_owned()),
            vec![
                "USB DAC".to_owned(),
                "   ".to_owned(),
                "Speakers (Realtek)".to_owned(),
                "AirPods".to_owned(),
                "USB DAC".to_owned(),
            ],
        );
        assert_eq!(
            devices,
            vec![
                AudioOutputDevice {
                    id: "Speakers (Realtek)".to_owned(),
                    name: "Speakers (Realtek)".to_owned(),
                    is_default: true,
                },
                AudioOutputDevice {
                    id: "AirPods".to_owned(),
                    name: "AirPods".to_owned(),
                    is_default: false,
                },
                AudioOutputDevice {
                    id: "USB DAC".to_owned(),
                    name: "USB DAC".to_owned(),
                    is_default: false,
                },
            ]
        );

        // Default device not present in the enumerated list is still included.
        let with_missing_default = collect_output_devices(
            Some("HDMI Audio".to_owned()),
            vec!["Speakers".to_owned()],
        );
        assert_eq!(with_missing_default.len(), 2);
        assert_eq!(with_missing_default[0].id, "HDMI Audio");
        assert!(with_missing_default[0].is_default);
    }

    #[test]
    fn output_device_resolution_falls_back_to_system_default_when_pinned_missing() {
        let available = vec!["Speakers".to_owned(), "Monitor HDMI".to_owned()];
        // System default mode resolves to the current OS default endpoint.
        assert_eq!(
            resolve_output_key_from(None, Some("Speakers".to_owned()), &available),
            Some("Speakers".to_owned())
        );
        // Available pinned device resolves to itself even if another device is OS default.
        assert_eq!(
            resolve_output_key_from(Some("Monitor HDMI"), Some("Speakers".to_owned()), &available),
            Some("Monitor HDMI".to_owned())
        );
        // Unplugged/missing pinned device cleanly falls back to the OS default endpoint.
        assert_eq!(
            resolve_output_key_from(Some("Headphones"), Some("Speakers".to_owned()), &available),
            Some("Speakers".to_owned())
        );
        // No devices at all yields None without erroring.
        assert_eq!(resolve_output_key_from(Some("Headphones"), None, &[]), None);
    }

    #[test]
    fn selected_output_device_normalizes_whitespace_and_tracks_pinned_flag() {
        set_selected_output_device(None);
        assert_eq!(selected_output_device(), None);
        assert!(!has_selected_output_device());
        assert!(!set_selected_output_device(Some("   ".to_owned())));
        assert!(set_selected_output_device(Some("  Headphones  ".to_owned())));
        assert_eq!(selected_output_device().as_deref(), Some("Headphones"));
        assert!(has_selected_output_device());
        assert!(!set_selected_output_device(Some("Headphones".to_owned())));
        assert!(set_selected_output_device(None));
        assert!(!has_selected_output_device());
    }
}
