use crate::error::{AppError, Result};
use crate::media::{
    classify_document, classify_photo, stable_media_key_for_document, stable_media_key_for_photo,
};
use crate::pacing::PaceBucket;
use crate::telegram::{RealMediaHandle, RealTelegramGateway, TelegramGateway};
use crate::types::{ChatKind, ChatSummary, MediaDescriptor, ScannedMessage};
use chrono::DateTime;
use grammers_client::InvocationError;
use grammers_client::media::Media;
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_session::Session;
use grammers_session::types::{PeerId, PeerRef};
use tracing::debug;

// Matches grammers' `MAX_LIMIT` for `GetDialogs`.
const DIALOG_PAGE_SIZE: usize = 100;

fn chat_summary_from_peer(peer: &Peer, handle: PeerRef) -> Result<ChatSummary<PeerRef>> {
    let kind = match peer {
        Peer::User(_) => ChatKind::User,
        Peer::Group(group) if group.is_megagroup() => ChatKind::Supergroup,
        Peer::Group(_) => ChatKind::Group,
        Peer::Channel(_) => ChatKind::Channel,
        Peer::Community(_) => ChatKind::Supergroup,
    };

    Ok(ChatSummary {
        id: peer.id().bot_api_dialog_id().ok_or_else(|| {
            AppError::ChatResolution("resolved peer has no dialog id".to_string())
        })?,
        title: peer.name().unwrap_or_default().to_string(),
        username: peer.username().map(ToString::to_string),
        kind,
        handle,
    })
}

pub(super) fn map_message(message: Message) -> ScannedMessage<RealMediaHandle> {
    let message_id = message.id();
    ScannedMessage {
        message_id,
        date: DateTime::from_timestamp_secs(message.date().as_second())
            .expect("Telegram message timestamps fit in Chrono"),
        media: message
            .media()
            .and_then(|media| map_media(message_id, media))
            .into_iter()
            .collect(),
    }
}

fn map_media(message_id: i32, media: Media) -> Option<MediaDescriptor<RealMediaHandle>> {
    match media {
        Media::Photo(photo) => {
            if photo.raw.photo.is_none() {
                debug!(message_id, "skipping Telegram photo with no payload");
                return None;
            }
            Some(MediaDescriptor {
                kind: classify_photo(&photo),
                telegram_media_key: stable_media_key_for_photo(&photo),
                mime_type: Some("image/jpeg".to_string()),
                file_size_bytes: photo.size().map(|size| size as i64),
                original_name: None,
                handle: RealMediaHandle::Photo(photo),
            })
        }
        Media::Document(document) => {
            if document.raw.document.is_none() {
                debug!(message_id, "skipping Telegram document with no payload");
                return None;
            }
            let kind = classify_document(&document)?;
            Some(MediaDescriptor {
                kind,
                telegram_media_key: stable_media_key_for_document(&document),
                mime_type: document.mime_type().map(ToString::to_string),
                file_size_bytes: document.size().map(|size| size as i64),
                original_name: document.name().map(ToString::to_string),
                handle: RealMediaHandle::Document(document),
            })
        }
        _ => None,
    }
}

pub(super) async fn list_chats_impl(
    gateway: &RealTelegramGateway,
) -> Result<Vec<ChatSummary<PeerRef>>> {
    if !gateway.is_authorized().await? {
        return Err(AppError::Authentication(
            "session is not authorized; run `tgbacky auth` first".to_string(),
        ));
    }

    let mut dialogs = gateway.client.iter_dialogs();
    let mut chats = Vec::new();
    let mut attempt = 0_u32;
    loop {
        // `iter_dialogs` fetches pages of DIALOG_PAGE_SIZE and serves the rest from
        // its buffer, so pace per page instead of per dialog.
        // ponytail: assumes full pages; a short page shifts pacing by a few items, harmless.
        if chats.len().is_multiple_of(DIALOG_PAGE_SIZE) {
            gateway.pacer.wait_for_turn(PaceBucket::Request).await;
        }
        match dialogs.next().await {
            Ok(Some(dialog)) => {
                attempt = 0;
                chats.push(chat_summary_from_peer(dialog.peer(), dialog.peer_ref())?);
            }
            Ok(None) => break,
            Err(InvocationError::Rpc(error)) if error.code == 420 => {
                let seconds = error.value.unwrap_or(0) as i32;
                gateway
                    .pacer
                    .sleep_on_flood_wait("list chats", seconds, attempt)
                    .await?;
                attempt += 1;
            }
            Err(error) => return Err(error.into()),
        }
    }

    chats.sort_by(|left, right| left.title.cmp(&right.title));
    Ok(chats)
}

