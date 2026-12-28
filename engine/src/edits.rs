//! Playlist and rootlist mutations over spclient's playlist4 protobuf service.
//!
//! - Playlist edits POST `ListChanges` to `/playlist/v2/playlist/{id}/changes`
//!   against the current `base_revision` (reviewed removals additionally require
//!   it to match the previewed snapshot).
//! - Create POSTs an `OpList` whose `UPDATE_LIST_ATTRIBUTES` op carries the name to
//!   `/playlist/v2/playlist`, then ADDs the URI at the top of
//!   `/playlist/v2/user/{user}/rootlist/changes` (`add_first`).
//! - Follow/unfollow are rootlist ADD (`add_first`) / REM (`items_as_key`) ops.
//! - Folders are `spotify:start-group:{16-hex}:{form-name}` / `spotify:end-group:{16-hex}`
//!   pairs edited positionally against a single-revision rootlist snapshot.
//! - MOV's `to_index` is an insert-before slot in pre-move coordinates.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use http::Method;
use librespot_core::{Session, SpotifyUri};
use librespot_metadata::{Metadata, Playlist as MetadataPlaylist};
use librespot_protocol as protocol;
use protobuf::Message;
use protocol::playlist4_external as p4;
use serde::Deserialize;

use crate::types::{LibraryItem, Playlist};

// ---------------------------------------------------------------------------
// pure op builders (unit-tested)
// ---------------------------------------------------------------------------

enum AddPosition {
    First,
    Last,
    At(usize),
}

fn item(uri: &str) -> p4::Item {
    let mut item = p4::Item::new();
    item.uri = Some(uri.to_owned());
    item
}

fn add_op(items: Vec<p4::Item>, position: AddPosition) -> p4::Op {
    let mut op = p4::Op::new();
    op.set_kind(p4::op::Kind::ADD);
    let mut add = p4::Add::new();
    match position {
        AddPosition::First => add.add_first = Some(true),
        AddPosition::Last => add.add_last = Some(true),
        AddPosition::At(at) => add.from_index = Some(clamp_index(at)),
    }
    add.items = items;
    op.add = protobuf::MessageField::some(add);
    op
}

fn add_tracks_op(uris: &[String]) -> p4::Op {
    add_op(uris.iter().map(|uri| item(uri)).collect(), AddPosition::Last)
}

/// Rootlist ADD placing a playlist at the top (`add_first` avoids racing a stale index).
fn rootlist_add_op(uri: &str) -> p4::Op {
    add_op(vec![item(uri)], AddPosition::First)
}

/// REM op keyed by item URI (`items_as_key`), used for both track removal and unfollow.
fn remove_tracks_op<S: AsRef<str>>(uris: &[S]) -> p4::Op {
    let mut op = p4::Op::new();
    op.set_kind(p4::op::Kind::REM);
    let mut rem = p4::Rem::new();
    rem.items_as_key = Some(true);
    rem.items = uris.iter().map(|uri| item(uri.as_ref())).collect();
    op.rem = protobuf::MessageField::some(rem);
    op
}

/// Converts a final-position target into MOV's pre-move insert-before index.
fn insert_before_index(from: usize, to: usize) -> usize {
    if to > from { to.saturating_add(1) } else { to }
}

fn move_block_op(from: usize, length: usize, to: usize) -> p4::Op {
    let mut op = p4::Op::new();
    op.set_kind(p4::op::Kind::MOV);
    let mut mov = p4::Mov::new();
    mov.from_index = Some(clamp_index(from));
    mov.length = Some(clamp_index(length));
    mov.to_index = Some(clamp_index(to));
    op.mov = protobuf::MessageField::some(mov);
    op
}

fn move_op(from: usize, to: usize) -> p4::Op {
    move_block_op(from, 1, insert_before_index(from, to))
}

fn rename_op(name: &str) -> p4::Op {
    let mut op = p4::Op::new();
    op.set_kind(p4::op::Kind::UPDATE_LIST_ATTRIBUTES);
    let mut attributes = p4::ListAttributes::new();
    attributes.name = Some(name.to_owned());
    let mut partial = p4::ListAttributesPartialState::new();
    partial.values = protobuf::MessageField::some(attributes);
    let mut update = p4::UpdateListAttributes::new();
    update.new_attributes = protobuf::MessageField::some(partial);
    op.update_list_attributes = protobuf::MessageField::some(update);
    op
}

/// The create body: the ops that make an empty list into the wanted one.
fn create_request(name: &str) -> p4::OpList {
    let mut request = p4::OpList::new();
    request.ops.push(rename_op(name));
    request
}

fn clamp_index(index: usize) -> i32 {
    i32::try_from(index).unwrap_or(i32::MAX)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn require_name<'a>(kind: &str, name: &'a str) -> Result<&'a str, String> {
    let name = name.trim();
    if name.is_empty() {
        Err(format!("{kind} name must not be empty"))
    } else {
        Ok(name)
    }
}

