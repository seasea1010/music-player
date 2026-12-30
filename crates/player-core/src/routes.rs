//! HTTP APIルーティング。Python版 `player.py` の routes と同じ仕様。

use crate::{lyrics, ytdlp, AppConfig, AppState};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

const MAX_UPLOAD_BYTES: usize = 1024 * 1024 * 1024; // 1GB

/// フロントが起動時トークンを送るヘッダ名。
pub const TOKEN_HEADER: &str = "x-music-player-token";

/// index.html 内でサーバーがトークンへ置換するプレースホルダ。
const TOKEN_PLACEHOLDER: &str = "__MUSIC_PLAYER_TOKEN__";

/// UIページの Content-Security-Policy（Tauriシェル／dev_server共通）。
/// インライン script / style / style属性 / onerror属性があるので
/// script-src・style-src に 'unsafe-inline' が要る。サムネイルは
/// https の外部画像と data:、音声と fetch は同一オリジンのみ。
const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; \
    script-src 'self' 'unsafe-inline'; \
    style-src 'self' 'unsafe-inline'; \
    img-src 'self' data: https:; \
    media-src 'self'; \
    connect-src 'self'; \
    font-src 'self' data:; \
    worker-src 'none'; \
    frame-src 'none'; \
    object-src 'none'; \
    base-uri 'none'; \
    form-action 'self'; \
    frame-ancestors 'none'";

/// APIだけのルーター。`/` のフロント配信は含まないので、
/// 通常は [`router_with_frontend`] を使うこと。
/// API・メディアは起動時トークン必須（HTML経由でしか渡らない）ため、
/// この形単体ではフロントから叩けない点に注意。
pub fn router(config: AppConfig) -> Router {
    router_and_token(config).0
}

/// APIルーターと、その起動時トークンを返す（組み込み・テスト用）。
pub fn router_and_token(config: AppConfig) -> (Router, String) {
    let state = prepare_state(config);
    let token = state.api_token.clone();
    (build_router(state, None), token)
}

/// フロント配信（`/`）込みのルーター。Tauriシェルも dev_server も
/// これを使う。`/` にも Host検証ミドルウェアが掛かり、HTMLには
/// 起動時トークンが埋め込まれる（フロントはAPI呼び出しで
/// [`TOKEN_HEADER`] ヘッダに載せて送る）。
pub fn router_with_frontend(config: AppConfig, index_html: &'static str) -> Router {
    let state = prepare_state(config);
    build_router(state, Some(index_html))
}

fn prepare_state(config: AppConfig) -> Arc<AppState> {
    // Tauriシェル経由でも data / library / .cache が揃うよう、ここで作る
    if let Err(e) = config.ensure_dirs() {
        eprintln!("[起動] フォルダを作れませんでした: {e}");
    }
    // キャッシュの定期prune（1時間ごと）
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let cache_dir = config.cache_dir();
        handle.spawn(async move {
            let mut interval =
                tokio::time::interval(std::time::Duration::from_secs(3600));
            interval.tick().await; // 起動直後は ensure_dirs で済んでいる
            loop {
                interval.tick().await;
                let dir = cache_dir.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    crate::prune_cache(&dir)
                })
                .await;
            }
        });
    }
    AppState::new(config)
}

fn build_router(state: Arc<AppState>, index_html: Option<&'static str>) -> Router {
    let mut app = Router::new()
        .route("/api/resolve", post(api_resolve))
        .route("/api/prepare", post(api_prepare))
        .route("/api/stream", get(api_stream))
        .route("/api/search", get(api_search))
        .route("/api/suggest", get(api_suggest))
        .route("/api/lyrics", post(api_lyrics))
        .route("/api/translate", post(api_translate))
        .route("/api/captions", post(api_captions))
        .route("/api/spotify", post(api_spotify))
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
        .route("/api/open-folder", post(api_open_folder));
    if let Some(html) = index_html {
        // トークンは起動ごとに固定なので、埋め込み済みHTMLを一度だけ作る
        let page = inject_token(html, &state.api_token);
        app = app.route(
            "/",
            get(move || {
                let page = page.clone();
                async move {
                    (
                        [
                            (header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY),
                            // トークン入りHTMLをキャッシュさせない
                            // （再起動後の古いトークン・漏洩防止）
                            (header::CACHE_CONTROL, "no-store"),
                        ],
                        Html(page),
                    )
                }
            }),
        );
    }
    app.layer(middleware::from_fn_with_state(state.clone(), local_only))
        .with_state(state)
}

