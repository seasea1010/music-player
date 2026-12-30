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

pub use routes::{router, router_and_token, router_with_frontend, TOKEN_HEADER};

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

    /// 必要なフォルダを作る。キャッシュは件数・容量の両上限で
    /// 古い順に消す（Python版 `_cache_dir()` の500件制限＋容量上限）。
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.data_dir())?;
        std::fs::create_dir_all(self.library_dir())?;
        std::fs::create_dir_all(self.cache_dir())?;
        prune_cache(&self.cache_dir());
        Ok(())
    }
}

/// キャッシュの上限（件数と合計バイト数）。
pub(crate) const CACHE_MAX_FILES: usize = 500;
pub(crate) const CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2GB

/// キャッシュを件数・容量上限まで古い順に削る。
/// 残骸（.part / .tmp）で古いものも掃除する。索引の掃除は ytdlp 側。
pub(crate) fn prune_cache(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name == "index.json" {
            continue;
        }
        let Ok(meta) = e.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(now);
        // 1日以上放置されたダウンロード／変換の残骸は消す
        let stale_part = (name.ends_with(".part") || name.contains(".tmp."))
            && now
                .duration_since(modified)
                .map(|d| d > std::time::Duration::from_secs(24 * 3600))
                .unwrap_or(false);
        if stale_part {
            let _ = std::fs::remove_file(e.path());
            continue;
        }
        files.push((modified, meta.len(), e.path()));
    }
    files.sort_by_key(|(t, _, _)| *t);
    let mut total: u64 = files.iter().map(|(_, s, _)| *s).sum();
    let mut count = files.len();
    for (_, size, path) in &files {
        if count <= CACHE_MAX_FILES && total <= CACHE_MAX_BYTES {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(*size);
            count -= 1;
        }
    }
}

/// Mutex の poison（保持スレッドの panic）から回復してロックを取る。
/// 中身はキャッシュ／索引など、壊れても再構築できるものだけに使う。
pub(crate) fn lock<T>(
    mutex: &std::sync::Mutex<T>,
) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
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
            thumbnail: {
                let sane = ytdlp::sane_thumbnail(thumbnail);
                if sane.is_empty() && ytdlp::is_video_id(video_id) {
                    format!(
                        "https://i.ytimg.com/vi/{video_id}/maxresdefault.jpg"
                    )
                } else {
                    sane
                }
            },
            chapters: Value::Array(vec![]),
            abr: 0.0,
            acodec: String::new(),
            source: "youtube".to_string(),
            file: String::new(),
            area: "cache".to_string(),
            url: if ytdlp::is_video_id(video_id) {
                format!("https://www.youtube.com/watch?v={video_id}")
            } else {
                String::new()
            },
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
        let mut map = lock(&self.map);
        let (at, value) = map.get(key)?;
        if at.elapsed() > ttl {
            map.remove(key);
            return None;
        }
        Some(value.clone())
    }
    pub fn put(&self, key: String, value: Value) {
        let mut map = lock(&self.map);
        if map.len() >= self.max && !map.contains_key(&key) {
            // 上限到達時は古い順にまとめて落とす（翻訳キャッシュの
            // ように上限が大きいものでは、1件ごとの全走査を避ける）
            let evict = (self.max / 8).max(1);
            let mut by_age: Vec<(std::time::Instant, String)> =
                map.iter().map(|(k, (at, _))| (*at, k.clone())).collect();
            by_age.sort_by_key(|(at, _)| *at);
            for (_, old) in by_age.into_iter().take(evict) {
                map.remove(&old);
            }
        }
        map.insert(key, (std::time::Instant::now(), value));
    }
    /// 1件だけ明示的に消す（失効したストリームURLの破棄など）。
    /// 空文字を入れて「消えたことにする」と TTL 判定が紛れるため。
    pub fn remove(&self, key: &str) {
        lock(&self.map).remove(key);
    }
}

/// キー別ロック表。同一キー処理の合流（in-flight dedupe）に使う。
/// ガードが落ちた時点で他に待っている人が居なければ表から消すので、
/// キーが無限に溜まらない。
pub struct KeyLocks {
    map: Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>,
        >,
    >,
}

