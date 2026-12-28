//! Soloist's audio quality and volume normalization. Its local API has neither;
//! Spotify stores both per Connect device, so they are written there, for our
//! own Soloist only. Each choice is sent once: a later change made in a Spotify
//! app stays until the setting here changes again.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use renderer_engine::playback_settings::{self, DeviceSettings};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use crate::app::{load_app_settings, soloist_dir, update_app_settings_async, AppSettings};
use crate::engine_host::EngineHost;
use crate::log;
use crate::soloist::SoloistManager;

const STORED_FILE: &str = "playback-settings.json";
const SYNC_ATTEMPTS: u32 = 5;
const SYNC_RETRY: Duration = Duration::from_secs(10);

static WRITES: AsyncMutex<()> = AsyncMutex::const_new(());

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoloistQuality {
    /// Whatever the Spotify app chose for this device.
    #[default]
    Auto,
    Normal,
    High,
    VeryHigh,
    Lossless,
}

impl SoloistQuality {
    fn level(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Normal => 2,
            Self::High => 3,
            Self::VeryHigh => 4,
            Self::Lossless => 6,
        }
    }
}

/// What Spotify last accepted from us.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    account: String,
    device: String,
    quality: SoloistQuality,
    normalisation: bool,
}

fn changes(last: Option<&Stored>, next: &Stored) -> DeviceSettings {
    let last = last.filter(|last| last.account == next.account && last.device == next.device);
    DeviceSettings {
        audio_quality: (last.map_or(SoloistQuality::Auto, |last| last.quality) != next.quality)
            .then(|| next.quality.level()),
        normalize: (last.map(|last| last.normalisation) != Some(next.normalisation))
            .then_some(next.normalisation),
    }
}

fn read_stored(path: &Path) -> Option<Stored> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

async fn push(host: &EngineHost, soloist: &SoloistManager, settings: &AppSettings) -> Result<(), String> {
    let Some(device) = soloist.connect_device_id() else {
        if soloist.is_connected() {
            return Err("Spotify Soloist did not report its device ID, so this could not be saved with Spotify.".to_owned());
        }
        // Not running: the next start sends it.
        return Ok(());
    };
    let session = host.session().await?;
    let next = Stored {
        account: session.username(),
        device,
        quality: settings.soloist_quality,
        normalisation: settings.normalisation,
    };
    let path = soloist_dir().join(STORED_FILE);
    let changes = changes(read_stored(&path).as_ref(), &next);
    if changes.is_empty() {
        return Ok(());
    }
    playback_settings::write(&session, &next.device, &changes).await?;
    log::info(&format!("saved Soloist playback settings with Spotify: {changes:?}"));
    let bytes = serde_json::to_vec(&next).map_err(|error| error.to_string())?;
    if let Err(error) = std::fs::write(&path, bytes) {
        log::warn(&format!("could not note Soloist's playback settings: {error}"));
    }
    Ok(())
}

/// Applies `change`, keeping it only once a running Soloist's side is saved.
pub async fn change(
    host: &EngineHost,
    soloist: &SoloistManager,
    change: impl Fn(&mut AppSettings) + Send + 'static,
) -> Result<AppSettings, String> {
    let _write = WRITES.lock().await;
    let mut wanted = load_app_settings();
    change(&mut wanted);
    push(host, soloist, &wanted).await?;
    update_app_settings_async(change).await
}

/// Sends choices made while Soloist was not running, each time it signs in.
pub async fn watch(host: Arc<EngineHost>, soloist: Arc<SoloistManager>) {
    let mut device = soloist.watch_connect_device();
    while device.changed().await.is_ok() {
        for attempt in 1..=SYNC_ATTEMPTS {
            let result = {
                let _write = WRITES.lock().await;
                push(&host, &soloist, &load_app_settings()).await
            };
            let Err(error) = result else { break; };
            log::warn(&format!("could not save Soloist playback settings (attempt {attempt}): {error}"));
            tokio::time::sleep(SYNC_RETRY).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(quality: SoloistQuality, normalisation: bool) -> Stored {
        Stored { account: "me".into(), device: "dev".into(), quality, normalisation }
    }

    #[test]
    fn a_choice_is_sent_once_and_an_unset_quality_is_left_to_spotify() {
        use SoloistQuality::*;
        let sent = |audio_quality, normalize| DeviceSettings { audio_quality, normalize };
        assert_eq!(changes(None, &stored(Auto, true)), sent(None, Some(true)));
        assert_eq!(changes(None, &stored(Lossless, false)), sent(Some(6), Some(false)));
        assert!(changes(Some(&stored(Lossless, true)), &stored(Lossless, true)).is_empty());
        assert_eq!(changes(Some(&stored(Lossless, true)), &stored(High, true)), sent(Some(3), None));
        assert_eq!(changes(Some(&stored(Lossless, true)), &stored(Auto, true)), sent(Some(0), None));
        // Another account or a re-paired device starts over.
        let other = Stored { device: "new".into(), ..stored(Lossless, true) };
        assert_eq!(changes(Some(&stored(Lossless, true)), &other), sent(Some(6), Some(true)));
        assert_eq!(serde_json::to_string(&VeryHigh).unwrap(), "\"very_high\"");
    }
}