/// HTMLへ起動時トークンを埋め込む。プレースホルダがあれば置換し、
/// 無ければ </head> の直前に meta を差し込む（旧HTMLでも壊れない）。
fn inject_token(html: &str, token: &str) -> String {
    if html.contains(TOKEN_PLACEHOLDER) {
        return html.replace(TOKEN_PLACEHOLDER, token);
    }
    let meta = format!(r#"<meta name="music-player-token" content="{token}">"#);
    if let Some(pos) = html.to_ascii_lowercase().find("</head>") {
        let mut out = String::with_capacity(html.len() + meta.len());
        out.push_str(&html[..pos]);
        out.push_str(&meta);
        out.push_str(&html[pos..]);
        out
    } else {
        format!("{meta}{html}")
    }
}

/// トークンの定数時間比較（長さが違う場合は即不一致）。
fn token_matches(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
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
    // ログにも長文・パス混じりの文面をそのまま残さない
    let logged: String = message.chars().take(200).collect();
    eprintln!("[エラー] {logged}");
    (
        status,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn bad_request(message: impl Into<String>) -> Response {
    err(message, StatusCode::BAD_REQUEST)
}

/// リクエストボディをJSONとして読む。
/// 壊れたJSON・大きすぎるボディ・JSON以外のContent-Typeは
/// 空オブジェクトに化けさせず、理由付きで400にする。
async fn json_body(req: Request) -> Result<Value, Response> {
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.starts_with("application/json") {
        return Err(bad_request(
            "Content-Typeはapplication/jsonで送ってね",
        ));
    }
    let bytes = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
        .await
        .map_err(|_| bad_request("リクエストが大きすぎます（16MBまで）"))?;
    if bytes.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| bad_request("JSONの形式が壊れています"))
}

/// 全メソッドで Host を検証し（DNSリバインディング対策）、
/// Origin がある場合はローカルOriginだけ許可する（CSRF対策）。
/// GETでも yt-dlp 起動や状態読み取りがあるので例外を作らない。
/// さらに `/`（トークン配布元）以外は起動時トークン必須にして、
/// Origin無しで叩けるローカルの他プロセス／curlを弾く。
/// トークンは原則ヘッダで受ける。`<audio>` のメディア取得と
/// sendBeacon はヘッダを付けられないため、クエリ `token=` も受ける。
async fn local_only(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(is_local_host)
        .unwrap_or(false);
    if !host_ok {
        return err("許可されていない送信元です", StatusCode::FORBIDDEN);
    }
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let origin = origin.to_str().unwrap_or("");
        if origin.is_empty() || !is_local_origin(origin) {
            return err("許可されていない送信元です", StatusCode::FORBIDDEN);
        }
    }
    // ブラウザが付ける Sec-Fetch-Site が cross-site なら外部サイト発
    if let Some(site) = req.headers().get("sec-fetch-site") {
        if site.to_str().unwrap_or("") == "cross-site" {
            return err("許可されていない送信元です", StatusCode::FORBIDDEN);
        }
    }
    // `/` 以外は起動時トークン必須（API全般＋メディア）
    if req.uri().path() != "/" {
        let header_token = req
            .headers()
            .get(TOKEN_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let query_token = req
            .uri()
            .query()
            .and_then(|q| {
                q.split('&').find_map(|pair| pair.strip_prefix("token="))
            })
            .unwrap_or("");
        if !token_matches(header_token, &state.api_token)
            && !token_matches(query_token, &state.api_token)
        {
            return err("許可されていない送信元です", StatusCode::FORBIDDEN);
        }
    }
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// Host ヘッダー（host[:port] / [::1][:port]）がローカルかどうか。
fn is_local_host(host_header: &str) -> bool {
    let host = parse_authority_host(host_header);
    matches!(host.as_deref(), Some("127.0.0.1" | "localhost" | "::1"))
}

/// authority 文字列からホスト部分だけを取り出す。
fn parse_authority_host(authority: &str) -> Option<String> {
    let authority = authority.trim();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        // [::1] / [::1]:port 形式
        let (host, tail) = rest.split_once(']')?;
        if tail.is_empty() || tail.starts_with(':') {
            return Some(host.to_ascii_lowercase());
        }
        return None;
    }
    let host = authority.split(':').next().unwrap_or("");
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

fn is_local_origin(origin: &str) -> bool {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    // パス付きOriginは通常あり得ない。authorityだけを見る
    match parse_authority_host(authority).as_deref() {
        Some("127.0.0.1" | "localhost" | "::1") => true,
        _ => false,
    }
}

// ===== 曲取得・検索 =====

async fn api_resolve(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let query = data
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if query.is_empty() {
        return bad_request("曲名かURLを入力してね");
    }
    if let Err(e) = ytdlp::validate_query(&query) {
        return bad_request(e);
    }
    let is_playlist = data.get("playlist").and_then(Value::as_bool) == Some(true)
        || (ytdlp::is_youtube_url(&query)
            && query.contains("list=")
            && !query.contains("watch?v="));
    // 同一クエリの同時解決は合流させ、yt-dlp起動は全体上限の中で行う
    let _key_guard = state
        .key_locks
        .lock(&format!("resolve:{is_playlist}:{query}"))
        .await;
    let _permit = state
        .ytdlp_semaphore
        .acquire()
        .await
        .expect("semaphore closed");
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
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let track = data.get("track").cloned().unwrap_or_else(|| json!({}));
    if let Some(file) = track.get("file").and_then(Value::as_str) {
        if !file.is_empty() {
            let dir = if track.get("area").and_then(Value::as_str) == Some("library") {
                state.config.library_dir()
            } else {
                state.config.cache_dir()
            };
            // area配下の実ファイル（symlinkで外を指さない）だけ即返す
            if ytdlp::file_within(&dir, file).is_some() {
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
    if query.is_empty() {
        return bad_request("曲が指定されていません");
    }
    if let Err(e) = ytdlp::validate_query(&query) {
        return bad_request(e);
    }
    // 同一曲の同時prepareは合流させる（キー別ロックで直列化し、
    // 後続はキャッシュ索引ヒットで即返る）。同時実行は全体上限の中。
    let key = track
        .get("video_id")
        .and_then(Value::as_str)
        .filter(|s| ytdlp::is_video_id(s))
        .unwrap_or(&query)
        .to_string();
    let _key_guard = state.key_locks.lock(&format!("prepare:{key}")).await;
    let _prepare_permit = state
        .prepare_semaphore
        .acquire()
        .await
        .expect("semaphore closed");
    let _permit = state
        .ytdlp_semaphore
        .acquire()
        .await
        .expect("semaphore closed");
    match ytdlp::resolve_one(&state.config, &state.http, &query).await {
        Ok(prepared) => ok(json!({ "track": prepared })),
        Err(e) => bad_request(format!("取得に失敗しました: {e}")),
    }
}


/// ストリーム再生: 直URLを取得して同一オリジンで中継する。
/// <audio> はすぐ再生を始められ、裏でキャッシュへのダウンロードも走る。
/// Range はそのまま上流へ転送するのでシークも効く。
async fn api_stream(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let video_id = params.get("video_id").map(|s| s.trim()).unwrap_or("");
    if !ytdlp::is_video_id(video_id) {
        return err("video_id が不正です", StatusCode::BAD_REQUEST);
    }
    // キャッシュ済みならそちらへ（Range・ETag は media 側に任せる）
    if let Some(cached) = ytdlp::cached_track(&state.config, video_id) {
        if !cached.file.is_empty() {
            let location = format!(
                "/media/{}/{}?token={}",
                cached.area,
                cached.file,
                params.get("token").cloned().unwrap_or_default()
            );
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::TEMPORARY_REDIRECT;
            if let Ok(v) = HeaderValue::from_str(&location) {
                resp.headers_mut().insert(header::LOCATION, v);
            }
            return resp;
        }
    }
    // 裏でキャッシュへダウンロード（同一曲は key_locks で合流し二重に走らない）
    {
        let state = state.clone();
        let video_id = video_id.to_string();
        tokio::spawn(async move {
            let _key_guard = state.key_locks.lock(&format!("prepare:{video_id}")).await;
            if ytdlp::cached_track(&state.config, &video_id).is_some() {
                return;
            }
            let Ok(_prepare_permit) = state.prepare_semaphore.acquire().await else {
                return;
            };
            let Ok(_permit) = state.ytdlp_semaphore.acquire().await else {
                return;
            };
            let query = format!("https://www.youtube.com/watch?v={video_id}");
            let _ = ytdlp::resolve_one(&state.config, &state.http, &query).await;
        });
    }
    // 直URL（30分キャッシュ、同一曲の同時取得は合流）
    let cache_key = format!("stream:{video_id}");
    let direct = match state
        .stream_cache
        .get_ttl(&cache_key, std::time::Duration::from_secs(1800))
        .and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()))
    {
        Some(url) => url,
        None => {
            let _key_guard = state.key_locks.lock(&cache_key).await;
            match state
                .stream_cache
                .get_ttl(&cache_key, std::time::Duration::from_secs(1800))
                .and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()))
            {
                Some(url) => url,
                None => {
                    let _permit = state
                        .ytdlp_semaphore
                        .acquire()
                        .await
                        .expect("semaphore closed");
                    match ytdlp::stream_url(&state.config, video_id).await {
                        Ok(url) => {
                            state.stream_cache.put(cache_key, json!(url));
                            url
                        }
                        Err(e) => {
                            return err(
                                format!("ストリーム取得に失敗しました: {e}"),
                                StatusCode::BAD_GATEWAY,
                            )
                        }
                    }
                }
            }
        }
    };
    // 上流へ Range を転送して中継。全体タイムアウトは付けない
    // （曲の長さ分流れるため）。接続だけ上限を付ける。
    let mut req = state
        .http
        .get(&direct)
        .header(header::USER_AGENT, ytdlp::BROWSER_UA)
        .timeout(std::time::Duration::from_secs(3600));
    if let Some(range) = headers.get(header::RANGE) {
        req = req.header(header::RANGE, range.clone());
    }
    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return err(
                format!("ストリームに接続できません: {e}"),
                StatusCode::BAD_GATEWAY,
            )
        }
    };
    let status = upstream.status();
    if !(status.is_success() || status == reqwest::StatusCode::PARTIAL_CONTENT) {
        // 直URL失効の可能性。キャッシュを捨てて次回取り直す
        state.stream_cache.put(format!("stream:{video_id}"), json!(""));
        return err("ストリームが取得できませんでした", StatusCode::BAD_GATEWAY);
    }
    let upstream_headers: Vec<(header::HeaderName, HeaderValue)> = [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ]
    .into_iter()
    .filter_map(|name| {
        upstream
            .headers()
            .get(&name)
            .and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok())
            .map(|v| (name, v))
    })
    .collect();
    let mut resp = Response::new(Body::from_stream(upstream.bytes_stream()));
    *resp.status_mut() =
        StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK);
    let h = resp.headers_mut();
    for (name, v) in upstream_headers {
        h.insert(name, v);
    }
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn api_search(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let q = params.get("q").map(|s| s.trim()).unwrap_or("");
    if q.is_empty() {
        return ok(json!({ "tracks": [] }));
    }
    if q.chars().count() > 200 {
        return bad_request("検索語が長すぎます");
    }
    // URL（内部・任意・YouTube問わず）を検索語として
    // yt-dlp／Invidious（第三者）へ流さない
    if ytdlp::is_url_like(q) {
        return bad_request("URLは検索ではなく再生・追加から入力してね");
    }
    let key = format!("search:{}", q.to_lowercase());
    if let Some(hit) = state
        .search_cache
        .get_ttl(&key, std::time::Duration::from_secs(300))
    {
        return ok(json!({ "tracks": hit }));
    }
    // 同一検索の同時実行は合流させ、後続はキャッシュで即返す
    let _key_guard = state.key_locks.lock(&key).await;
    if let Some(hit) = state
        .search_cache
        .get_ttl(&key, std::time::Duration::from_secs(300))
    {
        return ok(json!({ "tracks": hit }));
    }
    let _permit = state
        .ytdlp_semaphore
        .acquire()
        .await
        .expect("semaphore closed");
    // 全体上限。どの経路で詰まってもフロントを待たせ続けない
    let search = tokio::time::timeout(
        std::time::Duration::from_secs(50),
        ytdlp::search_tracks(&state.config, &state.http, q, 12),
    )
    .await
    .unwrap_or_else(|_| Err("検索がタイムアウトしました。もう一度試してね".to_string()));
    match search {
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
    if q.is_empty() || ytdlp::is_url_like(q) || q.chars().count() > 100 {
        return ok(json!({ "items": [] }));
    }
    let key = format!("suggest:{}", q.to_lowercase());
    if let Some(hit) = state
        .search_cache
        .get_ttl(&key, std::time::Duration::from_secs(300))
    {
        return ok(json!({ "items": hit }));
    }
    let _key_guard = state.key_locks.lock(&key).await;
    if let Some(hit) = state
        .search_cache
        .get_ttl(&key, std::time::Duration::from_secs(300))
    {
        return ok(json!({ "items": hit }));
    }
    // 入力中に出すのは曲ではなくキーワード候補だけ
    let keywords = ytdlp::suggest_keywords(&state.http, q).await;
    let value = Value::Array(
        keywords
            .into_iter()
            .map(|k| json!({ "keyword": k }))
            .collect(),
    );
    state.search_cache.put(key, value.clone());
    ok(json!({ "items": value }))
}

// ===== 歌詞・SponsorBlock =====

async fn api_lyrics(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let track = data.get("track").cloned().unwrap_or_else(|| json!({}));
    let source = data
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("auto")
        .to_string();
    if source.chars().count() > 64
        || !source
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.'))
    {
        return bad_request("歌詞ソース指定が不正です");
    }
    // 同名異曲で歌詞が混ざらないよう artist / duration もキーに入れる
    let field = |name: &str| {
        track
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase()
    };
    let duration = track
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite())
        .map(|d| d.round() as i64)
        .unwrap_or(0);
    let key = format!(
        "{}|{}|{}|{}|{source}",
        field("video_id"),
        field("title"),
        field("artist"),
        duration
    );
    let cached = |state: &AppState| -> Option<Value> {
        // okは30分、notfoundは10分保持
        let hit = state
            .lyrics_cache
            .get_ttl(&key, std::time::Duration::from_secs(1800))?;
        let notfound = hit.get("status").and_then(Value::as_str) == Some("notfound");
        if !notfound
            || state
                .lyrics_cache
                .get_ttl(&key, std::time::Duration::from_secs(600))
                .is_some()
        {
            Some(hit)
        } else {
            None
        }
    };
    if let Some(hit) = cached(&state) {
        return ok(json!({ "lyrics": hit }));
    }
    // 同一曲の歌詞取得は合流させ、同時実行にも上限を付ける
    let _key_guard = state.key_locks.lock(&format!("lyrics:{key}")).await;
    if let Some(hit) = cached(&state) {
        return ok(json!({ "lyrics": hit }));
    }
    let _permit = state
        .lyrics_semaphore
        .acquire()
        .await
        .expect("semaphore closed");
    match lyrics::fetch_lyrics(&track, &source).await {
        Ok(result) => {
            state.lyrics_cache.put(key, result.clone());
            ok(json!({ "lyrics": result }))
        }
        Err(e) => bad_request(format!("歌詞の取得に失敗しました: {e}")),
    }
}