// ---------------------------------------------------------------------------
// rootlist folders: pure planners over a snapshot (unit-tested)
// ---------------------------------------------------------------------------

const START_GROUP: &str = "spotify:start-group:";
const END_GROUP: &str = "spotify:end-group:";

#[derive(Clone, Debug, PartialEq)]
struct RootItem {
    uri: String,
    timestamp: Option<i64>,
}

fn group_start_id(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix(START_GROUP)?;
    Some(rest.split_once(':').map_or(rest, |(id, _)| id))
}

fn group_end_id(uri: &str) -> Option<&str> {
    uri.strip_prefix(END_GROUP)
}

fn folder_start_uri(id: &str, name: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
    format!("{START_GROUP}{id}:{encoded}")
}

fn folder_end_uri(id: &str) -> String {
    format!("{END_GROUP}{id}")
}

fn valid_folder_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Inclusive `(start, end)` marker indexes for `id`, matched by nesting depth.
fn folder_span(items: &[RootItem], id: &str) -> Result<(usize, usize), String> {
    let start = items
        .iter()
        .position(|item| group_start_id(&item.uri) == Some(id))
        .ok_or_else(|| "That folder is no longer in your library.".to_owned())?;
    let mut depth = 0usize;
    for (index, item) in items.iter().enumerate().skip(start) {
        if group_start_id(&item.uri).is_some() {
            depth += 1;
        } else if let Some(end) = group_end_id(&item.uri) {
            depth -= 1;
            if depth == 0 {
                return if end == id {
                    Ok((start, index))
                } else {
                    Err("Your library's folders are out of order; reload it and try again.".to_owned())
                };
            }
        }
    }
    Err("Your library's folders are out of order; reload it and try again.".to_owned())
}

/// Matches both canonical `spotify:playlist:{id}` and legacy `spotify:user:{owner}:playlist:{id}`.
fn is_playlist(uri: &str, id: &str) -> bool {
    uri.strip_prefix("spotify:playlist:") == Some(id)
        || uri.rsplit_once(":playlist:").is_some_and(|(_, tail)| tail == id)
}

fn item_span(items: &[RootItem], item: &LibraryItem) -> Result<(usize, usize), String> {
    match item {
        LibraryItem::Playlist { id } => items
            .iter()
            .position(|row| is_playlist(&row.uri, id))
            .map(|index| (index, 1))
            .ok_or_else(|| "That playlist is no longer in your library.".to_owned()),
        LibraryItem::Folder { id } => {
            folder_span(items, id).map(|(start, end)| (start, end - start + 1))
        }
    }
}

/// Start-marker indexes of folders containing `index`, outermost first.
fn ancestors(items: &[RootItem], index: usize) -> Vec<usize> {
    let mut open = Vec::new();
    for (position, item) in items.iter().enumerate().take(index) {
        if group_start_id(&item.uri).is_some() {
            open.push(position);
        } else if group_end_id(&item.uri).is_some() {
            open.pop();
        }
    }
    open
}

fn new_folder_id(items: &[RootItem]) -> String {
    use std::hash::{BuildHasher, Hasher};
    loop {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0),
        );
        let id = format!("{:016x}", hasher.finish());
        if !items.iter().any(|item| group_start_id(&item.uri) == Some(id.as_str())) {
            return id;
        }
    }
}

fn root_item(uri: String, timestamp: Option<i64>) -> p4::Item {
    let mut item = p4::Item::new();
    item.uri = Some(uri);
    if let Some(timestamp) = timestamp {
        let mut attributes = p4::ItemAttributes::new();
        attributes.timestamp = Some(timestamp);
        item.attributes = protobuf::MessageField::some(attributes);
    }
    item
}

fn remove_range_op(from: usize, length: usize, items: Vec<p4::Item>) -> p4::Op {
    let mut op = p4::Op::new();
    op.set_kind(p4::op::Kind::REM);
    let mut rem = p4::Rem::new();
    rem.from_index = Some(clamp_index(from));
    rem.length = Some(clamp_index(length));
    rem.items = items;
    op.rem = protobuf::MessageField::some(rem);
    op
}

fn create_folder_ops(
    items: &[RootItem],
    id: &str,
    name: &str,
    parent: Option<&str>,
    now_ms: i64,
) -> Result<Vec<p4::Op>, String> {
    let name = require_name("folder", name)?;
    if !valid_folder_id(id) || items.iter().any(|item| group_start_id(&item.uri) == Some(id)) {
        return Err("could not mint a new folder id".to_owned());
    }
    let at = match parent {
        Some(parent) => folder_span(items, parent)?.0 + 1,
        None => 0,
    };
    Ok(vec![add_op(
        vec![
            root_item(folder_start_uri(id, name), Some(now_ms)),
            root_item(folder_end_uri(id), Some(now_ms)),
        ],
        AddPosition::At(at),
    )])
}

