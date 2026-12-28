//! Spotify Soloist local playback backend: official binary download/update,
//! OS-keyring API key storage, headless daemon supervision, and local WebSocket
//! JSON control/event client.
//!
//! Spotifine never bundles or redistributes Spotify Soloist binaries. When the
//! user selects Soloist, the official release archive is downloaded directly
//! from Spotify's CDN into Spotifine's app data directory, configured via
//! `soloist setup-api-key --data-dir ...` over stdin (keeping the key out of
//! process command lines), and supervised with `--ws 127.0.0.1:0`.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, watch, Mutex as AsyncMutex};
use tokio_tungstenite::tungstenite::Message;

use crate::log;
use crate::presentation;
#[cfg(test)]
use crate::types::Track;

/// Spotify Connect device name advertised by the managed Soloist daemon.
pub const DEFAULT_DEVICE_NAME: &str = "Spotifine";

/// Exit code documented by Spotify Soloist when a 90-day build has expired.
pub const EXPIRED_EXIT_CODE: i32 = 10;

/// Minimum non-zero cache size accepted by `soloist --cache-size`.
const MIN_CACHE_SIZE_MB: u64 = 100;

/// Maximum time to wait for `ws.addr` and `ws.port` after spawning the daemon.
const WS_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const WS_DISCOVERY_POLL: Duration = Duration::from_millis(50);

/// Maximum consecutive unexpected daemon crashes before surfacing an error.
const MAX_CRASH_RETRIES: u32 = 3;

/// Marker inside `data_dir` recording that the current key has been installed
/// via `soloist setup-api-key`. Contains no secret material.
const API_KEY_MARKER: &str = ".spotifine_api_key_ready";

/// Cached HTTP validator (`ETag` / `Last-Modified`) for the installed binary,
/// allowing update checks to skip re-downloading when already on the latest build.
const RELEASE_TAG_FILE: &str = ".release_tag";

const VAULT_SERVICE: &str = "spotifine";
const VAULT_USER: &str = "soloist-api-key";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Official Spotify Soloist archive specification for the current platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformBuild {
    pub url: &'static str,
    pub binary_name: &'static str,
}

/// Returns the official Spotify CDN download specification for this platform,
/// or `None` when Spotify does not publish a Soloist build for this target.
pub const fn platform_build() -> Option<PlatformBuild> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        Some(PlatformBuild {
            url: "https://soloist-builds.spotifycdn.com/soloist_release_windows_x86_64.zip",
            binary_name: "soloist.exe",
        })
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some(PlatformBuild {
            url: "https://soloist-builds.spotifycdn.com/soloist_release_osx_arm64.tar.gz",
            binary_name: "soloist",
        })
    }
    #[cfg(not(any(
        all(windows, target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

/// Normalizes an audio cache limit in MB to what `soloist --cache-size` accepts:
/// `0` (unlimited) or at least `100`.
pub fn clamp_cache_size_mb(mb: u64) -> u64 {
    if mb == 0 {
        0
    } else {
        mb.max(MIN_CACHE_SIZE_MB)
    }
}

/// Validates a user-pasted Spotify Soloist API key without echoing it in errors.
pub fn validate_api_key(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter your Spotify Soloist API key.".to_owned());
    }
    if trimmed.len() < 16 || trimmed.len() > 512 {
        return Err("That does not look like a valid Spotify Soloist API key.".to_owned());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("The Soloist API key cannot contain spaces or line breaks.".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// App-owned directories for the managed Soloist binary and runtime state.
#[derive(Clone, Debug)]
pub struct SoloistPaths {
    pub binary: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl SoloistPaths {
    pub fn new(root: PathBuf) -> Self {
        let bin_name = platform_build().map_or("soloist", |b| b.binary_name);
        Self {
            binary: root.join("bin").join(bin_name),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
        }
    }

    fn ws_addr_path(&self) -> PathBuf {
        self.data_dir.join("ws.addr")
    }

    fn ws_port_path(&self) -> PathBuf {
        self.data_dir.join("ws.port")
    }

    fn key_marker_path(&self) -> PathBuf {
        self.data_dir.join(API_KEY_MARKER)
    }

    fn release_tag_path(&self) -> PathBuf {
        self.binary
            .parent()
            .unwrap_or(self.binary.as_path())
            .join(RELEASE_TAG_FILE)
    }
}

/// Result of checking for or applying a Spotify Soloist binary update.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SoloistUpdateOutcome {
    pub status: SoloistStatus,
    pub updated: bool,
    pub message: String,
}

/// Frontend-facing status snapshot for Spotify Soloist.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SoloistStatus {
    pub supported: bool,
    pub enabled: bool,
    pub installed: bool,
    pub version: String,
    pub has_api_key: bool,
    /// Lifecycle state:
    /// `"off" | "setup_required" | "downloading" | "starting" | "needs_pairing" | "ready" | "updating" | "error"`
    pub state: String,
    pub logged_in: bool,
    pub is_active: bool,
    pub device_name: String,
    /// What the current track streams as, such as "Lossless 24-bit"; empty when
    /// the installed build does not report it.
    pub stream_quality: String,
    pub error: String,
}

impl SoloistStatus {
    fn initial(supported: bool, installed: bool, version: String, has_api_key: bool) -> Self {
        Self {
            supported,
            enabled: false,
            installed,
            version,
            has_api_key,
            state: "off".to_owned(),
            logged_in: false,
            is_active: false,
            device_name: DEFAULT_DEVICE_NAME.to_owned(),
            stream_quality: String::new(),
            error: String::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire protocol: commands & events
// ---------------------------------------------------------------------------

/// High-level commands sent over Soloist's local JSON WebSocket API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SoloistCommand {
    Play,
    PlayUri(String),
    Pause,
    /// Moves to the front of Soloist's own queue, consuming that entry.
    SkipNext,
    Seek(u32),
    SetVolume(u8),
    SetShuffle(bool),
    /// `"off" | "context" | "track"` — expands to two wire commands.
    SetRepeat(String),
    AddToQueue(String),
    GetAuthState,
    /// Asks for the whole queue; the broadcasts stop at ten entries.
    GetQueue,
}

/// Encodes one high-level command into the exact JSON text frame(s) expected by
/// Spotify Soloist's WebSocket API (verified against `soloist ctl`).
pub fn encode_commands(command: &SoloistCommand) -> Vec<String> {
    match command {
        SoloistCommand::Play => vec![json!({"type": "command", "command": "play"}).to_string()],
        SoloistCommand::PlayUri(uri) => {
            vec![json!({"type": "command", "command": "play", "uri": uri}).to_string()]
        }
        SoloistCommand::Pause => vec![json!({"type": "command", "command": "pause"}).to_string()],
        SoloistCommand::SkipNext => {
            vec![json!({"type": "command", "command": "skip_next"}).to_string()]
        }
        SoloistCommand::Seek(position_ms) => vec![json!({
            "type": "command",
            "command": "seek",
            "position_ms": position_ms,
        })
        .to_string()],
        SoloistCommand::SetVolume(volume) => vec![json!({
            "type": "command",
            "command": "set_volume",
            "volume": (*volume).min(100),
        })
        .to_string()],
        SoloistCommand::SetShuffle(enabled) => vec![json!({
            "type": "command",
            "command": "set_shuffle",
            "enabled": enabled,
        })
        .to_string()],
        SoloistCommand::SetRepeat(mode) => match mode.as_str() {
            "track" => vec![
                json!({"type": "command", "command": "set_repeat_context", "enabled": false})
                    .to_string(),
                json!({"type": "command", "command": "set_repeat_track", "enabled": true})
                    .to_string(),
            ],
            "context" => vec![
                json!({"type": "command", "command": "set_repeat_track", "enabled": false})
                    .to_string(),
                json!({"type": "command", "command": "set_repeat_context", "enabled": true})
                    .to_string(),
            ],
            _ => vec![
                json!({"type": "command", "command": "set_repeat_track", "enabled": false})
                    .to_string(),
                json!({"type": "command", "command": "set_repeat_context", "enabled": false})
                    .to_string(),
            ],
        },
        SoloistCommand::AddToQueue(uri) => vec![json!({
            "type": "command",
            "command": "add_to_queue",
            "uri": uri,
        })
        .to_string()],
        SoloistCommand::GetAuthState => {
            vec![json!({"type": "command", "command": "get_auth_state"}).to_string()]
        }
        SoloistCommand::GetQueue => {
            vec![json!({"type": "command", "command": "get_queue", "limit": 0}).to_string()]
        }
    }
}

/// Position object emitted in `playback_state` and `position_sync` events.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SoloistPosition {
    pub position_ms: u32,
    pub timestamp_ms: u64,
    pub speed: f64,
}

impl SoloistPosition {
    /// Projects the reported position to the current wall clock when playing
    /// and `timestamp_ms` is a recent epoch timestamp.
    pub fn projected_now(&self, playing: bool) -> u32 {
        if !playing || self.timestamp_ms == 0 {
            return self.position_ms;
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if now_ms <= self.timestamp_ms {
            return self.position_ms;
        }
        let delta = now_ms.saturating_sub(self.timestamp_ms);
        // Ignore implausibly stale timestamps (> 5 minutes) to avoid bogus jumps.
        if delta > 300_000 {
            return self.position_ms;
        }
        let speed = if self.speed.is_finite() && self.speed > 0.0 {
            self.speed
        } else {
            1.0
        };
        let advance = (delta as f64 * speed).round().min(u32::MAX as f64) as u32;
        self.position_ms.saturating_add(advance)
    }
}

/// Common entity envelope used by Soloist for items, contexts, and queue rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SoloistEntity {
    pub uri: String,
    pub entity_type: String,
    pub name: String,
    pub cover_url: String,
    pub parent_uri: String,
    pub parent_name: String,
    pub creator_names: Vec<String>,
    pub creator_ids: Vec<String>,
    pub duration_ms: u32,
    pub explicit: bool,
}

impl SoloistEntity {
    #[cfg(test)]
    pub fn to_track(&self) -> Option<Track> {
        if self.uri.is_empty() {
            return None;
        }
        let id = spotify_uri_id(&self.uri).unwrap_or_default().to_owned();
        let album_id = spotify_uri_id(&self.parent_uri).unwrap_or_default().to_owned();
        let artist_id = self.creator_ids.first().cloned().unwrap_or_default();
        Some(Track {
            id,
            uri: self.uri.clone(),
            name: self.name.clone(),
            artist_names: self.creator_names.clone(),
            artist_ids: self.creator_ids.clone(),
            artist_id,
            album_id,
            album_name: self.parent_name.clone(),
            cover_url: self.cover_url.clone(),
            duration_ms: self.duration_ms,
            ..Track::default()
        })
    }
}

/// Full playback snapshot emitted by Soloist's `playback_state` event.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SoloistSnapshot {
    pub status: String,
    pub item: SoloistEntity,
    pub context: SoloistEntity,
    pub position: SoloistPosition,
    pub volume: u8,
    pub is_active: bool,
    pub shuffle: bool,
    pub repeat: String,
    pub stream_quality: String,
}

/// Parsed inbound WebSocket events from Soloist (plus internal disconnect notice).
#[derive(Clone, Debug, PartialEq)]
pub enum SoloistEvent {
    AuthState {
        logged_in: bool,
        is_active: bool,
        device_name: String,
    },
    PlaybackState(SoloistSnapshot),
    TrackChanged {
        item: SoloistEntity,
    },
    PlaybackChanged {
        status: String,
    },
    PositionSync {
        position: SoloistPosition,
    },
    VolumeChanged {
        volume: u8,
    },
    DeviceChanged {
        is_active: bool,
        device_name: String,
    },
    ContextChanged {
        context: SoloistEntity,
    },
    OptionsChanged {
        shuffle: bool,
        repeat: String,
    },
    /// URIs waiting in Soloist's own queue, without context or autoplay rows.
    QueueChanged {
        queued: Vec<String>,
    },
    CommandResult {
        command: String,
    },
    Error {
        message: String,
    },
    Disconnected,
}

fn spotify_uri_id(uri: &str) -> Option<&str> {
    let mut parts = uri.split(':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("spotify"), Some(_kind), Some(id), None) if !id.is_empty() => Some(id),
        _ => None,
    }
}

fn pick_cover_url(covers: Option<&Vec<Value>>) -> String {
    let Some(covers) = covers else {
        return String::new();
    };
    let rank = |size: &str| match size {
        "large" => 0,
        "default" => 1,
        "xlarge" => 2,
        "small" => 3,
        _ => 4,
    };
    covers
        .iter()
        .filter_map(|entry| {
            let url = entry.get("url").and_then(Value::as_str)?.trim();
            if url.is_empty() {
                return None;
            }
            let size = entry.get("size").and_then(Value::as_str).unwrap_or("");
            Some((rank(size), url))
        })
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, url)| url.to_owned())
        .unwrap_or_default()
}