pub(super) async fn resolve_chat_impl(
    gateway: &RealTelegramGateway,
    query: &str,
) -> Result<ChatSummary<PeerRef>> {
    if query.starts_with("http://") || query.starts_with("https://") {
        let parsed = url::Url::parse(query)
            .map_err(|_| AppError::ChatResolution("invalid invite or chat URL".to_string()))?;
        if parsed
            .domain()
            .is_some_and(|domain| domain.contains("t.me"))
        {
            return Err(AppError::Unsupported(
                "invite links are not implemented in this v1 build".to_string(),
            ));
        }
    }

    if query.starts_with('@') {
        let username = query.trim_start_matches('@').trim().to_string();
        let peer = gateway
            .invoke_with_policy(PaceBucket::Request, "resolve username", || {
                gateway.client.resolve_username(&username)
            })
            .await?
            .ok_or_else(|| AppError::ChatResolution(format!("no chat found for @{username}")))?;
        let handle = peer
            .to_ref()
            .await
            .map_err(|error| AppError::Session(error.to_string()))?
            .ok_or_else(|| AppError::ChatResolution("resolved peer is not usable".to_string()))?;
        return chat_summary_from_peer(&peer, handle);
    }

    if let Some(peer_id) = parse_bot_api_dialog_id(query)
        && let Some(handle) = gateway
            .session
            .peer_ref(peer_id)
            .await
            .map_err(|error| AppError::Session(error.to_string()))?
    {
        match gateway
            .invoke_with_policy(PaceBucket::Request, "resolve numeric chat", || {
                gateway.client.resolve_peer(handle)
            })
            .await
        {
            Ok(peer) => return chat_summary_from_peer(&peer, handle),
            Err(error) => {
                debug!(
                    chat = query,
                    %error,
                    "cached numeric chat resolution failed; falling back to dialog scan"
                );
            }
        }
    }

    let chats = list_chats_impl(gateway).await?;
    if let Ok(dialog_id) = query.trim().parse::<i64>() {
        return chats
            .into_iter()
            .find(|chat| chat.id == dialog_id)
            .ok_or_else(|| AppError::ChatResolution(format!("chat id {dialog_id} not found")));
    }

    let matches = chats
        .into_iter()
        .filter(|chat| chat.title == query)
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Err(AppError::ChatResolution(format!(
            "no chat with exact title `{query}` found"
        ))),
        [chat] => Ok(chat.clone()),
        _ => Err(AppError::ChatResolution(format!(
            "multiple chats share the title `{query}`; use @username or numeric id"
        ))),
    }
}

fn parse_bot_api_dialog_id(query: &str) -> Option<PeerId> {
    PeerId::from_bot_api_dialog_id(query.trim().parse().ok()?)
}

pub(super) async fn fetch_history_batch_impl(
    gateway: &RealTelegramGateway,
    chat: &PeerRef,
    offset_id: Option<i32>,
    max_date: Option<i32>,
    batch_size: usize,
) -> Result<Vec<ScannedMessage<RealMediaHandle>>> {
    let mut iterator = gateway.client.iter_messages(*chat).limit(batch_size);
    if let Some(offset_id) = offset_id {
        iterator = iterator.offset_id(offset_id);
    }
    if let Some(max_date) = max_date {
        iterator = iterator.offset_date(max_date);
    }

    let mut messages = Vec::new();
    let mut attempt = 0_u32;
    // `iter_messages(limit)` buffers a page of history internally. Pacing every
    // `next()` artificially adds request delay to buffered items too, which makes
    // long history scans much slower than necessary. We pace before the batch
    // starts and rely on FLOOD_WAIT handling if Telegram asks us to cool down.
    gateway.pacer.wait_for_turn(PaceBucket::Request).await;
    loop {
        match iterator.next().await {
            Ok(Some(message)) => {
                attempt = 0;
                messages.push(map_message(message));
            }
            Ok(None) => break,
            Err(InvocationError::Rpc(error)) if error.code == 420 => {
                let seconds = error.value.unwrap_or(0) as i32;
                gateway
                    .pacer
                    .sleep_on_flood_wait("fetch history", seconds, attempt)
                    .await?;
                gateway.pacer.wait_for_turn(PaceBucket::Request).await;
                attempt += 1;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(messages)
}

pub(super) async fn fetch_messages_by_ids_impl(
    gateway: &RealTelegramGateway,
    chat: &PeerRef,
    message_ids: &[i32],
) -> Result<Vec<ScannedMessage<RealMediaHandle>>> {
    if message_ids.is_empty() {
        return Ok(Vec::new());
    }

    let messages = gateway
        .invoke_with_policy(PaceBucket::Request, "fetch messages by id", || {
            gateway.client.get_messages_by_id(*chat, message_ids)
        })
        .await?;

    Ok(messages
        .into_iter()
        .flatten()
        .map(map_message)
        .collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use grammers_client::tl::types;

    #[test]
    fn maps_valid_photo_after_missing_payloads() {
        let attachments = [
            types::MessageMediaPhoto {
                spoiler: false,
                live_photo: false,
                photo: None,
                ttl_seconds: Some(5),
                video: None,
            }
            .into(),
            types::MessageMediaDocument {
                nopremium: false,
                spoiler: false,
                video: false,
                round: false,
                voice: false,
                document: None,
                alt_documents: None,
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
            }
            .into(),
            types::MessageMediaPhoto {
                spoiler: false,
                live_photo: false,
                photo: Some(
                    types::Photo {
                        has_stickers: false,
                        id: 42,
                        access_hash: 0,
                        file_reference: vec![],
                        date: 0,
                        sizes: vec![],
                        video_sizes: None,
                        dc_id: 1,
                    }
                    .into(),
                ),
                ttl_seconds: None,
                video: None,
            }
            .into(),
        ];
        let media_keys: Vec<_> = attachments
            .into_iter()
            .zip(1..)
            .filter_map(|(attachment, message_id)| {
                Media::from_raw(attachment).and_then(|media| map_media(message_id, media))
            })
            .map(|media| media.telegram_media_key)
            .collect();

        assert_eq!(media_keys, ["photo:42"]);
    }

    #[test]
    fn parses_channel_bot_api_dialog_id() {
        let peer_id = parse_bot_api_dialog_id("-1001406612170").expect("channel id");

        assert_eq!(peer_id.bot_api_dialog_id(), Some(-1001406612170));
    }

    #[test]
    fn parses_small_group_bot_api_dialog_id() {
        let peer_id = parse_bot_api_dialog_id("-12345").expect("small group id");

        assert_eq!(peer_id.bot_api_dialog_id(), Some(-12345));
    }

    #[test]
    fn ignores_non_numeric_chat_query() {
        assert!(parse_bot_api_dialog_id("dreamteam").is_none());
    }
}