/// 歌詞翻訳。無料経路（Google翻訳の公開エンドポイント→MyMemory）を順に試す。
/// 結果はキャッシュし、同じ行を何度も翻訳しない。

/// YouTube字幕トラック一覧。

/// Spotifyの曲/プレイリスト/アルバムURLから曲名・アーティスト一覧を取得する。
/// 公式APIは認証が必要なため、公開埋め込みページのデータを使う。
async fn api_spotify(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let url = data.get("url").and_then(Value::as_str).unwrap_or("");
    let Some((kind, id)) = parse_spotify_url(url) else {
        return bad_request("SpotifyのURLとして読み取れませんでした");
    };
    let embed = format!("https://open.spotify.com/embed/{kind}/{id}");
    let page = match state
        .http
        .get(&embed)
        .header("User-Agent", "Mozilla/5.0")
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.text().await {
            Ok(t) => t,
            Err(_) => return bad_request("Spotifyから取得できませんでした"),
        },
        _ => return bad_request("Spotifyから取得できませんでした（非公開プレイリスト等）"),
    };
    let Some(start) = page.find("__NEXT_DATA__") else {
        return bad_request("Spotifyのデータを読み取れませんでした");
    };
    let Some(json_start) = page[start..].find('>') else {
        return bad_request("Spotifyのデータを読み取れませんでした");
    };
    let rest = &page[start + json_start + 1..];
    let Some(json_end) = rest.find("</script>") else {
        return bad_request("Spotifyのデータを読み取れませんでした");
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&rest[..json_end]) else {
        return bad_request("Spotifyのデータを読み取れませんでした");
    };
    let entity = parsed
        .pointer("/props/pageProps/state/data/entity")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut tracks = Vec::new();
    let make_track = |t: &Value| -> Option<Value> {
        let title = t
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| t.get("name").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        if title.is_empty() {
            return None;
        }
        let artist = t
            .get("artists")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.get("name").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let duration = t
            .get("duration")
            .and_then(Value::as_f64)
            .map(|ms| ms / 1000.0)
            .unwrap_or(0.0);
        Some(json!({"title": title, "artist": artist, "duration": duration}))
    };
    if let Some(list) = entity.get("trackList").and_then(Value::as_array) {
        for t in list.iter().take(100) {
            if let Some(v) = make_track(t) {
                tracks.push(v);
            }
        }
    }
    if tracks.is_empty() {
        if let Some(v) = make_track(&entity) {
            tracks.push(v);
        }
    }
    if tracks.is_empty() {
        return bad_request("Spotifyの曲一覧が空でした");
    }
    ok(json!({
        "name": entity.get("name").and_then(Value::as_str).unwrap_or(""),
        "tracks": tracks,
    }))
}

