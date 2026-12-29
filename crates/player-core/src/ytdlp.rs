//! yt-dlp 実行と曲取得まわり。
//!
//! 実際の実行は [`crate::runner::YtDlpRunner`] 経由。デスクトップは
//! 子プロセス実装（引数は配列渡しでシェルを経由しない）、Android は
//! シェル側が注入する tauri-plugin-ytdlp アダプタが受ける。
//! ここでは argv の組み立てと出力の解釈だけを行う。

use crate::runner::{YtDlpOutput, YtDlpRequest};
use crate::{AppConfig, Track};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                              (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const AUDIO_EXTS: &[&str] = &[
    "mp3", "m4a", "aac", "wav", "flac", "ogg", "opus", "webm", "mp4", "aiff", "aif",
];

pub fn is_audio_ext(ext: &str) -> bool {
    AUDIO_EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

/// 外部バイナリ（yt-dlp / ffmpeg）の場所を解決する。
pub fn resolve_binary(
    configured: &Option<PathBuf>,
    env_key: &str,
    base_dir: &Path,
    name: &str,
) -> PathBuf {
    if let Some(p) = std::env::var_os(env_key) {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(p) = configured {
        return p.clone();
    }
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(&exe_name));
            candidates.push(dir.join("binaries").join(&exe_name));
            // macOS .app バンドル内 Resources
            candidates.push(dir.join("../Resources").join(&exe_name));
            // Tauri sidecar の命名（name-<target-triple>）にも一応対応
            if let Ok(entries) = std::fs::read_dir(dir) {
                for e in entries.flatten() {
                    let fname = e.file_name().to_string_lossy().to_string();
                    if fname.starts_with(&format!("{name}-")) {
                        candidates.push(e.path());
                    }
                }
            }
        }
    }
    candidates.push(base_dir.join(&exe_name));
    candidates.push(base_dir.join("binaries").join(&exe_name));
    for c in candidates {
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from(exe_name) // PATHに任せる
}

fn cookie_file(config: &AppConfig) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(p) = std::env::var_os("COOKIES_FILE") {
        candidates.push(PathBuf::from(p));
    }
    candidates.push(config.base_dir.join("cookies.txt"));
    candidates.push(PathBuf::from("cookies.txt"));
    candidates.into_iter().find(|p| p.is_file())
}

/// yt-dlp 共通引数（Python版 YDL_OPTS 相当）。
/// JSランタイム指定などプラットフォーム依存分は実行口の common_args が足す。
/// Android では同じフラグの繰り返しが最後の1つだけ残る変換を受けるため、
/// ここではフラグを重複させない。
fn common_args(config: &AppConfig, player_clients: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--quiet".into(),
        "--no-warnings".into(),
        "--socket-timeout".into(),
        "15".into(),
        "--extractor-args".into(),
        format!("youtube:player_client={player_clients}"),
        // YouTubeのJSチャレンジ用ソルバーをGitHubから取得できるようにする
        "--remote-components".into(),
        "ejs:github".into(),
    ];
    args.push("--concurrent-fragments".into());
    args.push("4".into());
    args.extend(config.ytdlp_runner().common_args());
    if let Some(cookies) = cookie_file(config) {
        args.push("--cookies".into());
        args.push(cookies.to_string_lossy().to_string());
    }
    args
}

/// 実行口へ投げてタイムアウトを掛ける。超えたら cancel も呼ぶ
/// （Android の spawn_blocking 先を止めるため。子プロセス実装は
/// future の drop でも殺される）。
async fn run_runner(
    config: &AppConfig,
    args: Vec<String>,
    timeout: Duration,
) -> Result<YtDlpOutput, String> {
    let runner = config.ytdlp_runner();
    let process_id = uuid::Uuid::new_v4().to_string();
    let request = YtDlpRequest {
        args,
        process_id: process_id.clone(),
    };
    match tokio::time::timeout(timeout, runner.run(request)).await {
        Ok(result) => result,
        Err(_) => {
            runner.cancel(&process_id);
            Err("yt-dlpがタイムアウトしました".to_string())
        }
    }
}

