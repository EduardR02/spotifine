//! Followed artists read over spclient (`GET /user-profile-view/v3/profile/{user}/following`).
//!
//! Entries are filtered to `spotify:artist:` URIs (profile collections can include user rows)
//! and `image_url` is already an HTTPS URL passed through verbatim.

use http::Method;
use librespot_core::Session;
use serde::Deserialize;

use crate::types::Artist;

const ARTIST_URI_PREFIX: &str = "spotify:artist:";

#[derive(Debug, Default, Deserialize)]
struct FollowingResponse {
    #[serde(default)]
    profiles: Vec<FollowedProfile>,
}

#[derive(Debug, Default, Deserialize)]
struct FollowedProfile {
    #[serde(default)]
    uri: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    image_url: String,
}

fn parse_following(payload: &[u8]) -> Result<Vec<Artist>, String> {
    let parsed: FollowingResponse = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable followed-artists response: {error}"))?;
    Ok(parsed
        .profiles
        .into_iter()
        .filter_map(|profile| {
            let id = profile.uri.strip_prefix(ARTIST_URI_PREFIX)?.trim();
            if id.is_empty() {
                return None;
            }
            Some(Artist {
                id: id.to_owned(),
                uri: profile.uri.clone(),
                name: profile.name,
                cover_url: profile.image_url,
            })
        })
        .collect())
}

/// Every artist the signed-in account follows, in the service's own order.
pub async fn followed_artists(session: &Session) -> Result<Vec<Artist>, String> {
    let user = crate::browse::profile_username_path(&session.username())?;
    let endpoint = format!("/user-profile-view/v3/profile/{user}/following");
    let payload = crate::browse::spclient_read(|| async {
        session.spclient().request(&Method::GET, &endpoint, None, None).await
    })
    .await
    .map_err(|error| format!("followed-artists request failed: {error}"))?;
    parse_following(&payload)
}

#[cfg(test)]
mod tests {
    use super::parse_following;

    #[test]
    fn live_response_shape_and_filtering() {
        let payload = br#"{
          "profiles": [
            {
              "uri": "spotify:artist:788qKGMEh4hfYUTy8yANRC",
              "name": "Conrad.",
              "image_url": "https://i.scdn.co/image/ab676161000051741cee0c15e2748fdabccab112",
              "followers_count": 14954,
              "is_following": true
            },
            {
              "uri": "spotify:artist:0TnOYISbd1XYRBk9myaseg",
              "name": "Pitbull",
              "image_url": "https://i.scdn.co/image/ab6761610000517412345678",
              "followers_count": 12000000,
              "is_following": true
            }
          ]
        }"#;
        let artists = parse_following(payload).unwrap();
        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].id, "788qKGMEh4hfYUTy8yANRC");
        assert_eq!(artists[0].uri, "spotify:artist:788qKGMEh4hfYUTy8yANRC");
        assert_eq!(artists[0].name, "Conrad.");
        assert_eq!(
            artists[0].cover_url,
            "https://i.scdn.co/image/ab676161000051741cee0c15e2748fdabccab112",
        );
        assert_eq!(artists[1].id, "0TnOYISbd1XYRBk9myaseg");

        let mixed = br#"{
          "profiles": [
            {"uri": "spotify:user:someone", "name": "A Person", "image_url": ""},
            {"uri": "spotify:artist:ar1", "name": "Artist One", "image_url": "https://art"},
            {"uri": "", "name": "Nothing", "image_url": ""},
            {"uri": "spotify:artist:", "name": "Prefix only", "image_url": ""}
          ]
        }"#;
        let artists = parse_following(mixed).unwrap();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].id, "ar1");

        let thin = parse_following(br#"{"profiles":[{"uri":"spotify:artist:ar2"}]}"#).unwrap();
        assert_eq!(thin.len(), 1);
        assert_eq!(thin[0].id, "ar2");
        assert!(thin[0].name.is_empty() && thin[0].cover_url.is_empty());

        assert!(parse_following(br#"{"profiles":[]}"#).unwrap().is_empty());
        assert!(parse_following(br#"{}"#).unwrap().is_empty());
        assert!(parse_following(br#"not json"#).is_err());
    }
}