fn parse_spotify_url(url: &str) -> Option<(&'static str, String)> {
    let rest = url
        .trim()
        .strip_prefix("https://open.spotify.com/")
        .or_else(|| url.trim().strip_prefix("http://open.spotify.com/"))
        .or_else(|| url.trim().strip_prefix("open.spotify.com/"))?;
    let rest = rest.strip_prefix("intl-ja/").unwrap_or(rest);
    let mut parts = rest.split('/');
    let kind = match parts.next()? {
        "track" => "track",
        "playlist" => "playlist",
        "album" => "album",
        _ => return None,
    };
    let id: String = parts
        .next()?
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    if id.len() < 10 {
        return None;
    }
    Some((kind, id))
}

async fn api_captions(State(_state): State<Arc<AppState>>, req: Request) -> Response {
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let track = data.get("track").cloned().unwrap_or_else(|| json!({}));
    let tracks = lyrics::list_captions(&track).await;
    ok(json!({ "captions": tracks }))
}

async fn api_translate(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let target = data
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("ja")
        .to_string();
    if !["ja", "en", "ko", "zh-CN", "zh-TW"].contains(&target.as_str()) {
        return bad_request("対応していない言語です");
    }
    let texts: Vec<String> = data
        .get("texts")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|t| t.chars().take(300).collect::<String>())
                .take(120)
                .collect()
        })
        .unwrap_or_default();
    let mut out: Vec<String> = Vec::with_capacity(texts.len());
    for text in &texts {
        if text.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let key = format!("translate:{target}:{text}");
        if let Some(hit) = state
            .lyrics_cache
            .get_ttl(&key, std::time::Duration::from_secs(86400))
            .and_then(|v| v.as_str().map(|s| s.to_string()))
        {
            out.push(hit);
            continue;
        }
        let translated = translate_one(&state.http, text, &target).await;
        if let Some(t) = &translated {
            state.lyrics_cache.put(key, json!(t));
        }
        out.push(translated.unwrap_or_default());
    }
    ok(json!({ "translations": out }))
}