fn parse_entity(value: Option<&Value>) -> SoloistEntity {
    let Some(obj) = value.and_then(Value::as_object) else {
        return SoloistEntity::default();
    };
    let uri = obj
        .get("uri")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let entity_type = obj
        .get("entity_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let decorations = obj.get("decorations");
    let name = decorations
        .and_then(|d| d.get("identity"))
        .and_then(|i| i.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let cover_url = pick_cover_url(
        decorations
            .and_then(|d| d.get("visual_identity"))
            .and_then(|v| v.get("cover"))
            .and_then(Value::as_array),
    );
    let parent_entity = decorations
        .and_then(|d| d.get("parent"))
        .and_then(|p| p.get("entity"));
    let parent_uri = parent_entity
        .and_then(|p| p.get("uri"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let parent_name = parent_entity
        .and_then(|p| p.get("decorations"))
        .and_then(|d| d.get("identity"))
        .and_then(|i| i.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut creator_names = Vec::new();
    let mut creator_ids = Vec::new();
    if let Some(creators) = decorations
        .and_then(|d| d.get("creators"))
        .and_then(Value::as_array)
    {
        for creator in creators {
            let entity = creator.get("entity").unwrap_or(creator);
            let cname = entity
                .get("decorations")
                .and_then(|d| d.get("identity"))
                .and_then(|i| i.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !cname.is_empty() {
                creator_names.push(cname.to_owned());
                let cid = entity
                    .get("uri")
                    .and_then(Value::as_str)
                    .and_then(spotify_uri_id)
                    .unwrap_or_default()
                    .to_owned();
                creator_ids.push(cid);
            }
        }
    }
    let playback = decorations.and_then(|d| d.get("playback"));
    let duration_ms = playback
        .and_then(|p| p.get("duration_ms"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(u64::from(u32::MAX)) as u32;
    let explicit = playback
        .and_then(|p| p.get("content_ratings"))
        .and_then(Value::as_array)
        .is_some_and(|ratings| {
            ratings
                .iter()
                .any(|r| r.as_str().is_some_and(|s| s.eq_ignore_ascii_case("explicit")))
        });
    SoloistEntity {
        uri,
        entity_type,
        name,
        cover_url,
        parent_uri,
        parent_name,
        creator_names,
        creator_ids,
        duration_ms,
        explicit,
    }
}

fn parse_position(value: Option<&Value>) -> SoloistPosition {
    let Some(obj) = value.and_then(Value::as_object) else {
        return SoloistPosition::default();
    };
    SoloistPosition {
        position_ms: obj
            .get("position_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(u64::from(u32::MAX)) as u32,
        timestamp_ms: obj
            .get("timestamp_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        speed: obj.get("speed").and_then(Value::as_f64).unwrap_or(1.0),
    }
}

fn stream_quality(value: Option<&Value>) -> String {
    let tier = match value.and_then(|q| q.get("tier")).and_then(Value::as_str) {
        Some("low") => "Low",
        Some("normal") => "Normal",
        Some("high") => "High",
        Some("very_high") => "Very high",
        Some("lossless") => "Lossless",
        _ => return String::new(),
    };
    match value.and_then(|q| q.get("source_bit_depth")).and_then(Value::as_u64) {
        Some(bits) if tier == "Lossless" => format!("{tier} {bits}-bit"),
        _ => tier.to_owned(),
    }
}

/// The Connect device id in Soloist's sign-in line, which its API never gives.
fn ready_device_id(line: &str) -> Option<&str> {
    let (_, ready) = line.split_once(": ready, device_name=")?;
    let (_, id) = ready.rsplit_once(" device_id=")?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')).then_some(id)
}

fn normalize_repeat(raw: Option<&str>) -> String {
    match raw {
        Some("track") => "track".to_owned(),
        Some("context") => "context".to_owned(),
        _ => "off".to_owned(),
    }
}

/// Parses one JSON text frame emitted by Soloist's WebSocket server.
pub fn parse_event(text: &str) -> Option<SoloistEvent> {
    let value: Value = serde_json::from_str(text).ok()?;
    let event_type = value.get("type").and_then(Value::as_str)?;
    match event_type {
        "auth_state" => Some(SoloistEvent::AuthState {
            logged_in: value
                .get("logged_in")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            is_active: value
                .get("is_active")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            device_name: value
                .get("device_name")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_DEVICE_NAME)
                .to_owned(),
        }),
        "playback_state" => {
            let options = value.get("options");
            Some(SoloistEvent::PlaybackState(SoloistSnapshot {
                status: value
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("idle")
                    .to_owned(),
                item: parse_entity(value.get("item")),
                context: parse_entity(value.get("context")),
                position: parse_position(value.get("position")),
                volume: value
                    .get("volume")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .min(100) as u8,
                is_active: value
                    .get("is_active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                shuffle: options
                    .and_then(|o| o.get("shuffle"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                repeat: normalize_repeat(
                    options.and_then(|o| o.get("repeat")).and_then(Value::as_str),
                ),
                stream_quality: stream_quality(value.get("audio_quality")),
            }))
        }
        "track_changed" => Some(SoloistEvent::TrackChanged {
            item: parse_entity(value.get("item")),
        }),
        "playback_changed" => Some(SoloistEvent::PlaybackChanged {
            status: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("idle")
                .to_owned(),
        }),
        "position_sync" => Some(SoloistEvent::PositionSync {
            position: parse_position(value.get("position")),
        }),
        "volume_changed" => Some(SoloistEvent::VolumeChanged {
            volume: value
                .get("volume")
                .and_then(Value::as_u64)
                .unwrap_or(100)
                .min(100) as u8,
        }),
        "device_changed" => Some(SoloistEvent::DeviceChanged {
            is_active: value
                .get("is_active")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            device_name: value
                .get("device_name")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_DEVICE_NAME)
                .to_owned(),
        }),
        "context_changed" => Some(SoloistEvent::ContextChanged {
            context: parse_entity(value.get("context")),
        }),
        "options_changed" => {
            let options = value.get("options");
            Some(SoloistEvent::OptionsChanged {
                shuffle: options
                    .and_then(|o| o.get("shuffle"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                repeat: normalize_repeat(
                    options.and_then(|o| o.get("repeat")).and_then(Value::as_str),
                ),
            })
        }
        "queue_changed" => {
            let queued = value
                .get("upcoming")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|entry| entry.get("source").and_then(Value::as_str) == Some("queue"))
                .filter_map(|entry| entry.get("item")?.get("uri")?.as_str())
                .map(str::to_owned)
                .collect();
            Some(SoloistEvent::QueueChanged { queued })
        }
        "command_result" => Some(SoloistEvent::CommandResult {
            command: value
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        "error" => Some(SoloistEvent::Error {
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Spotify Soloist reported an error")
                .to_owned(),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// OS keyring API key vault
// ---------------------------------------------------------------------------

fn vault() -> Result<keyring::Entry, String> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        keyring::Entry::new(VAULT_SERVICE, VAULT_USER)
            .map_err(|_| "native credential store unavailable".to_owned())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Err("native credential store unavailable on this platform".to_owned())
    }
}

fn load_api_key_sync() -> Result<Option<String>, String> {
    if presentation::active() {
        return Ok(None);
    }
    match vault()?.get_password() {
        Ok(key) if !key.trim().is_empty() => Ok(Some(key)),
        Ok(_) | Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Err("could not read the stored Soloist API key".to_owned()),
    }
}

fn save_api_key_sync(key: &str) -> Result<(), String> {
    vault()?
        .set_password(key)
        .map_err(|_| "could not save the Soloist API key to the system credential store".to_owned())
}

fn erase_api_key_sync() -> Result<(), String> {
    match vault()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err("could not remove the stored Soloist API key".to_owned()),
    }
}

async fn vault_blocking<T: Send + 'static>(
    join_error: &'static str,
    op: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(op)
        .await
        .map_err(|_| join_error.to_owned())?
}

// ---------------------------------------------------------------------------
// Binary download, extraction, version probe, and setup-api-key
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub fn extract_binary_from_archive(
    archive_bytes: &[u8],
    binary_name: &str,
    dest: &Path,
) -> Result<(), String> {
    let cursor = std::io::Cursor::new(archive_bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| format!("could not open Spotify Soloist zip archive: {e}"))?;
    let mut found = None;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("could not read archive entry: {e}"))?;
        let entry_name = entry
            .name()
            .map_err(|e| format!("could not read archive entry name: {e}"))?;
        let name = entry_name.rsplit(['/', '\\']).next().unwrap_or("");
        if name.eq_ignore_ascii_case(binary_name) && !entry.is_dir() {
            found = Some(i);
            break;
        }
    }
    let index = found.ok_or_else(|| {
        format!("Spotify Soloist archive did not contain {binary_name}")
    })?;
    let mut entry = archive
        .by_index(index)
        .map_err(|e| format!("could not open {binary_name} in archive: {e}"))?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create Soloist directory: {e}"))?;
    }
    let tmp = dest.with_extension("new");
    let mut file = std::fs::File::create(&tmp)
        .map_err(|e| format!("could not write temporary Soloist binary: {e}"))?;
    let copy_res = std::io::copy(&mut entry, &mut file)
        .and_then(|n| file.flush().map(|()| n));
    drop(file);
    let written = match copy_res {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("could not extract Soloist binary: {e}"));
        }
    };
    if written == 0 {
        let _ = std::fs::remove_file(&tmp);
        return Err("Extracted Soloist binary was empty".to_owned());
    }
    replace_file(&tmp, dest)
}

#[cfg(not(windows))]
pub fn extract_binary_from_archive(
    archive_bytes: &[u8],
    binary_name: &str,
    dest: &Path,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let gz = flate2::read::GzDecoder::new(std::io::Cursor::new(archive_bytes));
    let mut archive = tar::Archive::new(gz);
    let entries = archive
        .entries()
        .map_err(|e| format!("could not read Spotify Soloist tar archive: {e}"))?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create Soloist directory: {e}"))?;
    }
    let tmp = dest.with_extension("new");
    for entry in entries {
        let mut entry =
            entry.map_err(|e| format!("could not read archive entry: {e}"))?;
        let matches = {
            let path = entry
                .path()
                .map_err(|e| format!("could not read entry path: {e}"))?;
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == binary_name)
        };
        if !matches || !entry.header().entry_type().is_file() {
            continue;
        }
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| format!("could not write temporary Soloist binary: {e}"))?;
        let copy_res = std::io::copy(&mut entry, &mut file)
            .and_then(|n| file.flush().map(|()| n));
        drop(file);
        let written = match copy_res {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("could not extract Soloist binary: {e}"));
            }
        };
        if written == 0 {
            let _ = std::fs::remove_file(&tmp);
            return Err("Extracted Soloist binary was empty".to_owned());
        }
        if let Err(e) = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("could not mark Soloist executable: {e}"));
        }
        return replace_file(&tmp, dest);
    }
    Err(format!(
        "Spotify Soloist archive did not contain {binary_name}"
    ))
}

fn replace_file(tmp: &Path, dest: &Path) -> Result<(), String> {
    match std::fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            if dest.exists() {
                let _ = std::fs::remove_file(dest);
            }
            std::fs::rename(tmp, dest).map_err(|e| {
                let _ = std::fs::remove_file(tmp);
                format!("could not install Soloist binary: {e}")
            })
        }
    }
}

