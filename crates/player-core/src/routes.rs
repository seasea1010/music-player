//! HTTP APIルーティング。Python版 `player.py` の routes と同じ仕様。

use crate::{lyrics, ytdlp, AppConfig, AppState};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const MAX_UPLOAD_BYTES: usize = 1024 * 1024 * 1024; // 1GB

pub fn router(config: AppConfig) -> Router {
    let state = AppState::new(config);
    Router::new()
        .route("/api/resolve", post(api_resolve))
        .route("/api/prepare", post(api_prepare))
        .route("/api/search", get(api_search))
        .route("/api/suggest", get(api_suggest))
        .route("/api/lyrics", post(api_lyrics))
        .route("/api/sponsorblock", post(api_sponsorblock))
        .route(
            "/api/upload",
            post(api_upload).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/media/{area}/{name}", get(media))
        .route("/api/state", get(api_state_get).post(api_state_post))
        .route("/api/cache", get(api_cache))
        .route("/api/cache/clear", post(api_cache_clear))
        .route("/api/version", get(api_version))
        .route("/api/update-ytdlp", post(api_update_ytdlp))
        .route("/api/open-folder", post(api_open_folder))
        .layer(middleware::from_fn(local_only))
        .with_state(state)
}

// ===== 共通ヘルパー =====

fn ok(extra: Value) -> Response {
    let mut body = json!({ "ok": true });
    if let (Some(dst), Some(src)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    Json(body).into_response()
}

fn err(message: impl Into<String>, status: StatusCode) -> Response {
    let message = message.into();
    eprintln!("[エラー] {message}");
    (
        status,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn bad_request(message: impl Into<String>) -> Response {
    err(message, StatusCode::BAD_REQUEST)
}

/// リクエストボディをJSONとして読む。壊れていれば空オブジェクト（Python版 _json と同じ）。
async fn json_body(req: Request) -> Value {
    let bytes = match axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return json!({}),
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}))
}

/// POSTはローカルOriginからだけ許可（外部サイトからの操作を弾く）。
async fn local_only(req: Request, next: Next) -> Response {
    if req.method() == Method::POST {
        if let Some(origin) = req.headers().get(header::ORIGIN) {
            let origin = origin.to_str().unwrap_or("");
            if !origin.is_empty() && !is_local_origin(origin) {
                return err("許可されていない送信元です", StatusCode::FORBIDDEN);
            }
        }
    }
    next.run(req).await
}

fn is_local_origin(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let host_port = rest.split('/').next().unwrap_or("");
    let host = host_port.rsplit(':').last().unwrap_or(host_port);
    // ポート付きなら host:port 形式。ホスト部分だけ取り出す
    let host = if host_port.matches(':').count() == 1 {
        host_port.split(':').next().unwrap_or(host_port)
    } else {
        host
    };
    host == "127.0.0.1" || host == "localhost"
}

// ===== 曲取得・検索 =====

async fn api_resolve(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = json_body(req).await;
    let query = data
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if query.is_empty() {
        return bad_request("曲名かURLを入力してね");
    }
    let is_playlist = data.get("playlist").and_then(Value::as_bool) == Some(true)
        || (query.contains("list=") && !query.contains("watch?v="));
    if is_playlist {
        match ytdlp::resolve_playlist(&state.config, &query).await {
            Ok((name, tracks)) => ok(json!({ "name": name, "tracks": tracks })),
            Err(e) => bad_request(format!("取得に失敗しました: {e}")),
        }
    } else {
        match ytdlp::resolve_one(&state.config, &state.http, &query).await {
            Ok(track) => ok(json!({ "tracks": [track], "name": "" })),
            Err(e) => bad_request(format!("取得に失敗しました: {e}")),
        }
    }
}

async fn api_prepare(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = json_body(req).await;
    let track = data.get("track").cloned().unwrap_or_else(|| json!({}));
    if let Some(file) = track.get("file").and_then(Value::as_str) {
        if !file.is_empty() {
            let dir = if track.get("area").and_then(Value::as_str) == Some("library") {
                state.config.library_dir()
            } else {
                state.config.cache_dir()
            };
            let name = std::path::Path::new(file)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if dir.join(&name).is_file() {
                return ok(json!({ "track": track }));
            }
        }
    }
    let query = track
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| track.get("title").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    // 同一曲の同時prepareは合流させる（キー別ロックで直列化し、
    // 後続はキャッシュ索引ヒットで即返る）。同時実行は最大3本。
    let key = track
        .get("video_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&query)
        .to_string();
    let key_lock = state.prepare_lock(&key);
    let _key_guard = key_lock.lock().await;
    let _permit = state
        .prepare_semaphore
        .acquire()
        .await
        .expect("semaphore closed");
    match ytdlp::resolve_one(&state.config, &state.http, &query).await {
        Ok(prepared) => ok(json!({ "track": prepared })),
        Err(e) => bad_request(format!("取得に失敗しました: {e}")),
    }
}

async fn api_search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let q = params.get("q").map(|s| s.trim()).unwrap_or("");
    if q.is_empty() {
        return ok(json!({ "tracks": [] }));
    }
    let key = format!("search:{}", q.to_lowercase());
    if let Some(hit) = state
        .search_cache
        .get_ttl(&key, std::time::Duration::from_secs(300))
    {
        return ok(json!({ "tracks": hit }));
    }
    match ytdlp::search_tracks(&state.config, &state.http, q, 12).await {
        Ok(tracks) => {
            let value = serde_json::to_value(&tracks).unwrap_or_else(|_| json!([]));
            state.search_cache.put(key, value.clone());
            ok(json!({ "tracks": value }))
        }
        Err(e) => bad_request(format!("検索に失敗しました: {e}")),
    }
}

async fn api_suggest(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let q = params.get("q").map(|s| s.trim()).unwrap_or("");
    if q.is_empty() || q.starts_with("http") {
        return ok(json!({ "items": [] }));
    }
    let key = format!("suggest:{}", q.to_lowercase());
    if let Some(hit) = state
        .search_cache
        .get_ttl(&key, std::time::Duration::from_secs(300))
    {
        return ok(json!({ "items": hit }));
    }
    match ytdlp::search_tracks(&state.config, &state.http, q, 6).await {
        Ok(tracks) => {
            let items: Vec<Value> = tracks
                .iter()
                .map(|t| json!({ "title": t.title, "url": t.url }))
                .collect();
            let value = Value::Array(items);
            state.search_cache.put(key, value.clone());
            ok(json!({ "items": value }))
        }
        Err(_) => ok(json!({ "items": [] })),
    }
}

// ===== 歌詞・SponsorBlock =====

async fn api_lyrics(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = json_body(req).await;
    let track = data.get("track").cloned().unwrap_or_else(|| json!({}));
    let source = data
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();
    let track_key = ["video_id", "id", "title"]
        .iter()
        .filter_map(|k| track.get(k).and_then(Value::as_str))
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();
    let key = format!("{track_key}|{source}");
    // okは30分、notfoundは10分保持（保存時にTTLを分けるため
    // 取得時は長い方で見て、notfoundは保存時刻+10分で切る）
    if let Some(hit) = state
        .lyrics_cache
        .get_ttl(&key, std::time::Duration::from_secs(1800))
    {
        let notfound = hit.get("status").and_then(Value::as_str) == Some("notfound");
        if !notfound
            || state
                .lyrics_cache
                .get_ttl(&key, std::time::Duration::from_secs(600))
                .is_some()
        {
            return ok(json!({ "lyrics": hit }));
        }
    }
    match lyrics::fetch_lyrics(&track, &source).await {
        Ok(result) => {
            state.lyrics_cache.put(key, result.clone());
            ok(json!({ "lyrics": result }))
        }
        Err(e) => bad_request(format!("歌詞の取得に失敗しました: {e}")),
    }
}

async fn api_sponsorblock(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = json_body(req).await;
    let video_id = data
        .get("video_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(hit) = state
        .sponsor_cache
        .get_ttl(&video_id, std::time::Duration::from_secs(3600))
    {
        return ok(json!({ "segments": hit }));
    }
    let segments = sponsor_segments(&state.http, &video_id).await;
    let value = Value::Array(segments);
    state.sponsor_cache.put(video_id, value.clone());
    ok(json!({ "segments": value }))
}

async fn sponsor_segments(http: &reqwest::Client, video_id: &str) -> Vec<Value> {
    let valid = video_id.len() == 11
        && video_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid {
        return vec![];
    }
    let url = format!(
        "https://sponsor.ajay.app/api/skipSegments?videoID={video_id}\
         &categories=%5B%22sponsor%22%2C%22selfpromo%22%2C%22interaction%22\
         %2C%22intro%22%2C%22outro%22%2C%22music_offtopic%22%5D"
    );
    let Ok(resp) = http
        .get(&url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    else {
        return vec![];
    };
    let Ok(data) = resp.json::<Value>().await else {
        return vec![];
    };
    let Some(list) = data.as_array() else {
        return vec![];
    };
    list.iter()
        .filter_map(|s| {
            let seg = s.get("segment")?.as_array()?;
            Some(json!({
                "start": seg.first().cloned().unwrap_or(json!(0)),
                "end": seg.get(1).cloned().unwrap_or(json!(0)),
                "category": s.get("category").and_then(Value::as_str).unwrap_or(""),
            }))
        })
        .collect()
}

// ===== アップロード・メディア配信 =====

async fn api_upload(State(state): State<Arc<AppState>>, mut multipart: Multipart) -> Response {
    let mut tracks: Vec<Value> = Vec::new();
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return bad_request(format!("アップロードに失敗しました: {e}")),
        };
        if field.name() != Some("files") {
            continue;
        }
        let filename = field.file_name().unwrap_or("audio").to_string();
        let base_name = std::path::Path::new(&filename)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "audio".to_string());
        let ext = std::path::Path::new(&base_name)
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let mut field = field;
        if !ytdlp::is_audio_ext(&ext) {
            // 対応外は読み捨てる
            while let Ok(Some(_)) = field.chunk().await {}
            continue;
        }
        let stored = format!("{}.{}", &uuid::Uuid::new_v4().simple().to_string()[..16], ext);
        let path = state.config.library_dir().join(&stored);
        let mut file = match tokio::fs::File::create(&path).await {
            Ok(f) => f,
            Err(e) => return bad_request(format!("アップロードに失敗しました: {e}")),
        };
        let mut size: usize = 0;
        let mut write_error: Option<String> = None;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    size += chunk.len();
                    if size > MAX_UPLOAD_BYTES {
                        write_error = Some("ファイルが大きすぎます（1GBまで）".to_string());
                        break;
                    }
                    use tokio::io::AsyncWriteExt;
                    if let Err(e) = file.write_all(&chunk).await {
                        write_error = Some(format!("アップロードに失敗しました: {e}"));
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    write_error = Some(format!("アップロードに失敗しました: {e}"));
                    break;
                }
            }
        }
        drop(file);
        if let Some(message) = write_error {
            let _ = std::fs::remove_file(&path);
            return bad_request(message);
        }
        let converted = ytdlp::ensure_playable(&state.config, &path).await;
        let stored = if converted != path {
            let _ = std::fs::remove_file(&path);
            converted
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or(stored)
        } else {
            stored
        };
        let title = std::path::Path::new(&base_name)
            .file_stem()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or(base_name);
        tracks.push(json!({
            "id": format!("local-{stored}"),
            "title": title,
            "duration": 0,
            "artist": "",
            "track": "",
            "video_id": "",
            "thumbnail": "",
            "chapters": [],
            "source": "local",
            "file": stored,
            "area": "library",
            "url": "",
        }));
    }
    if tracks.is_empty() {
        return bad_request("対応している音声ファイルがありませんでした");
    }
    ok(json!({ "tracks": tracks }))
}

