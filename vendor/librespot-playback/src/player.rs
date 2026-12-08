use std::{
    collections::HashMap,
    fmt, fs,
    fs::File,
    future::Future,
    io::{self, Read, Seek, SeekFrom},
    mem,
    pin::Pin,
    process::exit,
    sync::Mutex,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};

#[cfg(feature = "passthrough-decoder")]
use crate::decoder::PassthroughDecoder;
use crate::{
    audio::{AudioDecrypt, AudioFetchParams, AudioFile, AudioKeyFailure, KeySource, StreamLoaderController},
    audio_backend::Sink,
    config::{Bitrate, NormalisationMethod, NormalisationType, PlayerConfig},
    convert::Converter,
    core::{Error, Session, SpotifyId, SpotifyUri},
    decoder::{AudioDecoder, AudioPacket, AudioPacketPosition, SymphoniaDecoder},
    local_file::{LocalFileLookup, create_local_file_lookup},
    metadata::audio::{AudioFileFormat, AudioFiles, AudioItem},
    mixer::VolumeGetter,
};
use futures_util::{
    FutureExt, StreamExt, future, future::FusedFuture,
    stream::futures_unordered::FuturesUnordered,
};
use librespot_metadata::{audio::UniqueFields, track::Tracks};

use symphonia::core::io::MediaSource;
use symphonia::core::probe::Hint;
use tokio::sync::{mpsc, oneshot};

use crate::SAMPLES_PER_SECOND;

const PRELOAD_NEXT_TRACK_BEFORE_END_DURATION_MS: u32 = 30000;
pub const DB_VOLTAGE_RATIO: f64 = 20.0;
pub const PCM_AT_0DBFS: f64 = 1.0;

// Spotify inserts a custom Ogg packet at the start with custom metadata values, that you would
// otherwise expect in Vorbis comments. This packet isn't well-formed and players may balk at it.
const SPOTIFY_OGG_HEADER_END: u64 = 0xa7;

const LOAD_HANDLES_POISON_MSG: &str = "load handles mutex should not be poisoned";

pub type PlayerResult = Result<(), Error>;

/// A decoder command owns its output revision. The commit runs on the player
/// thread after any old read/write completes; a superseded command is skipped.
pub struct DecoderTransition {
    pub revision: u64,
    pub commit: Box<dyn FnOnce() -> bool + Send>,
    pub is_current: Box<dyn Fn() -> bool + Send>,
}

pub struct Player {
    commands: Option<mpsc::UnboundedSender<PlayerCommand>>,
    thread_handle: Option<thread::JoinHandle<()>>,
}

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub enum SinkStatus {
    Running,
    Closed,
    TemporarilyClosed,
}

pub type SinkEventCallback = Box<dyn Fn(SinkStatus) + Send>;

struct PlayerInternal {
    session: Session,
    config: PlayerConfig,
    commands: mpsc::UnboundedReceiver<PlayerCommand>,
    load_handles: Arc<Mutex<HashMap<thread::ThreadId, thread::JoinHandle<()>>>>,

    state: PlayerState,
    preload: PlayerPreload,
    sink: Box<dyn Sink>,
    sink_status: SinkStatus,
    decoder_revision: u64,
    decoder_is_current: Option<Box<dyn Fn() -> bool + Send>>,
    selected_audio: Option<(SpotifyUri, crate::core::FileId, AudioFileFormat)>,
    sink_event_callback: Option<SinkEventCallback>,
    volume_getter: Box<dyn VolumeGetter + Send>,
    event_senders: Vec<mpsc::UnboundedSender<PlayerEvent>>,
    converter: Converter,

    normalisation_integrators: [f64; 2],
    normalisation_peaks: [f64; 2],
    normalisation_channel: usize,
    normalisation_knee_factor: f64,

    auto_normalise_as_album: bool,

    player_id: usize,
    cache_epoch: u64,
    last_progress_update: Instant,

    local_file_lookup: Arc<LocalFileLookup>,
}

static PLAYER_COUNTER: AtomicUsize = AtomicUsize::new(0);

