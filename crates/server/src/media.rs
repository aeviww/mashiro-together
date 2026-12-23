//! Ephemeral room audio. Tokens are issued over the authenticated websocket and
//! never embedded in playback URLs. No track names or account tokens are stored.
use crate::{
    app::Shared,
    rooms::{Registry, Seat},
};
use axum::{
    body::{to_bytes, Body},
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rand::{rngs::OsRng, RngCore};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use tokio::sync::Semaphore;

pub const MAX_FILE: usize = 64 * 1024 * 1024;
const MAX_TOTAL: usize = 512 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(3600);

#[derive(Debug)]
struct Audio {
    room: String,
    digest: String,
    file: NamedTempFile,
    len: usize,
    created: Instant,
}
#[derive(Debug)]
pub struct MediaStore {
    access: Mutex<HashMap<String, (String, Seat)>>,
    files: Mutex<HashMap<String, Arc<Audio>>>,
    io: Semaphore,
}
impl Default for MediaStore {
    fn default() -> Self {
        Self {
            access: Mutex::default(),
            files: Mutex::default(),
            io: Semaphore::new(2),
        }
    }
}
fn id() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
impl MediaStore {
    pub fn register(&self, room: String, seat: Seat) -> String {
        let token = id();
        self.access
            .lock()
            .unwrap()
            .insert(token.clone(), (room, seat));
        token
    }
    pub fn revoke(&self, token: &str) {
        self.access.lock().unwrap().remove(token);
    }
    fn authorize(
        &self,
        rooms: &Registry,
        headers: &HeaderMap,
        room: &str,
        host: bool,
    ) -> Result<(), StatusCode> {
        let token = headers
            .get("authorization")
            .and_then(|s| s.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        let access = self.access.lock().unwrap();
        let (given, seat) = access.get(token).ok_or(StatusCode::UNAUTHORIZED)?;
        if given != room || !rooms.media_access(room, *seat, host) {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }
    pub fn sweep(&self, rooms: &Registry) {
        self.files
            .lock()
            .unwrap()
            .retain(|_, a| a.created.elapsed() < TTL && rooms.has_online(&a.room));
    }
}

pub async fn upload(
    State(state): State<Shared>,
    Path(room): Path<String>,
    request: Request,
) -> Result<Json<serde_json::Value>, StatusCode> {
    state
        .media
        .authorize(&state.rooms, request.headers(), &room, true)?;
    let _permit = state
        .media
        .io
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let headers = request.headers().clone();
    let bytes = tokio::time::timeout(
        Duration::from_secs(180),
        to_bytes(request.into_body(), MAX_FILE),
    )
    .await
    .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
    .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    if bytes.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let task_state = state.clone();
    // Hash, lookup and commit under one lock on a blocking worker. Concurrent
    // uploads of identical bytes cannot create two files or consume two slots.
    tokio::task::spawn_blocking(move || {
        let digest = format!("{:x}", Sha256::digest(&bytes));
        task_state
            .media
            .authorize(&task_state.rooms, &headers, &room, true)?;
        task_state.media.sweep(&task_state.rooms);
        let mut files = task_state.media.files.lock().unwrap();
        if let Some((key, audio)) = files
            .iter()
            .find(|(_, a)| a.room == room && a.digest == digest)
        {
            return Ok(Json(
                json!({ "id": key, "ttl": TTL.saturating_sub(audio.created.elapsed()).as_secs() }),
            ));
        }
        let len = bytes.len();
        if files.values().filter(|a| a.room == room).count() >= 8 {
            if let Some(oldest) = files
                .iter()
                .filter(|(_, a)| a.room == room)
                .min_by_key(|(_, a)| a.created)
                .map(|(id, _)| id.clone())
            {
                files.remove(&oldest);
            }
        }
        if files.values().map(|a| a.len).sum::<usize>() + len > MAX_TOTAL {
            return Err(StatusCode::INSUFFICIENT_STORAGE);
        }
        let mut file = NamedTempFile::new().map_err(|_| StatusCode::INSUFFICIENT_STORAGE)?;
        file.write_all(&bytes)
            .map_err(|_| StatusCode::INSUFFICIENT_STORAGE)?;
        file.flush().map_err(|_| StatusCode::INSUFFICIENT_STORAGE)?;
        let key = id();
        files.insert(
            key.clone(),
            Arc::new(Audio {
                room,
                digest,
                file,
                len,
                created: Instant::now(),
            }),
        );
        Ok(Json(json!({ "id": key, "ttl": TTL.as_secs() })))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

/// Only the current host can check a hash, and only in its own room.
pub async fn lookup(
    State(state): State<Shared>,
    Path((room, digest)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    state.media.authorize(&state.rooms, &headers, &room, true)?;
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let files = state.media.files.lock().unwrap();
    let (key, audio) = files
        .iter()
        .find(|(_, a)| {
            a.room == room && a.digest == digest.to_ascii_lowercase() && a.created.elapsed() < TTL
        })
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok((
        [("cache-control", "no-store")],
        Json(json!({ "id": key, "ttl": TTL.saturating_sub(audio.created.elapsed()).as_secs() })),
    )
        .into_response())
}

fn byte_range(range: Option<&str>, len: usize) -> Result<(usize, usize, bool), ()> {
    let Some(range) = range else {
        return Ok((0, len - 1, false));
    };
    let (start, end) = range
        .strip_prefix("bytes=")
        .ok_or(())?
        .split_once('-')
        .ok_or(())?;
    if start.is_empty() {
        let suffix = end.parse::<usize>().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        return Ok((len.saturating_sub(suffix), len - 1, true));
    }
    let start = start.parse::<usize>().map_err(|_| ())?;
    let end = if end.is_empty() {
        len - 1
    } else {
        end.parse::<usize>().map_err(|_| ())?.min(len - 1)
    };
    if start >= len || start > end {
        return Err(());
    }
    Ok((start, end, true))
}

pub async fn download(
    State(state): State<Shared>,
    Path((room, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    state
        .media
        .authorize(&state.rooms, &headers, &room, false)?;
    let _permit = state
        .media
        .io
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let audio = state
        .media
        .files
        .lock()
        .unwrap()
        .get(&key)
        .filter(|a| a.room == room && a.created.elapsed() < TTL)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    let range = headers
        .get("range")
        .map(|h| h.to_str().unwrap_or("invalid"));
    let (start, end, partial) = match byte_range(range, audio.len) {
        Ok(range) => range,
        Err(()) => {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [("content-range", format!("bytes */{}", audio.len))],
            )
                .into_response())
        }
    };
    let len = audio.len;
    let body = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        let mut file = audio.file.reopen()?;
        file.seek(SeekFrom::Start(start as u64))?;
        let mut bytes = vec![0; end - start + 1];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut response = Response::builder()
        .status(if partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header("content-type", "audio/mpeg")
        .header("content-length", body.len())
        .header("accept-ranges", "bytes")
        .header("cache-control", "no-store")
        .header("referrer-policy", "no-referrer");
    if partial {
        response = response.header("content-range", format!("bytes {start}-{end}/{len}"));
    }
    Ok(response.body(Body::from(body)).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    async fn call(
        state: Shared,
        token: &str,
        method: &str,
        path: &str,
        range: Option<&str>,
        bytes: &[u8],
    ) -> Response {
        let mut request = HttpRequest::builder().method(method).uri(path);
        if !token.is_empty() {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(range) = range {
            request = request.header("range", range);
        }
        crate::app::router::build(state)
            .oneshot(request.body(Body::from(bytes.to_vec())).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn room_audio_is_private_seekable_and_revoked_on_leave() {
        let state = crate::AppState::shared(crate::Config::default());
        let (outbox, _receiver) = crate::ws::Outbox::new();
        let lease = state
            .ip_guard
            .acquire_room(state.ip_guard.key("127.0.0.1".parse().unwrap()))
            .unwrap();
        let host = state
            .rooms
            .create(
                "room".into(),
                None,
                lease,
                [1; 32],
                "host".into(),
                outbox,
                Instant::now(),
            )
            .unwrap();
        let (outbox, _guest_receiver) = crate::ws::Outbox::new();
        let guest = state
            .rooms
            .join("room", [2; 32], "guest".into(), outbox, Instant::now())
            .unwrap();
        let host_token = state.media.register("room".into(), host.seat);
        let guest_token = state.media.register("room".into(), guest.seat);
        let path = "/rooms/room/media";
        assert_eq!(
            call(state.clone(), "", "POST", path, None, b"audio")
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(state.clone(), &guest_token, "POST", path, None, b"audio")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        let uploaded = call(
            state.clone(),
            &host_token,
            "POST",
            path,
            None,
            b"0123456789",
        )
        .await;
        assert_eq!(uploaded.status(), StatusCode::OK);
        let bytes = to_bytes(uploaded.into_body(), 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let key = value["id"].as_str().unwrap();
        let digest = format!("{:x}", Sha256::digest(b"0123456789"));
        let lookup_path = format!("/rooms/room/media/by-hash/{digest}");
        assert_eq!(
            call(state.clone(), &guest_token, "GET", &lookup_path, None, b"")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        let found = call(state.clone(), &host_token, "GET", &lookup_path, None, b"").await;
        assert_eq!(found.status(), StatusCode::OK);
        let found: serde_json::Value =
            serde_json::from_slice(&to_bytes(found.into_body(), 1024).await.unwrap()).unwrap();
        assert_eq!(found["id"], key);
        // Even concurrent legacy POSTs must keep a single physical file.
        let (one, two) = tokio::join!(
            call(
                state.clone(),
                &host_token,
                "POST",
                "/rooms/room/media",
                None,
                b"0123456789"
            ),
            call(
                state.clone(),
                &host_token,
                "POST",
                "/rooms/room/media",
                None,
                b"0123456789"
            ),
        );
        for response in [one, two] {
            assert_eq!(response.status(), StatusCode::OK);
            let repeated: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 1024).await.unwrap())
                    .unwrap();
            assert_eq!(repeated["id"], key);
        }
        assert_eq!(state.media.files.lock().unwrap().len(), 1);
        let missing = format!("/rooms/room/media/by-hash/{}", "0".repeat(64));
        assert_eq!(
            call(state.clone(), &host_token, "GET", &missing, None, b"")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        let path = format!("/rooms/room/media/{key}");
        let response = call(
            state.clone(),
            &guest_token,
            "GET",
            &path,
            Some("bytes=2-5"),
            b"",
        )
        .await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()["content-range"], "bytes 2-5/10");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(
            &to_bytes(response.into_body(), 10).await.unwrap()[..],
            b"2345"
        );
        assert_eq!(
            call(
                state.clone(),
                &guest_token,
                "GET",
                &path,
                Some("bytes=10-"),
                b""
            )
            .await
            .status(),
            StatusCode::RANGE_NOT_SATISFIABLE
        );
        assert_eq!(
            call(
                state.clone(),
                &guest_token,
                "GET",
                &format!("/rooms/other/media/{key}"),
                None,
                b""
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        state
            .rooms
            .handoff("room", host.seat, guest.seat.id)
            .unwrap();
        assert_eq!(
            call(
                state.clone(),
                &host_token,
                "POST",
                "/rooms/room/media",
                None,
                b"audio"
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        state.rooms.leave("room", guest.seat, Instant::now());
        assert_eq!(
            call(state.clone(), &guest_token, "GET", &path, None, b"")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        state.media.revoke(&guest_token);
        assert_eq!(
            call(state.clone(), &guest_token, "GET", &path, None, b"")
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        {
            let mut files = state.media.files.lock().unwrap();
            Arc::get_mut(files.get_mut(key).unwrap()).unwrap().created = Instant::now() - TTL;
        }
        assert_eq!(
            call(state.clone(), &host_token, "GET", &lookup_path, None, b"")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        let file_path = state.media.files.lock().unwrap()[key]
            .file
            .path()
            .to_owned();
        state.rooms.leave("room", host.seat, Instant::now());
        state.media.sweep(&state.rooms);
        assert!(state.media.files.lock().unwrap().is_empty());
        assert!(!file_path.exists());
    }
    #[test]
    fn ranges_cover_seeking_and_reject_invalid_requests() {
        assert_eq!(byte_range(None, 100), Ok((0, 99, false)));
        assert_eq!(byte_range(Some("bytes=10-19"), 100), Ok((10, 19, true)));
        assert_eq!(byte_range(Some("bytes=90-"), 100), Ok((90, 99, true)));
        assert_eq!(byte_range(Some("bytes=-5"), 100), Ok((95, 99, true)));
        for value in [
            "bytes=100-",
            "bytes=5-2",
            "bytes=-0",
            "bytes=0-1,3-4",
            "invalid",
        ] {
            assert!(byte_range(Some(value), 100).is_err(), "{value}");
        }
    }
}