/// Rangeヘッダーを (開始, 終了) に解釈する。無効ならNone（全体配信）。
fn parse_range(header_value: &str, total: u64) -> Option<(u64, u64)> {
    let spec = header_value.strip_prefix("bytes=")?.trim();
    // 複数範囲は先頭だけ扱う
    let spec = spec.split(',').next()?.trim();
    let (start_s, end_s) = spec.split_once('-')?;
    if total == 0 {
        return None;
    }
    if start_s.is_empty() {
        // suffix: 末尾Nバイト
        let n: u64 = end_s.parse().ok()?;
        if n == 0 {
            return None;
        }
        let start = total.saturating_sub(n);
        return Some((start, total - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total {
        return None;
    }
    let end: u64 = if end_s.is_empty() {
        total - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

async fn media(
    State(state): State<Arc<AppState>>,
    Path((area, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let dir = match area.as_str() {
        "library" => state.config.library_dir(),
        "cache" => state.config.cache_dir(),
        _ => return err("見つかりません", StatusCode::NOT_FOUND),
    };
    // パストラバーサル防止: ファイル名部分だけ使う
    let name = std::path::Path::new(&name)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return err("見つかりません", StatusCode::NOT_FOUND);
    }
    let path = dir.join(&name);
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return err("見つかりません", StatusCode::NOT_FOUND),
    };
    let meta = match file.metadata().await {
        Ok(m) if m.is_file() => m,
        _ => return err("見つかりません", StatusCode::NOT_FOUND),
    };
    let total = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let etag = format!("\"{total}-{mtime}\"");
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == etag)
        .unwrap_or(false)
    {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        resp.headers_mut()
            .insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=86400"),
        );
        return resp;
    }
    let content_type = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();

    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_range(v, total));

    let (status, start, length) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        None => {
            // Range指定があったのに解釈できない場合は416
            if headers.contains_key(header::RANGE) && total > 0 {
                let mut resp = err("範囲が不正です", StatusCode::RANGE_NOT_SATISFIABLE);
                resp.headers_mut().insert(
                    header::CONTENT_RANGE,
                    HeaderValue::from_str(&format!("bytes */{total}")).unwrap(),
                );
                return resp;
            }
            (StatusCode::OK, 0, total)
        }
    };

    if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
        return err("読み込みに失敗しました", StatusCode::INTERNAL_SERVER_ERROR);
    }
    let stream =
        tokio_util::io::ReaderStream::with_capacity(file.take(length), 256 * 1024);
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(&content_type).unwrap());
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    if status == StatusCode::PARTIAL_CONTENT {
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {}-{}/{}", start, start + length - 1, total))
                .unwrap(),
        );
    }
    resp
}