enum PlayerCommand {
    Load {
        track_id: SpotifyUri,
        play: bool,
        position_ms: u32,
        transition: DecoderTransition,
        play_request_id: u64,
        cache_epoch: u64,
    },
    Preload {
        track_id: SpotifyUri,
        cache_epoch: u64,
    },
    StopAndWait(oneshot::Sender<()>),
    Play(Option<DecoderTransition>),
    Pause,
    Stop,
    Seek {
        position_ms: u32,
        play: bool,
        keep_output_running: bool,
        transition: DecoderTransition,
    },
    SetSession(Session),
    AddEventSender(mpsc::UnboundedSender<PlayerEvent>),
    SetSinkEventCallback(Option<SinkEventCallback>),
    EmitVolumeChangedEvent(u16),
    SetAutoNormaliseAsAlbum(bool),
    EmitSessionDisconnectedEvent {
        connection_id: String,
        user_name: String,
    },
    EmitSessionConnectedEvent {
        connection_id: String,
        user_name: String,
    },
    EmitSessionClientChangedEvent {
        client_id: String,
        client_name: String,
        client_brand_name: String,
        client_model_name: String,
    },
    EmitFilterExplicitContentChangedEvent(bool),
    EmitShuffleChangedEvent(bool),
    EmitRepeatChangedEvent {
        context: bool,
        track: bool,
    },
    EmitAutoPlayChangedEvent(bool),
}

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    // Play request id changed
    PlayRequestIdChanged {
        play_request_id: u64,
    },
    // Fired when the player is stopped (e.g. by issuing a "stop" command to the player).
    Stopped {
        play_request_id: u64,
        track_id: SpotifyUri,
    },
    // The player is delayed by loading a track.
    Loading {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    // The player is preloading a track.
    Preloading {
        track_id: SpotifyUri,
    },
    // The player is playing a track.
    // This event is issued at the start of playback of whenever the position must be communicated
    // because it is out of sync. This includes:
    // start of a track
    // un-pausing
    // after a seek
    // after a buffer-underrun
    Playing {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    // The player entered a paused state.
    Paused {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    // The player thinks it's a good idea to issue a preload command for the next track now.
    // This event is intended for use within spirc.
    TimeToPreloadNextTrack {
        play_request_id: u64,
        track_id: SpotifyUri,
    },
    // The player reached the end of a track.
    // This event is intended for use within spirc. Spirc will respond by issuing another command.
    EndOfTrack {
        play_request_id: u64,
        track_id: SpotifyUri,
        decoder_revision: u64,
    },
    // The player was unable to load the requested track.
    Unavailable {
        play_request_id: u64,
        track_id: SpotifyUri,
    },
    // The requested track's audio key was unavailable. The failure says
    // whether Spotify refused it or the request went unanswered.
    AudioKeyUnavailable {
        play_request_id: u64,
        track_id: SpotifyUri,
        failure: AudioKeyFailure,
    },
    // The mixer volume was set to a new level.
    VolumeChanged {
        volume: u16,
    },
    PositionCorrection {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    /// Requires `PlayerConfig::position_update_interval` to be set to Some.
    /// Once set this event will be sent periodically while playing the track to inform about the
    /// current playback position
    PositionChanged {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    Seeked {
        play_request_id: u64,
        track_id: SpotifyUri,
        position_ms: u32,
    },
    TrackChanged {
        audio_item: Box<AudioItem>,
        play_request_id: u64,
    },
    /// The remote file actually selected after availability/relink resolution.
    /// Emitted only when that loaded file becomes the current playback.
    SelectedAudio {
        play_request_id: u64,
        track_id: SpotifyUri,
        resolved_track_id: SpotifyUri,
        file_id: crate::core::FileId,
        format: AudioFileFormat,
    },
    SessionConnected {
        connection_id: String,
        user_name: String,
    },
    SessionDisconnected {
        connection_id: String,
        user_name: String,
    },
    SessionClientChanged {
        client_id: String,
        client_name: String,
        client_brand_name: String,
        client_model_name: String,
    },
    ShuffleChanged {
        shuffle: bool,
    },
    RepeatChanged {
        context: bool,
        track: bool,
    },
    AutoPlayChanged {
        auto_play: bool,
    },
    FilterExplicitContentChanged {
        filter: bool,
    },
}

impl PlayerEvent {
    pub fn get_play_request_id(&self) -> Option<u64> {
        use PlayerEvent::*;
        match self {
            Loading {
                play_request_id, ..
            }
            | Unavailable {
                play_request_id, ..
            }
            | AudioKeyUnavailable {
                play_request_id, ..
            }
            | Playing {
                play_request_id, ..
            }
            | TimeToPreloadNextTrack {
                play_request_id, ..
            }
            | EndOfTrack {
                play_request_id, ..
            }
            | Paused {
                play_request_id, ..
            }
            | Stopped {
                play_request_id, ..
            }
            | PositionCorrection {
                play_request_id, ..
            }
            | TrackChanged {
                play_request_id, ..
            }
            | SelectedAudio {
                play_request_id, ..
            }
            | Seeked {
                play_request_id, ..
            } => Some(*play_request_id),
            _ => None,
        }
    }
}

pub type PlayerEventChannel = mpsc::UnboundedReceiver<PlayerEvent>;

#[inline]
pub fn db_to_ratio(db: f64) -> f64 {
    f64::powf(10.0, db / DB_VOLTAGE_RATIO)
}

#[inline]
pub fn ratio_to_db(ratio: f64) -> f64 {
    ratio.log10() * DB_VOLTAGE_RATIO
}

pub fn duration_to_coefficient(duration: Duration) -> f64 {
    f64::exp(-1.0 / (duration.as_secs_f64() * SAMPLES_PER_SECOND as f64))
}

pub fn coefficient_to_duration(coefficient: f64) -> Duration {
    Duration::from_secs_f64(-1.0 / f64::ln(coefficient) / SAMPLES_PER_SECOND as f64)
}

#[derive(Clone, Copy, Debug)]
pub struct NormalisationData {
    // Spotify provides these as `f32`, but audio metadata can contain up to `f64`.
    // Also, this negates the need for casting during sample processing.
    pub track_gain_db: f64,
    pub track_peak: f64,
    pub album_gain_db: f64,
    pub album_peak: f64,
}

impl Default for NormalisationData {
    fn default() -> Self {
        Self {
            track_gain_db: 0.0,
            track_peak: 1.0,
            album_gain_db: 0.0,
            album_peak: 1.0,
        }
    }
}

impl NormalisationData {
    fn parse_from_ogg<T: Read + Seek>(mut file: T) -> io::Result<NormalisationData> {
        const SPOTIFY_NORMALIZATION_HEADER_START_OFFSET: u64 = 144;
        const NORMALISATION_DATA_SIZE: usize = 16;

        let newpos = file.seek(SeekFrom::Start(SPOTIFY_NORMALIZATION_HEADER_START_OFFSET))?;
        if newpos != SPOTIFY_NORMALIZATION_HEADER_START_OFFSET {
            error!(
                "NormalisationData::parse_from_file seeking to {SPOTIFY_NORMALIZATION_HEADER_START_OFFSET} but position is now {newpos}"
            );

            error!("Falling back to default (non-track and non-album) normalisation data.");

            return Ok(NormalisationData::default());
        }

        let mut buf = [0u8; NORMALISATION_DATA_SIZE];

        file.read_exact(&mut buf)?;

        let track_gain_db = f32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as f64;
        let track_peak = f32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as f64;
        let album_gain_db = f32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as f64;
        let album_peak = f32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as f64;

        Ok(Self {
            track_gain_db,
            track_peak,
            album_gain_db,
            album_peak,
        })
    }

    fn get_factor(config: &PlayerConfig, data: NormalisationData) -> f64 {
        if !config.normalisation {
            return 1.0;
        }

        let (gain_db, gain_peak) = if config.normalisation_type == NormalisationType::Album {
            (data.album_gain_db, data.album_peak)
        } else {
            (data.track_gain_db, data.track_peak)
        };

        // As per the ReplayGain 1.0 & 2.0 (proposed) spec:
        // https://wiki.hydrogenaud.io/index.php?title=ReplayGain_1.0_specification#Clipping_prevention
        // https://wiki.hydrogenaud.io/index.php?title=ReplayGain_2.0_specification#Clipping_prevention
        let normalisation_factor = if config.normalisation_method == NormalisationMethod::Basic {
            // For Basic Normalisation, factor = min(ratio of (ReplayGain + PreGain), 1.0 / peak level).
            // https://wiki.hydrogenaud.io/index.php?title=ReplayGain_1.0_specification#Peak_amplitude
            // https://wiki.hydrogenaud.io/index.php?title=ReplayGain_2.0_specification#Peak_amplitude
            // We then limit that to 1.0 as not to exceed dBFS (0.0 dB).
            let factor = f64::min(
                db_to_ratio(gain_db + config.normalisation_pregain_db),
                PCM_AT_0DBFS / gain_peak,
            );

            if factor > PCM_AT_0DBFS {
                info!(
                    "Lowering gain by {:.2} dB for the duration of this track to avoid potentially exceeding dBFS.",
                    ratio_to_db(factor)
                );

                PCM_AT_0DBFS
            } else {
                factor
            }
        } else {
            // For Dynamic Normalisation it's up to the player to decide,
            // factor = ratio of (ReplayGain + PreGain).
            // We then let the dynamic limiter handle gain reduction.
            let factor = db_to_ratio(gain_db + config.normalisation_pregain_db);
            let threshold_ratio = db_to_ratio(config.normalisation_threshold_dbfs);

            if factor > PCM_AT_0DBFS {
                let factor_db = gain_db + config.normalisation_pregain_db;
                let limiting_db = factor_db + config.normalisation_threshold_dbfs.abs();

                warn!(
                    "This track may exceed dBFS by {factor_db:.2} dB and be subject to {limiting_db:.2} dB of dynamic limiting at its peak."
                );
            } else if factor > threshold_ratio {
                let limiting_db = gain_db
                    + config.normalisation_pregain_db
                    + config.normalisation_threshold_dbfs.abs();

                info!(
                    "This track may be subject to {limiting_db:.2} dB of dynamic limiting at its peak."
                );
            }

            factor
        };

        debug!("Normalisation Data: {data:?}");
        debug!(
            "Calculated Normalisation Factor for {:?}: {:.2}%",
            config.normalisation_type,
            normalisation_factor * 100.0
        );

        normalisation_factor
    }
}

impl Player {
    pub fn new<F>(
        config: PlayerConfig,
        session: Session,
        volume_getter: Box<dyn VolumeGetter + Send>,
        sink_builder: F,
    ) -> Arc<Self>
    where
        F: FnOnce() -> Box<dyn Sink> + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

        if config.normalisation {
            debug!("Normalisation Type: {:?}", config.normalisation_type);
            debug!(
                "Normalisation Pregain: {:.1} dB",
                config.normalisation_pregain_db
            );
            debug!(
                "Normalisation Threshold: {:.1} dBFS",
                config.normalisation_threshold_dbfs
            );
            debug!("Normalisation Method: {:?}", config.normalisation_method);

            if config.normalisation_method == NormalisationMethod::Dynamic {
                // as_millis() has rounding errors (truncates)
                debug!(
                    "Normalisation Attack: {:.0} ms",
                    coefficient_to_duration(config.normalisation_attack_cf).as_secs_f64() * 1000.
                );
                debug!(
                    "Normalisation Release: {:.0} ms",
                    coefficient_to_duration(config.normalisation_release_cf).as_secs_f64() * 1000.
                );
                debug!("Normalisation Knee: {} dB", config.normalisation_knee_db);
            }
        }

        // Reuse a calling multi-thread Tokio runtime so Player::new does not
        // spawn a second `num_cpus` worker pool; fall back to a current-thread
        // runtime when called outside one (or from a single-thread test runtime
        // where blocking in `Player::drop` would otherwise deadlock the reactor).
        let runtime_handle = tokio::runtime::Handle::try_current()
            .ok()
            .filter(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);

        let handle = thread::spawn(move || {
            let player_id = PLAYER_COUNTER.fetch_add(1, Ordering::AcqRel);
            debug!("new Player [{player_id}]");

            let converter = Converter::new(config.ditherer);
            let normalisation_knee_factor = 1.0 / (8.0 * config.normalisation_knee_db);

            // TODO: it would be neat if we could watch for added or modified files in the
            // specified directories, and dynamically update the lookup. Currently, a new player
            // must be created for any new local files to be playable.
            let local_file_lookup =
                create_local_file_lookup(config.local_file_directories.as_slice());

            let internal = PlayerInternal {
                session,
                config,
                commands: cmd_rx,
                load_handles: Arc::new(Mutex::new(HashMap::new())),

                state: PlayerState::Stopped,
                preload: PlayerPreload::None,
                sink: sink_builder(),
                sink_status: SinkStatus::Closed,
                decoder_revision: 0,
                decoder_is_current: None,
                selected_audio: None,
                sink_event_callback: None,
                volume_getter,
                event_senders: vec![],
                converter,

                normalisation_peaks: [0.0; 2],
                normalisation_integrators: [0.0; 2],
                normalisation_channel: 0,
                normalisation_knee_factor,

                auto_normalise_as_album: false,

                player_id,
                cache_epoch: crate::audio::cache_epoch(),
                last_progress_update: Instant::now(),

                local_file_lookup: Arc::new(local_file_lookup),
            };

            // While PlayerInternal is written as a future, it still contains blocking code.
            // It must be run by using block_on() in a dedicated thread.
            if let Some(handle) = runtime_handle {
                handle.block_on(internal);
            } else {
                // `load_track` runs `handle.block_on(...)` on a helper thread
                // that `PlayerInternal::drop` joins; a `current_thread`
                // runtime would deadlock if `drop` runs while the helper
                // waits for the reactor. One dedicated worker avoids both
                // deadlocks and `num_cpus` thread bloat.
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .expect("Failed to create Tokio runtime");
                runtime.block_on(internal);
            }

            debug!("PlayerInternal thread finished.");
        });

        Arc::new(Self {
            commands: Some(cmd_tx),
            thread_handle: Some(handle),
        })
    }

    pub fn is_invalid(&self) -> bool {
        if let Some(handle) = self.thread_handle.as_ref() {
            return handle.is_finished();
        }
        true
    }

    fn command(&self, cmd: PlayerCommand) {
        if let Some(commands) = self.commands.as_ref() {
            if let Err(e) = commands.send(cmd) {
                error!("Player Commands Error: {e}");
            }
        }
    }

    pub fn load(&self, track_id: SpotifyUri, start_playing: bool, position_ms: u32, transition: DecoderTransition) -> u64 {
        let play_request_id = transition.revision;
        self.command(PlayerCommand::Load {
            track_id,
            play: start_playing,
            position_ms,
            transition,
            play_request_id,
            cache_epoch: crate::audio::cache_epoch(),
        });
        play_request_id
    }

    pub fn preload(&self, track_id: SpotifyUri) {
        self.command(PlayerCommand::Preload { track_id, cache_epoch: crate::audio::cache_epoch() });
    }

    pub fn play(&self, transition: Option<DecoderTransition>) {
        self.command(PlayerCommand::Play(transition))
    }

    pub fn pause(&self) {
        self.command(PlayerCommand::Pause)
    }

    pub fn stop(&self) {
        self.command(PlayerCommand::Stop)
    }
    pub async fn stop_and_wait(&self) -> Result<(), Error> {
        let (sender, receiver) = oneshot::channel();
        self.command(PlayerCommand::StopAndWait(sender));
        receiver.await.map_err(|_| Error::unavailable("audio player stopped before acknowledging cache clear"))
    }


    /// `keep_output_running` is for renderers that discard their queued PCM
    /// before seeking and let native callbacks drain the device during the gap.
    pub fn seek(&self, position_ms: u32, play: bool, keep_output_running: bool, transition: DecoderTransition) {
        self.command(PlayerCommand::Seek { position_ms, play, keep_output_running, transition });
    }

    pub fn set_session(&self, session: Session) {
        self.command(PlayerCommand::SetSession(session));
    }

    pub fn get_player_event_channel(&self) -> PlayerEventChannel {
        let (event_sender, event_receiver) = mpsc::unbounded_channel();
        self.command(PlayerCommand::AddEventSender(event_sender));
        event_receiver
    }

    pub async fn await_end_of_track(&self) {
        let mut channel = self.get_player_event_channel();
        while let Some(event) = channel.recv().await {
            if matches!(
                event,
                PlayerEvent::EndOfTrack { .. } | PlayerEvent::Stopped { .. }
            ) {
                return;
            }
        }
    }

    pub fn set_sink_event_callback(&self, callback: Option<SinkEventCallback>) {
        self.command(PlayerCommand::SetSinkEventCallback(callback));
    }

    pub fn emit_volume_changed_event(&self, volume: u16) {
        self.command(PlayerCommand::EmitVolumeChangedEvent(volume));
    }

    pub fn set_auto_normalise_as_album(&self, setting: bool) {
        self.command(PlayerCommand::SetAutoNormaliseAsAlbum(setting));
    }

    pub fn emit_filter_explicit_content_changed_event(&self, filter: bool) {
        self.command(PlayerCommand::EmitFilterExplicitContentChangedEvent(filter));
    }

    pub fn emit_session_connected_event(&self, connection_id: String, user_name: String) {
        self.command(PlayerCommand::EmitSessionConnectedEvent {
            connection_id,
            user_name,
        });
    }

    pub fn emit_session_disconnected_event(&self, connection_id: String, user_name: String) {
        self.command(PlayerCommand::EmitSessionDisconnectedEvent {
            connection_id,
            user_name,
        });
    }

    pub fn emit_session_client_changed_event(
        &self,
        client_id: String,
        client_name: String,
        client_brand_name: String,
        client_model_name: String,
    ) {
        self.command(PlayerCommand::EmitSessionClientChangedEvent {
            client_id,
            client_name,
            client_brand_name,
            client_model_name,
        });
    }

    pub fn emit_shuffle_changed_event(&self, shuffle: bool) {
        self.command(PlayerCommand::EmitShuffleChangedEvent(shuffle));
    }

    pub fn emit_repeat_changed_event(&self, context: bool, track: bool) {
        self.command(PlayerCommand::EmitRepeatChangedEvent { context, track });
    }

    pub fn emit_auto_play_changed_event(&self, auto_play: bool) {
        self.command(PlayerCommand::EmitAutoPlayChangedEvent(auto_play));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        debug!("Shutting down player thread ...");
        self.commands = None;
        if let Some(handle) = self.thread_handle.take() {
            if let Err(e) = handle.join() {
                error!("Player thread Error: {e:?}");
            }
        }
    }
}

struct PlayerLoadedTrackData {
    decoder: Decoder,
    normalisation_data: NormalisationData,
    stream_loader_controller: StreamLoaderController,
    audio_item: AudioItem,
    bytes_per_second: usize,
    duration_ms: u32,
    stream_position_ms: u32,
    is_explicit: bool,
    selected_audio: Option<(crate::core::FileId, AudioFileFormat)>,
}

/// Why a load produced no track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadFailure {
    /// The track cannot be played as asked: no such track, no playable file,
    /// or a file that does not decode.
    Unavailable,
    /// Spotify did not hand over the audio key. The track itself is fine.
    Key(AudioKeyFailure),
}

type LoadResult = Result<PlayerLoadedTrackData, LoadFailure>;
type Loader = Pin<Box<dyn FusedFuture<Output = LoadResult> + Send>>;

enum PlayerPreload {
    None,
    Loading {
        track_id: SpotifyUri,
        loader: Loader,
    },
    Ready {
        track_id: SpotifyUri,
        loaded_track: Box<PlayerLoadedTrackData>,
    },
}

type Decoder = Box<dyn AudioDecoder + Send>;

enum PlayerState {
    Stopped,
    Loading {
        track_id: SpotifyUri,
        play_request_id: u64,
        start_playback: bool,
        loader: Loader,
        /// Where a seek that arrived during the load asked playback to start.
        /// The load keeps running; the position is applied when it lands.
        seek_to: Option<u32>,
    },
    Paused {
        track_id: SpotifyUri,
        play_request_id: u64,
        decoder: Decoder,
        audio_item: AudioItem,
        normalisation_data: NormalisationData,
        normalisation_factor: f64,
        stream_loader_controller: StreamLoaderController,
        bytes_per_second: usize,
        duration_ms: u32,
        stream_position_ms: u32,
        suggested_to_preload_next_track: bool,
        is_explicit: bool,
    },
    Playing {
        track_id: SpotifyUri,
        play_request_id: u64,
        decoder: Decoder,
        normalisation_data: NormalisationData,
        audio_item: AudioItem,
        normalisation_factor: f64,
        stream_loader_controller: StreamLoaderController,
        bytes_per_second: usize,
        duration_ms: u32,
        stream_position_ms: u32,
        reported_nominal_start_time: Option<Instant>,
        suggested_to_preload_next_track: bool,
        is_explicit: bool,
    },
    EndOfTrack {
        track_id: SpotifyUri,
        play_request_id: u64,
        loaded_track: PlayerLoadedTrackData,
    },
    Invalid,
}

impl PlayerState {
    fn is_playing(&self) -> bool {
        use self::PlayerState::*;
        match *self {
            Stopped | EndOfTrack { .. } | Paused { .. } | Loading { .. } => false,
            Playing { .. } => true,
            Invalid => {
                error!("PlayerState::is_playing in invalid state");
                exit(1);
            }
        }
    }

    #[allow(dead_code)]
    fn is_stopped(&self) -> bool {
        use self::PlayerState::*;
        matches!(self, Stopped)
    }

    #[allow(dead_code)]
    fn is_loading(&self) -> bool {
        use self::PlayerState::*;
        matches!(self, Loading { .. })
    }

    fn decoder(&mut self) -> Option<&mut Decoder> {
        use self::PlayerState::*;
        match *self {
            Stopped | EndOfTrack { .. } | Loading { .. } => None,
            Paused {
                ref mut decoder, ..
            }
            | Playing {
                ref mut decoder, ..
            } => Some(decoder),
            Invalid => {
                error!("PlayerState::decoder in invalid state");
                exit(1);
            }
        }
    }

    fn playing_to_end_of_track(&mut self) {
        use self::PlayerState::*;
        let new_state = mem::replace(self, Invalid);
        match new_state {
            Playing {
                track_id,
                play_request_id,
                decoder,
                duration_ms,
                bytes_per_second,
                normalisation_data,
                stream_loader_controller,
                stream_position_ms,
                is_explicit,
                audio_item,
                ..
            } => {
                *self = EndOfTrack {
                    track_id,
                    play_request_id,
                    loaded_track: PlayerLoadedTrackData {
                        decoder,
                        normalisation_data,
                        stream_loader_controller,
                        audio_item,
                        bytes_per_second,
                        duration_ms,
                        stream_position_ms,
                        is_explicit,
                        selected_audio: None,
                    },
                };
            }
            _ => {
                error!("Called playing_to_end_of_track in non-playing state: {new_state:?}");
                exit(1);
            }
        }
    }

    fn paused_to_playing(&mut self) {
        use self::PlayerState::*;
        let new_state = mem::replace(self, Invalid);
        match new_state {
            Paused {
                track_id,
                play_request_id,
                decoder,
                audio_item,
                normalisation_data,
                normalisation_factor,
                stream_loader_controller,
                duration_ms,
                bytes_per_second,
                stream_position_ms,
                suggested_to_preload_next_track,
                is_explicit,
            } => {
                *self = Playing {
                    track_id,
                    play_request_id,
                    decoder,
                    audio_item,
                    normalisation_data,
                    normalisation_factor,
                    stream_loader_controller,
                    duration_ms,
                    bytes_per_second,
                    stream_position_ms,
                    reported_nominal_start_time: Instant::now()
                        .checked_sub(Duration::from_millis(stream_position_ms as u64)),
                    suggested_to_preload_next_track,
                    is_explicit,
                };
            }
            _ => {
                error!("PlayerState::paused_to_playing in invalid state: {new_state:?}");
                exit(1);
            }
        }
    }

    fn playing_to_paused(&mut self) {
        use self::PlayerState::*;
        let new_state = mem::replace(self, Invalid);
        match new_state {
            Playing {
                track_id,
                play_request_id,
                decoder,
                audio_item,
                normalisation_data,
                normalisation_factor,
                stream_loader_controller,
                duration_ms,
                bytes_per_second,
                stream_position_ms,
                suggested_to_preload_next_track,
                is_explicit,
                ..
            } => {
                *self = Paused {
                    track_id,
                    play_request_id,
                    decoder,
                    audio_item,
                    normalisation_data,
                    normalisation_factor,
                    stream_loader_controller,
                    duration_ms,
                    bytes_per_second,
                    stream_position_ms,
                    suggested_to_preload_next_track,
                    is_explicit,
                };
            }
            _ => {
                error!("PlayerState::playing_to_paused in invalid state: {new_state:?}");
                exit(1);
            }
        }
    }
}

/// Asks for the audio key only while someone still wants the load: a track
/// nobody is waiting for any more is not worth one.
async fn key_unless_abandoned<F: Future>(
    abandoned: &dyn Fn() -> bool,
    request: impl FnOnce() -> F,
) -> Option<F::Output> {
    if abandoned() {
        return None;
    }
    Some(request().await)
}

struct PlayerTrackLoader {
    session: Session,
    config: PlayerConfig,
    local_file_lookup: Arc<LocalFileLookup>,
    cache_epoch: u64,
}

impl PlayerTrackLoader {
    async fn find_available_alternative(&self, audio_item: AudioItem) -> Option<AudioItem> {
        if let Err(e) = audio_item.availability {
            error!("Track is unavailable: {e}");
            None
        } else if !audio_item.files.is_empty() {
            Some(audio_item)
        } else if let Some(alternatives) = audio_item.alternatives {
            let Tracks(alternatives_vec) = alternatives; // required to make `into_iter` able to move

            let alternatives: FuturesUnordered<_> = alternatives_vec
                .into_iter()
                .map(|alt_id| AudioItem::get_file(&self.session, alt_id))
                .collect();

            alternatives
                .filter_map(|x| future::ready(x.ok()))
                .filter(|x| future::ready(x.availability.is_ok()))
                .next()
                .await
        } else {
            error!("Track should be available, but no alternatives found.");
            None
        }
    }

    fn stream_data_rate(&self, format: AudioFileFormat) -> Option<usize> {
        let kbps = match format {
            AudioFileFormat::OGG_VORBIS_96 => 12.,
            AudioFileFormat::OGG_VORBIS_160 => 20.,
            AudioFileFormat::OGG_VORBIS_320 => 40.,
            AudioFileFormat::MP3_256 => 32.,
            AudioFileFormat::MP3_320 => 40.,
            AudioFileFormat::MP3_160 => 20.,
            AudioFileFormat::MP3_96 => 12.,
            AudioFileFormat::MP3_160_ENC => 20.,
            AudioFileFormat::AAC_24 => 3.,
            AudioFileFormat::AAC_48 => 6.,
            AudioFileFormat::AAC_160 => 20.,
            AudioFileFormat::AAC_320 => 40.,
            AudioFileFormat::MP4_128 => 16.,
            AudioFileFormat::OTHER5 => 40.,
            AudioFileFormat::FLAC_FLAC => 112., // assume 900 kbit/s on average
            AudioFileFormat::XHE_AAC_12 => 1.5,
            AudioFileFormat::XHE_AAC_16 => 2.,
            AudioFileFormat::XHE_AAC_24 => 3.,
            AudioFileFormat::FLAC_FLAC_24BIT => 3.,
        };
        let data_rate: f32 = kbps * 1024.;
        Some(data_rate.ceil() as usize)
    }

    /// `None` when `abandoned` says nobody is waiting for the result any more:
    /// the player moved on to another load or preload, so the rest of the work,
    /// the audio key above all, is not worth doing.
    async fn load_track(
        &self,
        track_uri: SpotifyUri,
        position_ms: u32,
        abandoned: &dyn Fn() -> bool,
    ) -> Option<LoadResult> {
        match track_uri {
            SpotifyUri::Track { .. } | SpotifyUri::Episode { .. } => {
                self.load_remote_track(track_uri, position_ms, abandoned).await
            }
            SpotifyUri::Local { .. } => Some(
                self.load_local_track(track_uri, position_ms).await.ok_or(LoadFailure::Unavailable),
            ),
            _ => {
                error!("Cannot handle load of track with URI: <{track_uri}>",);
                Some(Err(LoadFailure::Unavailable))
            }
        }
    }

    async fn load_remote_track(
        &self,
        track_uri: SpotifyUri,
        position_ms: u32,
        abandoned: &dyn Fn() -> bool,
    ) -> Option<LoadResult> {
        let track_id: SpotifyId = match (&track_uri).try_into() {
            Ok(id) => id,
            Err(_) => {
                warn!("<{track_uri}> could not be converted to a base62 ID");
                return Some(Err(LoadFailure::Unavailable));
            }
        };

        if abandoned() {
            return None;
        }
        let audio_item = match AudioItem::get_file(&self.session, track_uri.clone()).await {
            Ok(audio) => match self.find_available_alternative(audio).await {
                Some(audio) => audio,
                None => {
                    warn!(
                        "spotify:track:<{}> is not available",
                        track_id.to_base62().unwrap_or_default()
                    );
                    return Some(Err(LoadFailure::Unavailable));
                }
            },
            Err(e) => {
                error!("Unable to load audio item: {e:?}");
                return Some(Err(LoadFailure::Unavailable));
            }
        };

        info!(
            "Loading <{}> with Spotify URI <{}>",
            audio_item.name, audio_item.uri
        );

        // (Most) podcasts seem to support only 96 kbps Ogg Vorbis, so fall back to it
        let formats = match self.config.bitrate {
            Bitrate::Bitrate96 => [
                AudioFileFormat::OGG_VORBIS_96,
                AudioFileFormat::MP3_96,
                AudioFileFormat::OGG_VORBIS_160,
                AudioFileFormat::MP3_160,
                AudioFileFormat::MP3_256,
                AudioFileFormat::OGG_VORBIS_320,
                AudioFileFormat::MP3_320,
            ],
            Bitrate::Bitrate160 => [
                AudioFileFormat::OGG_VORBIS_160,
                AudioFileFormat::MP3_160,
                AudioFileFormat::OGG_VORBIS_96,
                AudioFileFormat::MP3_96,
                AudioFileFormat::MP3_256,
                AudioFileFormat::OGG_VORBIS_320,
                AudioFileFormat::MP3_320,
            ],
            Bitrate::Bitrate320 => [
                AudioFileFormat::OGG_VORBIS_320,
                AudioFileFormat::MP3_320,
                AudioFileFormat::MP3_256,
                AudioFileFormat::OGG_VORBIS_160,
                AudioFileFormat::MP3_160,
                AudioFileFormat::OGG_VORBIS_96,
                AudioFileFormat::MP3_96,
            ],
        };

        let (format, file_id) =
            match formats
                .iter()
                .find_map(|format| match audio_item.files.get(format) {
                    Some(&file_id) => Some((*format, file_id)),
                    _ => None,
                }) {
                Some(t) => t,
                None => {
                    warn!(
                        "<{}> is not available in any supported format",
                        audio_item.name
                    );
                    return Some(Err(LoadFailure::Unavailable));
                }
            };

        let Some(bytes_per_second) = self.stream_data_rate(format) else {
            return Some(Err(LoadFailure::Unavailable));
        };

        // Songs are always encrypted, so a song without its key has nothing to
        // decode. Episodes keep librespot's fallback of trying the file plain.
        let always_encrypted = matches!(track_uri, SpotifyUri::Track { .. });
        // A kept key gets one chance to be replaced by Spotify's before a file
        // that will not decode is blamed on the file.
        let mut kept_key_rejected = false;

        // This is only a loop to be able to reload the file or its key if an
        // error occurred while opening a cached one.
        loop {
            if abandoned() {
                return None;
            }
            let encrypted_file = AudioFile::open(
                &self.session,
                file_id,
                bytes_per_second,
                &track_uri,
                self.cache_epoch,
            );
            let key = key_unless_abandoned(abandoned, || {
                crate::audio::audio_key(&self.session, &track_uri, track_id, file_id, self.cache_epoch)
            });
            let (encrypted_file, key) = future::join(encrypted_file, key).await;
            if abandoned() {
                return None;
            }

            let encrypted_file = match encrypted_file {
                Ok(encrypted_file) => encrypted_file,
                Err(e) => {
                    error!("Unable to load encrypted file: {e:?}");
                    return Some(Err(LoadFailure::Unavailable));
                }
            };

            let is_cached = encrypted_file.is_cached();

            let Ok(stream_loader_controller) = encrypted_file.get_stream_loader_controller() else {
                return Some(Err(LoadFailure::Unavailable));
            };

            let Some(key) = key else {
                return None;
            };
            let (key, key_source, key_failure) = match key {
                Ok((key, source)) => (Some(key), Some(source), None),
                Err(failure) if always_encrypted => {
                    warn!("Audio key for <{}> {failure}; nothing to decode without it", audio_item.name);
                    return Some(Err(LoadFailure::Key(failure)));
                }
                Err(failure) => {
                    warn!("Audio key {failure}, continuing without decryption");
                    (None, None, Some(failure))
                }
            };

            let mut decrypted_file = AudioDecrypt::new(key, encrypted_file);

            let is_ogg_vorbis = AudioFiles::is_ogg_vorbis(format);
            let (offset, mut normalisation_data) = if is_ogg_vorbis {
                // Spotify stores normalisation data in a custom Ogg packet instead of Vorbis comments.
                let normalisation_data =
                    NormalisationData::parse_from_ogg(&mut decrypted_file).ok();
                (SPOTIFY_OGG_HEADER_END, normalisation_data)
            } else {
                (0, None)
            };

            let audio_file = match Subfile::new(
                decrypted_file,
                offset,
                stream_loader_controller.len() as u64,
            ) {
                Ok(audio_file) => audio_file,
                Err(e) => {
                    error!("PlayerTrackLoader::load_track error opening subfile: {e}");
                    return Some(Err(LoadFailure::Unavailable));
                }
            };

            let mut symphonia_decoder = |audio_file, format| {
                SymphoniaDecoder::new(audio_file, format).map(|mut decoder| {
                    // For formats other that Vorbis, we'll try getting normalisation data from
                    // ReplayGain metadata fields, if present.
                    if normalisation_data.is_none() {
                        normalisation_data = decoder.normalisation_data();
                    }
                    Box::new(decoder) as Decoder
                })
            };

            let mut hint = Hint::new();
            if let Some(mime_type) = AudioFiles::mime_type(format) {
                hint.mime_type(mime_type);
            }

            #[cfg(feature = "passthrough-decoder")]
            let decoder_type = if self.config.passthrough {
                PassthroughDecoder::new(audio_file, format).map(|x| Box::new(x) as Decoder)
            } else {
                symphonia_decoder(audio_file, hint)
            };

            #[cfg(not(feature = "passthrough-decoder"))]
            let decoder_type = { symphonia_decoder(audio_file, hint) };

            let normalisation_data = normalisation_data.unwrap_or_else(|| {
                warn!("Unable to get normalisation data, continuing with defaults.");
                NormalisationData::default()
            });

            let mut decoder = match decoder_type {
                Ok(decoder) => decoder,
                Err(e) if key_source == Some(KeySource::Kept) && !kept_key_rejected => {
                    warn!("Unable to read audio file with its kept key: {e}. Asking Spotify for the key again.");
                    crate::audio::forget_audio_key(&self.session, &track_uri, file_id);
                    kept_key_rejected = true;
                    continue;
                }
                Err(e) => match key_failure {
                    // The plain-file gamble lost: the missing key is the reason,
                    // and the file says nothing about the cache.
                    Some(failure) => {
                        warn!("Unable to read audio file without its key: {e}");
                        return Some(Err(LoadFailure::Key(failure)));
                    }
                    None if is_cached => {
                        warn!("Unable to read cached audio file: {e}. Trying to download it.");

                        if let Err(error) = crate::audio::remove_cached_audio(&self.session, &track_uri, file_id, self.cache_epoch) {
                            error!("Error removing file from cache: {error}");
                            return Some(Err(LoadFailure::Unavailable));
                        }

                        // Just try it again
                        continue;
                    }
                    None => {
                        error!("Unable to read audio file: {e}");
                        return Some(Err(LoadFailure::Unavailable));
                    }
                },
            };

            let duration_ms = audio_item.duration_ms;
            // Don't try to seek past the track's duration.
            // If the position is invalid just start from
            // the beginning of the track.
            let position_ms = if position_ms > duration_ms {
                warn!(
                    "Invalid start position of {position_ms} ms exceeds track's duration of {duration_ms} ms, starting track from the beginning"
                );
                0
            } else {
                position_ms
            };

            // A freshly created SymphoniaDecoder already sits at frame 0 after
            // Subfile::new + probe; calling seek(0) forces OggReader to
            // binary-search the file over the CDN. Only seek when starting
            // mid-track or using the passthrough decoder.
            let stream_position_ms = if position_ms == 0 && !self.config.passthrough {
                0
            } else {
                match decoder.seek(position_ms) {
                    Ok(new_position_ms) => new_position_ms,
                    Err(e) => {
                        error!(
                            "PlayerTrackLoader::load_track error seeking to starting position {position_ms}: {e}"
                        );
                        return Some(Err(LoadFailure::Unavailable));
                    }
                }
            };

            // Ensure streaming mode now that we are ready to play from the requested position.
            stream_loader_controller.set_stream_mode();

            let is_explicit = audio_item.is_explicit;

            info!("<{}> ({} ms) loaded", audio_item.name, duration_ms);

            return Some(Ok(PlayerLoadedTrackData {
                decoder,
                normalisation_data,
                stream_loader_controller,
                audio_item,
                bytes_per_second,
                duration_ms,
                stream_position_ms,
                is_explicit,
                selected_audio: Some((file_id, format)),
            }));
        }
    }

    async fn load_local_track(
        &self,
        track_uri: SpotifyUri,
        position_ms: u32,
    ) -> Option<PlayerLoadedTrackData> {
        info!("Loading local file with Spotify URI <{}>", track_uri);

        let SpotifyUri::Local { duration, .. } = track_uri else {
            error!("Unable to determine track duration for local file: not a local file URI");
            return None;
        };

        let entry = self.local_file_lookup.get(&track_uri);

        let Some(path) = entry else {
            error!("Unable to find file path for local file <{track_uri}>");
            return None;
        };

        let src = match File::open(path) {
            Ok(src) => src,
            Err(e) => {
                error!("Failed to open local file: {e}");
                return None;
            }
        };

        let mut hint = Hint::new();
        if let Some(file_extension) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(file_extension);
        }

        let decoder = match SymphoniaDecoder::new(src, hint) {
            Ok(decoder) => decoder,
            Err(e) => {
                error!("Error decoding local file: {e}");
                return None;
            }
        };

        let mut decoder = Box::new(decoder);
        let normalisation_data = decoder.normalisation_data().unwrap_or_else(|| {
            warn!("Unable to get normalisation data, continuing with defaults.");
            NormalisationData::default()
        });

        let local_file_metadata = decoder.local_file_metadata().unwrap_or_default();

        let stream_position_ms = match decoder.seek(position_ms) {
            Ok(new_position_ms) => new_position_ms,
            Err(e) => {
                error!(
                    "PlayerTrackLoader::load_local_track error seeking to starting position {position_ms}: {e}"
                );
                return None;
            }
        };

        let file_size = fs::metadata(path).ok()?.len();
        let bytes_per_second = (file_size / duration.as_secs()) as usize;

        let stream_loader_controller = StreamLoaderController::from_local_file(file_size);

        let name = local_file_metadata.name.unwrap_or_default();

        info!("Loaded <{name}> from path <{}>", path.display());

        Some(PlayerLoadedTrackData {
            decoder,
            normalisation_data,
            stream_loader_controller,
            bytes_per_second,
            duration_ms: duration.as_millis() as u32,
            stream_position_ms,
            is_explicit: false,
            selected_audio: None,
            audio_item: AudioItem {
                duration_ms: duration.as_millis() as u32,
                uri: track_uri.to_uri().unwrap_or_default(),
                track_id: track_uri,
                files: Default::default(),
                name,
                // We can't get a CoverImage.URL for the track image, applications will have to parse the file metadata themselves using unique_fields.path
                covers: vec![],
                language: local_file_metadata
                    .language
                    .map(|val| vec![val])
                    .unwrap_or_default(),
                is_explicit: false,
                availability: Ok(()),
                alternatives: None,
                unique_fields: UniqueFields::Local {
                    artists: local_file_metadata.artists,
                    album: local_file_metadata.album,
                    album_artists: local_file_metadata.album_artists,
                    number: local_file_metadata.number,
                    disc_number: local_file_metadata.disc_number,
                    path: path.to_path_buf(),
                },
            },
        })
    }
}

impl Future for PlayerInternal {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // While this is written as a future, it still contains blocking code.
        // It must be run on its own thread.
        let passthrough = self.config.passthrough;

        loop {
            let mut all_futures_completed_or_not_ready = true;

            // Drain ready controls before another potentially blocking decoder
            // read or sink write. In particular, a queued Play followed by Pause
            // must not resume output and then wait on a CDN read before pausing.
            loop {
                match self.commands.poll_recv(cx) {
                    Poll::Ready(None) => return Poll::Ready(()),
                    Poll::Ready(Some(cmd)) => {
                        all_futures_completed_or_not_ready = false;
                        if let Err(e) = self.handle_command(cmd) {
                            error!("Error handling command: {e}");
                        }
                    }
                    Poll::Pending => break,
                }
            }

            // Handle loading of a new track to play
            if let PlayerState::Loading {
                ref mut loader,
                ref track_id,
                start_playback,
                play_request_id,
                seek_to,
            } = self.state
            {
                // The loader may be terminated if we are trying to load the same track
                // as before, and that track failed to open before.
                let track_id = track_id.clone();

                if !loader.as_mut().is_terminated() {
                    match loader.as_mut().poll(cx) {
                        Poll::Ready(Ok(mut loaded_track)) => {
                            // This may be blocking.
                            let landed = match seek_to {
                                Some(position_ms) => loaded_track.decoder.seek(position_ms)
                                    .map(|position_ms| loaded_track.stream_position_ms = position_ms),
                                None => Ok(()),
                            };
                            match landed {
                                Ok(()) => {
                                    self.start_playback(
                                        track_id,
                                        play_request_id,
                                        loaded_track,
                                        start_playback,
                                    );
                                    if let PlayerState::Loading { .. } = self.state {
                                        error!("The state wasn't changed by start_playback()");
                                        exit(1);
                                    }
                                }
                                // The engine already moved the pipeline and the
                                // playhead to the seek's target, so audio from
                                // the load position must not play under it: this
                                // is a failed load, as in the Seek arm.
                                Err(e) => {
                                    error!("Unable to seek the loaded track <{track_id:?}>: {e}");
                                    let _ = self.fail_decoder_transition(track_id, play_request_id, e.into());
                                }
                            }
                        }
                        Poll::Ready(Err(LoadFailure::Unavailable)) => {
                            error!("Skipping to next track, unable to load track <{track_id:?}>");
                            self.send_event(PlayerEvent::Unavailable {
                                track_id,
                                play_request_id,
                            })
                        }
                        Poll::Ready(Err(LoadFailure::Key(failure))) => {
                            warn!("Audio key for <{track_id:?}> {failure}; holding the track");
                            self.send_event(PlayerEvent::AudioKeyUnavailable {
                                track_id,
                                play_request_id,
                                failure,
                            })
                        }
                        Poll::Pending => (),
                    }
                }
            }

            // handle pending preload requests.
            if let PlayerPreload::Loading {
                ref mut loader,
                ref track_id,
            } = self.preload
            {
                let track_id = track_id.clone();
                match loader.as_mut().poll(cx) {
                    Poll::Ready(Ok(loaded_track)) => {
                        self.send_event(PlayerEvent::Preloading {
                            track_id: track_id.clone(),
                        });
                        self.preload = PlayerPreload::Ready {
                            track_id,
                            loaded_track: Box::new(loaded_track),
                        };
                    }
                    // The load of this track, when it comes, asks for the key
                    // again; a refusal now says nothing about the track itself.
                    Poll::Ready(Err(LoadFailure::Key(failure))) => {
                        debug!("Audio key for preload {track_id:?} {failure}");
                        self.preload = PlayerPreload::None;
                    }
                    Poll::Ready(Err(LoadFailure::Unavailable)) => {
                        debug!("Unable to preload {track_id:?}");
                        self.preload = PlayerPreload::None;
                        // Let Spirc know that the track was unavailable.
                        if let PlayerState::Playing {
                            play_request_id, ..
                        }
                        | PlayerState::Paused {
                            play_request_id, ..
                        } = self.state
                        {
                            self.send_event(PlayerEvent::Unavailable {
                                track_id,
                                play_request_id,
                            });
                        }
                    }
                    Poll::Pending => (),
                }
            }

            if self.state.is_playing() {
                self.ensure_sink_running();
            }
            if self.state.is_playing() && self.decoder_current() {
                let buffer = self.sink.take_buffer();

                if let PlayerState::Playing {
                    ref track_id,
                    play_request_id,
                    ref mut decoder,
                    normalisation_factor,
                    ref mut stream_position_ms,
                    ref mut reported_nominal_start_time,
                    ..
                } = self.state
                {
                    let track_id = track_id.clone();
                    match decoder.next_packet_into(buffer) {
                        Ok(result) => {
                            if let Some((ref packet_position, ref packet)) = result {
                                let new_stream_position_ms = packet_position.position_ms;
                                let expected_position_ms = std::mem::replace(
                                    &mut *stream_position_ms,
                                    new_stream_position_ms,
                                );

                                if !passthrough {
                                    match packet.samples() {
                                        Ok(_) => {
                                            let new_stream_position = Duration::from_millis(
                                                new_stream_position_ms as u64,
                                            );

                                            let now = Instant::now();

                                            // Only notify if we're skipped some packets *or* we are behind.
                                            // If we're ahead it's probably due to a buffer of the backend
                                            // and we're actually in time.
                                            let notify_about_position =
                                                match *reported_nominal_start_time {
                                                    None => true,
                                                    Some(reported_nominal_start_time) => {
                                                        let mut notify = false;

                                                        if packet_position.skipped {
                                                            if let Some(ahead) = new_stream_position
                                                                .checked_sub(Duration::from_millis(
                                                                    expected_position_ms as u64,
                                                                ))
                                                            {
                                                                notify |=
                                                                    ahead >= Duration::from_secs(1)
                                                            }
                                                        }

                                                        if let Some(lag) = now
                                                            .checked_duration_since(
                                                                reported_nominal_start_time,
                                                            )
                                                        {
                                                            if let Some(lag) =
                                                                lag.checked_sub(new_stream_position)
                                                            {
                                                                notify |=
                                                                    lag >= Duration::from_secs(1)
                                                            }
                                                        }

                                                        notify
                                                    }
                                                };

                                            if notify_about_position {
                                                *reported_nominal_start_time =
                                                    now.checked_sub(new_stream_position);
                                                self.send_event(PlayerEvent::PositionCorrection {
                                                    play_request_id,
                                                    track_id: track_id.clone(),
                                                    position_ms: new_stream_position_ms,
                                                });
                                            }

                                            if let Some(interval) =
                                                self.config.position_update_interval
                                            {
                                                let last_progress_update_since_ms =
                                                    now.duration_since(self.last_progress_update);

                                                if last_progress_update_since_ms > interval {
                                                    self.last_progress_update = now;
                                                    self.send_event(PlayerEvent::PositionChanged {
                                                        play_request_id,
                                                        track_id,
                                                        position_ms: new_stream_position_ms,
                                                    });
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            error!(
                                                "Skipping to next track, unable to decode samples for track <{track_id:?}>: {e:?}"
                                            );
                                            let decoder_revision = self.decoder_revision;
                                            self.send_event(PlayerEvent::EndOfTrack {
                                                track_id,
                                                play_request_id,
                                                decoder_revision,
                                            })
                                        }
                                    }
                                }
                            }

                            self.handle_packet(result, normalisation_factor);
                        }
                        Err(e) => {
                            error!(
                                "Skipping to next track, unable to get next packet for track <{track_id:?}>: {e:?}"
                            );
                            let decoder_revision = self.decoder_revision;
                            self.send_event(PlayerEvent::EndOfTrack {
                                track_id,
                                play_request_id,
                                decoder_revision,
                            })
                        }
                    }
                } else {
                    error!("PlayerInternal poll: Invalid PlayerState");
                    exit(1);
                };
            }

            if let PlayerState::Playing {
                ref track_id,
                play_request_id,
                duration_ms,
                stream_position_ms,
                ref mut stream_loader_controller,
                ref mut suggested_to_preload_next_track,
                ..
            }
            | PlayerState::Paused {
                ref track_id,
                play_request_id,
                duration_ms,
                stream_position_ms,
                ref mut stream_loader_controller,
                ref mut suggested_to_preload_next_track,
                ..
            } = self.state
            {
                let track_id = track_id.clone();

                if (!*suggested_to_preload_next_track)
                    && ((duration_ms as i64 - stream_position_ms as i64)
                        < PRELOAD_NEXT_TRACK_BEFORE_END_DURATION_MS as i64)
                    && stream_loader_controller.range_to_end_available()
                {
                    *suggested_to_preload_next_track = true;
                    self.send_event(PlayerEvent::TimeToPreloadNextTrack {
                        track_id,
                        play_request_id,
                    });
                }
            }

            if all_futures_completed_or_not_ready && !(self.state.is_playing() && self.decoder_current()) {
                return Poll::Pending;
            }
        }
    }
}

impl PlayerInternal {
    fn decoder_current(&self) -> bool {
        self.decoder_is_current.as_ref().is_none_or(|current| current())
    }

    fn ensure_sink_running(&mut self) {
        if self.sink_status != SinkStatus::Running && self.decoder_current() {
            trace!("== Starting sink ==");
            if let Some(callback) = &mut self.sink_event_callback {
                callback(SinkStatus::Running);
            }
            match self.sink.start() {
                Ok(()) => {
                    self.sink_status = SinkStatus::Running;
                    if !self.decoder_current() {
                        self.ensure_sink_stopped(false);
                    }
                }
                Err(e) => {
                    error!("{e}");
                    self.handle_pause();
                }
            }
        }
    }

    fn ensure_sink_stopped(&mut self, temporarily: bool) {
        match self.sink_status {
            SinkStatus::Running => {
                trace!("== Stopping sink ==");
                match self.sink.stop() {
                    Ok(()) => {
                        self.sink_status = if temporarily {
                            SinkStatus::TemporarilyClosed
                        } else {
                            SinkStatus::Closed
                        };
                        if let Some(callback) = &mut self.sink_event_callback {
                            callback(self.sink_status);
                        }
                    }
                    Err(e) => {
                        error!("{e}");
                        exit(1);
                    }
                }
            }
            SinkStatus::TemporarilyClosed => {
                if !temporarily {
                    self.sink_status = SinkStatus::Closed;
                    if let Some(callback) = &mut self.sink_event_callback {
                        callback(SinkStatus::Closed);
                    }
                }
            }
            SinkStatus::Closed => (),
        }
    }

    fn handle_player_stop(&mut self) {
        self.preload = PlayerPreload::None;
        match self.state {
            PlayerState::Playing {
                ref track_id,
                play_request_id,
                ..
            }
            | PlayerState::Paused {
                ref track_id,
                play_request_id,
                ..
            }
            | PlayerState::EndOfTrack {
                ref track_id,
                play_request_id,
                ..
            }
            | PlayerState::Loading {
                ref track_id,
                play_request_id,
                ..
            } => {
                let track_id = track_id.clone();

                self.ensure_sink_stopped(false);
                self.send_event(PlayerEvent::Stopped {
                    track_id,
                    play_request_id,
                });
                self.state = PlayerState::Stopped;
            }
            PlayerState::Stopped => (),
            PlayerState::Invalid => {
                error!("PlayerInternal::handle_player_stop in invalid state");
                exit(1);
            }
        }
    }

    fn handle_play(&mut self) {
        match self.state {
            PlayerState::Paused {
                ref track_id,
                play_request_id,
                stream_position_ms,
                ..
            } => {
                let track_id = track_id.clone();

                self.state.paused_to_playing();
                self.send_event(PlayerEvent::Playing {
                    track_id,
                    play_request_id,
                    position_ms: stream_position_ms,
                });
                self.ensure_sink_running();
            }
            PlayerState::Loading {
                ref mut start_playback,
                ..
            } => {
                *start_playback = true;
            }
            _ => error!("Player::play called from invalid state: {:?}", self.state),
        }
    }

    fn handle_pause(&mut self) {
        match self.state {
            PlayerState::Paused { .. } => self.ensure_sink_stopped(false),
            PlayerState::Playing {
                ref track_id,
                play_request_id,
                stream_position_ms,
                ..
            } => {
                let track_id = track_id.clone();

                self.state.playing_to_paused();

                self.ensure_sink_stopped(false);
                self.send_event(PlayerEvent::Paused {
                    track_id,
                    play_request_id,
                    position_ms: stream_position_ms,
                });
            }
            PlayerState::Loading {
                ref mut start_playback,
                ..
            } => {
                *start_playback = false;
            }
            _ => error!("Player::pause called from invalid state: {:?}", self.state),
        }
    }

    fn handle_packet(
        &mut self,
        packet: Option<(AudioPacketPosition, AudioPacket)>,
        normalisation_factor: f64,
    ) {
        match packet {
            Some((mut position, mut packet)) => {
                position.revision = self.decoder_revision;
                if !packet.is_empty() {
                    if let AudioPacket::Samples(ref mut data) = packet {
                        // Get the volume for the packet. In the case of hardware volume control
                        // this will always be 1.0 (no change).
                        let volume = self.volume_getter.attenuation_factor();

                        // For the basic normalisation method, a normalisation factor of 1.0
                        // indicates that there is nothing to normalise (all samples should pass
                        // unaltered). For the dynamic method, there may still be peaks that we
                        // want to shave off.
                        //
                        // No matter the case we apply volume attenuation last if there is any.
                        match (self.config.normalisation, self.config.normalisation_method) {
                            (false, _) => {
                                if volume < 1.0 {
                                    let gain = volume as f32;
                                    for sample in data.iter_mut() {
                                        *sample *= gain;
                                    }
                                }
                            }
                            (true, NormalisationMethod::Dynamic) => {
                                // zero-cost shorthands
                                let threshold_db = self.config.normalisation_threshold_dbfs;
                                let knee_db = self.config.normalisation_knee_db;
                                let attack_cf = self.config.normalisation_attack_cf;
                                let release_cf = self.config.normalisation_release_cf;

                                for sample in data.iter_mut() {
                                    // Feedforward limiter in the log domain
                                    // After: Giannoulis, D., Massberg, M., & Reiss, J.D. (2012).
                                    // Digital Dynamic Range Compressor Design—A Tutorial and
                                    // Analysis. Journal of The Audio Engineering Society, 60,
                                    // 399-408.

                                    // This implementation assumes audio is stereo.

                                    // step 0: apply gain stage
                                    let mut sample_f64 = f64::from(*sample) * normalisation_factor;

                                    // step 1-4: half-wave rectification and conversion into dB, and
                                    // gain computer with soft knee and subtractor
                                    let limiter_db = {
                                        // Add slight DC offset. Some samples are silence, which is
                                        // -inf dB and gets the limiter stuck. Adding a small
                                        // positive offset prevents this.
                                        sample_f64 += f64::MIN_POSITIVE;

                                        let bias_db = ratio_to_db(sample_f64.abs()) - threshold_db;
                                        let knee_boundary_db = bias_db * 2.0;
                                        if knee_boundary_db < -knee_db {
                                            0.0
                                        } else if knee_boundary_db.abs() <= knee_db {
                                            let term = knee_boundary_db + knee_db;
                                            term * term * self.normalisation_knee_factor
                                        } else {
                                            bias_db
                                        }
                                    };

                                    // track left/right channel
                                    let channel = self.normalisation_channel;
                                    self.normalisation_channel ^= 1;

                                    // step 5: smooth, decoupled peak detector for each channel
                                    // Use direct references to reduce repeated array indexing
                                    let integrator = &mut self.normalisation_integrators[channel];
                                    let peak = &mut self.normalisation_peaks[channel];

                                    *integrator = f64::max(
                                        limiter_db,
                                        release_cf * *integrator + (1.0 - release_cf) * limiter_db,
                                    );
                                    *peak = attack_cf * *peak + (1.0 - attack_cf) * *integrator;

                                    // steps 6-8: conversion into level and multiplication into gain
                                    // stage. Find maximum peak across both channels to couple the
                                    // gain and maintain stereo imaging.
                                    let max_peak = f64::max(
                                        self.normalisation_peaks[0],
                                        self.normalisation_peaks[1],
                                    );
                                    *sample = (sample_f64 * db_to_ratio(-max_peak) * volume) as f32;
                                }
                            }
                            (true, NormalisationMethod::Basic) => {
                                if normalisation_factor < 1.0 || volume < 1.0 {
                                    let gain = (normalisation_factor * volume) as f32;
                                    for sample in data.iter_mut() {
                                        *sample *= gain;
                                    }
                                }
                            }
                        }
                    }

                    if let Err(e) = self.sink.write(position, packet, &mut self.converter) {
                        error!("{e}");
                        self.handle_pause();
                    }
                }
            }

            None => {
                self.state.playing_to_end_of_track();
                if let PlayerState::EndOfTrack {
                    ref track_id,
                    play_request_id,
                    ..
                } = self.state
                {
                    self.send_event(PlayerEvent::EndOfTrack {
                        track_id: track_id.clone(),
                        play_request_id,
                        decoder_revision: self.decoder_revision,
                    })
                } else {
                    error!("PlayerInternal handle_packet: Invalid PlayerState");
                    exit(1);
                }
            }
        }
    }

    fn start_playback(
        &mut self,
        track_id: SpotifyUri,
        play_request_id: u64,
        loaded_track: PlayerLoadedTrackData,
        start_playback: bool,
    ) {
        let audio_item = Box::new(loaded_track.audio_item.clone());

        self.send_event(PlayerEvent::TrackChanged { audio_item, play_request_id });
        if let Some((file_id, format)) = loaded_track.selected_audio {
            self.selected_audio = Some((loaded_track.audio_item.track_id.clone(), file_id, format));
        }
        if let Some((_, file_id, format)) = self.selected_audio.as_ref()
            .filter(|(uri, _, _)| *uri == loaded_track.audio_item.track_id).cloned()
        {
            self.send_event(PlayerEvent::SelectedAudio {
                play_request_id,
                track_id: track_id.clone(),
                resolved_track_id: loaded_track.audio_item.track_id.clone(),
                file_id,
                format,
            });
        }

        let position_ms = loaded_track.stream_position_ms;

        let mut config = self.config.clone();
        if config.normalisation_type == NormalisationType::Auto {
            if self.auto_normalise_as_album {
                config.normalisation_type = NormalisationType::Album;
            } else {
                config.normalisation_type = NormalisationType::Track;
            }
        };
        let normalisation_factor =
            NormalisationData::get_factor(&config, loaded_track.normalisation_data);

        if start_playback {
            self.ensure_sink_running();
            self.send_event(PlayerEvent::Playing {
                track_id: track_id.clone(),
                play_request_id,
                position_ms,
            });

            self.state = PlayerState::Playing {
                track_id,
                play_request_id,
                decoder: loaded_track.decoder,
                audio_item: loaded_track.audio_item,
                normalisation_data: loaded_track.normalisation_data,
                normalisation_factor,
                stream_loader_controller: loaded_track.stream_loader_controller,
                duration_ms: loaded_track.duration_ms,
                bytes_per_second: loaded_track.bytes_per_second,
                stream_position_ms: loaded_track.stream_position_ms,
                reported_nominal_start_time: Instant::now()
                    .checked_sub(Duration::from_millis(position_ms as u64)),
                suggested_to_preload_next_track: false,
                is_explicit: loaded_track.is_explicit,
            };
        } else {
            self.ensure_sink_stopped(false);

            self.state = PlayerState::Paused {
                track_id: track_id.clone(),
                play_request_id,
                decoder: loaded_track.decoder,
                audio_item: loaded_track.audio_item,
                normalisation_data: loaded_track.normalisation_data,
                normalisation_factor,
                stream_loader_controller: loaded_track.stream_loader_controller,
                duration_ms: loaded_track.duration_ms,
                bytes_per_second: loaded_track.bytes_per_second,
                stream_position_ms: loaded_track.stream_position_ms,
                suggested_to_preload_next_track: false,
                is_explicit: loaded_track.is_explicit,
            };

            self.send_event(PlayerEvent::Paused {
                track_id,
                play_request_id,
                position_ms,
            });
        }
    }

    fn take_ended_track_at(&mut self, position_ms: u32) -> Result<(SpotifyUri, PlayerLoadedTrackData), Error> {
        let PlayerState::EndOfTrack { track_id, mut loaded_track, .. } =
            mem::replace(&mut self.state, PlayerState::Invalid)
        else {
            unreachable!("only a retained EOF track can be restarted");
        };
        // The last reported packet start is not the decoder's current cursor.
        loaded_track.stream_position_ms = loaded_track.decoder.seek(position_ms)?;
        Ok((track_id, loaded_track))
    }

    fn handle_command_load(
        &mut self,
        track_id: SpotifyUri,
        play_request_id: u64,
        play: bool,
        position_ms: u32,
    ) -> PlayerResult {

        self.send_event(PlayerEvent::PlayRequestIdChanged { play_request_id });

        if !self.config.gapless {
            self.ensure_sink_stopped(play);
        }

        if matches!(self.state, PlayerState::Invalid) {
            return Err(Error::internal(format!(
                "Player::handle_command_load called from invalid state: {:?}",
                self.state
            )));
        }

        // Now we check at different positions whether we already have a pre-loaded version
        // of this track somewhere. If so, use it and return.

        // Check if there's a matching loaded track in the EndOfTrack player state.
        // This is the case if we're repeating the same track again.
        if let PlayerState::EndOfTrack {
            track_id: previous_track_id,
            ..
        } = &self.state
        {
            if *previous_track_id == track_id {
                let (track_id, loaded_track) = self.take_ended_track_at(position_ms)?;
                self.preload = PlayerPreload::None;
                self.start_playback(track_id, play_request_id, loaded_track, play);
                return Ok(());
            }
        }

        // Check if we are already playing the track. If so, just do a seek and update our info.
        if let PlayerState::Playing {
            track_id: ref current_track_id,
            ref mut stream_position_ms,
            ref mut decoder,
            ..
        }
        | PlayerState::Paused {
            track_id: ref current_track_id,
            ref mut stream_position_ms,
            ref mut decoder,
            ..
        } = self.state
        {
            if *current_track_id == track_id {
                // The reported position is the start of the last decoded
                // packet, not necessarily the next unread frame.
                *stream_position_ms = decoder.seek(position_ms)?;

                // Move the info from the current state into a PlayerLoadedTrackData so we can use
                // the usual code path to start playback.
                let old_state = mem::replace(&mut self.state, PlayerState::Invalid);

                if let PlayerState::Playing {
                    stream_position_ms,
                    decoder,
                    audio_item,
                    stream_loader_controller,
                    bytes_per_second,
                    duration_ms,
                    normalisation_data,
                    is_explicit,
                    ..
                }
                | PlayerState::Paused {
                    stream_position_ms,
                    decoder,
                    audio_item,
                    stream_loader_controller,
                    bytes_per_second,
                    duration_ms,
                    normalisation_data,
                    is_explicit,
                    ..
                } = old_state
                {
                    let loaded_track = PlayerLoadedTrackData {
                        decoder,
                        normalisation_data,
                        stream_loader_controller,
                        audio_item,
                        bytes_per_second,
                        duration_ms,
                        stream_position_ms,
                        is_explicit,
                        selected_audio: None,
                    };

                    self.preload = PlayerPreload::None;
                    self.start_playback(track_id, play_request_id, loaded_track, play);

                    if let PlayerState::Invalid = self.state {
                        return Err(Error::internal(format!(
                            "PlayerInternal::handle_command_load already playing this track: start_playback() did not transition to valid player state: {:?}",
                            self.state
                        )));
                    }

                    return Ok(());
                } else {
                    return Err(Error::internal(format!(
                        "PlayerInternal::handle_command_load already playing this track: invalid state: {:?}",
                        self.state
                    )));
                }
            }
        }

        // Check if the requested track has been preloaded already. If so use the preloaded data.
        if let PlayerPreload::Ready {
            track_id: loaded_track_id,
            ..
        } = &self.preload
        {
            if track_id == *loaded_track_id {
                let preload = std::mem::replace(&mut self.preload, PlayerPreload::None);
                if let PlayerPreload::Ready {
                    track_id,
                    mut loaded_track,
                } = preload
                {
                    if position_ms != loaded_track.stream_position_ms {
                        // This may be blocking
                        loaded_track.stream_position_ms = loaded_track.decoder.seek(position_ms)?;
                    }
                    self.start_playback(track_id, play_request_id, *loaded_track, play);
                    return Ok(());
                } else {
                    return Err(Error::internal(format!(
                        "PlayerInternal::handle_command_loading preloaded track: invalid state: {:?}",
                        self.state
                    )));
                }
            }
        }

        self.send_event(PlayerEvent::Loading {
            track_id: track_id.clone(),
            play_request_id,
            position_ms,
        });

        // Try to extract a pending loader from the preloading mechanism
        let loader = if let PlayerPreload::Loading {
            track_id: loaded_track_id,
            ..
        } = &self.preload
        {
            if (track_id == *loaded_track_id) && (position_ms == 0) {
                let mut preload = PlayerPreload::None;
                std::mem::swap(&mut preload, &mut self.preload);
                if let PlayerPreload::Loading { loader, .. } = preload {
                    Some(loader)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        self.preload = PlayerPreload::None;

        // If we don't have a loader yet, create one from scratch.
        let loader =
            loader.unwrap_or_else(|| Box::pin(self.load_track(track_id.clone(), position_ms, self.cache_epoch)));

        // Set ourselves to a loading state.
        self.state = PlayerState::Loading {
            track_id,
            play_request_id,
            start_playback: play,
            loader,
            seek_to: None,
        };

        Ok(())
    }

    fn handle_command_preload(&mut self, track_id: SpotifyUri, cache_epoch: u64) {
        debug!("Preloading track");
        let mut preload_track = true;
        // check whether the track is already loaded somewhere or being loaded.
        if let PlayerPreload::Loading {
            track_id: currently_loading,
            ..
        }
        | PlayerPreload::Ready {
            track_id: currently_loading,
            ..
        } = &self.preload
        {
            if *currently_loading == track_id {
                // we're already preloading the requested track.
                preload_track = false;
            } else {
                // we're preloading something else - cancel it.
                self.preload = PlayerPreload::None;
            }
        }

        if let PlayerState::Playing {
            track_id: current_track_id,
            ..
        }
        | PlayerState::Paused {
            track_id: current_track_id,
            ..
        }
        | PlayerState::EndOfTrack {
            track_id: current_track_id,
            ..
        } = &self.state
        {
            if *current_track_id == track_id {
                // we already have the requested track loaded.
                preload_track = false;
            }
        }

        // schedule the preload of the current track if desired.
        if preload_track {
            let loader = self.load_track(track_id.clone(), 0, cache_epoch);
            self.preload = PlayerPreload::Loading {
                track_id,
                loader: Box::pin(loader),
            }
        }
    }

    fn handle_command_seek(&mut self, position_ms: u32) -> PlayerResult {
        // When we are still loading, the user may immediately ask to seek to
        // another position yet the decoder won't be ready for that. The load
        // keeps running and lands at the requested position: starting it over
        // would pay for the metadata, the file and the audio key again. Only
        // a load that already failed is started over, at the new position.
        if let PlayerState::Loading {
            ref track_id,
            play_request_id,
            start_playback,
            ref loader,
            ref mut seek_to,
        } = self.state
        {
            if !loader.is_terminated() {
                *seek_to = Some(position_ms);
                return Ok(());
            }
            return self.handle_command_load(
                track_id.clone(),
                play_request_id,
                start_playback,
                position_ms,
            );
        }

        if let Some(decoder) = self.state.decoder() {
            match decoder.seek(position_ms) {
                Ok(new_position_ms) => {
                    if let PlayerState::Playing {
                        ref mut stream_position_ms,
                        ref track_id,
                        play_request_id,
                        ..
                    }
                    | PlayerState::Paused {
                        ref mut stream_position_ms,
                        ref track_id,
                        play_request_id,
                        ..
                    } = self.state
                    {
                        *stream_position_ms = new_position_ms;

                        self.send_event(PlayerEvent::Seeked {
                            play_request_id,
                            track_id: track_id.clone(),
                            position_ms: new_position_ms,
                        });
                    }
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            return Err(Error::failed_precondition(format!("cannot seek player state {:?}", self.state)));
        }

        // ensure we have a bit of a buffer of downloaded data
        self.preload_data_before_playback()?;

        if let PlayerState::Playing {
            ref mut reported_nominal_start_time,
            ..
        } = self.state
        {
            *reported_nominal_start_time =
                Instant::now().checked_sub(Duration::from_millis(position_ms as u64));
        }

        Ok(())
    }

    /// Commits without stopping the sink. A load while playing keeps the
    /// device running, so what it still holds plays out at once; stopped and
    /// restarted, that remnant of the old track would sound after the load.
    fn commit_transition(&mut self, transition: DecoderTransition, keep_output_running: bool) -> bool {
        if !(transition.commit)() {
            if !keep_output_running {
                self.handle_pause();
            }
            return false;
        }
        self.decoder_revision = transition.revision;
        self.decoder_is_current = Some(transition.is_current);
        true
    }

    fn fail_decoder_transition(&mut self, track_id: SpotifyUri, play_request_id: u64, error: Error) -> PlayerResult {
        self.send_event(PlayerEvent::Unavailable { track_id, play_request_id });
        self.preload = PlayerPreload::None;
        self.ensure_sink_stopped(false);
        self.state = PlayerState::Stopped;
        Err(error)
    }

    fn handle_command(&mut self, cmd: PlayerCommand) -> PlayerResult {
        debug!("command={cmd:?}");
        match cmd {
            PlayerCommand::Load {
                track_id,
                play,
                position_ms,
                transition,
                play_request_id,
                cache_epoch,
            } => {
                if self.commit_transition(transition, false) {
                    self.cache_epoch = cache_epoch;
                    if let Err(error) = self.handle_command_load(track_id.clone(), play_request_id, play, position_ms) {
                        self.fail_decoder_transition(track_id, play_request_id, error)?;
                    }
                }
            }

            PlayerCommand::Preload { track_id, cache_epoch } => self.handle_command_preload(track_id, cache_epoch),

            PlayerCommand::Seek { position_ms, play, keep_output_running, transition } => {
                let continuous = play && keep_output_running;
                if self.commit_transition(transition, continuous) {
                    if keep_output_running {
                        if let PlayerState::EndOfTrack { track_id, play_request_id, .. } = &self.state {
                            // An incumbent read can reach EOF after the seek supersedes its event.
                            let (uri, request) = (track_id.clone(), *play_request_id);
                            match self.take_ended_track_at(position_ms) {
                                Ok((track, loaded)) => self.start_playback(track, request, loaded, play),
                                Err(error) => self.fail_decoder_transition(uri, request, error)?,
                            }
                            return Ok(());
                        }
                    }
                    if continuous && self.state.is_playing() {
                        // Pause decoder work, but keep the emptied output ring
                        // running so old device PCM cannot freeze across a slow seek.
                        self.state.playing_to_paused();
                    } else {
                        self.handle_pause();
                    }
                    // Failure must not resume old PCM under the target revision.
                    if let Err(error) = self.handle_command_seek(position_ms) {
                        let (track_id, play_request_id) = match &self.state {
                            PlayerState::Paused { track_id, play_request_id, .. }
                            | PlayerState::Loading { track_id, play_request_id, .. } => (track_id.clone(), *play_request_id),
                            _ => return Err(error),
                        };
                        self.fail_decoder_transition(track_id, play_request_id, error)?;
                    }
                    if play {
                        self.handle_play();
                    }
                }
            }

            PlayerCommand::Play(transition) => {
                if transition.is_none_or(|transition| self.commit_transition(transition, false)) {
                    self.handle_play();
                }
            }

            PlayerCommand::Pause => self.handle_pause(),

            PlayerCommand::Stop => self.handle_player_stop(),
            PlayerCommand::StopAndWait(sender) => {
                self.handle_player_stop();
                let _ = sender.send(());
            }

            PlayerCommand::SetSession(session) => self.session = session,

            PlayerCommand::AddEventSender(sender) => self.event_senders.push(sender),

            PlayerCommand::SetSinkEventCallback(callback) => self.sink_event_callback = callback,

            PlayerCommand::EmitVolumeChangedEvent(volume) => {
                self.send_event(PlayerEvent::VolumeChanged { volume })
            }

            PlayerCommand::EmitRepeatChangedEvent { context, track } => {
                self.send_event(PlayerEvent::RepeatChanged { context, track })
            }

            PlayerCommand::EmitShuffleChangedEvent(shuffle) => {
                self.send_event(PlayerEvent::ShuffleChanged { shuffle })
            }

            PlayerCommand::EmitAutoPlayChangedEvent(auto_play) => {
                self.send_event(PlayerEvent::AutoPlayChanged { auto_play })
            }

            PlayerCommand::EmitSessionClientChangedEvent {
                client_id,
                client_name,
                client_brand_name,
                client_model_name,
            } => self.send_event(PlayerEvent::SessionClientChanged {
                client_id,
                client_name,
                client_brand_name,
                client_model_name,
            }),

            PlayerCommand::EmitSessionConnectedEvent {
                connection_id,
                user_name,
            } => self.send_event(PlayerEvent::SessionConnected {
                connection_id,
                user_name,
            }),

            PlayerCommand::EmitSessionDisconnectedEvent {
                connection_id,
                user_name,
            } => self.send_event(PlayerEvent::SessionDisconnected {
                connection_id,
                user_name,
            }),

            PlayerCommand::SetAutoNormaliseAsAlbum(setting) => {
                self.auto_normalise_as_album = setting
            }

            PlayerCommand::EmitFilterExplicitContentChangedEvent(filter) => {
                self.send_event(PlayerEvent::FilterExplicitContentChanged { filter });

                if filter {
                    if let PlayerState::Playing {
                        ref track_id,
                        play_request_id,
                        is_explicit,
                        ..
                    }
                    | PlayerState::Paused {
                        ref track_id,
                        play_request_id,
                        is_explicit,
                        ..
                    } = self.state
                    {
                        let track_id = track_id.clone();

                        if is_explicit {
                            warn!(
                                "Currently loaded track is explicit, which client setting forbids -- skipping to next track."
                            );
                            self.send_event(PlayerEvent::EndOfTrack {
                                track_id,
                                play_request_id,
                                decoder_revision: self.decoder_revision,
                            })
                        }
                    }
                }
            }
        };

        Ok(())
    }

    fn send_event(&mut self, event: PlayerEvent) {
        // A blocking read/seek/load can complete after its decoder revision
        // was superseded. Its events have the same ownership as its PCM.
        let decoder_event = event.get_play_request_id().is_some()
            || matches!(&event, PlayerEvent::PlayRequestIdChanged { .. }
                | PlayerEvent::PositionChanged { .. } | PlayerEvent::TrackChanged { .. }
                | PlayerEvent::Preloading { .. });
        if decoder_event && !self.decoder_current() {
            return;
        }
        self.event_senders
            .retain(|sender| sender.send(event.clone()).is_ok());
    }

    fn load_track(
        &mut self,
        spotify_uri: SpotifyUri,
        position_ms: u32,
        cache_epoch: u64,
    ) -> impl FusedFuture<Output = LoadResult> + Send + 'static {
        // This method creates a future that returns the loaded stream and associated info.
        // Ideally all work should be done using asynchronous code. However, seek() on the
        // audio stream is implemented in a blocking fashion. Thus, we can't turn it into future
        // easily. Instead we spawn a thread to do the work and return a one-shot channel as the
        // future to work with.
        //
        // Dropping that future is how a newer load or preload replaces this
        // one, and the thread watches for it: a load nobody is waiting for
        // stops before it asks Spotify for anything more.

        let loader = PlayerTrackLoader {
            session: self.session.clone(),
            config: self.config.clone(),
            local_file_lookup: self.local_file_lookup.clone(),
            cache_epoch,
        };

        let (result_tx, result_rx) = oneshot::channel();

        let load_handles_clone = self.load_handles.clone();
        let handle = tokio::runtime::Handle::current();

        let load_handle = thread::spawn(move || {
            let result = handle.block_on(loader.load_track(spotify_uri, position_ms, &|| result_tx.is_closed()));
            if let Some(result) = result {
                let _ = result_tx.send(result);
            }

            let mut load_handles = load_handles_clone.lock().expect(LOAD_HANDLES_POISON_MSG);
            load_handles.remove(&thread::current().id());
        });

        let mut load_handles = self.load_handles.lock().expect(LOAD_HANDLES_POISON_MSG);
        load_handles.insert(load_handle.thread().id(), load_handle);

        // A sender dropped without a result means the thread died with it.
        result_rx.map(|result| result.unwrap_or(Err(LoadFailure::Unavailable)))
    }

    fn preload_data_before_playback(&mut self) -> PlayerResult {
        if let PlayerState::Playing {
            bytes_per_second,
            ref mut stream_loader_controller,
            ..
        } = self.state
        {
            let read_ahead_during_playback = AudioFetchParams::get().read_ahead_during_playback;
            // Request our read ahead range
            let request_data_length =
                (read_ahead_during_playback.as_secs_f32() * bytes_per_second as f32) as usize;

            // Request the part we want to wait for blocking. This effectively means we wait for the previous request to partially complete.
            let wait_for_data_length =
                (read_ahead_during_playback.as_secs_f32() * bytes_per_second as f32) as usize;

            stream_loader_controller.fetch_next_and_wait(request_data_length, wait_for_data_length)
        } else {
            Ok(())
        }
    }
}

impl Drop for PlayerInternal {
    fn drop(&mut self) {
        debug!("drop PlayerInternal[{}]", self.player_id);

        let handles: Vec<thread::JoinHandle<()>> = {
            // waiting for the thread while holding the mutex would result in a deadlock
            let mut load_handles = self.load_handles.lock().expect(LOAD_HANDLES_POISON_MSG);

            load_handles
                .drain()
                .map(|(_thread_id, handle)| handle)
                .collect()
        };

        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl fmt::Debug for PlayerCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlayerCommand::Load {
                track_id,
                play,
                position_ms,
                ..
            } => f
                .debug_tuple("Load")
                .field(&track_id)
                .field(&play)
                .field(&position_ms)
                .finish(),
            PlayerCommand::Preload { track_id, .. } => {
                f.debug_tuple("Preload").field(&track_id).finish()
            }
            PlayerCommand::Play(_) => f.debug_tuple("Play").finish(),
            PlayerCommand::Pause => f.debug_tuple("Pause").finish(),
            PlayerCommand::Stop => f.debug_tuple("Stop").finish(),
            PlayerCommand::StopAndWait(_) => f.debug_tuple("StopAndWait").finish(),
            PlayerCommand::Seek { position_ms, .. } => f.debug_tuple("Seek").field(position_ms).finish(),
            PlayerCommand::SetSession(_) => f.debug_tuple("SetSession").finish(),
            PlayerCommand::AddEventSender(_) => f.debug_tuple("AddEventSender").finish(),
            PlayerCommand::SetSinkEventCallback(_) => {
                f.debug_tuple("SetSinkEventCallback").finish()
            }
            PlayerCommand::EmitVolumeChangedEvent(volume) => f
                .debug_tuple("EmitVolumeChangedEvent")
                .field(&volume)
                .finish(),
            PlayerCommand::SetAutoNormaliseAsAlbum(setting) => f
                .debug_tuple("SetAutoNormaliseAsAlbum")
                .field(&setting)
                .finish(),
            PlayerCommand::EmitFilterExplicitContentChangedEvent(filter) => f
                .debug_tuple("EmitFilterExplicitContentChangedEvent")
                .field(&filter)
                .finish(),
            PlayerCommand::EmitSessionConnectedEvent {
                connection_id,
                user_name,
            } => f
                .debug_tuple("EmitSessionConnectedEvent")
                .field(&connection_id)
                .field(&user_name)
                .finish(),
            PlayerCommand::EmitSessionDisconnectedEvent {
                connection_id,
                user_name,
            } => f
                .debug_tuple("EmitSessionDisconnectedEvent")
                .field(&connection_id)
                .field(&user_name)
                .finish(),
            PlayerCommand::EmitSessionClientChangedEvent {
                client_id,
                client_name,
                client_brand_name,
                client_model_name,
            } => f
                .debug_tuple("EmitSessionClientChangedEvent")
                .field(&client_id)
                .field(&client_name)
                .field(&client_brand_name)
                .field(&client_model_name)
                .finish(),
            PlayerCommand::EmitShuffleChangedEvent(shuffle) => f
                .debug_tuple("EmitShuffleChangedEvent")
                .field(&shuffle)
                .finish(),
            PlayerCommand::EmitRepeatChangedEvent { context, track } => f
                .debug_tuple("EmitRepeatChangedEvent")
                .field(&context)
                .field(&track)
                .finish(),
            PlayerCommand::EmitAutoPlayChangedEvent(auto_play) => f
                .debug_tuple("EmitAutoPlayChangedEvent")
                .field(&auto_play)
                .finish(),
        }
    }
}

impl fmt::Debug for PlayerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use PlayerState::*;
        match self {
            Stopped => f.debug_struct("Stopped").finish(),
            Loading {
                track_id,
                play_request_id,
                ..
            } => f
                .debug_struct("Loading")
                .field("track_id", &track_id)
                .field("play_request_id", &play_request_id)
                .finish(),
            Paused {
                track_id,
                play_request_id,
                ..
            } => f
                .debug_struct("Paused")
                .field("track_id", &track_id)
                .field("play_request_id", &play_request_id)
                .finish(),
            Playing {
                track_id,
                play_request_id,
                ..
            } => f
                .debug_struct("Playing")
                .field("track_id", &track_id)
                .field("play_request_id", &play_request_id)
                .finish(),
            EndOfTrack {
                track_id,
                play_request_id,
                ..
            } => f
                .debug_struct("EndOfTrack")
                .field("track_id", &track_id)
                .field("play_request_id", &play_request_id)
                .finish(),
            Invalid => f.debug_struct("Invalid").finish(),
        }
    }
}

struct Subfile<T: Read + Seek> {
    stream: T,
    offset: u64,
    length: u64,
}

impl<T: Read + Seek> Subfile<T> {
    pub fn new(mut stream: T, offset: u64, length: u64) -> Result<Subfile<T>, io::Error> {
        let target = SeekFrom::Start(offset);
        stream.seek(target)?;

        Ok(Subfile {
            stream,
            offset,
            length,
        })
    }
}

impl<T: Read + Seek> Read for Subfile<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl<T: Read + Seek> Seek for Subfile<T> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let pos = match pos {
            SeekFrom::Start(offset) => SeekFrom::Start(offset + self.offset),
            SeekFrom::End(offset) => {
                if (self.length as i64 - offset) < self.offset as i64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "newpos would be < self.offset",
                    ));
                }
                pos
            }
            _ => pos,
        };

        let newpos = self.stream.seek(pos)?;
        Ok(newpos - self.offset)
    }
}