/// キー別ロックのガード。drop 時に表の掃除もする。
pub struct KeyLockGuard {
    _guard: tokio::sync::OwnedMutexGuard<()>,
    map: Arc<
        std::sync::Mutex<
            std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>,
        >,
    >,
    key: String,
    inner: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for KeyLockGuard {
    fn drop(&mut self) {
        let mut map = lock(&self.map);
        // 表の中の参照 + 自分の参照（inner と OwnedMutexGuard）だけなら、
        // 待っている人は居ない。待っている人が居ればその分だけ多い。
        if Arc::strong_count(&self.inner) <= 3 {
            if let Some(current) = map.get(&self.key) {
                if Arc::ptr_eq(current, &self.inner) {
                    map.remove(&self.key);
                }
            }
        }
    }
}

impl KeyLocks {
    pub fn new() -> Self {
        Self {
            map: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// 同一キーの処理が終わるまで待ってからロックを取る。
    pub async fn lock(&self, key: &str) -> KeyLockGuard {
        let inner = {
            let mut map = lock(&self.map);
            map.entry(key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let guard = inner.clone().lock_owned().await;
        KeyLockGuard {
            _guard: guard,
            map: self.map.clone(),
            key: key.to_string(),
            inner,
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        lock(&self.map).len()
    }
}

impl Default for KeyLocks {
    fn default() -> Self {
        Self::new()
    }
}

/// サーバー内部で共有する状態。
pub struct AppState {
    pub config: AppConfig,
    pub http: reqwest::Client,
    /// ストリーム中継専用クライアント。一般用と分ける理由:
    /// - gzip/brotli 解凍を切る（解凍後ボディに圧縮時の
    ///   Content-Length / Content-Range を付け直す不整合を防ぐ）
    /// - リダイレクト先を googlevideo 等の許可ホストに限定する
    /// - 全体タイムアウトを付けない（長時間曲。接続だけ上限あり）
    pub stream_http: reqwest::Client,
    /// prepare（ダウンロード）の同時実行上限
    pub prepare_semaphore: Arc<tokio::sync::Semaphore>,
    /// yt-dlp 起動全般（検索・候補・解決・prepare）の同時実行上限
    pub ytdlp_semaphore: Arc<tokio::sync::Semaphore>,
    /// 歌詞取得の同時実行上限
    pub lyrics_semaphore: Arc<tokio::sync::Semaphore>,
    /// 翻訳（外部API）の同時実行上限
    pub translate_semaphore: Arc<tokio::sync::Semaphore>,
    /// 字幕一覧取得の同時実行上限
    pub captions_semaphore: Arc<tokio::sync::Semaphore>,
    /// アップロードの同時実行上限
    pub upload_semaphore: Arc<tokio::sync::Semaphore>,
    /// ストリーム再生時の裏ダウンロード task の上限
    /// （実行中＋待機中。Range 連打で spawn が積み上がらないように）
    pub background_prepare_semaphore: Arc<tokio::sync::Semaphore>,
    /// 裏ダウンロードが既に走っている video_id 集合（spawn 前の合流判定）
    pub background_prepare_inflight:
        std::sync::Mutex<std::collections::HashSet<String>>,
    /// 同一キー処理の合流用ロック表（prepare / 検索 / 歌詞 / 解決）
    pub key_locks: KeyLocks,
    /// 状態ファイル保存の直列化
    pub state_lock: tokio::sync::Mutex<()>,
    /// yt-dlp バージョンのキャッシュ（毎回 spawn しない）
    pub version_cache:
        std::sync::Mutex<Option<(std::time::Instant, String)>>,
    pub search_cache: TtlCache,
    pub lyrics_cache: TtlCache,
    pub sponsor_cache: TtlCache,
    /// ストリーム直URLのキャッシュ（video_id -> URL、30分）。
    /// 取得失敗のネガティブキャッシュ（`{"neg":true}`、短TTL）も入る。
    pub stream_cache: TtlCache,
    /// 翻訳専用キャッシュ。歌詞キャッシュ（100件）を翻訳行で
    /// 追い出さないよう、大きめに分ける。失敗も短TTLで保持する。
    pub translate_cache: TtlCache,
    /// 字幕トラック一覧のキャッシュ（video_id -> 一覧）
    pub captions_cache: TtlCache,
    /// 裏ダウンロード失敗のネガティブキャッシュ。
    /// 失敗した曲へ Range が来るたび yt-dlp を再実行する連鎖を止める。
    /// 明示的な /api/prepare はこのキャッシュを見ない（再試行できる）。
    pub prepare_negative_cache: TtlCache,
    /// 起動ごとに生成するランダムトークン。
    /// HTML配信時にフロントへ埋め込み、API／メディア要求で
    /// ヘッダ（またはメディア・beacon用のクエリ）照合する。
    ///
    /// 脅威モデル（正直に）: これはローカルの他プロセスに対する
    /// 認証ではない。同一マシン上の任意のプロセス／ユーザーは
    /// Host ヘッダを付けて `/` を取得すればトークンを読めてしまう
    /// （HTMLに埋め込む以上、原理的にそうなる）。実際に防げるのは
    /// 外部Webサイトからの CSRF / DNSリバインディング（Host・Origin・
    /// Sec-Fetch-Site 検証と組み合わせ、トークンは同一オリジン制限で
    /// 外部サイトからは読めない）と、トークンを知らずに盲目的に
    /// ローカルポートを叩くリクエストまで。本当にローカル他プロセスと
    /// 分離したいなら Tauri IPC 化や OS の権限付きソケットが要るが、
    /// それはシェル側の担当で本クレートの範囲外。
    pub api_token: String,
}

/// 一般用クライアントのリダイレクト方針。
/// https へのみ追い（ダウングレード禁止）、userinfo 付き・内部
/// アドレス（ループバック／プライベート／リンクローカル等）・
/// 元URLと違う非標準ポートへのリダイレクトは追わない。
/// Invidious 等の第三者サーバー経由で LAN 内へリクエストを
/// 飛ばされる SSRF を防ぐ。ホスト名が公開でも DNS で内部IPへ
/// 化けるケースは [`PublicOnlyResolver`] が接続時に弾く。
fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("リダイレクトが多すぎます");
        }
        let url = attempt.url();
        let previous = attempt.previous().last();
        let port_ok = match url.port() {
            None | Some(443) => true,
            // 元がカスタムポートのインスタンスなら、同一ホスト・
            // 同一ポートへのリダイレクトだけ許可
            Some(p) => {
                previous.map(|u| u.port()) == Some(Some(p))
                    && previous.and_then(|u| u.host_str()) == url.host_str()
            }
        };
        let ok = url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && port_ok
            && url
                .host_str()
                .map(|host| !ytdlp::is_private_host(host))
                .unwrap_or(false);
        if ok {
            attempt.follow()
        } else {
            attempt.error("許可されていないリダイレクト先です")
        }
    })
}

/// ストリーム中継用リダイレクト方針。直URLと同じ許可ホスト
/// （googlevideo 等）・https・userinfo無し・標準ポートだけ追う。
fn stream_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("リダイレクトが多すぎます");
        }
        if ytdlp::validate_stream_url(attempt.url().as_str()).is_ok() {
            attempt.follow()
        } else {
            attempt.error("許可されていないストリームのリダイレクト先です")
        }
    })
}