fn rename_folder_ops(items: &[RootItem], id: &str, name: &str) -> Result<Vec<p4::Op>, String> {
    let name = require_name("folder", name)?;
    let (start, _) = folder_span(items, id)?;
    let uri = folder_start_uri(id, name);
    if items[start].uri == uri {
        return Ok(Vec::new());
    }
    Ok(vec![
        remove_range_op(start, 1, Vec::new()),
        add_op(vec![root_item(uri, items[start].timestamp)], AddPosition::At(start)),
    ])
}

fn delete_folder_ops(items: &[RootItem], id: &str) -> Result<Vec<p4::Op>, String> {
    let (start, end) = folder_span(items, id)?;
    let removed = items[start..=end]
        .iter()
        .map(|item| root_item(item.uri.clone(), None))
        .collect();
    Ok(vec![remove_range_op(start, end - start + 1, removed)])
}

/// Moves a playlist or folder to the top of `folder`, or just after its outermost folder when `None`.
fn move_item_ops(
    items: &[RootItem],
    item: &LibraryItem,
    folder: Option<&str>,
) -> Result<Vec<p4::Op>, String> {
    let (from, length) = item_span(items, item)?;
    let parents = ancestors(items, from);
    let to = match folder {
        Some(folder) => {
            let (start, _) = folder_span(items, folder)?;
            if (from..from + length).contains(&start) {
                return Err("A folder can't go inside itself.".to_owned());
            }
            if parents.last() == Some(&start) {
                return Ok(Vec::new());
            }
            start + 1
        }
        None => {
            let Some(&outermost) = parents.first() else {
                return Ok(Vec::new());
            };
            let outer = group_start_id(&items[outermost].uri).unwrap_or_default();
            folder_span(items, outer)?.1 + 1
        }
    };
    Ok(vec![move_block_op(from, length, to)])
}

fn list_changes(base_revision: &[u8], ops: Vec<p4::Op>) -> p4::ListChanges {
    let mut changes = p4::ListChanges::new();
    changes.base_revision = Some(base_revision.to_vec());
    let mut delta = p4::Delta::new();
    delta.ops = ops;
    changes.deltas.push(delta);
    changes.want_resulting_revisions = Some(true);
    changes
}

fn change_info(session: &Session) -> p4::ChangeInfo {
    let mut info = p4::ChangeInfo::new();
    info.user = Some(session.username().to_owned());
    info.timestamp = Some(now_ms());
    let mut source = p4::SourceInfo::new();
    source.set_client(p4::source_info::Client::CLIENT);
    source.app = Some("spotifine".to_owned());
    info.source = protobuf::MessageField::some(source);
    info
}

// ---------------------------------------------------------------------------
// session-backed operations
// ---------------------------------------------------------------------------

fn playlist_uri(id: &str) -> Result<SpotifyUri, String> {
    SpotifyUri::from_uri(&format!("spotify:playlist:{id}"))
        .map_err(|error| format!("invalid playlist id: {error}"))
}

async fn playlist_revision(session: &Session, id: &str) -> Result<Vec<u8>, String> {
    let uri = playlist_uri(id)?;
    let playlist = MetadataPlaylist::get(session, &uri)
        .await
        .map_err(|error| format!("playlist fetch failed: {error}"))?;
    Ok(playlist.revision)
}

async fn rootlist_revision(session: &Session) -> Result<Vec<u8>, String> {
    let user = crate::browse::profile_username_path(&session.username())?;
    let endpoint = format!(
        "/playlist/v2/user/{user}/rootlist?decorate=revision,attributes,length,owner,capabilities,status_code&from=0&length=1",
    );
    let body = session
        .spclient()
        .request_as_json(&Method::GET, &endpoint, None, None)
        .await
        .map_err(|error| format!("rootlist request failed: {error}"))?;
    let (revision, _, _) = parse_rootlist_page(&body)?;
    Ok(revision)
}

async fn post_list_ops(
    session: &Session,
    endpoint: &str,
    label: &str,
    revision: &[u8],
    ops: Vec<p4::Op>,
) -> Result<(), String> {
    if ops.is_empty() {
        return Ok(());
    }
    let mut changes = list_changes(revision, ops);
    if let Some(delta) = changes.deltas.first_mut() {
        delta.info = protobuf::MessageField::some(change_info(session));
    }
    let body = session
        .spclient()
        .request_with_protobuf(&Method::POST, endpoint, None, &changes)
        .await
        .map_err(|error| format!("{label} change failed: {error}"))?;
    p4::SelectedListContent::parse_from_bytes(&body)
        .map_err(|error| format!("unparseable {label} change response: {error}"))?;
    Ok(())
}

async fn post_playlist_changes(
    session: &Session,
    id: &str,
    ops: Vec<p4::Op>,
    expected_snapshot_id: Option<&str>,
) -> Result<(), String> {
    let revision = playlist_revision(session, id).await?;
    if let Some(expected) = expected_snapshot_id {
        require_reviewed_revision(&revision, expected)?;
    }
    post_list_ops(session, &format!("/playlist/v2/playlist/{id}/changes"), "playlist", &revision, ops)
        .await
}