fn configure_hidden(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn configure_hidden_std(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Probes `soloist --version` synchronously on startup/install.
pub fn probe_version_sync(binary: &Path) -> Option<String> {
    if !binary.is_file() {
        return None;
    }
    let mut cmd = std::process::Command::new(binary);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_hidden_std(&mut cmd);
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let line = raw.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_owned())
    }
}

/// Runs `soloist setup-api-key --data-dir <data_dir>` piping the API key via
/// stdin so it never appears in process command lines or logs.
async fn apply_api_key_to_data_dir(
    binary: &Path,
    data_dir: &Path,
    marker: &Path,
    api_key: &str,
) -> Result<(), String> {
    tokio::fs::create_dir_all(data_dir)
        .await
        .map_err(|e| format!("could not create Soloist data directory: {e}"))?;
    let mut cmd = tokio::process::Command::new(binary);
    cmd.arg("setup-api-key")
        .arg("--data-dir")
        .arg(data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_hidden(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start Soloist to save the API key: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = String::with_capacity(api_key.len() + 1);
        payload.push_str(api_key);
        payload.push('\n');
        stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|e| format!("could not pass API key to Soloist: {e}"))?;
        let _ = stdin.shutdown().await;
    }
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .map_err(|_| "Timed out while configuring Spotify Soloist API key.".to_owned())?
        .map_err(|e| format!("could not finish Soloist API key setup: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("Soloist rejected the API key");
        return Err(format!("Soloist API key setup failed: {}", detail.trim()));
    }
    let _ = tokio::fs::write(marker, b"1").await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Supervisor & WebSocket client
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ControlState {
    ws_tx: Option<mpsc::Sender<SoloistCommand>>,
    session_id: u64,
    stop_tx: Option<watch::Sender<bool>>,
    child: Option<tokio::process::Child>,
    closed: bool,
}

impl ControlState {
    fn stopping(&self) -> bool {
        self.closed || self.stop_tx.as_ref().is_some_and(|tx| *tx.borrow())
    }
}

#[derive(Clone)]
pub(crate) struct SessionEvent {
    pub(crate) session_id: u64,
    pub(crate) event: SoloistEvent,
}

/// Manages the Spotify Soloist binary, API key, background daemon process, and
/// local WebSocket session.
pub struct SoloistManager {
    paths: SoloistPaths,
    http: reqwest::Client,
    status: Mutex<SoloistStatus>,
    status_tx: broadcast::Sender<SoloistStatus>,
    events_tx: broadcast::Sender<SessionEvent>,
    control: Mutex<ControlState>,
    supervisor_task: AsyncMutex<Option<tokio::task::JoinHandle<()>>>,
    op_lock: AsyncMutex<()>,
    binary_install: Arc<AsyncMutex<()>>,
    cache_limit_mb: AtomicU64,
    initial_volume: AtomicU8,
    connect_device: watch::Sender<Option<String>>,
}

impl SoloistManager {
    /// Creates a manager backed by `root_dir` (normally `data_dir().join("soloist")`).
    /// Never runs synchronous subprocesses or OS keyring prompts on the main thread.
    pub fn new(root_dir: PathBuf, cache_limit_mb: u64) -> Arc<Self> {
        let paths = SoloistPaths::new(root_dir);
        let supported = platform_build().is_some();
        let installed = paths.binary.is_file();
        let has_api_key = !presentation::active() && paths.key_marker_path().is_file();
        let (status_tx, _) = broadcast::channel(32);
        let (events_tx, _) = broadcast::channel(128);
        let http = reqwest::Client::builder()
            .user_agent("Spotifine")
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(Self {
            paths,
            http,
            status: Mutex::new(SoloistStatus::initial(
                supported,
                installed,
                String::new(),
                has_api_key,
            )),
            status_tx,
            events_tx,
            control: Mutex::new(ControlState::default()),
            supervisor_task: AsyncMutex::new(None),
            op_lock: AsyncMutex::new(()),
            binary_install: Arc::new(AsyncMutex::new(())),
            cache_limit_mb: AtomicU64::new(cache_limit_mb),
            initial_volume: AtomicU8::new(100),
            connect_device: watch::Sender::new(None),
        })
    }

    pub fn status(&self) -> SoloistStatus {
        self.status.lock().clone()
    }

    pub fn subscribe_status(&self) -> broadcast::Receiver<SoloistStatus> {
        self.status_tx.subscribe()
    }

    pub(crate) fn subscribe_events(&self) -> broadcast::Receiver<SessionEvent> {
        self.events_tx.subscribe()
    }

    pub fn set_cache_limit_mb(&self, mb: u64) {
        self.cache_limit_mb.store(mb, Ordering::Relaxed);
    }

    pub fn set_initial_volume(&self, volume: u8) {
        self.initial_volume
            .store(volume.min(100), Ordering::Relaxed);
    }

    /// The running Soloist's Connect id, once it has signed in.
    pub fn connect_device_id(&self) -> Option<String> {
        self.connect_device.borrow().clone()
    }

    pub fn watch_connect_device(&self) -> watch::Receiver<Option<String>> {
        self.connect_device.subscribe()
    }

    pub fn is_connected(&self) -> bool {
        self.control.lock().ws_tx.is_some()
    }

    pub(crate) fn session_id(&self) -> u64 {
        self.control.lock().session_id
    }

    fn update_status(&self, mutate: impl FnOnce(&mut SoloistStatus)) -> SoloistStatus {
        let (changed, next) = {
            let mut guard = self.status.lock();
            let before = guard.clone();
            mutate(&mut guard);
            let changed = *guard != before;
            (changed, guard.clone())
        };
        if changed {
            let _ = self.status_tx.send(next.clone());
        }
        next
    }

    /// Sends only to the session the caller prepared its command for.
    pub(crate) async fn send(&self, session_id: u64, command: SoloistCommand) -> Result<(), String> {
        let tx = {
            let ctl = self.control.lock();
            if ctl.session_id != session_id {
                return Err("Spotify Soloist disconnected. Try again in a moment.".to_owned());
            }
            ctl.ws_tx.clone()
        };
        let Some(tx) = tx else {
            return Err(self.not_ready_message());
        };
        tx.send(command)
            .await
            .map_err(|_| self.not_ready_message())
    }

    /// Returns a clear user-facing explanation when Soloist cannot yet play.
    pub fn not_ready_message(&self) -> String {
        let status = self.status();
        if !status.supported {
            return "Spotify Soloist is not supported on this platform.".to_owned();
        }
        if !status.has_api_key {
            return "Add your Spotify Soloist API key in Settings to use Soloist playback."
                .to_owned();
        }
        match status.state.as_str() {
            "downloading" => "Spotify Soloist is still downloading. Try again in a moment."
                .to_owned(),
            "updating" => "Spotify Soloist is updating. Try again in a moment.".to_owned(),
            "starting" => "Spotify Soloist is starting up. Try again in a moment.".to_owned(),
            "needs_pairing" => format!(
                "Pair once in the Spotify app: select \"{}\" in Spotify's device picker to start Soloist playback.",
                status.device_name
            ),
            "error" if !status.error.is_empty() => status.error,
            _ => "Spotify Soloist is not connected yet.".to_owned(),
        }
    }

    /// Enables or disables the managed Soloist daemon.
    pub(crate) async fn set_enabled(self: &Arc<Self>, enabled: bool) -> SoloistStatus {
        let _op = self.op_lock.lock().await;
        if presentation::active() {
            return self.update_status(|s| {
                s.enabled = false;
                s.state = "off".to_owned();
            });
        }
        if !enabled {
            self.stop_locked().await;
            return self.update_status(|s| {
                s.enabled = false;
                s.state = "off".to_owned();
                s.logged_in = false;
                s.is_active = false;
                s.error.clear();
            });
        }
        let current = self.status();
        if current.enabled || !current.supported {
            return current;
        }
        let has_key = self.refresh_has_api_key().await;
        let installed = self.paths.binary.is_file();
        let status = self.update_status(|s| {
            s.enabled = true;
            s.has_api_key = has_key;
            s.installed = installed;
            s.error.clear();
            s.state = if !has_key {
                "setup_required".to_owned()
            } else if installed {
                "starting".to_owned()
            } else {
                "downloading".to_owned()
            };
        });
        if !has_key {
            return status;
        }
        self.start_supervisor_locked().await;
        self.status()
    }

    /// Saves a Soloist API key into the OS credential store, configures Soloist
    /// via stdin when installed, and starts/restarts the daemon if enabled.
    pub async fn set_api_key(self: &Arc<Self>, raw_key: String) -> Result<SoloistStatus, String> {
        let _op = self.op_lock.lock().await;
        let key = validate_api_key(&raw_key)?;
        let key_for_vault = key.clone();
        vault_blocking("Soloist credential store task failed", move || {
            save_api_key_sync(&key_for_vault)
        })
        .await?;
        let _ = tokio::fs::remove_file(self.paths.key_marker_path()).await;
        let installed = self.paths.binary.is_file();
        let enabled = self.status.lock().enabled;
        self.update_status(|s| {
            s.has_api_key = true;
            s.installed = installed;
            s.error.clear();
            if enabled {
                s.state = if installed {
                    "starting".to_owned()
                } else {
                    "downloading".to_owned()
                };
            }
        });
        if enabled {
            self.stop_locked().await;
            self.start_supervisor_locked().await;
        } else if installed {
            apply_api_key_to_data_dir(
                &self.paths.binary,
                &self.paths.data_dir,
                &self.paths.key_marker_path(),
                &key,
            )
            .await?;
        }
        Ok(self.status())
    }

    /// Removes the stored API key and stops any running Soloist daemon.
    pub async fn clear_api_key(self: &Arc<Self>) -> Result<SoloistStatus, String> {
        let _op = self.op_lock.lock().await;
        self.stop_locked().await;
        vault_blocking("Soloist credential store task failed", erase_api_key_sync).await?;
        if self.paths.data_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&self.paths.data_dir).await;
        }
        Ok(self.update_status(|s| {
            s.has_api_key = false;
            s.logged_in = false;
            s.is_active = false;
            s.error.clear();
            s.state = if s.enabled {
                "setup_required".to_owned()
            } else {
                "off".to_owned()
            };
        }))
    }

    /// Checks whether a newer official Soloist build is available on Spotify's
    /// CDN (via `ETag` / `Last-Modified`), downloading and replacing the binary
    /// only when missing or actually updated.
    pub async fn install_or_update(self: &Arc<Self>) -> Result<SoloistUpdateOutcome, String> {
        let _op = self.op_lock.lock().await;
        let build = platform_build()
            .ok_or_else(|| "Spotify Soloist has no official build for this platform.".to_owned())?;
        let already_installed = self.paths.binary.is_file();

        let cached_tag = if already_installed {
            tokio::fs::read_to_string(self.paths.release_tag_path())
                .await
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        if let Some(cached) = cached_tag.as_deref() {
            if let Ok(resp) = self.http.head(build.url).send().await {
                if resp.status().is_success() {
                    if let Some(remote_tag) = response_release_tag(&resp) {
                        if remote_tag == cached {
                            return Ok(SoloistUpdateOutcome {
                                status: self.status(),
                                updated: false,
                                message: "Already on the latest version.".to_owned(),
                            });
                        }
                    }
                }
            }
        }

        let (was_enabled, previous_version, previous_state) = {
            let st = self.status.lock();
            (st.enabled, st.version.clone(), st.state.clone())
        };
        let phase = if already_installed { "updating" } else { "downloading" };
        let (bytes, release_tag) = match self.fetch_archive(build.url, phase).await {
            Ok(fetched) => fetched,
            Err(error) => {
                // Keep the existing running daemon untouched and restore its previous state.
                if already_installed {
                    self.update_status(|s| {
                        s.state = previous_state;
                    });
                } else {
                    self.update_status(|s| {
                        s.state = "error".to_owned();
                        s.error = error.clone();
                    });
                }
                return Err(error);
            }
        };

        self.stop_locked().await;
        let dest = self.paths.binary.clone();
        let binary_name = build.binary_name;
        let extracted = tokio::task::spawn_blocking(move || -> Result<String, String> {
            extract_binary_from_archive(&bytes, binary_name, &dest)?;
            Ok(probe_version_sync(&dest).unwrap_or_default())
        })
        .await
        .map_err(|e| format!("Soloist extraction task failed: {e}"))?;

        let version = match extracted {
            Ok(v) => v,
            Err(error) => {
                self.update_status(|s| {
                    s.state = "error".to_owned();
                    s.logged_in = false;
                    s.is_active = false;
                    s.error = error.clone();
                });
                return Err(error);
            }
        };
        if let Some(tag) = release_tag.as_deref() {
            let _ = tokio::fs::write(self.paths.release_tag_path(), tag).await;
        }
        self.update_status(|s| {
            s.installed = true;
            s.version = version.clone();
            s.error.clear();
        });
        if was_enabled && self.status.lock().has_api_key {
            self.start_supervisor_locked().await;
        } else {
            self.update_status(|s| {
                s.state = if s.enabled {
                    "setup_required".to_owned()
                } else {
                    "off".to_owned()
                };
            });
        }
        let updated = !already_installed
            || version != previous_version
            || (release_tag.is_some() && release_tag != cached_tag);
        let message = if !already_installed {
            "Downloaded Spotify Soloist.".to_owned()
        } else if updated {
            "Updated to the latest version.".to_owned()
        } else {
            "Already on the latest version.".to_owned()
        };
        Ok(SoloistUpdateOutcome {
            status: self.status(),
            updated,
            message,
        })
    }

    /// Clears the paired Spotify Connect session in Soloist's data directory
    /// while keeping the API key, then restarts so the user can re-pair.
    pub async fn reset_session(self: &Arc<Self>) -> Result<SoloistStatus, String> {
        let _op = self.op_lock.lock().await;
        let was_enabled = self.status.lock().enabled;
        self.stop_locked().await;
        if self.paths.data_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&self.paths.data_dir).await;
        }
        self.update_status(|s| {
            s.logged_in = false;
            s.is_active = false;
            s.error.clear();
        });
        if was_enabled && self.status.lock().has_api_key {
            self.start_supervisor_locked().await;
        }
        Ok(self.status())
    }

    /// Synchronously stops any running Soloist child process on app exit so
    /// no orphan daemon is ever left behind.
    pub fn shutdown_sync(&self) {
        let mut ctl = self.control.lock();
        ctl.closed = true;
        self.request_stop(&mut ctl);
        let _ = std::fs::remove_file(self.paths.ws_addr_path());
        let _ = std::fs::remove_file(self.paths.ws_port_path());
    }

    async fn refresh_has_api_key(&self) -> bool {
        if self.paths.key_marker_path().is_file() {
            return true;
        }
        vault_blocking("Soloist credential read failed", load_api_key_sync)
            .await
            .ok()
            .flatten()
            .is_some()
    }

    fn request_stop(&self, ctl: &mut ControlState) {
        if let Some(tx) = &ctl.stop_tx {
            tx.send_replace(true);
        }
        self.end_session(ctl);
        if let Some(child) = ctl.child.as_mut() {
            let _ = child.start_kill();
        }
    }

    fn end_session(&self, ctl: &mut ControlState) {
        if ctl.ws_tx.take().is_none() {
            return;
        }
        // Advance on disconnect, before any replacement session can be used.
        ctl.session_id = ctl.session_id.wrapping_add(1);
        self.update_status(|s| {
            s.logged_in = false;
            s.is_active = false;
            s.stream_quality.clear();
        });
        let _ = self.events_tx.send(SessionEvent {
            session_id: ctl.session_id,
            event: SoloistEvent::Disconnected,
        });
    }

    async fn stop_locked(&self) {
        self.request_stop(&mut self.control.lock());
        let mut task = self.supervisor_task.lock().await;
        if let Some(handle) = task.as_mut() {
            let _ = handle.await;
            *task = None;
        }
        // A stopped supervisor may have dispatched extraction to the blocking
        // pool. Don't let it race the next lifecycle operation.
        let _install = self.binary_install.lock().await;
    }

    /// Holds the lifecycle lock so a backend change cannot restart the daemon
    /// halfway through audio cache deletion.
    pub(crate) async fn with_cache_stopped<T, F: Future<Output = T>>(
        self: &Arc<Self>,
        clear: F,
    ) -> T {
        let _op = self.op_lock.lock().await;
        self.stop_locked().await;
        let result = clear.await;
        let status = self.status();
        if status.enabled && status.has_api_key {
            self.start_supervisor_locked().await;
        }
        result
    }

    async fn fetch_archive(&self, url: &str, phase: &str) -> Result<(Vec<u8>, Option<String>), String> {
        self.update_status(|s| {
            s.state = phase.to_owned();
            s.error.clear();
        });
        log::info(&format!("downloading Spotify Soloist from {url}"));
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| format!("Could not download Spotify Soloist: {e}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "Spotify Soloist download returned HTTP {}",
                response.status().as_u16()
            ));
        }
        let release_tag = response_release_tag(&response);
        let bytes = response
            .bytes()
            .await
            .map_err(|e| format!("Could not read Spotify Soloist download: {e}"))?;
        Ok((bytes.to_vec(), release_tag))
    }

    async fn download_and_extract(&self, phase: &str) -> Result<String, String> {
        let build = platform_build()
            .ok_or_else(|| "Spotify Soloist has no official build for this platform.".to_owned())?;
        let (bytes, release_tag) = self.fetch_archive(build.url, phase).await?;
        let dest = self.paths.binary.clone();
        let binary_name = build.binary_name;
        let tag_path = self.paths.release_tag_path();
        let install = Arc::clone(&self.binary_install).lock_owned().await;
        let version = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let _install = install;
            extract_binary_from_archive(&bytes, binary_name, &dest)?;
            if let Some(tag) = release_tag {
                let _ = std::fs::write(tag_path, tag);
            }
            Ok(probe_version_sync(&dest).unwrap_or_default())
        })
        .await
        .map_err(|e| format!("Soloist extraction task failed: {e}"))??;
        log::info(&format!("installed Spotify Soloist: {version}"));
        self.update_status(|s| {
            s.installed = true;
            s.version = version.clone();
            s.error.clear();
        });
        Ok(version)
    }

    async fn ensure_key_applied(&self) -> Result<(), String> {
        if self.paths.key_marker_path().is_file() {
            return Ok(());
        }
        let key = vault_blocking("Soloist credential read failed", load_api_key_sync)
            .await?
            .ok_or_else(|| {
                "No Spotify Soloist API key saved. Paste your key in Settings.".to_owned()
            })?;
        apply_api_key_to_data_dir(
            &self.paths.binary,
            &self.paths.data_dir,
            &self.paths.key_marker_path(),
            &key,
        )
        .await
    }

    async fn start_supervisor_locked(self: &Arc<Self>) {
        self.start_task_locked(Self::run_supervisor).await;
    }

    async fn start_task_locked<F: Future<Output = ()> + Send + 'static>(
        self: &Arc<Self>,
        run: impl FnOnce(Arc<Self>) -> F,
    ) {
        self.stop_locked().await;
        let mut task = self.supervisor_task.lock().await;
        let mut ctl = self.control.lock();
        if ctl.closed {
            return;
        }
        let (stop_tx, mut stop_rx) = watch::channel(false);
        ctl.stop_tx = Some(stop_tx);
        let run = run(Arc::clone(self));
        let manager = Arc::clone(self);
        *task = Some(tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {}
                _ = run => {}
            }
            manager.end_session(&mut manager.control.lock());
            manager.kill_child().await;
        }));
    }

    async fn run_supervisor(self: Arc<Self>) {
        if !self.paths.binary.is_file() {
            if let Err(error) = self.download_and_extract("downloading").await {
                log::error(&format!("Soloist download failed: {error}"));
                self.update_status(|s| {
                    s.state = "error".to_owned();
                    s.error = error;
                });
                return;
            }
        } else if self.status.lock().version.is_empty() {
            let bin = self.paths.binary.clone();
            if let Ok(Some(version)) = tokio::task::spawn_blocking(move || probe_version_sync(&bin)).await {
                self.update_status(|s| {
                    s.installed = true;
                    s.version = version;
                });
            }
        }
        if let Err(error) = self.ensure_key_applied().await {
            log::error(&format!("Soloist key setup failed: {error}"));
            self.update_status(|s| {
                s.state = "error".to_owned();
                s.error = error;
            });
            return;
        }

        let mut crash_count: u32 = 0;
        let mut updated_for_expiry = false;

        loop {
            self.update_status(|s| {
                s.state = "starting".to_owned();
                s.logged_in = false;
                s.is_active = false;
                s.error.clear();
            });

            if let Err(e) = tokio::fs::create_dir_all(&self.paths.data_dir).await {
                self.set_supervisor_error(format!("Could not create Soloist data dir: {e}"));
                return;
            }
            if let Err(e) = tokio::fs::create_dir_all(&self.paths.cache_dir).await {
                self.set_supervisor_error(format!("Could not create Soloist cache dir: {e}"));
                return;
            }
            let _ = tokio::fs::remove_file(self.paths.ws_addr_path()).await;
            let _ = tokio::fs::remove_file(self.paths.ws_port_path()).await;

            let cache_mb = clamp_cache_size_mb(self.cache_limit_mb.load(Ordering::Relaxed));
            let initial_vol = self.initial_volume.load(Ordering::Relaxed).min(100);

            let mut cmd = tokio::process::Command::new(&self.paths.binary);
            cmd.arg("-n")
                .arg(DEFAULT_DEVICE_NAME)
                .arg("-D")
                .arg(&self.paths.data_dir)
                .arg("-C")
                .arg(&self.paths.cache_dir)
                .arg("-z")
                .arg(cache_mb.to_string())
                .arg("-i")
                .arg(initial_vol.to_string())
                .arg("-w")
                .arg("127.0.0.1:0")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            configure_hidden(&mut cmd);

            let (stdout, stderr) = {
                let mut ctl = self.control.lock();
                if ctl.stopping() {
                    return;
                }
                let mut child = match cmd.spawn() {
                    Ok(child) => child,
                    Err(error) => {
                        self.set_supervisor_error(format!("Could not start Spotify Soloist: {error}"));
                        return;
                    }
                };
                self.connect_device.send_replace(None);
                let pipes = (child.stdout.take(), child.stderr.take());
                ctl.child = Some(child);
                pipes
            };

            let last_stderr = Arc::new(Mutex::new(String::new()));
            if let Some(stderr) = stderr {
                let last = Arc::clone(&last_stderr);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stderr).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            log::warn(&format!("soloist: {trimmed}"));
                            *last.lock() = trimmed.to_owned();
                        }
                    }
                });
            }
            if let Some(stdout) = stdout {
                let connect_device = self.connect_device.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stdout).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            log::info(&format!("soloist: {trimmed}"));
                            if let Some(id) = ready_device_id(trimmed) {
                                connect_device.send_replace(Some(id.to_owned()));
                            }
                        }
                    }
                });
            }

            match self.wait_for_ws_endpoint().await {
                WsDiscovery::Exited(code) => {
                    if self.control.lock().stopping() {
                        return;
                    }
                    if code == Some(EXPIRED_EXIT_CODE) && !updated_for_expiry {
                        log::info("Spotify Soloist build expired (exit code 10); updating automatically");
                        updated_for_expiry = true;
                        match self.download_and_extract("updating").await {
                            Ok(_) => continue,
                            Err(error) => {
                                self.set_supervisor_error(error);
                                return;
                            }
                        }
                    }
                    let detail = last_stderr.lock().clone();
                    let message = if detail.is_empty() {
                        format!("Spotify Soloist exited unexpectedly (code {:?}).", code)
                    } else {
                        format!("Spotify Soloist stopped: {detail}")
                    };
                    if code == Some(1) {
                        // Exit code 1 typically indicates a configuration or API-key error;
                        // surface it immediately rather than looping.
                        self.set_supervisor_error(message);
                        return;
                    }
                    crash_count += 1;
                    if crash_count > MAX_CRASH_RETRIES {
                        self.set_supervisor_error(message);
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(u64::from(crash_count) * 2)).await;
                    continue;
                }
                WsDiscovery::TimedOut => {
                    self.set_supervisor_error(
                        "Spotify Soloist started but did not open its local WebSocket API."
                            .to_owned(),
                    );
                    return;
                }
                WsDiscovery::Ready(ws_url) => {
                    log::info(&format!("connecting to Spotify Soloist at {ws_url}"));
                    let session_started = Instant::now();
                    self.run_ws_session(&ws_url).await;
                    {
                        let mut ctl = self.control.lock();
                        self.end_session(&mut ctl);
                        if ctl.stopping() {
                            return;
                        }
                    }
                    if session_started.elapsed() >= Duration::from_secs(5) {
                        crash_count = 0;
                    }

                    // Give an exiting daemon (e.g., 90-day expiry exit code 10) a brief
                    // window to finish exiting before forcefully killing it.
                    let exit_code = self.wait_for_child_exit().await;

                    if let Some(code) = exit_code {
                        if code == Some(EXPIRED_EXIT_CODE) && !updated_for_expiry {
                            log::info("Spotify Soloist build expired; updating automatically");
                            updated_for_expiry = true;
                            match self.download_and_extract("updating").await {
                                Ok(_) => continue,
                                Err(error) => {
                                    self.set_supervisor_error(error);
                                    return;
                                }
                            }
                        }
                        crash_count += 1;
                        if crash_count > MAX_CRASH_RETRIES {
                            let detail = last_stderr.lock().clone();
                            self.set_supervisor_error(if detail.is_empty() {
                                format!("Spotify Soloist exited (code {:?}).", code)
                            } else {
                                format!("Spotify Soloist stopped: {detail}")
                            });
                            return;
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    } else {
                        // Daemon is still running; terminate and restart cleanly.
                        {
                            let mut ctl = self.control.lock();
                            if let Some(proc) = ctl.child.as_mut() {
                                let _ = proc.start_kill();
                            }
                        }
                        if self.wait_for_child_exit().await.is_none() {
                            self.set_supervisor_error("Could not stop Spotify Soloist after losing its local API.".to_owned());
                            return;
                        }
                        crash_count += 1;
                        if crash_count > MAX_CRASH_RETRIES {
                            self.set_supervisor_error(
                                "Lost connection to Spotify Soloist local API.".to_owned(),
                            );
                            return;
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
    }

    fn set_supervisor_error(&self, error: String) {
        self.update_status(|s| {
            s.state = "error".to_owned();
            s.logged_in = false;
            s.is_active = false;
            s.error = error;
        });
    }

    async fn kill_child(&self) {
        self.connect_device.send_replace(None);
        let child = {
            let mut ctl = self.control.lock();
            // Never take a live child out of reach of synchronous shutdown
            // without first terminating it through the owned process handle.
            if let Some(proc) = ctl.child.as_mut() {
                let _ = proc.start_kill();
            }
            ctl.child.take()
        };
        if let Some(mut proc) = child {
            let _ = proc.wait().await;
        }
        let _ = tokio::fs::remove_file(self.paths.ws_addr_path()).await;
        let _ = tokio::fs::remove_file(self.paths.ws_port_path()).await;
    }

    fn reap_child_if_exited(&self) -> Option<Option<i32>> {
        let mut ctl = self.control.lock();
        let status = ctl.child.as_mut()?.try_wait().ok()??;
        ctl.child = None;
        Some(status.code())
    }

    async fn wait_for_child_exit(&self) -> Option<Option<i32>> {
        let deadline = Instant::now() + Duration::from_millis(300);
        loop {
            if let Some(code) = self.reap_child_if_exited() {
                return Some(code);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(WS_DISCOVERY_POLL).await;
        }
    }

    async fn wait_for_ws_endpoint(&self) -> WsDiscovery {
        let deadline = Instant::now() + WS_DISCOVERY_TIMEOUT;
        loop {
            if let (Ok(addr), Ok(port)) = (
                tokio::fs::read_to_string(self.paths.ws_addr_path()).await,
                tokio::fs::read_to_string(self.paths.ws_port_path()).await,
            ) {
                let addr = addr.trim();
                let port: u16 = port.trim().parse().unwrap_or(0);
                if !addr.is_empty() && port > 0 {
                    return WsDiscovery::Ready(format!("ws://{addr}:{port}"));
                }
            }
            if let Some(code) = self.reap_child_if_exited() {
                return WsDiscovery::Exited(code);
            }
            if Instant::now() >= deadline {
                return WsDiscovery::TimedOut;
            }
            tokio::time::sleep(WS_DISCOVERY_POLL).await;
        }
    }

    async fn run_ws_session(&self, ws_url: &str) {
        let mut stream = None;
        for attempt in 0..5u8 {
            match tokio_tungstenite::connect_async(ws_url).await {
                Ok((ws, _)) => {
                    stream = Some(ws);
                    break;
                }
                Err(error) => {
                    if attempt == 4 {
                        log::warn(&format!("could not connect to Soloist WebSocket {ws_url}: {error}"));
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(80)).await;
                }
            }
        }
        let Some(stream) = stream else {
            return;
        };

        let (mut write, mut read) = stream.split();
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SoloistCommand>(64);
        {
            let mut ctl = self.control.lock();
            if ctl.stopping() {
                return;
            }
            ctl.ws_tx = Some(cmd_tx);
        }

        // Request auth_state proactively (Soloist also sends it on connect).
        let _ = write
            .send(Message::Text(
                encode_commands(&SoloistCommand::GetAuthState)
                    .into_iter()
                    .next()
                    .unwrap_or_default()
                    .into(),
            ))
            .await;

        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { return; };
                    for frame in encode_commands(&cmd) {
                        if write.send(Message::Text(frame.into())).await.is_err() {
                            return;
                        }
                    }
                }
                incoming = read.next() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            if let Some(event) = parse_event(&text) {
                                // Entries can outlive the session that queued them.
                                let logged_in = matches!(event, SoloistEvent::AuthState { logged_in: true, .. });
                                {
                                    let ctl = self.control.lock();
                                    if ctl.stopping() {
                                        return;
                                    }
                                    self.apply_event_to_status(&event);
                                    let _ = self.events_tx.send(SessionEvent {
                                        session_id: ctl.session_id,
                                        event,
                                    });
                                }
                                if logged_in {
                                    for frame in encode_commands(&SoloistCommand::GetQueue) {
                                        if write.send(Message::Text(frame.into())).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = write.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                        Some(Ok(_)) => {}
                    }
                }
            }
        }
    }

    fn apply_event_to_status(&self, event: &SoloistEvent) {
        match event {
            SoloistEvent::AuthState {
                logged_in,
                is_active,
                device_name,
            } => {
                self.update_status(|s| {
                    s.logged_in = *logged_in;
                    s.is_active = *is_active;
                    if !device_name.is_empty() {
                        s.device_name = device_name.clone();
                    }
                    s.error.clear();
                    s.state = if *logged_in {
                        "ready".to_owned()
                    } else {
                        "needs_pairing".to_owned()
                    };
                });
            }
            SoloistEvent::DeviceChanged {
                is_active,
                device_name,
            } => {
                self.update_status(|s| {
                    s.is_active = *is_active;
                    if !device_name.is_empty() {
                        s.device_name = device_name.clone();
                    }
                });
            }
            SoloistEvent::PlaybackState(snapshot) => {
                self.update_status(|s| {
                    s.logged_in = true;
                    s.is_active = snapshot.is_active;
                    s.stream_quality.clone_from(&snapshot.stream_quality);
                    s.state = "ready".to_owned();
                    s.error.clear();
                });
            }
            _ => {}
        }
    }

    /// Runs the real session lifecycle against a local test WebSocket.
    #[cfg(test)]
    pub(crate) async fn connect_ws_for_test(self: &Arc<Self>, ws_url: String) {
        let _op = self.op_lock.lock().await;
        self.start_task_locked(move |manager| async move {
            manager.run_ws_session(&ws_url).await;
        }).await;
        for _ in 0..40 {
            if self.is_connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn response_release_tag(response: &reqwest::Response) -> Option<String> {
    if let Some(etag) = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("etag:{etag}"));
    }
    response
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|lm| format!("lm:{lm}"))
}

enum WsDiscovery {
    Ready(String),
    Exited(Option<i32>),
    TimedOut,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn encodes_every_soloist_wire_command_accurately() {
        assert_eq!(
            encode_commands(&SoloistCommand::Play),
            vec![r#"{"command":"play","type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::PlayUri("spotify:track:abc".into())),
            vec![r#"{"command":"play","type":"command","uri":"spotify:track:abc"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::Pause),
            vec![r#"{"command":"pause","type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::Seek(42_500)),
            vec![r#"{"command":"seek","position_ms":42500,"type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetVolume(150)),
            vec![r#"{"command":"set_volume","type":"command","volume":100}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetShuffle(true)),
            vec![r#"{"command":"set_shuffle","enabled":true,"type":"command"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::AddToQueue("spotify:track:xyz".into())),
            vec![r#"{"command":"add_to_queue","type":"command","uri":"spotify:track:xyz"}"#]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetRepeat("off".into())),
            vec![
                r#"{"command":"set_repeat_track","enabled":false,"type":"command"}"#,
                r#"{"command":"set_repeat_context","enabled":false,"type":"command"}"#,
            ]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetRepeat("context".into())),
            vec![
                r#"{"command":"set_repeat_track","enabled":false,"type":"command"}"#,
                r#"{"command":"set_repeat_context","enabled":true,"type":"command"}"#,
            ]
        );
        assert_eq!(
            encode_commands(&SoloistCommand::SetRepeat("track".into())),
            vec![
                r#"{"command":"set_repeat_context","enabled":false,"type":"command"}"#,
                r#"{"command":"set_repeat_track","enabled":true,"type":"command"}"#,
            ]
        );
    }

    #[test]
    fn parses_playback_state_and_entity_into_track() {
        let raw = r#"{
            "type": "playback_state",
            "status": "playing",
            "item": {
                "uri": "spotify:track:2JRo0gjbX4GrCqBYdRohoo",
                "entity_type": "track",
                "decorations": {
                    "identity": { "name": "My Song" },
                    "visual_identity": {
                        "cover": [
                            { "url": "https://i.scdn.co/small", "size": "small" },
                            { "url": "https://i.scdn.co/large", "size": "large" }
                        ]
                    },
                    "parent": {
                        "entity": {
                            "uri": "spotify:album:4aawyAB9vmqN3uQ7FjRGTy",
                            "entity_type": "album",
                            "decorations": { "identity": { "name": "Album Name" } }
                        }
                    },
                    "creators": [
                        {
                            "entity": {
                                "uri": "spotify:artist:12345",
                                "entity_type": "artist",
                                "decorations": { "identity": { "name": "Artist One" } }
                            }
                        }
                    ],
                    "playback": { "duration_ms": 210000, "content_ratings": ["explicit"] }
                }
            },
            "context": {
                "uri": "spotify:playlist:37i9dQZF1DXcBWIGoYBM5M",
                "entity_type": "playlist"
            },
            "position": { "position_ms": 45000, "timestamp_ms": 0, "speed": 1.0 },
            "volume": 65,
            "is_active": true,
            "options": { "shuffle": false, "repeat": "context" }
        }"#;

        let event = parse_event(raw).expect("valid playback_state");
        let SoloistEvent::PlaybackState(snap) = event else {
            panic!("expected PlaybackState");
        };
        assert_eq!(snap.status, "playing");
        assert_eq!(snap.volume, 65);
        assert!(snap.is_active);
        assert_eq!(snap.repeat, "context");
        assert_eq!(snap.position.position_ms, 45_000);

        let track = snap.item.to_track().expect("track conversion");
        assert_eq!(track.id, "2JRo0gjbX4GrCqBYdRohoo");
        assert_eq!(track.name, "My Song");
        assert_eq!(track.cover_url, "https://i.scdn.co/large");
        assert_eq!(track.album_id, "4aawyAB9vmqN3uQ7FjRGTy");
        assert_eq!(track.album_name, "Album Name");
        assert_eq!(track.artist_names, vec!["Artist One"]);
        assert_eq!(track.artist_ids, vec!["12345"]);
        assert_eq!(track.duration_ms, 210_000);
        assert!(snap.item.explicit);
    }

    #[test]
    fn parses_granular_events() {
        assert_eq!(
            parse_event(r#"{"type":"auth_state","logged_in":false,"is_active":false,"device_name":"Spotifine"}"#),
            Some(SoloistEvent::AuthState {
                logged_in: false,
                is_active: false,
                device_name: "Spotifine".into(),
            })
        );
        assert_eq!(
            parse_event(r#"{"type":"playback_changed","status":"paused"}"#),
            Some(SoloistEvent::PlaybackChanged {
                status: "paused".into()
            })
        );
        assert_eq!(
            parse_event(r#"{"type":"volume_changed","volume":42}"#),
            Some(SoloistEvent::VolumeChanged { volume: 42 })
        );
        assert_eq!(
            parse_event(r#"{"type":"options_changed","options":{"shuffle":true,"repeat":"track"}}"#),
            Some(SoloistEvent::OptionsChanged {
                shuffle: true,
                repeat: "track".into()
            })
        );
        assert_eq!(
            parse_event(r#"{"type":"error","message":"Not logged in"}"#),
            Some(SoloistEvent::Error {
                message: "Not logged in".into()
            })
        );
    }

    #[test]
    fn queue_events_keep_only_soloists_own_queue() {
        let event = parse_event(r#"{"type":"queue_changed","previous":[],"upcoming":[
            {"uid":"1","source":"queue","item":{"uri":"spotify:track:a"}},
            {"uid":"2","source":"context","item":{"uri":"spotify:track:b"}},
            {"uid":"3","source":"autoplay","item":{"uri":"spotify:track:c"}}]}"#);
        assert_eq!(event, Some(SoloistEvent::QueueChanged { queued: vec!["spotify:track:a".into()] }));
        assert_eq!(encode_commands(&SoloistCommand::SkipNext), [r#"{"command":"skip_next","type":"command"}"#]);
    }

    #[test]
    fn reads_the_stream_quality_and_the_connect_device_id() {
        let quality = |json: &str| stream_quality(Some(&serde_json::from_str(json).unwrap()));
        assert_eq!(quality(r#"{"tier":"lossless","source_bit_depth":24}"#), "Lossless 24-bit");
        assert_eq!(quality(r#"{"tier":"very_high","source_bit_depth":null}"#), "Very high");
        assert_eq!(quality(r#"{"tier":"unknown"}"#), "");
        assert_eq!(stream_quality(None), "");
        assert_eq!(
            ready_device_id("2026-12-25 19:06:42.622: ready, device_name=My device_id=x device_id=01234567-89ab-cdef-0123-456789abcdef"),
            Some("01234567-89ab-cdef-0123-456789abcdef"),
        );
        assert_eq!(ready_device_id("2026-12-25 19:06:42.622: became active device"), None);
    }

    #[test]
    fn clamps_cache_size_and_validates_api_key() {
        assert_eq!(clamp_cache_size_mb(0), 0);
        assert_eq!(clamp_cache_size_mb(1), 100);
        assert_eq!(clamp_cache_size_mb(99), 100);
        assert_eq!(clamp_cache_size_mb(1024), 1024);

        assert!(validate_api_key("").is_err());
        assert!(validate_api_key("short").is_err());
        assert!(validate_api_key("has space in key 123456").is_err());
        assert_eq!(
            validate_api_key("  valid_api_key_1234567890  ").unwrap(),
            "valid_api_key_1234567890"
        );
    }

    #[cfg(windows)]
    #[test]
    fn extracts_windows_zip_archive() {
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file("CHANGELOG.md", options).unwrap();
            writer.write_all(b"changelog").unwrap();
            writer.start_file("soloist.exe", options).unwrap();
            writer.write_all(b"MZ-fake-soloist-binary").unwrap();
            writer.finish().unwrap();
        }
        let dir = std::env::temp_dir().join(format!(
            "spotifine-soloist-zip-test-{}",
            std::process::id()
        ));
        let dest = dir.join("bin").join("soloist.exe");
        extract_binary_from_archive(buf.get_ref(), "soloist.exe", &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZ-fake-soloist-binary");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn websocket_client_handles_pairing_state_and_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let received_srv = Arc::clone(&received);

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let (mut write, mut read) = ws.split();

            // First emit unpaired auth_state, then paired auth_state + playback_state.
            write
                .send(Message::Text(
                    json!({
                        "type": "auth_state",
                        "logged_in": false,
                        "is_active": false,
                        "device_name": "Spotifine"
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();

            // Wait for get_auth_state + 3 test commands (play_uri, set_repeat (2 frames)).
            let mut count = 0usize;
            while let Some(Ok(Message::Text(text))) = read.next().await {
                let parsed: Value = serde_json::from_str(&text).unwrap();
                received_srv.lock().push(parsed.clone());
                count += 1;
                if count == 1 {
                    write
                        .send(Message::Text(
                            json!({
                                "type": "auth_state",
                                "logged_in": true,
                                "is_active": true,
                                "device_name": "Spotifine"
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                }
                if count >= 5 {
                    break;
                }
            }
        });

        let root = std::env::temp_dir().join(format!(
            "spotifine-soloist-ws-test-{}",
            std::process::id()
        ));
        let manager = SoloistManager::new(root.clone(), 1024);
        let mut events = manager.subscribe_events();
        manager.connect_ws_for_test(format!("ws://{addr}")).await;

        // First auth_state (unpaired)
        let first = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            first.event,
            SoloistEvent::AuthState {
                logged_in: false,
                ..
            }
        ));

        // Second auth_state (paired)
        let second = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            second.event,
            SoloistEvent::AuthState {
                logged_in: true,
                is_active: true,
                ..
            }
        ));
        assert_eq!(manager.status().state, "ready");

        manager
            .send(manager.session_id(), SoloistCommand::PlayUri("spotify:track:abc123".into()))
            .await
            .unwrap();
        manager
            .send(manager.session_id(), SoloistCommand::SetRepeat("track".into()))
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        manager.stop_locked().await;

        let frames = received.lock().clone();
        assert_eq!(frames[0]["command"], "get_auth_state");
        assert_eq!(frames[1]["command"], "get_queue", "signing in reads what an earlier session left queued");
        assert_eq!(frames[2]["command"], "play");
        assert_eq!(frames[2]["uri"], "spotify:track:abc123");
        assert_eq!(frames[3]["command"], "set_repeat_context");
        assert_eq!(frames[3]["enabled"], false);
        assert_eq!(frames[4]["command"], "set_repeat_track");
        assert_eq!(frames[4]["enabled"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn early_daemon_exit_leaves_no_child_for_shutdown() {
        let root = std::env::temp_dir().join(format!("spotifine-soloist-early-exit-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
        cmd.arg("--list").stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
        configure_hidden(&mut cmd);
        manager.control.lock().child = Some(cmd.spawn().unwrap());

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), manager.wait_for_ws_endpoint()).await.unwrap(),
            WsDiscovery::Exited(Some(0))
        ));
        assert!(manager.control.lock().child.is_none(), "endpoint discovery reaped the owned process");
        manager.shutdown_sync();
    }

    #[tokio::test]
    async fn websocket_stop_and_close_emit_one_disconnect_and_fence_old_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (close_tx, close_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut first = tokio_tungstenite::accept_async(tcp).await.unwrap();
            close_rx.await.unwrap();
            let _ = first.close(None).await;

            let (tcp, _) = listener.accept().await.unwrap();
            let mut second = tokio_tungstenite::accept_async(tcp).await.unwrap();
            second.next().await.unwrap().unwrap(); // get_auth_state
            let frame = second.next().await.unwrap().unwrap().into_text().unwrap();
            let command: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(command["uri"], "spotify:track:current");
        });
        let root = std::env::temp_dir().join(format!("spotifine-soloist-stop-{}", std::process::id()));
        let manager = SoloistManager::new(root, 1024);
        let mut events = manager.subscribe_events();
        manager.connect_ws_for_test(url.clone()).await;
        let first = manager.session_id();
        close_tx.send(()).unwrap();
        manager.stop_locked().await;

        let disconnected = events.try_recv().unwrap();
        assert_eq!(disconnected.event, SoloistEvent::Disconnected);
        assert!(events.try_recv().is_err(), "close and stop must not end the same session twice");

        manager.connect_ws_for_test(url).await;
        assert!(manager.send(first, SoloistCommand::Play).await.is_err());
        manager.send(disconnected.session_id, SoloistCommand::PlayUri("spotify:track:current".into())).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
        manager.stop_locked().await;
    }
}