/// DNS 解決結果から内部IPを除くリゾルバ。
/// ホスト名チェックだけでは「公開ホスト名が DNS で 192.168.x.x 等へ
/// 化ける」リバインディングを防げないため、実際に接続するIPの
/// 段階でも非グローバルアドレスを落とす。全部落ちたら解決失敗。
///
/// 例外: 198.18.0.0/15（ベンチマーク用）は fake-IP 方式の
/// ローカルプロキシが公開ドメインへ割り当てることがあるため、
/// 解決結果としては通す（リテラルURLのホストとしては別途弾く）。
/// この範囲が実LANとして使われている環境では、その分だけ
/// 守りが薄くなる点は承知のトレードオフ。
struct PublicOnlyResolver;

impl reqwest::dns::Resolve for PublicOnlyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0))
                    .await?
                    .filter(|addr| ytdlp::is_public_ip_for_dns(addr.ip()))
                    .collect();
            if addrs.is_empty() {
                return Err("内部アドレスへ解決されるホストは許可しません".into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

impl AppState {
    pub fn new(config: AppConfig) -> Arc<Self> {
        // 構築に失敗したら黙って劣化させず、起動時に気付けるよう落とす
        let http = reqwest::Client::builder()
            .user_agent(ytdlp::BROWSER_UA)
            .timeout(std::time::Duration::from_secs(30))
            .connect_timeout(std::time::Duration::from_secs(10))
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .tcp_keepalive(std::time::Duration::from_secs(60))
            .gzip(true)
            .brotli(true)
            .redirect(redirect_policy())
            .dns_resolver(Arc::new(PublicOnlyResolver))
            .build()
            .expect("HTTPクライアントを構築できませんでした");
        // ストリーム中継専用: 解凍しない・全体タイムアウト無し
        // （長時間曲。1リクエスト側で上限を付ける）・許可ホスト限定
        let stream_http = reqwest::Client::builder()
            .user_agent(ytdlp::BROWSER_UA)
            .connect_timeout(std::time::Duration::from_secs(10))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .tcp_keepalive(std::time::Duration::from_secs(60))
            .gzip(false)
            .brotli(false)
            .redirect(stream_redirect_policy())
            .dns_resolver(Arc::new(PublicOnlyResolver))
            .build()
            .expect("ストリーム用HTTPクライアントを構築できませんでした");
        Arc::new(Self {
            config,
            http,
            stream_http,
            prepare_semaphore: Arc::new(tokio::sync::Semaphore::new(3)),
            ytdlp_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            lyrics_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            translate_semaphore: Arc::new(tokio::sync::Semaphore::new(8)),
            captions_semaphore: Arc::new(tokio::sync::Semaphore::new(4)),
            upload_semaphore: Arc::new(tokio::sync::Semaphore::new(2)),
            background_prepare_semaphore: Arc::new(tokio::sync::Semaphore::new(6)),
            background_prepare_inflight: std::sync::Mutex::new(
                std::collections::HashSet::new(),
            ),
            key_locks: KeyLocks::new(),
            state_lock: tokio::sync::Mutex::new(()),
            version_cache: std::sync::Mutex::new(None),
            search_cache: TtlCache::new(100),
            lyrics_cache: TtlCache::new(100),
            sponsor_cache: TtlCache::new(200),
            stream_cache: TtlCache::new(100),
            translate_cache: TtlCache::new(2000),
            captions_cache: TtlCache::new(200),
            prepare_negative_cache: TtlCache::new(200),
            // uuid v4 ×2 = 244bit相当の乱数。外部crate追加なしで
            // 全プラットフォーム（Android含む）で生成できる。
            api_token: format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ),
        })
    }
}

/// 指定アドレスでAPIサーバーを起動する（原則 127.0.0.1 のみで使う）。
pub async fn serve(config: AppConfig, addr: std::net::SocketAddr) -> std::io::Result<()> {
    if !addr.ip().is_loopback() {
        eprintln!(
            "[警告] {addr} で待ち受けます。Host検証と起動時トークンはありますが、\
             トークンは `/` を取得できる相手には読めるため認証にはならず、\
             ローカル以外へ公開する想定ではありません"
        );
    }
    config.ensure_dirs()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(config)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn key_locks_do_not_accumulate() {
        let locks = KeyLocks::new();
        for i in 0..50 {
            let _guard = locks.lock(&format!("key-{i}")).await;
        }
        assert_eq!(locks.len(), 0);
        // 同一キーで待っている人が居る間は表に残り、最後に消える
        let first = locks.lock("same").await;
        let locks_ref = &locks;
        let waiter = async move {
            let _g = locks_ref.lock("same").await;
        };
        tokio::pin!(waiter);
        assert!(futures_poll_once(&mut waiter).await.is_none());
        assert_eq!(locks.len(), 1);
        drop(first);
        waiter.await;
        assert_eq!(locks.len(), 0);
    }

    async fn futures_poll_once<F: std::future::Future>(
        fut: &mut std::pin::Pin<&mut F>,
    ) -> Option<F::Output> {
        use std::task::{Context, Poll, Wake};
        struct Nop;
        impl Wake for Nop {
            fn wake(self: Arc<Self>) {}
        }
        let waker = Arc::new(Nop).into();
        let mut cx = Context::from_waker(&waker);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => Some(v),
            Poll::Pending => None,
        }
    }
}