// ===== 状態保存 =====

async fn api_state_get(State(state): State<Arc<AppState>>) -> Response {
    let path = state.config.state_path();
    match tokio::fs::read_to_string(&path).await {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(state_value) => ok(json!({ "state": state_value })),
            Err(e) => {
                eprintln!("[状態] 保存データが壊れているので退避します: {e}");
                let broken = path.with_extension("json.broken");
                let _ = tokio::fs::rename(&path, &broken).await;
                ok(json!({ "state": Value::Null }))
            }
        },
        Err(_) => ok(json!({ "state": Value::Null })),
    }
}

async fn api_state_post(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = json_body(req).await;
    let Some(state_value) = data.get("state").filter(|s| s.is_object()) else {
        return bad_request("保存データが不正です");
    };
    let path = state.config.state_path();
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string(state_value).unwrap_or_else(|_| "{}".to_string());
    if let Err(e) = tokio::fs::write(&tmp, text).await {
        return bad_request(format!("保存に失敗しました: {e}"));
    }
    if let Err(e) = tokio::fs::rename(&tmp, &path).await {
        return bad_request(format!("保存に失敗しました: {e}"));
    }
    ok(json!({}))
}

// ===== キャッシュ =====

fn dir_stats(dir: &std::path::Path, exclude_index: bool) -> (u64, u64) {
    let mut total = 0u64;
    let mut count = 0u64;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if exclude_index && e.file_name() == "index.json" {
                continue;
            }
            if let Ok(meta) = e.metadata() {
                if meta.is_file() {
                    total += meta.len();
                    count += 1;
                }
            }
        }
    }
    (total, count)
}

