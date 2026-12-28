//! Playback settings Spotify keeps on its servers per Connect device: the ones
//! its own apps change in the device menu. Soloist follows them.

use bytes::Bytes;
use http::{Method, Request};
use librespot_core::Session;
use serde_json::{Value, json};

const WRITE_PATH: &str =
    "/playback-settings/spotify.playbacksettings.PlaybackSettingsService/WriteDeviceValue";

/// Fields to change on one device; `None` leaves a field as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceSettings {
    /// Spotify's quality level: 0 clears the choice, 6 is lossless.
    pub audio_quality: Option<u8>,
    pub normalize: Option<bool>,
}

impl DeviceSettings {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn request(&self, device_id: &str) -> Value {
        let mut fields = Vec::new();
        if let Some(level) = self.audio_quality {
            fields.push(json!({"id": "AUDIO_QUALITY", "value": {"int_value": level}}));
        }
        if let Some(enabled) = self.normalize {
            fields.push(json!({"id": "NORMALIZE", "value": {"bool_value": enabled}}));
        }
        json!({"device_descriptor": {"device_id": device_id}, "field": fields})
    }
}

pub async fn write(session: &Session, device_id: &str, settings: &DeviceSettings) -> Result<(), String> {
    let failed = |error: librespot_core::Error| format!("Spotify did not save the playback settings: {error}");
    // SpClient adds a query string to every request, which this service answers with 404.
    let base = session.spclient().base_url().await.map_err(failed)?;
    let token = session.login5().auth_token().await.map_err(failed)?;
    let client_token = session.spclient().client_token().await.map_err(failed)?;
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{base}{WRITE_PATH}"))
        .header("Content-Type", "application/json")
        .header("Authorization", format!("{} {}", token.token_type, token.access_token))
        .header("client-token", client_token)
        .body(Bytes::from(settings.request(device_id).to_string()))
        .map_err(|error| format!("Could not build the playback settings request: {error}"))?;
    session.http_client().request_body(request).await.map_err(failed)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_changed_fields_are_sent_for_the_named_device() {
        assert!(DeviceSettings::default().is_empty());
        let both = DeviceSettings { audio_quality: Some(6), normalize: Some(false) };
        assert_eq!(both.request("dev"), json!({
            "device_descriptor": {"device_id": "dev"},
            "field": [
                {"id": "AUDIO_QUALITY", "value": {"int_value": 6}},
                {"id": "NORMALIZE", "value": {"bool_value": false}},
            ],
        }));
        let one = DeviceSettings { normalize: Some(true), ..Default::default() };
        assert_eq!(one.request("dev")["field"], json!([{"id": "NORMALIZE", "value": {"bool_value": true}}]));
    }
}