async fn run_ytdlp(
    config: &AppConfig,
    args: &[String],
    timeout: Duration,
) -> Result<String, String> {
    let output = run_runner(config, args.to_vec(), timeout).await?;
    if !output.success() {
        let tail: Vec<&str> = output.stderr.lines().rev().take(3).collect();
        let msg = tail.into_iter().rev().collect::<Vec<_>>().join(" / ");
        return Err(if msg.is_empty() {
            format!("yt-dlpが失敗しました（終了コード {}）", output.exit_code)
        } else {
            msg
        });
    }
    Ok(output.stdout)
}

pub async fn ytdlp_version(config: &AppConfig) -> String {
    let runner = config.ytdlp_runner();
    match tokio::time::timeout(Duration::from_secs(30), runner.version()).await {
        Ok(Ok(out)) if out.success() => out.stdout.trim().to_string(),
        _ => "不明".to_string(),
    }
}

/// yt-dlp 本体を更新する。デスクトップは自己更新（-U）、
/// Android は同梱 yt-dlp の差し替え（プラグイン側）。
pub async fn ytdlp_update(config: &AppConfig) -> Result<String, String> {
    let runner = config.ytdlp_runner();
    let output = tokio::time::timeout(Duration::from_secs(300), runner.update())
        .await
        .map_err(|_| "更新がタイムアウトしました".to_string())??;
    if output.success() {
        Ok("更新したよ。再起動で反映される".to_string())
    } else {
        Err(format!(
            "更新に失敗しました: {}",
            output.stderr.lines().last().unwrap_or("")
        ))
    }
}

// ===== URLまわり =====

fn is_video_id(s: &str) -> bool {
    s.len() == 11
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// URL文字列から動画ID（11文字）を抜く。
pub fn extract_video_id(text: &str) -> Option<String> {
    for marker in ["watch?v=", "youtu.be/", "shorts/", "live/", "embed/", "v="] {
        let mut rest = text;
        while let Some(pos) = rest.find(marker) {
            let after = &rest[pos + marker.len()..];
            let id: String = after.chars().take(11).collect();
            if is_video_id(&id) {
                return Some(id);
            }
            rest = &rest[pos + marker.len()..];
        }
    }
    None
}

/// 短縮URLやShorts・MusicのURLを通常のwatch URLに直す。
pub fn normalize_query(query: &str) -> String {
    let q = query.trim();
    if q.contains("youtube.com") || q.contains("youtu.be") {
        if let Some(id) = extract_video_id(q) {
            // プレイリストURL（list=付きでwatchでないもの）はそのまま
            if !(q.contains("list=") && !q.contains("watch?v=")) {
                return format!("https://www.youtube.com/watch?v={id}");
            }
        }
    }
    q.to_string()
}

// ===== キャッシュ索引（Python版 index.json と同じ形式） =====

fn cache_index_path(config: &AppConfig) -> PathBuf {
    config.cache_dir().join("index.json")
}

/// キャッシュ索引はメモリ保持し、変更時だけファイルへ書く。
/// (パス, 内容) を保持し、別フォルダ（テスト等）では読み直す。
fn cache_index_store() -> &'static std::sync::Mutex<Option<(PathBuf, Value)>> {
    static STORE: std::sync::OnceLock<
        std::sync::Mutex<Option<(PathBuf, Value)>>,
    > = std::sync::OnceLock::new();
    STORE.get_or_init(|| std::sync::Mutex::new(None))
}

fn load_cache_index(config: &AppConfig) -> Value {
    let path = cache_index_path(config);
    let mut store = cache_index_store().lock().unwrap();
    if let Some((stored_path, value)) = store.as_ref() {
        if *stored_path == path {
            return value.clone();
        }
    }
    let value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}));
    *store = Some((path, value.clone()));
    value
}