async fn translate_one(http: &reqwest::Client, text: &str, target: &str) -> Option<String> {
    // 1) Google翻訳 公開エンドポイント
    if let Ok(resp) = http
        .get("https://translate.googleapis.com/translate_a/single")
        .query(&[
            ("client", "gtx"),
            ("sl", "auto"),
            ("tl", target),
            ("dt", "t"),
            ("q", text),
        ])
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(data) = resp.json::<Value>().await {
                if let Some(segments) = data.get(0).and_then(Value::as_array) {
                    let joined: String = segments
                        .iter()
                        .filter_map(|seg| seg.get(0).and_then(Value::as_str))
                        .collect();
                    if !joined.trim().is_empty() {
                        return Some(joined);
                    }
                }
            }
        }
    }
    // 2) MyMemory（無料枠）
    let langpair = format!("autodetect|{target}");
    if let Ok(resp) = http
        .get("https://api.mymemory.translated.net/get")
        .query(&[("q", text), ("langpair", langpair.as_str())])
        .timeout(std::time::Duration::from_secs(8))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(data) = resp.json::<Value>().await {
                if let Some(t) = data
                    .get("responseData")
                    .and_then(|d| d.get("translatedText"))
                    .and_then(Value::as_str)
                {
                    if !t.trim().is_empty() && !t.contains("MYMEMORY WARNING") {
                        return Some(t.to_string());
                    }
                }
            }
        }
    }
    None
}