impl<R> MediaSource for Subfile<R>
where
    R: Read + Seek + Send + Sync,
{
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_backend::SinkResult;
    use crate::decoder::{DecoderError, DecoderResult};
    use crate::mixer::NoOpVolume;
    use crate::SAMPLE_RATE;

    struct ControlledDecoder {
        reads: Arc<AtomicUsize>,
        commands: mpsc::UnboundedSender<PlayerCommand>,
    }

    impl AudioDecoder for ControlledDecoder {
        fn seek(&mut self, _: u32) -> Result<u32, DecoderError> {
            panic!("ordinary resume must not seek the retained decoder");
        }

        fn next_packet(&mut self) -> DecoderResult<Option<(AudioPacketPosition, AudioPacket)>> {
            let packet = self.reads.fetch_add(1, Ordering::SeqCst);
            // Stop after one packet so polling is deterministic and needs no
            // hardware, download or timing-dependent background thread.
            self.commands.send(PlayerCommand::Pause).unwrap();
            Ok(Some((AudioPacketPosition {
                position_ms: 1_000 + packet as u32 * 10,
                source_frame: 44_100 + packet as u64 * 441,
                revision: 0,
                skipped: false,
            }, AudioPacket::Samples(vec![0.25; 882]))))
        }
    }

    #[derive(Default)]
    struct OutputProbe {
        running: bool,
        starts: usize,
        stops: usize,
        frames: Vec<u64>,
    }

    struct ProbeSink(Arc<Mutex<OutputProbe>>);

    impl Sink for ProbeSink {
        fn start(&mut self) -> SinkResult<()> {
            let mut output = self.0.lock().unwrap();
            output.running = true;
            output.starts += 1;
            Ok(())
        }

        fn stop(&mut self) -> SinkResult<()> {
            let mut output = self.0.lock().unwrap();
            output.running = false;
            output.stops += 1;
            Ok(())
        }

        fn write(&mut self, position: AudioPacketPosition, _: AudioPacket, _: &mut Converter) -> SinkResult<()> {
            let mut output = self.0.lock().unwrap();
            assert!(output.running);
            output.frames.push(position.source_frame);
            Ok(())
        }
    }

    fn test_track() -> SpotifyUri {
        SpotifyUri::from_uri("spotify:track:0000000000000000000001").unwrap()
    }

    fn test_audio_item() -> AudioItem {
        let track_id = test_track();
        AudioItem {
            duration_ms: 60_000,
            uri: track_id.to_uri().unwrap(),
            track_id,
            files: Default::default(),
            name: "Control test".to_owned(),
            covers: vec![],
            language: vec![],
            is_explicit: false,
            availability: Ok(()),
            alternatives: None,
            unique_fields: UniqueFields::Local {
                artists: None,
                album: None,
                album_artists: None,
                number: None,
                disc_number: None,
                path: Default::default(),
            },
        }
    }

    fn test_player(
        state: PlayerState,
        commands: mpsc::UnboundedReceiver<PlayerCommand>,
        output: &Arc<Mutex<OutputProbe>>,
    ) -> PlayerInternal {
        let config = PlayerConfig::default();
        PlayerInternal {
            session: Session::new(Default::default(), None),
            converter: Converter::new(config.ditherer),
            config,
            commands,
            load_handles: Arc::new(Mutex::new(HashMap::new())),
            state,
            preload: PlayerPreload::None,
            sink: Box::new(ProbeSink(Arc::clone(output))),
            sink_status: SinkStatus::Closed,
            decoder_revision: 1,
            decoder_is_current: None,
            selected_audio: None,
            sink_event_callback: None,
            volume_getter: Box::new(NoOpVolume),
            event_senders: vec![],
            normalisation_integrators: [0.0; 2],
            normalisation_peaks: [0.0; 2],
            normalisation_channel: 0,
            normalisation_knee_factor: 1.0,
            auto_normalise_as_album: false,
            player_id: 0,
            cache_epoch: 0,
            last_progress_update: Instant::now(),
            local_file_lookup: Arc::new(create_local_file_lookup(&[])),
        }
    }

    #[test]
    fn queued_pause_stops_output_before_another_read_and_resume_retains_the_decoder() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        let (commands, receiver) = mpsc::unbounded_channel();
        let reads = Arc::new(AtomicUsize::new(0));
        let output = Arc::new(Mutex::new(OutputProbe::default()));
        let mut player = test_player(PlayerState::Paused {
            track_id: test_track(),
            play_request_id: 1,
            decoder: Box::new(ControlledDecoder { reads: Arc::clone(&reads), commands: commands.clone() }),
            audio_item: test_audio_item(),
            normalisation_data: NormalisationData::default(),
            normalisation_factor: 1.0,
            stream_loader_controller: StreamLoaderController::from_local_file(1),
            bytes_per_second: 1,
            duration_ms: 60_000,
            stream_position_ms: 1_000,
            suggested_to_preload_next_track: false,
            is_explicit: false,
        }, receiver, &output);
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());

        for _ in 0..3 {
            commands.send(PlayerCommand::Play(None)).unwrap();
            commands.send(PlayerCommand::Pause).unwrap();
        }
        assert!(Pin::new(&mut player).poll(&mut context).is_pending());
        assert_eq!(reads.load(Ordering::SeqCst), 0,
            "queued pause must stop output without entering a read that could block on the CDN");
        {
            let output = output.lock().unwrap();
            assert!(!output.running);
            assert_eq!((output.starts, output.stops), (3, 3));
            assert!(output.frames.is_empty(), "no extra PCM may slip between queued controls");
        }
        assert!(matches!(player.state, PlayerState::Paused { stream_position_ms: 1_000, .. }));

        for _ in 0..2 {
            commands.send(PlayerCommand::Play(None)).unwrap();
            assert!(Pin::new(&mut player).poll(&mut context).is_pending());
        }
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        let output = output.lock().unwrap();
        assert!(!output.running);
        assert_eq!(output.frames, [44_100, 44_541],
            "later resume continues the same decoder without losing or replaying a packet");
    }

    /// Records every seek, and lands it unless told it cannot.
    struct SeekProbe {
        seeks: Arc<Mutex<Vec<u32>>>,
        lands: bool,
    }

    impl AudioDecoder for SeekProbe {
        fn seek(&mut self, position_ms: u32) -> Result<u32, DecoderError> {
            self.seeks.lock().unwrap().push(position_ms);
            if self.lands {
                Ok(position_ms)
            } else {
                Err(DecoderError::SymphoniaDecoder("seek past the downloaded audio".to_owned()))
            }
        }

        fn next_packet(&mut self) -> DecoderResult<Option<(AudioPacketPosition, AudioPacket)>> {
            Ok(None)
        }
    }

    struct SeekDuringLoad {
        player: PlayerInternal,
        loaded: oneshot::Sender<LoadResult>,
        events: mpsc::UnboundedReceiver<PlayerEvent>,
        // The player ends once its command channel closes.
        _commands: mpsc::UnboundedSender<PlayerCommand>,
    }

    /// A player still loading the test track, with a seek to 42 s sent to it
    /// while it loads, and the sender that finishes the load.
    fn seek_during_load(play: bool, output: &Arc<Mutex<OutputProbe>>) -> SeekDuringLoad {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (loaded, loading) = oneshot::channel::<LoadResult>();
        let mut player = test_player(PlayerState::Loading {
            track_id: test_track(),
            play_request_id: 1,
            start_playback: play,
            loader: Box::pin(loading.map(|result| result.unwrap_or(Err(LoadFailure::Unavailable)))),
            seek_to: None,
        }, receiver, output);
        let (events, heard) = mpsc::unbounded_channel();
        player.event_senders.push(events);
        commands.send(PlayerCommand::Seek {
            position_ms: 42_000,
            play,
            keep_output_running: false,
            transition: DecoderTransition { revision: 2, commit: Box::new(|| true), is_current: Box::new(|| true) },
        }).unwrap();
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(Pin::new(&mut player).poll(&mut context).is_pending());
        SeekDuringLoad { player, loaded, events: heard, _commands: commands }
    }

    fn loaded_track(decoder: impl AudioDecoder + Send + 'static) -> LoadResult {
        Ok(PlayerLoadedTrackData {
            decoder: Box::new(decoder),
            normalisation_data: NormalisationData::default(),
            stream_loader_controller: StreamLoaderController::from_local_file(1),
            audio_item: test_audio_item(),
            bytes_per_second: 1,
            duration_ms: 60_000,
            stream_position_ms: 0,
            is_explicit: false,
            selected_audio: None,
        })
    }

    #[test]
    fn reloading_the_same_track_does_not_skip_the_first_packet() {
        struct AdvancedDecoder(u64, mpsc::UnboundedSender<PlayerCommand>);
        impl AudioDecoder for AdvancedDecoder {
            fn seek(&mut self, position_ms: u32) -> Result<u32, DecoderError> {
                self.0 = u64::from(position_ms) * u64::from(SAMPLE_RATE) / 1_000;
                Ok(position_ms)
            }

            fn next_packet(&mut self) -> DecoderResult<Option<(AudioPacketPosition, AudioPacket)>> {
                self.1.send(PlayerCommand::Pause).unwrap();
                Ok(Some((AudioPacketPosition {
                    position_ms: (self.0 * 1_000 / u64::from(SAMPLE_RATE)) as u32,
                    source_frame: self.0, revision: 0, skipped: false,
                }, AudioPacket::Samples(vec![0.25; 882]))))
            }
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        for ended in [false, true] {
            let (commands, receiver) = mpsc::unbounded_channel();
            let output = Arc::new(Mutex::new(OutputProbe::default()));
            let mut player = test_player(PlayerState::Stopped, receiver, &output);
            // Packet zero has already been decoded, but its start is still the reported position.
            let loaded_track = loaded_track(AdvancedDecoder(441, commands)).unwrap();
            if ended {
                player.state = PlayerState::EndOfTrack {
                    track_id: test_track(), play_request_id: 1, loaded_track,
                };
            } else {
                player.start_playback(test_track(), 1, loaded_track, false);
            }
            player.handle_command_load(test_track(), 2, true, 0).unwrap();
            let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
            assert!(Pin::new(&mut player).poll(&mut context).is_pending());
            assert_eq!(output.lock().unwrap().frames, [0]);
        }
    }

    #[test]
    fn renderer_seek_drains_the_device_tail_during_a_decode_gap_instead_of_replaying_it() {
        struct SeekGap {
            output: Arc<Mutex<OutputProbe>>,
            device_tail: Arc<Mutex<Option<u32>>>,
        }

        impl AudioDecoder for SeekGap {
            fn seek(&mut self, position_ms: u32) -> Result<u32, DecoderError> {
                // A device callback during the decoder's seek drains old PCM
                // only while the native stream is running.
                if self.output.lock().unwrap().running {
                    self.device_tail.lock().unwrap().take();
                }
                Ok(position_ms)
            }

            fn next_packet(&mut self) -> DecoderResult<Option<(AudioPacketPosition, AudioPacket)>> {
                Ok(None)
            }
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        for (keep_output_running, play, ended) in [(true, true, false), (true, true, true), (true, false, false), (false, true, false)] {
            let (_commands, receiver) = mpsc::unbounded_channel();
            let output = Arc::new(Mutex::new(OutputProbe::default()));
            let device_tail = Arc::new(Mutex::new(Some(1_000)));
            let mut player = test_player(PlayerState::Stopped, receiver, &output);
            let loaded = loaded_track(SeekGap {
                output: Arc::clone(&output),
                device_tail: Arc::clone(&device_tail),
            }).unwrap();
            player.start_playback(test_track(), 1, loaded, true);
            let (events, mut heard) = mpsc::unbounded_channel();
            player.event_senders.push(events);
            if ended {
                player.decoder_is_current = Some(Box::new(|| false));
                player.handle_packet(None, 1.0);
                assert!(heard.try_recv().is_err(), "superseded EOF is not delivered");
            }
            if keep_output_running && play && !ended {
                player.handle_command(PlayerCommand::Seek {
                    position_ms: 30_000, play, keep_output_running,
                    transition: DecoderTransition { revision: 2, commit: Box::new(|| false), is_current: Box::new(|| false) },
                }).unwrap();
            }

            player.handle_command(PlayerCommand::Seek {
                position_ms: 42_000, play, keep_output_running,
                transition: DecoderTransition { revision: 2, commit: Box::new(|| true), is_current: Box::new(|| true) },
            }).unwrap();
            if play {
                assert!(matches!(player.state, PlayerState::Playing { stream_position_ms: 42_000, .. }));
                let first_output = device_tail.lock().unwrap().take().unwrap_or(42_000);
                assert_eq!(first_output, if keep_output_running { 42_000 } else { 1_000 });
            } else {
                assert!(matches!(player.state, PlayerState::Paused { stream_position_ms: 42_000, .. }));
                assert!(!output.lock().unwrap().running);
            }
        }
    }

    /// A seek that lands while the track is still loading must not start the
    /// load over: that would fetch the metadata, the file and the audio key a
    /// second time. The running load lands where the seek asked instead.
    #[test]
    fn a_seek_during_a_load_moves_where_it_lands_instead_of_loading_again() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        let output = Arc::new(Mutex::new(OutputProbe::default()));
        let SeekDuringLoad { mut player, loaded, _commands, .. } = seek_during_load(false, &output);
        assert!(player.load_handles.lock().unwrap().is_empty(), "no second load was started");
        assert!(matches!(player.state, PlayerState::Loading { seek_to: Some(42_000), .. }));

        let seeks = Arc::new(Mutex::new(Vec::new()));
        loaded.send(loaded_track(SeekProbe { seeks: Arc::clone(&seeks), lands: true })).ok().unwrap();
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(Pin::new(&mut player).poll(&mut context).is_pending());
        assert_eq!(*seeks.lock().unwrap(), [42_000]);
        assert!(matches!(player.state, PlayerState::Paused { stream_position_ms: 42_000, .. }));
    }

    /// The engine set up its pipeline and playhead at the seek's target, so a
    /// load that cannot land there must not start playing from where it
    /// loaded: it fails like any other load.
    #[test]
    fn a_seek_that_cannot_land_fails_the_load_instead_of_playing_from_elsewhere() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        let output = Arc::new(Mutex::new(OutputProbe::default()));
        let SeekDuringLoad { mut player, loaded, mut events, _commands } = seek_during_load(true, &output);

        loaded.send(loaded_track(SeekProbe { seeks: Default::default(), lands: false })).ok().unwrap();
        let mut context = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(Pin::new(&mut player).poll(&mut context).is_pending());
        assert!(matches!(player.state, PlayerState::Stopped));
        assert_eq!(output.lock().unwrap().starts, 0, "nothing was played");
        let mut unavailable = false;
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, PlayerEvent::Playing { .. }), "nothing claimed to play");
            unavailable |= matches!(event, PlayerEvent::Unavailable { play_request_id: 1, .. });
        }
        assert!(unavailable, "the load is reported failed");
    }

    /// Dropping a load's future is how a newer click replaces it; the loader
    /// thread sees that as its sender closing, and asks for no key after it.
    #[tokio::test]
    async fn a_replaced_load_asks_for_no_audio_key() {
        let asked = AtomicUsize::new(0);
        let ask = || async {
            asked.fetch_add(1, Ordering::SeqCst);
        };

        let (wanted, receiver) = oneshot::channel::<()>();
        assert!(key_unless_abandoned(&|| wanted.is_closed(), ask).await.is_some());
        drop(receiver);
        assert!(key_unless_abandoned(&|| wanted.is_closed(), ask).await.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
}
