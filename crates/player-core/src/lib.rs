//! Music Player のコアAPIサーバー。
//!
//! Python版 `player.py` のサーバー側APIをRust（axum + tokio）で書き直したもの。
//! フロントエンド（HTML/CSS/JS）は無変更で使えるよう、エンドポイントと
//! JSONの形はPython版と揃えてある。
//!
//! 使い方:
//! ```no_run
//! # async fn run() -> std::io::Result<()> {
//! let config = player_core::AppConfig::from_env();
//! let addr: std::net::SocketAddr = "127.0.0.1:45003".parse().unwrap();
//! player_core::serve(config, addr).await
//! # }
//! ```
//! Tauri等に組み込む場合は [`router`] でaxumのRouterだけ取り出して
//! 自前でbindしてもよい（アプリ内ローカルサーバー方式）。

pub mod lyrics;
pub mod runner;
mod routes;
mod ytdlp;

pub use runner::{ProcessYtDlpRunner, YtDlpFuture, YtDlpOutput, YtDlpRequest, YtDlpRunner};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

pub use routes::router;

/// アプリの置き場所まわりの設定。
///
/// Python版はスクリプトと同じフォルダに `data/` `library/` `.cache/` を作っていた。
/// Rust版も同じレイアウトを `base_dir` 配下に作る。
#[derive(Clone)]
pub struct AppConfig {
    /// data / library / .cache を置く基準フォルダ
    pub base_dir: PathBuf,
    /// yt-dlp のパス（Noneなら環境変数→同梱sidecar→PATHの順で探す）
    /// `ytdlp_runner` が注入されている場合は使われない。
    pub ytdlp_path: Option<PathBuf>,
    /// ffmpeg のパス（Noneなら環境変数→同梱sidecar→PATHの順で探す）
    /// `ytdlp_runner` が注入されている場合は使われない。
    pub ffmpeg_path: Option<PathBuf>,
    /// yt-dlp の実行口。None なら子プロセス実行（デスクトップ）。
    /// Android ではシェル側が tauri-plugin-ytdlp のハンドルを包んだ
    /// 実装を注入する（docs/android-ytdlp.md 参照）。
    pub ytdlp_runner: Option<Arc<dyn YtDlpRunner>>,
}

impl std::fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppConfig")
            .field("base_dir", &self.base_dir)
            .field("ytdlp_path", &self.ytdlp_path)
            .field("ffmpeg_path", &self.ffmpeg_path)
            .field(
                "ytdlp_runner",
                &self.ytdlp_runner.as_ref().map(|_| "<injected>"),
            )
            .finish()
    }
}

impl AppConfig {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
            ytdlp_path: None,
            ffmpeg_path: None,
            ytdlp_runner: None,
        }
    }

    /// yt-dlp 実行口を注入する（Android 用）。
    pub fn with_ytdlp_runner(mut self, runner: Arc<dyn YtDlpRunner>) -> Self {
        self.ytdlp_runner = Some(runner);
        self
    }

    /// 実際に使う yt-dlp 実行口。注入が無ければ子プロセス実装を作る。
    pub fn ytdlp_runner(&self) -> Arc<dyn YtDlpRunner> {
        match &self.ytdlp_runner {
            Some(runner) => runner.clone(),
            None => Arc::new(ProcessYtDlpRunner::from_config(self)),
        }
    }

    /// 環境変数から作る。`MUSIC_PLAYER_DIR` があればそこ、無ければ
    /// 実行ファイルのフォルダ、それも取れなければカレントディレクトリ。
    pub fn from_env() -> Self {
        let base_dir = std::env::var_os("MUSIC_PLAYER_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        Self::new(base_dir)
    }

    pub fn data_dir(&self) -> PathBuf {
        self.base_dir.join("data")
    }
    pub fn library_dir(&self) -> PathBuf {
        self.base_dir.join("library")
    }
    pub fn cache_dir(&self) -> PathBuf {
        self.base_dir.join(".cache")
    }
    pub fn state_path(&self) -> PathBuf {
        self.data_dir().join("state.json")
    }

    /// 必要なフォルダを作る。キャッシュが500ファイルを超えたら古い順に消す
    /// （Python版 `_cache_dir()` と同じ挙動）。
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.data_dir())?;
        std::fs::create_dir_all(self.library_dir())?;
        std::fs::create_dir_all(self.cache_dir())?;
        prune_cache(&self.cache_dir(), 500);
        Ok(())
    }
}