async fn api_sponsorblock(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let video_id = data
        .get("video_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // 不正IDはキャッシュにも外部照会にも回さない
    if !ytdlp::is_video_id(&video_id) {
        return ok(json!({ "segments": [] }));
    }
    if let Some(hit) = state
        .sponsor_cache
        .get_ttl(&video_id, std::time::Duration::from_secs(3600))
    {
        return ok(json!({ "segments": hit }));
    }
    let _key_guard = state
        .key_locks
        .lock(&format!("sponsor:{video_id}"))
        .await;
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

/// SponsorBlock をハッシュプレフィックス照会で引く。
/// video_id そのものを外部へ送らない（SHA-256 の先頭4桁だけ）。
async fn sponsor_segments(http: &reqwest::Client, video_id: &str) -> Vec<Value> {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(video_id.as_bytes());
    let prefix = format!("{:02x}{:02x}", hash[0], hash[1]);
    let url = format!(
        "https://sponsor.ajay.app/api/skipSegments/{prefix}         ?categories=%5B%22sponsor%22%2C%22selfpromo%22%2C%22interaction%22         %2C%22intro%22%2C%22outro%22%2C%22music_offtopic%22%5D"
    );
    let Ok(resp) = http
        .get(&url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    else {
        return vec![];
    };
    if !resp.status().is_success() {
        return vec![];
    }
    let Ok(body) = ytdlp::read_body_capped(resp, 1024 * 1024).await else {
        return vec![];
    };
    let Ok(data) = serde_json::from_slice::<Value>(&body) else {
        return vec![];
    };
    let Some(list) = data.as_array() else {
        return vec![];
    };
    const CATEGORIES: &[&str] = &[
        "sponsor",
        "selfpromo",
        "interaction",
        "intro",
        "outro",
        "music_offtopic",
    ];
    // ハッシュ照会の応答は [{videoID, segments:[...]}] 形式。
    // 自分の videoID のものだけ拾う。
    let mut out = Vec::new();
    for entry in list {
        if entry.get("videoID").and_then(Value::as_str) != Some(video_id) {
            continue;
        }
        let Some(segments) = entry.get("segments").and_then(Value::as_array) else {
            continue;
        };
        for s in segments {
            let Some(seg) = s.get("segment").and_then(Value::as_array) else {
                continue;
            };
            let start = seg.first().and_then(Value::as_f64);
            let end = seg.get(1).and_then(Value::as_f64);
            let category = s.get("category").and_then(Value::as_str).unwrap_or("");
            if let (Some(start), Some(end)) = (start, end) {
                if start.is_finite()
                    && end.is_finite()
                    && start >= 0.0
                    && end > start
                    && end - start <= 3600.0
                    && CATEGORIES.contains(&category)
                {
                    out.push(json!({
                        "start": start,
                        "end": end,
                        "category": category,
                    }));
                }
            }
        }
    }
    out
}

// ===== アップロード・メディア配信 =====

const MAX_UPLOAD_FILES: usize = 100;

/// 先頭バイトで音声ファイルらしいか確認する（拡張子偽装対策）。
fn sniff_audio(head: &[u8], ext: &str) -> bool {
    let starts = |magic: &[u8]| head.starts_with(magic);
    match ext {
        "mp3" => starts(b"ID3") || (head.len() >= 2 && head[0] == 0xFF && head[1] & 0xE0 == 0xE0),
        "flac" => starts(b"fLaC"),
        "ogg" | "opus" => starts(b"OggS"),
        "wav" => head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE",
        "aiff" | "aif" => {
            head.len() >= 12 && &head[0..4] == b"FORM" && &head[8..11] == b"AIF"
        }
        "m4a" | "mp4" | "aac" => {
            (head.len() >= 8 && &head[4..8] == b"ftyp")
                || (head.len() >= 2 && head[0] == 0xFF && head[1] & 0xF6 == 0xF0)
        }
        "webm" => starts(&[0x1A, 0x45, 0xDF, 0xA3]),
        _ => false,
    }
}

async fn api_upload(State(state): State<Arc<AppState>>, mut multipart: Multipart) -> Response {
    let _ = tokio::fs::create_dir_all(state.config.library_dir()).await;
    let mut tracks: Vec<Value> = Vec::new();
    // 途中失敗時に孤児ファイルを残さないよう、作ったものを全部覚える
    let mut created: Vec<std::path::PathBuf> = Vec::new();
    let mut total_bytes: usize = 0;
    let mut file_count: usize = 0;

    macro_rules! fail {
        ($message:expr) => {{
            for path in &created {
                let _ = std::fs::remove_file(path);
            }
            return bad_request($message);
        }};
    }

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => fail!(format!("アップロードに失敗しました: {e}")),
        };
        if field.name() != Some("files") {
            continue;
        }
        file_count += 1;
        if file_count > MAX_UPLOAD_FILES {
            fail!(format!("一度に取り込めるのは{MAX_UPLOAD_FILES}ファイルまでだよ"));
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
            // 対応外は読み捨てる（全体上限には数える）
            loop {
                match field.chunk().await {
                    Ok(Some(chunk)) => {
                        total_bytes += chunk.len();
                        if total_bytes > MAX_UPLOAD_BYTES {
                            fail!("ファイルが大きすぎます（合計1GBまで）".to_string());
                        }
                    }
                    _ => break,
                }
            }
            continue;
        }
        let stored = format!("{}.{}", &uuid::Uuid::new_v4().simple().to_string()[..16], ext);
        let path = state.config.library_dir().join(&stored);
        let mut file = match tokio::fs::File::create(&path).await {
            Ok(f) => f,
            Err(e) => fail!(format!("アップロードに失敗しました: {e}")),
        };
        created.push(path.clone());
        let mut size: usize = 0;
        let mut head: Vec<u8> = Vec::new();
        let mut write_error: Option<String> = None;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    size += chunk.len();
                    total_bytes += chunk.len();
                    if head.len() < 16 {
                        let take = (16 - head.len()).min(chunk.len());
                        head.extend_from_slice(&chunk[..take]);
                    }
                    if total_bytes > MAX_UPLOAD_BYTES {
                        write_error =
                            Some("ファイルが大きすぎます（合計1GBまで）".to_string());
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
            fail!(message);
        }
        if size == 0 {
            let _ = std::fs::remove_file(&path);
            created.retain(|p| p != &path);
            continue;
        }
        if !sniff_audio(&head, &ext) {
            let _ = std::fs::remove_file(&path);
            created.retain(|p| p != &path);
            continue;
        }
        let converted = ytdlp::ensure_playable(&state.config, &path).await;
        let stored = if converted != path {
            created.push(converted.clone());
            let _ = std::fs::remove_file(&path);
            created.retain(|p| p != &path);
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
        for path in &created {
            let _ = std::fs::remove_file(path);
        }
        return bad_request("対応している音声ファイルがありませんでした");
    }
    ok(json!({ "tracks": tracks }))
}

/// Rangeヘッダーを (開始, 終了) に解釈する。無効ならNone。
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
    let start: u64 = start_s.trim().parse().ok()?;
    if start >= total {
        return None;
    }
    let end: u64 = if end_s.trim().is_empty() {
        total - 1
    } else {
        end_s.trim().parse::<u64>().ok()?.min(total - 1)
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
    // area配下の実ファイルだけ配信（トラバーサル・symlink脱出防止）
    let Some(path) = ytdlp::file_within(&dir, &name) else {
        return err("見つかりません", StatusCode::NOT_FOUND);
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => return err("見つかりません", StatusCode::NOT_FOUND),
    };
    let meta = match file.metadata().await {
        Ok(m) if m.is_file() => m,
        _ => return err("見つかりません", StatusCode::NOT_FOUND),
    };
    let total = meta.len();
    // ETag はサイズ＋mtime（ナノ秒）で、同秒差し替えでも変わる
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let etag = format!("\"{total}-{mtime_nanos}\"");
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .any(|candidate| candidate.trim() == etag || candidate.trim() == "*")
        })
        .unwrap_or(false);
    if if_none_match {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        let h = resp.headers_mut();
        h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
        h.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=300"),
        );
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return resp;
    }
    let content_type = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();

    // If-Range が現在のETagと違う場合はRangeを無視して全体を返す
    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let if_range_ok = headers
        .get(header::IF_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == etag)
        .unwrap_or(true);
    let range = if if_range_ok {
        range_header.and_then(|v| parse_range(v, total))
    } else {
        None
    };

    let (status, start, length) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        None => {
            // Range指定があったのに解釈できない場合は416
            // （空ファイルへのRangeも含む）
            if range_header.is_some() && if_range_ok {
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
        HeaderValue::from_static("private, max-age=300"),
    );
    h.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
    // アップロード偽装ファイルが同一オリジンでHTMLとして
    // 解釈されないよう、スニッフィング禁止＋CSPで固める
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline"),
    );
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
                // 退避先は一意にして、前の退避を上書きしない
                let broken = path.with_extension(format!(
                    "json.broken-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                let _ = tokio::fs::rename(&path, &broken).await;
                ok(json!({
                    "state": Value::Null,
                    "warning": "保存データが壊れていたので退避しました",
                }))
            }
        },
        // ファイルが無いときだけ「初期状態」。権限エラー等を null に
        // 化けさせると、フロントの次の保存で既存データを消してしまう。
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ok(json!({ "state": Value::Null }))
        }
        Err(e) => err(
            format!("保存データを読めませんでした: {e}"),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

async fn api_state_post(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(state_value) = data.get("state").filter(|s| s.is_object()).cloned() else {
        return bad_request("保存データが不正です");
    };
    // 保存同士を直列化し、一意tmp→fsync→renameで原子的に書く
    let _guard = state.state_lock.lock().await;
    let path = state.config.state_path();
    let text = match serde_json::to_string(&state_value) {
        Ok(t) => t,
        Err(_) => return bad_request("保存データが不正です"),
    };
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!(
            "json.tmp-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let written = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &path)?;
            // rename 自体の永続化（Unix）
            #[cfg(unix)]
            if let Some(parent) = path.parent() {
                if let Ok(dir) = std::fs::File::open(parent) {
                    let _ = dir.sync_all();
                }
            }
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    })
    .await;
    match result {
        Ok(Ok(())) => ok(json!({})),
        Ok(Err(e)) => bad_request(format!("保存に失敗しました: {e}")),
        Err(_) => err("保存に失敗しました", StatusCode::INTERNAL_SERVER_ERROR),
    }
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
    let cache_dir = state.config.cache_dir();
    let library_dir = state.config.library_dir();
    let stats = tokio::task::spawn_blocking(move || {
        let (cache_bytes, cache_count) = dir_stats(&cache_dir, true);
        let (library_bytes, _) = dir_stats(&library_dir, false);
        (cache_bytes, cache_count, library_bytes)
    })
    .await
    .unwrap_or((0, 0, 0));
    ok(json!({
        "cache_bytes": stats.0,
        "cache_count": stats.1,
        "library_bytes": stats.2,
    }))
}