fn save_cache_index(config: &AppConfig, index: &Value) {
    let path = cache_index_path(config);
    {
        let mut store = cache_index_store().lock().unwrap();
        *store = Some((path.clone(), index.clone()));
    }
    if let Ok(s) = serde_json::to_string(index) {
        let _ = std::fs::write(path, s);
    }
}

pub fn clear_cache_index(config: &AppConfig) {
    save_cache_index(config, &json!({}));
}

fn cached_track(config: &AppConfig, video_id: &str) -> Option<Track> {
    if video_id.is_empty() {
        return None;
    }
    let index = load_cache_index(config);
    let entry = index.get(video_id)?;
    let file = entry.get("file")?.as_str()?;
    let path = config.cache_dir().join(file);
    if !path.is_file() || std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0 {
        return None;
    }
    let title = entry
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("不明")
        .to_string();
    Some(Track {
        id: video_id.to_string(),
        title,
        duration: entry.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
        artist: entry
            .get("artist")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        track: entry
            .get("track")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        video_id: video_id.to_string(),
        thumbnail: entry
            .get("thumbnail")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        chapters: entry.get("chapters").cloned().unwrap_or_else(|| json!([])),
        abr: entry.get("abr").and_then(Value::as_f64).unwrap_or(0.0),
        acodec: entry
            .get("acodec")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        source: "youtube".to_string(),
        file: file.to_string(),
        area: "cache".to_string(),
        url: format!("https://www.youtube.com/watch?v={video_id}"),
        description: entry
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

fn remember_track(config: &AppConfig, track: &Track) {
    if track.video_id.is_empty() {
        return;
    }
    let mut index = load_cache_index(config);
    if let Some(obj) = index.as_object_mut() {
        obj.insert(
            track.video_id.clone(),
            json!({
                "title": track.title,
                "duration": track.duration,
                "file": track.file,
                "artist": track.artist,
                "track": track.track,
                "thumbnail": track.thumbnail,
                "description": track.description,
                "chapters": track.chapters,
                "abr": track.abr,
                "acodec": track.acodec,
            }),
        );
    }
    save_cache_index(config, &index);
}

// ===== 検索・プレイリスト（flat） =====

fn entry_to_track(e: &Value) -> Option<Track> {
    let id = e.get("id")?.as_str()?;
    if id.is_empty() {
        return None;
    }
    let thumbnail = e
        .get("thumbnails")
        .and_then(Value::as_array)
        .and_then(|t| t.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .or_else(|| e.get("thumbnail").and_then(Value::as_str))
        .unwrap_or("");
    Some(Track::youtube_stub(
        id,
        e.get("title").and_then(Value::as_str).unwrap_or("不明"),
        e.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
        e.get("uploader")
            .or_else(|| e.get("channel"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        thumbnail,
    ))
}

/// --flat-playlist --dump-json の出力をエントリ一覧にほぐす。
/// 1行1エントリ形式と、entries入り単一JSON形式の両方に対応。
fn parse_flat_entries(stdout: &str) -> (Vec<Value>, Option<String>) {
    let mut entries = Vec::new();
    let mut playlist_title = None;
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(list) = v.get("entries").and_then(Value::as_array) {
            playlist_title = v
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string);
            entries.extend(list.iter().cloned());
        } else {
            if playlist_title.is_none() {
                playlist_title = v
                    .get("playlist_title")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            entries.push(v);
        }
    }
    (entries, playlist_title)
}

async fn flat_list(
    config: &AppConfig,
    target: &str,
    extra: &[&str],
) -> Result<(Vec<Value>, Option<String>), String> {
    let mut args = common_args(config, "default,android");
    args.extend(
        [
            "--flat-playlist",
            "--dump-json",
            "--ignore-errors",
            "--retries",
            "1",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    args.extend(extra.iter().map(|s| s.to_string()));
    args.push("--".to_string());
    args.push(target.to_string());
    let stdout = run_ytdlp(config, &args, Duration::from_secs(90)).await?;
    Ok(parse_flat_entries(&stdout))
}

pub async fn search_tracks(
    config: &AppConfig,
    http: &reqwest::Client,
    query: &str,
    n: usize,
) -> Result<Vec<Track>, String> {
    match flat_list(config, &format!("ytsearch{n}:{query}"), &[]).await {
        Ok((entries, _)) => {
            let tracks: Vec<Track> = entries.iter().filter_map(entry_to_track).collect();
            if !tracks.is_empty() {
                return Ok(tracks);
            }
            invidious_search(http, query, n).await
        }
        Err(e) => {
            eprintln!("[検索] yt-dlp失敗、Invidiousを試します: {e}");
            invidious_search(http, query, n).await
        }
    }
}

pub async fn resolve_playlist(
    config: &AppConfig,
    query: &str,
) -> Result<(String, Vec<Track>), String> {
    let (entries, title) = flat_list(config, query, &["--playlist-end", "200"]).await?;
    let mut tracks = Vec::new();
    for e in &entries {
        let Some(stub) = entry_to_track(e) else {
            continue;
        };
        if let Some(cached) = cached_track(config, &stub.video_id) {
            tracks.push(cached);
        } else {
            tracks.push(stub);
        }
        if tracks.len() >= 200 {
            break;
        }
    }
    if tracks.is_empty() {
        return Err("プレイリストから曲を取得できませんでした".to_string());
    }
    Ok((title.unwrap_or_else(|| "プレイリスト".to_string()), tracks))
}

// ===== 取得（ダウンロード） =====

/// MacのWKWebViewで鳴らない形式を、できるだけ音質を落とさず変換する。
/// FLAC等のロスレスはALAC、Opus等はAAC 320kbps（aac_at優先）。
pub async fn ensure_playable(config: &AppConfig, path: &Path) -> PathBuf {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ["m4a", "mp3", "aac", "wav", "aiff", "aif", "mp4"].contains(&ext.as_str()) {
        return path.to_path_buf();
    }
    let lossless = ["flac", "ape", "wv", "tta"].contains(&ext.as_str());
    let out = path.with_extension("hq.m4a");
    if out.is_file() && std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0) > 0 {
        return out;
    }
    let tmp = path.with_extension("hq.tmp.m4a");
    let codec_args: Vec<Vec<&str>> = if lossless {
        vec![vec!["-c:a", "alac"]]
    } else {
        vec![
            vec!["-c:a", "aac_at", "-b:a", "320k"],
            vec!["-c:a", "aac", "-b:a", "320k"],
        ]
    };
    let runner = config.ytdlp_runner();
    for args in codec_args {
        let mut ffmpeg_args: Vec<String> = vec![
            "-y".into(),
            "-i".into(),
            path.to_string_lossy().to_string(),
            "-vn".into(),
        ];
        ffmpeg_args.extend(args.iter().map(|a| a.to_string()));
        ffmpeg_args.push(tmp.to_string_lossy().to_string());
        let result =
            tokio::time::timeout(Duration::from_secs(900), runner.run_ffmpeg(ffmpeg_args))
                .await;
        match result {
            Ok(Ok(output)) if output.success() => {
                if std::fs::rename(&tmp, &out).is_ok() {
                    return out;
                }
            }
            Ok(Ok(output)) => {
                eprintln!(
                    "[変換] {}失敗: {}",
                    args[1],
                    output.stderr.lines().last().unwrap_or("")
                );
            }
            Ok(Err(e)) => {
                // ffmpeg が無い／対応していない実行口（Android等）。
                // Android の WebView はそのまま鳴らせる形式が多いので元ファイルで続行。
                eprintln!("[変換] ffmpeg変換できないのでそのまま使います: {e}");
                return path.to_path_buf();
            }
            Err(_) => eprintln!("[変換] {}タイムアウト", args[1]),
        }
        let _ = std::fs::remove_file(&tmp);
    }
    path.to_path_buf()
}

fn track_from_info(info: &Value, file_name: &str) -> Track {
    let video_id = info.get("id").and_then(Value::as_str).unwrap_or("");
    Track {
        id: if video_id.is_empty() {
            file_name.to_string()
        } else {
            video_id.to_string()
        },
        title: info
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("不明")
            .to_string(),
        duration: info.get("duration").and_then(Value::as_f64).unwrap_or(0.0),
        artist: info
            .get("artist")
            .or_else(|| info.get("creator"))
            .or_else(|| info.get("uploader"))
            .or_else(|| info.get("channel"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        track: info
            .get("track")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        video_id: video_id.to_string(),
        thumbnail: info
            .get("thumbnail")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        chapters: info.get("chapters").cloned().unwrap_or_else(|| json!([])),
        abr: info.get("abr").and_then(Value::as_f64).unwrap_or(0.0),
        acodec: info
            .get("acodec")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        source: if video_id.is_empty() {
            "file".to_string()
        } else {
            "youtube".to_string()
        },
        file: file_name.to_string(),
        area: "cache".to_string(),
        url: if video_id.is_empty() {
            String::new()
        } else {
            format!("https://www.youtube.com/watch?v={video_id}")
        },
        description: info
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

async fn download_with_ytdlp(config: &AppConfig, query: &str) -> Result<Track, String> {
    let template = config.cache_dir().join("%(id)s.%(ext)s");
    let mut args = common_args(config, "default,android,ios,tv");
    args.extend(
        [
            // 音声トラックのあるフォーマットを優先（映像だけを掴まない）
            "-f",
            "bestaudio[acodec!=none]/bestaudio/best",
            "--no-playlist",
            "--default-search",
            "ytsearch",
            "-o",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    args.push(template.to_string_lossy().to_string());
    args.push("--dump-json".to_string());
    args.push("--no-simulate".to_string());
    args.push("--".to_string());
    args.push(query.to_string());

    let stdout = run_ytdlp(config, &args, Duration::from_secs(900)).await?;
    // 出力から最後のJSONオブジェクト（曲情報）を取る
    let mut info: Option<Value> = None;
    for line in stdout.lines() {
        let line = line.trim();
        if line.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if v.get("id").is_some() {
                    info = Some(v);
                }
            }
        }
    }
    let info = info.ok_or_else(|| "yt-dlpの出力から曲情報を読めませんでした".to_string())?;
    // entries入りで返ってきたら先頭を使う
    let info = match info.get("entries").and_then(Value::as_array) {
        Some(entries) if !entries.is_empty() => entries[0].clone(),
        _ => info,
    };

    let downloaded = info
        .get("requested_downloads")
        .and_then(Value::as_array)
        .and_then(|d| d.first())
        .and_then(|d| d.get("filepath"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let id = info.get("id")?.as_str()?;
            let ext = info.get("ext").and_then(Value::as_str).unwrap_or("");
            let p = config.cache_dir().join(format!("{id}.{ext}"));
            if p.is_file() {
                return Some(p);
            }
            // 拡張子がずれた場合に備えて id.* を探す
            std::fs::read_dir(config.cache_dir()).ok()?.flatten().find_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                (name.starts_with(&format!("{id}."))
                    && !name.ends_with(".part")
                    && !name.ends_with(".json"))
                .then(|| e.path())
            })
        })
        .ok_or_else(|| "ダウンロードしたファイルが見つかりません".to_string())?;

    let playable = ensure_playable(config, &downloaded).await;
    let file_name = playable
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let track = track_from_info(&info, &file_name);
    remember_track(config, &track);
    Ok(track)
}

/// URLまたは検索キーワード → ダウンロード済みTrack。
/// キャッシュ済みなら即返す。yt-dlpがダメならInvidious経由を試す。
pub async fn resolve_one(
    config: &AppConfig,
    http: &reqwest::Client,
    query: &str,
) -> Result<Track, String> {
    let mut query = normalize_query(query);
    if let Some(id) = extract_video_id(&query) {
        if let Some(cached) = cached_track(config, &id) {
            return Ok(cached);
        }
    } else if !query.starts_with("http") {
        // 検索はまず軽い取得でIDだけ取り、キャッシュがあれば即追加
        if let Ok((entries, _)) = flat_list(config, &format!("ytsearch1:{query}"), &[]).await {
            if let Some(first) = entries.first().and_then(entry_to_track) {
                if let Some(cached) = cached_track(config, &first.video_id) {
                    return Ok(cached);
                }
                query = first.url;
            }
        }
    }
    match download_with_ytdlp(config, &query).await {
        Ok(track) => Ok(track),
        Err(e) => {
            eprintln!("[extract] yt-dlp失敗、Invidious経由を試します: {e}");
            invidious_download(config, http, &query).await
        }
    }
}

// ===== Invidious予備経路 =====

async fn invidious_instances(http: &reqwest::Client) -> Vec<String> {
    let mut instances = vec!["https://yt.chocolatemoo53.com".to_string()];
    if let Ok(resp) = http
        .get("https://api.invidious.io/instances.json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        if let Ok(data) = resp.json::<Value>().await {
            if let Some(list) = data.as_array() {
                for item in list {
                    if let Some(info) = item.get(1) {
                        if info.get("type").and_then(Value::as_str) == Some("https")
                            && info.get("api").and_then(Value::as_bool) == Some(true)
                        {
                            if let Some(uri) = info.get("uri").and_then(Value::as_str) {
                                if !instances.iter().any(|i| i == uri) {
                                    instances.push(uri.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    instances
}

async fn invidious_get_json(
    http: &reqwest::Client,
    path: &str,
) -> Result<(String, Value), String> {
    let mut last_error = String::new();
    for base in invidious_instances(http).await {
        match http
            .get(format!("{base}{path}"))
            .timeout(Duration::from_secs(15))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
                Ok(data) => return Ok((base, data)),
                Err(e) => last_error = e.to_string(),
            },
            Ok(resp) => last_error = format!("HTTP {}", resp.status()),
            Err(e) => last_error = e.to_string(),
        }
    }
    Err(format!("Invidiousに接続できません: {last_error}"))
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn invidious_search(
    http: &reqwest::Client,
    query: &str,
    n: usize,
) -> Result<Vec<Track>, String> {
    let (_base, data) = invidious_get_json(
        http,
        &format!("/api/v1/search?q={}&type=video", urlencode(query)),
    )
    .await?;
    let mut out = Vec::new();
    if let Some(list) = data.as_array() {
        for e in list {
            if e.get("type").and_then(Value::as_str) == Some("video") {
                if let Some(id) = e.get("videoId").and_then(Value::as_str) {
                    out.push(Track::youtube_stub(
                        id,
                        e.get("title").and_then(Value::as_str).unwrap_or("不明"),
                        e.get("lengthSeconds").and_then(Value::as_f64).unwrap_or(0.0),
                        e.get("author").and_then(Value::as_str).unwrap_or(""),
                        "",
                    ));
                    if out.len() >= n {
                        break;
                    }
                }
            }
        }
    }
    if out.is_empty() {
        Err("検索結果がありませんでした".to_string())
    } else {
        Ok(out)
    }
}

async fn invidious_download(
    config: &AppConfig,
    http: &reqwest::Client,
    query: &str,
) -> Result<Track, String> {
    let video_id = match extract_video_id(query) {
        Some(id) => id,
        None => {
            let results = invidious_search(http, query, 1).await?;
            results[0].video_id.clone()
        }
    };
    if let Some(cached) = cached_track(config, &video_id) {
        return Ok(cached);
    }
    let (base, info) =
        invidious_get_json(http, &format!("/api/v1/videos/{video_id}")).await?;
    let title = info
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("不明")
        .to_string();
    let duration = info
        .get("lengthSeconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let author = info
        .get("author")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let thumbnail = info
        .get("videoThumbnails")
        .and_then(Value::as_array)
        .and_then(|t| t.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    for (itag, ext) in [(251, "webm"), (140, "m4a")] {
        let path = config.cache_dir().join(format!("{video_id}.{ext}"));
        if path.is_file() && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 0 {
            let playable = ensure_playable(config, &path).await;
            let track = Track {
                file: playable
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                ..Track::youtube_stub(&video_id, &title, duration, &author, &thumbnail)
            };
            remember_track(config, &track);
            return Ok(track);
        }
        let url = format!("{base}/latest_version?id={video_id}&itag={itag}&local=true");
        let downloaded = async {
            let resp = http
                .get(&url)
                .timeout(Duration::from_secs(120))
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!("HTTP {}", resp.status()));
            }
            let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
            if bytes.is_empty() {
                return Err("空のファイルでした".to_string());
            }
            tokio::fs::write(&path, &bytes)
                .await
                .map_err(|e| e.to_string())
        }
        .await;
        match downloaded {
            Ok(()) => {
                let playable = ensure_playable(config, &path).await;
                let track = Track {
                    file: playable
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    ..Track::youtube_stub(&video_id, &title, duration, &author, &thumbnail)
                };
                remember_track(config, &track);
                return Ok(track);
            }
            Err(e) => {
                eprintln!("[invidious] itag={itag} 失敗: {e}");
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    Err("Invidious経由のダウンロードに失敗しました".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_id_extraction() {
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://youtu.be/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/shorts/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(extract_video_id("ただの検索ワード"), None);
    }

    #[test]
    fn normalize_urls() {
        assert_eq!(
            normalize_query("https://youtu.be/dQw4w9WgXcQ?si=xyz"),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(
            normalize_query("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(normalize_query("夜に駆ける"), "夜に駆ける");
    }

    #[test]
    fn flat_entries_both_shapes() {
        let lines = "{\"id\":\"aaaaaaaaaaa\",\"title\":\"A\"}\n{\"id\":\"bbbbbbbbbbb\",\"title\":\"B\",\"playlist_title\":\"PL\"}\n";
        let (entries, title) = parse_flat_entries(lines);
        assert_eq!(entries.len(), 2);
        assert_eq!(title.as_deref(), Some("PL"));

        let single = "{\"title\":\"PL2\",\"entries\":[{\"id\":\"aaaaaaaaaaa\"}]}";
        let (entries, title) = parse_flat_entries(single);
        assert_eq!(entries.len(), 1);
        assert_eq!(title.as_deref(), Some("PL2"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn search_and_resolve_with_fake_ytdlp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "player-core-fake-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut config = AppConfig::new(&dir);
        config.ensure_dirs().unwrap();
        let script = dir.join("yt-dlp");
        std::fs::write(
            &script,
            r#"#!/bin/sh
for a in "$@"; do
  if [ "$a" = "--flat-playlist" ]; then
    echo '{"id":"dQw4w9WgXcQ","title":"Test Song","duration":213,"uploader":"Tester"}'
    exit 0
  fi
done
out=""; prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ]; then out="$a"; fi
  prev="$a"
done
file=$(printf '%s' "$out" | sed 's/%(id)s/dQw4w9WgXcQ/; s/%(ext)s/m4a/')
printf 'fakeaudio' > "$file"
printf '{"id":"dQw4w9WgXcQ","title":"Test Song","duration":213,"uploader":"Tester","ext":"m4a","abr":128,"acodec":"mp4a.40.2","thumbnail":"https://example.com/t.jpg","requested_downloads":[{"filepath":"%s"}]}\n' "$file"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        config.ytdlp_path = Some(script);
        let http = reqwest::Client::new();

        let tracks = search_tracks(&config, &http, "test", 12).await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].video_id, "dQw4w9WgXcQ");
        assert_eq!(tracks[0].file, "");

        let track = resolve_one(&config, &http, "https://youtu.be/dQw4w9WgXcQ")
            .await
            .unwrap();
        assert_eq!(track.title, "Test Song");
        assert_eq!(track.file, "dQw4w9WgXcQ.m4a");
        assert_eq!(track.artist, "Tester");
        assert!(config.cache_dir().join(&track.file).is_file());

        // 2回目はキャッシュ索引から即返る
        let cached = resolve_one(&config, &http, "https://youtu.be/dQw4w9WgXcQ")
            .await
            .unwrap();
        assert_eq!(cached.file, track.file);

        let _ = std::fs::remove_dir_all(&dir);
    }
    /// Android アダプタの代わりになる偽の実行口。
    /// 子プロセスを一切使わずに検索・取得が回ることを確かめる。
    struct FakeRunner {
        cache_dir: PathBuf,
        cancelled: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        hang: bool,
    }

    impl crate::YtDlpRunner for FakeRunner {
        fn run<'a>(&'a self, request: YtDlpRequest) -> crate::YtDlpFuture<'a> {
            let cache_dir = self.cache_dir.clone();
            let hang = self.hang;
            Box::pin(async move {
                if hang {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                if request.args.iter().any(|a| a == "--flat-playlist") {
                    return Ok(YtDlpOutput {
                        stdout: "{\"id\":\"dQw4w9WgXcQ\",\"title\":\"Fake Song\",\"duration\":213,\"uploader\":\"Tester\"}\n".to_string(),
                        stderr: String::new(),
                        exit_code: 0,
                    });
                }
                // ダウンロード相当: -o テンプレートの場所にファイルを作る
                let template = request
                    .args
                    .windows(2)
                    .find(|w| w[0] == "-o")
                    .map(|w| w[1].clone())
                    .unwrap_or_default();
                let file = template
                    .replace("%(id)s", "dQw4w9WgXcQ")
                    .replace("%(ext)s", "m4a");
                std::fs::write(&file, b"fakeaudio").unwrap();
                let _ = cache_dir;
                Ok(YtDlpOutput {
                    stdout: format!(
                        "{{\"id\":\"dQw4w9WgXcQ\",\"title\":\"Fake Song\",\"duration\":213,\"uploader\":\"Tester\",\"ext\":\"m4a\",\"requested_downloads\":[{{\"filepath\":\"{file}\"}}]}}\n"
                    ),
                    stderr: String::new(),
                    exit_code: 0,
                })
            })
        }

        fn cancel(&self, process_id: &str) {
            self.cancelled
                .lock()
                .unwrap()
                .push(process_id.to_string());
        }
    }

    #[tokio::test]
    async fn search_and_resolve_with_injected_runner() {
        let dir = std::env::temp_dir().join(format!(
            "player-core-fake-runner-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut config = AppConfig::new(&dir);
        config.ensure_dirs().unwrap();
        let cancelled = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        config = config.with_ytdlp_runner(std::sync::Arc::new(FakeRunner {
            cache_dir: dir.join(".cache"),
            cancelled: cancelled.clone(),
            hang: false,
        }));
        let http = reqwest::Client::new();

        let tracks = search_tracks(&config, &http, "test", 12).await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Fake Song");

        let track = resolve_one(&config, &http, "https://youtu.be/dQw4w9WgXcQ")
            .await
            .unwrap();
        assert_eq!(track.file, "dQw4w9WgXcQ.m4a");
        assert!(config.cache_dir().join(&track.file).is_file());
        assert!(cancelled.lock().unwrap().is_empty());

        // ffmpeg 非対応の実行口では変換せず元ファイルを返す
        let opus = config.cache_dir().join("x.opus");
        std::fs::write(&opus, b"opus").unwrap();
        assert_eq!(ensure_playable(&config, &opus).await, opus);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn timeout_cancels_runner() {
        let dir = std::env::temp_dir().join(format!(
            "player-core-hang-runner-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut config = AppConfig::new(&dir);
        config.ensure_dirs().unwrap();
        let cancelled = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        config = config.with_ytdlp_runner(std::sync::Arc::new(FakeRunner {
            cache_dir: dir.join(".cache"),
            cancelled: cancelled.clone(),
            hang: true,
        }));
        let err = run_ytdlp(&config, &["--version".to_string()], Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.contains("タイムアウト"), "{err}");
        assert_eq!(cancelled.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