async fn post_rootlist_ops(session: &Session, revision: &[u8], ops: Vec<p4::Op>) -> Result<(), String> {
    let user = crate::browse::profile_username_path(&session.username())?;
    post_list_ops(
        session,
        &format!("/playlist/v2/user/{user}/rootlist/changes"),
        "rootlist",
        revision,
        ops,
    )
    .await
}

async fn post_rootlist_changes(session: &Session, ops: Vec<p4::Op>) -> Result<(), String> {
    let revision = rootlist_revision(session).await?;
    post_rootlist_ops(session, &revision, ops).await
}

fn require_reviewed_revision(revision: &[u8], expected: &str) -> Result<(), String> {
    let matches = !revision.is_empty()
        && expected.len() == revision.len() * 2
        && expected.as_bytes().chunks_exact(2).zip(revision).all(|(pair, byte)| {
            let digit = |value: u8| (value as char).to_digit(16);
            match (digit(pair[0]), digit(pair[1])) {
                (Some(high), Some(low)) => ((high << 4) | low) as u8 == *byte,
                _ => false,
            }
        });
    if matches {
        Ok(())
    } else {
        Err("This playlist changed since your preview. Reload it and review the matches before removing songs.".to_owned())
    }
}

#[derive(Deserialize)]
struct RootlistPageJson {
    revision: String,
    #[serde(default)]
    length: usize,
    #[serde(default)]
    contents: RootlistPageContents,
}

#[derive(Default, Deserialize)]
struct RootlistPageContents {
    #[serde(default)]
    items: Vec<RootlistPageItem>,
}

#[derive(Deserialize)]
struct RootlistPageItem {
    uri: String,
    #[serde(default)]
    attributes: Option<serde_json::Value>,
}

const ROOTLIST_PAGE: usize = 1000;
const ROOTLIST_MAX_PAGES: usize = 20;

fn parse_rootlist_page(payload: &[u8]) -> Result<(Vec<u8>, usize, Vec<RootItem>), String> {
    let page: RootlistPageJson = serde_json::from_slice(payload)
        .map_err(|error| format!("unparseable rootlist response: {error}"))?;
    let revision = base64::engine::general_purpose::STANDARD
        .decode(&page.revision)
        .map_err(|error| format!("rootlist revision is not valid base64: {error}"))?;
    let items = page
        .contents
        .items
        .into_iter()
        .map(|item| RootItem {
            timestamp: item.attributes.as_ref().and_then(|attributes| {
                let value = attributes.get("timestamp")?;
                value.as_i64().or_else(|| value.as_str()?.parse().ok())
            }),
            uri: item.uri,
        })
        .collect();
    Ok((revision, page.length, items))
}

/// Reads the full rootlist at one consistent revision, retrying if it mutates mid-read.
async fn rootlist_snapshot(session: &Session) -> Result<(Vec<u8>, Vec<RootItem>), String> {
    let user = crate::browse::profile_username_path(&session.username())?;
    'read: for _ in 0..3 {
        let mut revision = Vec::new();
        let mut items = Vec::new();
        for _ in 0..ROOTLIST_MAX_PAGES {
            let endpoint = format!(
                "/playlist/v2/user/{user}/rootlist?decorate=revision&from={from}&length={ROOTLIST_PAGE}",
                from = items.len(),
            );
            let body = session
                .spclient()
                .request_as_json(&Method::GET, &endpoint, None, None)
                .await
                .map_err(|error| format!("rootlist request failed: {error}"))?;
            let (page_revision, length, page) = parse_rootlist_page(&body)?;
            if items.is_empty() {
                revision = page_revision;
            } else if page_revision != revision {
                continue 'read;
            }
            let received = page.len();
            items.extend(page);
            if items.len() >= length || received == 0 {
                return Ok((revision, items));
            }
        }
        return Err("your library is too large to edit its folders".to_owned());
    }
    Err("your library kept changing while it was read; try again".to_owned())
}

fn validate_track_uris(uris: &[String]) -> Result<(), String> {
    for uri in uris {
        let parsed = SpotifyUri::from_uri(uri)
            .map_err(|error| format!("invalid Spotify track URI '{uri}': {error}"))?;
        if !matches!(&parsed, SpotifyUri::Track { .. }) {
            return Err(format!(
                "playlist edit item is not a Spotify track URI: {uri}"
            ));
        }
    }
    Ok(())
}