async fn api_cache_clear(State(state): State<Arc<AppState>>) -> Response {
    // ダウンロード中・再生取得中のファイルを消さないよう、
    // prepare の許可を全部取ってから消す
    let _permits = state
        .prepare_semaphore
        .acquire_many(3)
        .await
        .expect("semaphore closed");
    let cache_dir = state.config.cache_dir();
    let removed = tokio::task::spawn_blocking(move || {
        let mut removed = 0u64;
        if let Ok(entries) = std::fs::read_dir(&cache_dir) {
            for e in entries.flatten() {
                if e.file_name() == "index.json" {
                    continue;
                }
                // ディレクトリは消さない（想定外のものに触らない）
                let is_file = e
                    .file_type()
                    .map(|t| t.is_file() || t.is_symlink())
                    .unwrap_or(false);
                if is_file && std::fs::remove_file(e.path()).is_ok() {
                    removed += 1;
                }
            }
        }
        removed
    })
    .await
    .unwrap_or(0);
    ytdlp::clear_cache_index(&state.config).await;
    ok(json!({ "removed": removed }))
}

// ===== バージョン・更新・フォルダ =====

async fn api_version(State(state): State<Arc<AppState>>) -> Response {
    // バージョン取得で毎回 yt-dlp を spawn しない（5分キャッシュ＋合流）
    let cached = {
        let cache = crate::lock(&state.version_cache);
        cache
            .as_ref()
            .filter(|(at, _)| at.elapsed() < std::time::Duration::from_secs(300))
            .map(|(_, v)| v.clone())
    };
    let yt_dlp = match cached {
        Some(v) => v,
        None => {
            let _key_guard = state.key_locks.lock("version").await;
            let cached = {
                let cache = crate::lock(&state.version_cache);
                cache
                    .as_ref()
                    .filter(|(at, _)| {
                        at.elapsed() < std::time::Duration::from_secs(300)
                    })
                    .map(|(_, v)| v.clone())
            };
            match cached {
                Some(v) => v,
                None => {
                    let v = ytdlp::ytdlp_version(&state.config).await;
                    if v != "不明" {
                        *crate::lock(&state.version_cache) =
                            Some((std::time::Instant::now(), v.clone()));
                    }
                    v
                }
            }
        }
    };
    ok(json!({
        "runtime": "rust",
        "version": env!("CARGO_PKG_VERSION"),
        "yt_dlp": yt_dlp,
        "cookies_in_use": ytdlp::cookies_in_use(&state.config),
        "platform": format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
    }))
}

async fn api_update_ytdlp(State(state): State<Arc<AppState>>) -> Response {
    // 実行中の yt-dlp（検索・ダウンロード等）が終わるまで待ってから
    // 更新する。更新中にバイナリを差し替えない。
    let _permits = state
        .ytdlp_semaphore
        .acquire_many(4)
        .await
        .expect("semaphore closed");
    match ytdlp::ytdlp_update(&state.config).await {
        Ok(message) => {
            *crate::lock(&state.version_cache) = None;
            ok(json!({ "message": message }))
        }
        Err(e) => bad_request(e),
    }
}