async fn api_cache(State(state): State<Arc<AppState>>) -> Response {
    let (cache_bytes, cache_count) = dir_stats(&state.config.cache_dir(), true);
    let (library_bytes, _) = dir_stats(&state.config.library_dir(), false);
    ok(json!({
        "cache_bytes": cache_bytes,
        "cache_count": cache_count,
        "library_bytes": library_bytes,
    }))
}

async fn api_cache_clear(State(state): State<Arc<AppState>>) -> Response {
    let mut removed = 0u64;
    if let Ok(entries) = std::fs::read_dir(state.config.cache_dir()) {
        for e in entries.flatten() {
            if e.file_name() == "index.json" {
                continue;
            }
            if std::fs::remove_file(e.path()).is_ok() {
                removed += 1;
            }
        }
    }
    ytdlp::clear_cache_index(&state.config);
    ok(json!({ "removed": removed }))
}

// ===== バージョン・更新・フォルダ =====

async fn api_version(State(state): State<Arc<AppState>>) -> Response {
    let yt_dlp = ytdlp::ytdlp_version(&state.config).await;
    ok(json!({
        "runtime": "rust",
        "version": env!("CARGO_PKG_VERSION"),
        "yt_dlp": yt_dlp,
        "platform": format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
    }))
}

async fn api_update_ytdlp(State(state): State<Arc<AppState>>) -> Response {
    match ytdlp::ytdlp_update(&state.config).await {
        Ok(message) => ok(json!({ "message": message })),
        Err(e) => bad_request(e),
    }
}