pub async fn create_playlist(session: &Session, name: &str) -> Result<Playlist, String> {
    let name = require_name("playlist", name)?;
    let request = create_request(name);
    let body = session
        .spclient()
        .request_with_protobuf(&Method::POST, "/playlist/v2/playlist", None, &request)
        .await
        .map_err(|error| format!("playlist creation failed: {error}"))?;
    let reply = p4::CreateListReply::parse_from_bytes(&body)
        .map_err(|error| format!("unparseable playlist creation response: {error}"))?;
    let uri = reply
        .uri
        .ok_or_else(|| "the server returned no playlist URI".to_owned())?;
    let parsed = SpotifyUri::from_uri(&uri)
        .map_err(|error| format!("the server returned an invalid playlist URI: {error}"))?;
    let SpotifyUri::Playlist { id, .. } = &parsed else {
        return Err(format!("the server returned a non-playlist URI: {uri}"));
    };
    let id = id.to_base62().unwrap_or_default();
    post_rootlist_changes(session, vec![rootlist_add_op(&uri)]).await?;
    let owner_id = session.username();
    Ok(Playlist {
        id,
        uri,
        name: name.to_owned(),
        snapshot_id: reply
            .revision
            .as_deref()
            .filter(|bytes| !bytes.is_empty())
            .map(crate::browse::hex)
            .unwrap_or_default(),
        owner: owner_id.clone(),
        owner_id,
        ..Playlist::default()
    })
}

pub async fn rename_playlist(session: &Session, id: &str, name: &str) -> Result<(), String> {
    let name = require_name("playlist", name)?;
    post_playlist_changes(session, id, vec![rename_op(name)], None).await
}

fn delete_playlist_ops(items: &[RootItem], id: &str) -> Vec<p4::Op> {
    let mut uris: Vec<&str> = Vec::new();
    for row in items {
        if is_playlist(&row.uri, id) && !uris.contains(&row.uri.as_str()) {
            uris.push(row.uri.as_str());
        }
    }
    uris.into_iter().map(|uri| remove_tracks_op(&[uri])).collect()
}

pub async fn delete_playlist(session: &Session, id: &str) -> Result<(), String> {
    playlist_uri(id)?;
    let (revision, items) = rootlist_snapshot(session).await?;
    let ops = delete_playlist_ops(&items, id);
    post_rootlist_ops(session, &revision, ops).await
}

pub async fn follow_playlist(session: &Session, id: &str) -> Result<(), String> {
    playlist_uri(id)?;
    post_rootlist_changes(session, vec![rootlist_add_op(&format!("spotify:playlist:{id}"))]).await
}

pub async fn create_folder(
    session: &Session,
    name: &str,
    parent: Option<&str>,
) -> Result<String, String> {
    let (revision, items) = rootlist_snapshot(session).await?;
    let id = new_folder_id(&items);
    let ops = create_folder_ops(&items, &id, name, parent, now_ms())?;
    post_rootlist_ops(session, &revision, ops).await?;
    Ok(id)
}

pub async fn rename_folder(session: &Session, id: &str, name: &str) -> Result<(), String> {
    let (revision, items) = rootlist_snapshot(session).await?;
    let ops = rename_folder_ops(&items, id, name)?;
    post_rootlist_ops(session, &revision, ops).await
}

pub async fn delete_folder(session: &Session, id: &str) -> Result<(), String> {
    let (revision, items) = rootlist_snapshot(session).await?;
    let ops = delete_folder_ops(&items, id)?;
    post_rootlist_ops(session, &revision, ops).await
}

pub async fn move_library_item(
    session: &Session,
    item: &LibraryItem,
    folder: Option<&str>,
) -> Result<(), String> {
    let (revision, items) = rootlist_snapshot(session).await?;
    let ops = move_item_ops(&items, item, folder)?;
    post_rootlist_ops(session, &revision, ops).await
}

pub async fn add_tracks(session: &Session, id: &str, uris: &[String]) -> Result<(), String> {
    if uris.is_empty() {
        return Err("no tracks to add".to_owned());
    }
    validate_track_uris(uris)?;
    post_playlist_changes(session, id, vec![add_tracks_op(uris)], None).await
}

pub async fn remove_tracks(
    session: &Session,
    id: &str,
    uris: &[String],
    expected_snapshot_id: Option<&str>,
) -> Result<(), String> {
    if uris.is_empty() {
        return Err("no tracks to remove".to_owned());
    }
    validate_track_uris(uris)?;
    post_playlist_changes(session, id, vec![remove_tracks_op(uris)], expected_snapshot_id).await
}

/// Moves one track to final index `to`, converting once to MOV's pre-move insert-before slot.
pub async fn reorder_tracks(
    session: &Session,
    id: &str,
    from: usize,
    to: usize,
    row_count: usize,
) -> Result<(), String> {
    if from == to {
        return Ok(());
    }
    let uri = playlist_uri(id)?;
    let playlist = MetadataPlaylist::get(session, &uri)
        .await
        .map_err(|error| format!("playlist fetch failed: {error}"))?;
    require_complete_reorder(usize::try_from(playlist.length).ok(), row_count, from, to)?;
    post_list_ops(
        session,
        &format!("/playlist/v2/playlist/{id}/changes"),
        "playlist",
        &playlist.revision,
        vec![move_op(from, to)],
    )
    .await
}