fn prune_cache(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_name() != "index.json")
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((meta.modified().ok()?, e.path()))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by_key(|(t, _)| *t);
    for (_, path) in &files[..files.len() - keep] {
        let _ = std::fs::remove_file(path);
    }
}

/// フロントエンドとやり取りする曲データ。Python版のTrack dictと同じフィールド。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub duration: f64,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub track: String,
    #[serde(default)]
    pub video_id: String,
    #[serde(default)]
    pub thumbnail: String,
    #[serde(default)]
    pub chapters: Value,
    #[serde(default)]
    pub abr: f64,
    #[serde(default)]
    pub acodec: String,
    /// "youtube" / "local" / "file"
    pub source: String,
    /// cache か library の中のファイル名（未ダウンロードなら空）
    #[serde(default)]
    pub file: String,
    /// "cache" / "library"
    #[serde(default = "default_area")]
    pub area: String,
    #[serde(default)]
    pub url: String,
    /// 歌詞取得（概要欄ソース）用。空ならJSONに出さない
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

fn default_area() -> String {
    "cache".to_string()
}

impl Track {
    pub fn youtube_stub(
        video_id: &str,
        title: &str,
        duration: f64,
        artist: &str,
        thumbnail: &str,
    ) -> Self {
        Self {
            id: video_id.to_string(),
            title: title.to_string(),
            duration,
            artist: artist.to_string(),
            track: String::new(),
            video_id: video_id.to_string(),
            thumbnail: if thumbnail.is_empty() {
                format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")
            } else {
                thumbnail.to_string()
            },
            chapters: Value::Array(vec![]),
            abr: 0.0,
            acodec: String::new(),
            source: "youtube".to_string(),
            file: String::new(),
            area: "cache".to_string(),
            url: format!("https://www.youtube.com/watch?v={video_id}"),
            description: String::new(),
        }
    }
}

/// TTL付きメモリキャッシュ（検索・歌詞・SponsorBlock用）。
pub struct TtlCache {
    map: std::sync::Mutex<
        std::collections::HashMap<String, (std::time::Instant, Value)>,
    >,
    max: usize,
}

impl TtlCache {
    pub fn new(max: usize) -> Self {
        Self {
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
            max,
        }
    }
    /// TTL判定付き取得。期限切れは消してNone。
    pub fn get_ttl(&self, key: &str, ttl: std::time::Duration) -> Option<Value> {
        let mut map = self.map.lock().unwrap();
        let (at, value) = map.get(key)?;
        if at.elapsed() > ttl {
            map.remove(key);
            return None;
        }
        Some(value.clone())
    }
    pub fn put(&self, key: String, value: Value) {
        let mut map = self.map.lock().unwrap();
        if map.len() >= self.max && !map.contains_key(&key) {
            // 一番古いものを1つ落とす
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(key, (std::time::Instant::now(), value));
    }
}

/// サーバー内部で共有する状態。
pub struct AppState {
    pub config: AppConfig,
    pub http: reqwest::Client,
    /// prepare（ダウンロード）の同時実行上限
    pub prepare_semaphore: Arc<tokio::sync::Semaphore>,
    /// 同一曲prepareの合流用キー別ロック
    pub prepare_locks:
        std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub search_cache: TtlCache,
    pub lyrics_cache: TtlCache,
    pub sponsor_cache: TtlCache,
}

impl AppState {
    pub fn new(config: AppConfig) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .user_agent(ytdlp::BROWSER_UA)
            .timeout(std::time::Duration::from_secs(30))
            .connect_timeout(std::time::Duration::from_secs(10))
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .tcp_keepalive(std::time::Duration::from_secs(60))
            .gzip(true)
            .brotli(true)
            .build()
            .unwrap_or_default();
        Arc::new(Self {
            config,
            http,
            prepare_semaphore: Arc::new(tokio::sync::Semaphore::new(3)),
            prepare_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            search_cache: TtlCache::new(100),
            lyrics_cache: TtlCache::new(100),
            sponsor_cache: TtlCache::new(200),
        })
    }

    /// 同一キーprepare用のロックを取り出す（無ければ作る）。
    pub fn prepare_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.prepare_locks.lock().unwrap();
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

/// 指定アドレスでAPIサーバーを起動する（原則 127.0.0.1 のみで使う）。
pub async fn serve(config: AppConfig, addr: std::net::SocketAddr) -> std::io::Result<()> {
    config.ensure_dirs()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(config)).await
}