async fn api_open_folder(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = json_body(req).await;
    let name = data.get("name").and_then(Value::as_str).unwrap_or("");
    let path = match name {
        "cache" => state.config.cache_dir(),
        "library" => state.config.library_dir(),
        "data" => state.config.data_dir(),
        "app" => state.config.base_dir.clone(),
        _ => return bad_request("不明なフォルダです"),
    };
    let _ = std::fs::create_dir_all(&path);
    match open_folder(&path) {
        Ok(()) => ok(json!({})),
        Err(e) => bad_request(format!("開けませんでした: {e}")),
    }
}

fn open_folder(path: &std::path::Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(path);
        c
    };
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let mut cmd = {
        // Android等では開けない。Linuxデスクトップではxdg-openが使える
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use tower::ServiceExt;

    fn test_config() -> (AppConfig, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "player-core-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let config = AppConfig::new(&dir);
        config.ensure_dirs().unwrap();
        (config, dir)
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn range_parsing() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=100-", 1000), Some((100, 999)));
        assert_eq!(parse_range("bytes=-50", 1000), Some((950, 999)));
        assert_eq!(parse_range("bytes=0-9999", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=abc", 1000), None);
    }

    #[test]
    fn local_origin_check() {
        assert!(is_local_origin("http://127.0.0.1:45003"));
        assert!(is_local_origin("http://localhost:45003"));
        assert!(!is_local_origin("https://evil.example.com"));
        assert!(!is_local_origin("http://127.0.0.1.evil.com"));
    }

    #[tokio::test]
    async fn state_roundtrip_and_cache_and_media_range() {
        let (config, dir) = test_config();
        let app = router(config.clone());

        // 状態が無いときは state: null
        let resp = app
            .clone()
            .oneshot(Request::get("/api/state").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_json(resp).await["state"], Value::Null);

        // 保存 → 読み戻し
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/state")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"state":{"version":1,"queue":[]}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(Request::get("/api/state").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(body_json(resp).await["state"]["version"], json!(1));

        // 外部OriginのPOSTは403
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/state")
                    .header(header::ORIGIN, "https://evil.example.com")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"state":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // メディアRange配信
        std::fs::write(config.cache_dir().join("song.m4a"), b"0123456789").unwrap();
        let resp = app
            .clone()
            .oneshot(
                Request::get("/media/cache/song.m4a")
                    .header(header::RANGE, "bytes=2-5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 2-5/10"
        );
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&bytes[..], b"2345");

        // トラバーサルは404
        let resp = app
            .clone()
            .oneshot(
                Request::get("/media/cache/..%2Fstate.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // キャッシュ集計と削除
        let resp = app
            .clone()
            .oneshot(Request::get("/api/cache").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["cache_count"], json!(1));
        assert_eq!(v["cache_bytes"], json!(10));
        let resp = app
            .oneshot(
                Request::post("/api/cache/clear")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(body_json(resp).await["removed"], json!(1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_empty_query_is_error() {
        let (config, dir) = test_config();
        let app = router(config);
        let resp = app
            .oneshot(
                Request::post("/api/resolve")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"query":""}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(resp).await["ok"], json!(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