fn require_complete_reorder(
    source_count: Option<usize>,
    row_count: usize,
    from: usize,
    to: usize,
) -> Result<(), String> {
    if source_count != Some(row_count) || from >= row_count || to >= row_count {
        return Err("Reordering is unavailable because not every playlist item is shown. Refresh the playlist and try again.".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use protobuf::Message;

    use super::*;

    const OUTER: &str = "0123456789abcdef";
    const INNER: &str = "fedcba9876543210";
    const OTHER: &str = "00000000000000aa";

    fn round_trip(op: &p4::Op) -> p4::Op {
        p4::Op::parse_from_bytes(&op.write_to_bytes().unwrap()).unwrap()
    }

    fn uris(items: &[p4::Item]) -> Vec<&str> {
        items.iter().map(|item| item.uri.as_deref().unwrap_or_default()).collect()
    }

    fn only(ops: Vec<p4::Op>) -> p4::Op {
        assert_eq!(ops.len(), 1, "one op expected");
        round_trip(&ops[0])
    }

    fn row(uri: &str) -> RootItem {
        RootItem { uri: uri.to_owned(), timestamp: Some(1_665_495_078_416) }
    }

    fn folder(id: &str) -> LibraryItem {
        LibraryItem::Folder { id: id.to_owned() }
    }

    fn list(id: &str) -> LibraryItem {
        LibraryItem::Playlist { id: id.to_owned() }
    }

    /// [0] A, [1..=6] OUTER { [2] B, [3..=5] INNER { [4] C } }, [7..=8] OTHER {}, [9] D
    fn library() -> Vec<RootItem> {
        vec![
            row("spotify:playlist:A"),
            row(&format!("spotify:start-group:{OUTER}:Road+Trips")),
            row("spotify:playlist:B"),
            row(&format!("spotify:start-group:{INNER}:Old%3A+80s")),
            row("spotify:playlist:C"),
            row(&format!("spotify:end-group:{INNER}")),
            row(&format!("spotify:end-group:{OUTER}")),
            row(&format!("spotify:start-group:{OTHER}:Empty")),
            row(&format!("spotify:end-group:{OTHER}")),
            row("spotify:playlist:D"),
        ]
    }

    #[test]
    fn guards_reject_omitted_rows_stale_revisions_and_non_track_uris() {
        for (source, rows, from, to, ok) in [
            (Some(4), 3, 1, 0, false),
            (None, 3, 1, 0, false),
            (Some(3), 3, 3, 0, false),
            (Some(3), 3, 1, 3, false),
            (Some(3), 3, 1, 0, true),
            (Some(3), 3, 0, 2, true),
        ] {
            assert_eq!(require_complete_reorder(source, rows, from, to).is_ok(), ok);
        }

        let revision = [0x01, 0xab, 0xff];
        assert!(require_reviewed_revision(&revision, "01abff").is_ok());
        assert!(require_reviewed_revision(&revision, "01ABFF").is_ok());
        for stale in ["01abfe", "", "01ab", "01abffff", "01abzz"] {
            assert!(require_reviewed_revision(&revision, stale).is_err());
        }
        assert!(require_reviewed_revision(&[], "").is_err());

        assert!(validate_track_uris(&["spotify:track:0123456789ABCDEFGHIJKL".to_owned()]).is_ok());
        assert!(validate_track_uris(&["spotify:album:0123456789ABCDEFGHIJKL".to_owned()]).is_err());
        assert!(validate_track_uris(&["not-a-uri".to_owned()]).is_err());
        assert!(validate_track_uris(&[]).is_ok());
    }

    #[test]
    fn add_remove_rename_and_list_changes_ops_round_trip() {
        let t1 = "spotify:track:0123456789ABCDEFGHIJKL".to_owned();
        let t2 = "spotify:track:1abcdefghijklmnopqrstu".to_owned();
        let pl = "spotify:playlist:0123456789ABCDEFGHIJKL";

        let tracks = round_trip(&add_tracks_op(&[t1.clone(), t2.clone()]));
        assert_eq!(tracks.kind(), p4::op::Kind::ADD);
        let add = tracks.add.unwrap();
        assert_eq!((add.add_last, add.add_first), (Some(true), None));
        assert_eq!(uris(&add.items), vec![t1.as_str(), t2.as_str()]);

        let root_add = round_trip(&rootlist_add_op(pl));
        assert_eq!(root_add.kind(), p4::op::Kind::ADD);
        let add = root_add.add.unwrap();
        assert_eq!(uris(&add.items), vec![pl]);
        assert_eq!(add.add_first, Some(true));
        assert!(add.add_last.is_none() && add.from_index.is_none());
        assert!(add.add_before_item.is_none() && add.add_after_item.is_none());

        for (op, expected) in [
            (remove_tracks_op(&[t1.clone()]), t1.as_str()),
            (remove_tracks_op(&[pl]), pl),
        ] {
            let rem = round_trip(&op);
            assert_eq!(rem.kind(), p4::op::Kind::REM);
            let body = rem.rem.unwrap();
            assert_eq!(body.items_as_key, Some(true));
            assert_eq!(uris(&body.items), vec![expected]);
        }

        let rename = round_trip(&rename_op("Road Trip"));
        assert_eq!(rename.kind(), p4::op::Kind::UPDATE_LIST_ATTRIBUTES);
        let update = rename.update_list_attributes.unwrap();
        assert!(update.old_attributes.is_none());
        let partial = update.new_attributes.unwrap();
        assert_eq!(partial.values.unwrap().name.as_deref(), Some("Road Trip"));
        assert!(partial.no_value.is_empty());

        let create = p4::OpList::parse_from_bytes(&create_request("Road Trip").write_to_bytes().unwrap()).unwrap();
        assert_eq!(create.ops, [rename_op("Road Trip")], "the name travels in the create itself");

        let base = vec![0xde, 0xad, 0xbe, 0xef];
        let changes = list_changes(&base, vec![add_tracks_op(&[t1])]);
        assert_eq!(changes.base_revision.as_deref(), Some(&base[..]));
        assert_eq!(changes.want_resulting_revisions, Some(true));
        assert_eq!(changes.deltas.len(), 1);
        assert_eq!(changes.deltas[0].ops[0].kind(), p4::op::Kind::ADD);
        assert!(changes.deltas[0].info.is_none());
    }

    #[test]
    fn move_op_converts_final_targets_to_insert_before_coordinates() {
        for (from, to, expected_to) in [(3, 1, 1), (2, 5, 6), (0, 2, 3), (0, 1, 2), (1, 0, 0)] {
            assert_eq!(insert_before_index(from, to), expected_to);
            let op = round_trip(&move_op(from, to));
            assert_eq!(op.kind(), p4::op::Kind::MOV);
            let mov = op.mov.unwrap();
            assert_eq!(
                (mov.from_index, mov.length, mov.to_index),
                (Some(from as i32), Some(1), Some(expected_to as i32))
            );
        }
    }

    #[test]
    fn folder_markers_spans_and_ids() {
        assert_eq!(folder_start_uri(OUTER, "New Folder"), format!("spotify:start-group:{OUTER}:New+Folder"));
        assert_eq!(folder_start_uri(OUTER, "Old: 80s & more"), format!("spotify:start-group:{OUTER}:Old%3A+80s+%26+more"));
        assert_eq!(folder_end_uri(OUTER), format!("spotify:end-group:{OUTER}"));
        assert_eq!(group_start_id(&folder_start_uri(OUTER, "x")), Some(OUTER));
        assert_eq!(group_end_id(&folder_end_uri(OUTER)), Some(OUTER));

        let items = library();
        assert_eq!(folder_span(&items, OUTER), Ok((1, 6)));
        assert_eq!(folder_span(&items, INNER), Ok((3, 5)));
        assert_eq!(folder_span(&items, OTHER), Ok((7, 8)));
        assert!(folder_span(&items, "ffffffffffffffff").is_err());
        let mut broken = items.clone();
        broken.remove(5);
        assert!(folder_span(&broken, INNER).is_err());
        assert_eq!(ancestors(&items, 4), vec![1, 3]);
        assert_eq!(ancestors(&items, 2), vec![1]);
        assert!(ancestors(&items, 9).is_empty());

        let id = new_folder_id(&items);
        assert!(valid_folder_id(&id), "{id}");
        assert!(folder_span(&items, &id).is_err());
    }

    #[test]
    fn folder_create_rename_and_delete_ops() {
        let items = library();
        let at_top = only(create_folder_ops(&items, "1111111111111111", " Gym ", None, 42).unwrap());
        assert_eq!(at_top.kind(), p4::op::Kind::ADD);
        let add = at_top.add.unwrap();
        assert_eq!(add.from_index, Some(0));
        assert!(add.add_first.is_none() && add.add_last.is_none());
        assert_eq!(
            uris(&add.items),
            vec!["spotify:start-group:1111111111111111:Gym", "spotify:end-group:1111111111111111"]
        );
        assert!(add.items.iter().all(|item| item.attributes.timestamp == Some(42)));
        let nested = only(create_folder_ops(&items, "1111111111111111", "Gym", Some(INNER), 42).unwrap());
        assert_eq!(nested.add.unwrap().from_index, Some(4));
        assert!(create_folder_ops(&items, "1111111111111111", "  ", None, 42).is_err());
        assert!(create_folder_ops(&items, OUTER, "Again", None, 42).is_err());
        assert!(create_folder_ops(&items, "not-hex", "Gym", None, 42).is_err());
        assert!(create_folder_ops(&items, "1111111111111111", "Gym", Some("ffffffffffffffff"), 42).is_err());

        let ops = rename_folder_ops(&items, INNER, "Synthwave").unwrap();
        assert_eq!(ops.len(), 2);
        let rem = round_trip(&ops[0]).rem.unwrap();
        assert_eq!((rem.from_index, rem.length), (Some(3), Some(1)));
        assert!(rem.items.is_empty() && rem.items_as_key.is_none());
        let add = round_trip(&ops[1]).add.unwrap();
        assert_eq!(add.from_index, Some(3));
        assert_eq!(uris(&add.items), vec![format!("spotify:start-group:{INNER}:Synthwave").as_str()]);
        assert_eq!(add.items[0].attributes.timestamp, Some(1_665_495_078_416));
        assert!(rename_folder_ops(&items, INNER, "Old: 80s").unwrap().is_empty());
        assert!(rename_folder_ops(&items, INNER, "").is_err());
        assert!(rename_folder_ops(&items, "ffffffffffffffff", "x").is_err());

        let del = only(delete_folder_ops(&items, OUTER).unwrap()).rem.unwrap();
        assert_eq!((del.from_index, del.length), (Some(1), Some(6)));
        assert!(del.items_as_key.is_none());
        assert_eq!(uris(&del.items), items[1..=6].iter().map(|i| i.uri.as_str()).collect::<Vec<_>>());
        let empty = only(delete_folder_ops(&items, OTHER).unwrap()).rem.unwrap();
        assert_eq!((empty.from_index, empty.length), (Some(7), Some(2)));
    }

    #[test]
    fn move_item_ops_handles_into_out_of_noop_and_invalid_targets() {
        let items = library();
        for (item, dest, expected) in [
            (list("D"), Some(OUTER), (9, 1, 2)),
            (list("A"), Some(OTHER), (0, 1, 8)),
            (list("B"), Some(INNER), (2, 1, 4)),
            (folder(OTHER), Some(INNER), (7, 2, 4)),
            (folder(INNER), Some(OTHER), (3, 3, 8)),
            (list("C"), None, (4, 1, 7)),
            (folder(INNER), None, (3, 3, 7)),
        ] {
            let op = only(move_item_ops(&items, &item, dest).unwrap());
            assert_eq!(op.kind(), p4::op::Kind::MOV);
            let mov = op.mov.unwrap();
            assert_eq!((mov.from_index.unwrap(), mov.length.unwrap(), mov.to_index.unwrap()), expected);
        }

        assert!(move_item_ops(&items, &list("A"), None).unwrap().is_empty());
        assert!(move_item_ops(&items, &list("C"), Some(INNER)).unwrap().is_empty());
        for (item, dest) in [
            (folder(OUTER), Some(OUTER)),
            (folder(OUTER), Some(INNER)),
            (list("Z"), Some(OUTER)),
            (list("A"), Some("ffffffffffffffff")),
        ] {
            assert!(move_item_ops(&items, &item, dest).is_err());
        }
    }

    #[test]
    fn rootlist_page_parsing_and_legacy_playlist_uri_deletion() {
        let body = br#"{"revision":"AAAAELqqrKuzaoeUKYP7gEzCzrx3h0rD","length":4,"attributes":{},"contents":{"pos":0,"truncated":false,"items":[
            {"uri":"spotify:start-group:123456789abcdefa:Abablagan","attributes":{"timestamp":"1665495078416","seenAt":"0","public":false}},
            {"uri":"spotify:end-group:123456789abcdefa","attributes":{"timestamp":"1665495078416"}},
            {"uri":"spotify:playlist:5aNzxEEkRE9MgNkiuXmpOR"},
            {"uri":"spotify:playlist:3FKTkhbClLGgKdPpbx3aHy","attributes":{"timestamp":1665486908663}}],
            "metaItems":[{},{},{"length":0},{"length":1}]}}"#;
        let (revision, length, items) = parse_rootlist_page(body).unwrap();
        assert_eq!((revision.len(), length, items.len()), (24, 4, 4));
        assert_eq!(items[0].timestamp, Some(1_665_495_078_416));
        assert_eq!(items[2].timestamp, None);
        assert_eq!(items[3].timestamp, Some(1_665_486_908_663));
        assert_eq!(folder_span(&items, "123456789abcdefa"), Ok((0, 1)));

        let items = vec![
            RootItem { uri: "spotify:playlist:canonical123".to_owned(), timestamp: None },
            RootItem { uri: "spotify:user:legacy%20owner:playlist:legacy456".to_owned(), timestamp: None },
        ];
        assert_eq!(only(delete_playlist_ops(&items, "canonical123")).rem.unwrap().items[0].uri(), "spotify:playlist:canonical123");
        assert_eq!(only(delete_playlist_ops(&items, "legacy456")).rem.unwrap().items[0].uri(), "spotify:user:legacy%20owner:playlist:legacy456");
        assert!(delete_playlist_ops(&items, "missing789").is_empty());
    }
}