async fn api_open_folder(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let data = match json_body(req).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let name = data.get("name").and_then(Value::as_str).unwrap_or("");
    let path = match name {
        "cache" => state.config.cache_dir(),
        "library" => state.config.library_dir(),
        "data" => state.config.data_dir(),
        "app" => state.config.base_dir.clone(),
        _ => return bad_request("不明なフォルダです"),
    };
    let _ = std::fs::create_dir_all(&path);
    match tokio::task::spawn_blocking(move || open_folder(&path)).await {
        Ok(Ok(())) => ok(json!({})),
        Ok(Err(e)) => bad_request(format!("開けませんでした: {e}")),
        Err(_) => err("開けませんでした", StatusCode::INTERNAL_SERVER_ERROR),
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
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    // ゾンビを残さないよう終了を待つ（最大10秒）。
    // explorer.exe は成功でも非0で返ることがあるので、Windowsでは
    // 終了コードを見ない。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                #[cfg(windows)]
                {
                    let _ = status;
                    return Ok(());
                }
                #[cfg(not(windows))]
                {
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(format!("終了コード {}", status.code().unwrap_or(-1)))
                    };
                }
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("タイムアウトしました".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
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
        let (app, token) = router_and_token(config.clone());

        // 状態が無いときは state: null
        let resp = app
            .clone()
            .oneshot(Request::get("/api/state")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str()).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_json(resp).await["state"], Value::Null);

        // 保存 → 読み戻し
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/state")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"state":{"version":1,"queue":[]}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(Request::get("/api/state")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str()).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(body_json(resp).await["state"]["version"], json!(1));

        // 外部OriginのPOSTは403
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/state")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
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
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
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
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // キャッシュ集計と削除
        let resp = app
            .clone()
            .oneshot(Request::get("/api/cache")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str()).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["cache_count"], json!(1));
        assert_eq!(v["cache_bytes"], json!(10));
        let resp = app
            .oneshot(
                Request::post("/api/cache/clear")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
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
        let (app, token) = router_and_token(config);
        let resp = app
            .oneshot(
                Request::post("/api/resolve")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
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

    #[test]
    fn local_host_check() {
        assert!(is_local_host("127.0.0.1:17654"));
        assert!(is_local_host("localhost"));
        assert!(is_local_host("[::1]:17654"));
        assert!(!is_local_host("evil.example.com"));
        assert!(!is_local_host("127.0.0.1.evil.com"));
        assert!(!is_local_host("user@127.0.0.1"));
        assert!(is_local_origin("http://[::1]:17654"));
        assert!(!is_local_origin("http://[::1].evil.com"));
        assert!(!is_local_origin("null"));
    }

    #[test]
    fn audio_sniffing() {
        assert!(sniff_audio(b"ID3\x04\x00\x00\x00", "mp3"));
        assert!(sniff_audio(b"fLaC\x00\x00", "flac"));
        assert!(!sniff_audio(b"<html>hello", "mp3"));
        assert!(!sniff_audio(b"ID3\x04", "flac"));
    }

    #[tokio::test]
    async fn host_header_is_enforced_on_get_too() {
        let (config, dir) = test_config();
        let (app, token) = router_and_token(config);
        // 悪意あるHost（DNSリバインディング想定）はGETでも403
        let resp = app
            .clone()
            .oneshot(
                Request::get("/api/state")
                    .header(header::HOST, "evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // Host無しも403
        let resp = app
            .clone()
            .oneshot(Request::get("/api/state").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // 外部OriginのGETも403
        let resp = app
            .clone()
            .oneshot(
                Request::get("/api/search?q=test")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
                    .header(header::ORIGIN, "https://evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // 壊れたJSONは400（空オブジェクトに化けない）
        let resp = app
            .oneshot(
                Request::post("/api/state")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from("{broken"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn concurrent_state_saves_do_not_corrupt() {
        let (config, dir) = test_config();
        let (app, token) = router_and_token(config.clone());
        let mut handles = Vec::new();
        for i in 0..20 {
            let app = app.clone();
            let token = token.clone();
            handles.push(tokio::spawn(async move {
                let resp = app
                    .oneshot(
                        Request::post("/api/state")
                            .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(format!(
                                r#"{{"state":{{"version":{i}}}}}"#
                            )))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                resp.status()
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap(), StatusCode::OK);
        }
        let text = std::fs::read_to_string(config.state_path()).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(value["version"].as_u64().unwrap() < 20);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn frontend_host_check_and_token_guard() {
        let (config, dir) = test_config();
        std::fs::write(config.cache_dir().join("song.m4a"), b"0123456789").unwrap();
        let app = router_with_frontend(
            config,
            "<html><head><meta name=\"music-player-token\" \
             content=\"__MUSIC_PLAYER_TOKEN__\"></head><body>ui</body></html>",
        );

        // 悪意あるHostでは `/` も403（トークンを配らない）
        let resp = app
            .clone()
            .oneshot(
                Request::get("/")
                    .header(header::HOST, "evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 正規Hostでは200で、トークンが埋め込まれている
        let resp = app
            .clone()
            .oneshot(
                Request::get("/")
                    .header(header::HOST, "127.0.0.1:17654")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!html.contains("__MUSIC_PLAYER_TOKEN__"));
        let token = html
            .split("content=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or("")
            .to_string();
        assert_eq!(token.len(), 64, "html: {html}");

        // Origin無し・トークン無しPOSTは403
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/state")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"state":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 間違ったトークンも403
        let resp = app
            .clone()
            .oneshot(
                Request::get("/api/state")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, "wrong-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 正しいトークンのヘッダでPOST 200
        let resp = app
            .clone()
            .oneshot(
                Request::post("/api/state")
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(TOKEN_HEADER, token.as_str())
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"state":{"version":1}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // beacon用のクエリトークンでもPOSTできる
        let resp = app
            .clone()
            .oneshot(
                Request::post(format!("/api/state?token={token}"))
                    .header(header::HOST, "127.0.0.1:17654")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"state":{"version":2}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // メディアはトークン無し403、クエリトークンで200
        let resp = app
            .clone()
            .oneshot(
                Request::get("/media/cache/song.m4a")
                    .header(header::HOST, "127.0.0.1:17654")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let resp = app
            .oneshot(
                Request::get(format!("/media/cache/song.m4a?token={token}"))
                    .header(header::HOST, "127.0.0.1:17654")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
