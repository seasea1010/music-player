//! Music Player の Tauri シェル。
//!
//! 構成:
//! - アプリ内 axum サーバーを別スレッドで起動する（127.0.0.1 のみ）
//! - API ルーター本体は player-core クレート（`player_core::router`）
//! - `/` では frontend/index.html をそのまま配信する（UI 無変更）
//! - WebView は `http://127.0.0.1:<port>/` を開く
//! - yt-dlp の実行経路（player-core の `YtDlpRunner` trait 経由）:
//!   - Windows / Mac: 同梱 sidecar のパスを `AppConfig::ytdlp_path` で渡し、
//!     player-core 既定の子プロセス実装が実行する
//!   - Android: tauri-plugin-ytdlp（Kotlin / youtubedl-android）のハンドルを
//!     包んだ `AndroidYtDlpRunner` を `AppConfig::ytdlp_runner` へ注入する
//!     （docs/android-ytdlp.md 参照）

use std::net::TcpListener;
use std::path::PathBuf;

use axum::{response::Html, routing::get, Router};
use player_core::AppConfig;
use tauri::{Manager, WebviewUrl};

/// frontend/index.html をそのまま埋め込む（UI 無変更）。
const INDEX_HTML: &str = include_str!("../../frontend/index.html");

/// localStorage の origin を安定させるため固定ポートを優先し、
/// 埋まっていたら空きポートにフォールバックする。
const PREFERRED_PORT: u16 = 17654;

/// sidecar バイナリの場所を探す。
/// 1. 環境変数（開発用）
/// 2. リソースフォルダの binaries/<name>(.exe)（externalBin の配置先）
/// 3. 実行ファイルと同じフォルダ
/// 4. PATH 上の名前そのまま
#[cfg(not(target_os = "android"))]
fn find_sidecar(app: &tauri::AppHandle, env_key: &str, name: &str) -> PathBuf {
    if let Ok(path) = std::env::var(env_key) {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    let file_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    if let Ok(resource_dir) = app.path().resource_dir() {
        for candidate in [
            resource_dir.join("binaries").join(&file_name),
            resource_dir.join(&file_name),
        ] {
            if candidate.exists() {
                return candidate;
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(&file_name);
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from(file_name)
}


/// Android 用 yt-dlp 実行口。tauri-plugin-ytdlp のハンドルを包んで
/// player-core の `YtDlpRunner` として注入する。
/// プラグイン呼び出しは同期ブロッキングなので spawn_blocking に逃がす。
/// タイムアウト時は player-core 側が `cancel` を呼ぶので、
/// Kotlin 側のプロセスも destroyProcessById で止まる。
#[cfg(target_os = "android")]
struct AndroidYtDlpRunner {
    handle: tauri_plugin_ytdlp::YtDlp<tauri::Wry>,
}

#[cfg(target_os = "android")]
impl AndroidYtDlpRunner {
    fn convert(
        result: Result<tauri_plugin_ytdlp::RunResponse, String>,
    ) -> Result<player_core::YtDlpOutput, String> {
        result.map(|r| player_core::YtDlpOutput {
            stdout: r.stdout,
            stderr: r.stderr,
            exit_code: r.exit_code,
        })
    }
}

#[cfg(target_os = "android")]
impl player_core::YtDlpRunner for AndroidYtDlpRunner {
    fn run<'a>(
        &'a self,
        request: player_core::YtDlpRequest,
    ) -> player_core::YtDlpFuture<'a> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let result = tauri::async_runtime::spawn_blocking(move || {
                handle.run(request.args, request.process_id)
            })
            .await
            .map_err(|e| e.to_string())?;
            Self::convert(result)
        })
    }

    fn update<'a>(&'a self) -> player_core::YtDlpFuture<'a> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let result = tauri::async_runtime::spawn_blocking(move || {
                handle.update("stable".to_string())
            })
            .await
            .map_err(|e| e.to_string())?;
            Self::convert(result)
        })
    }

    fn version<'a>(&'a self) -> player_core::YtDlpFuture<'a> {
        let handle = self.handle.clone();
        Box::pin(async move {
            let result = tauri::async_runtime::spawn_blocking(move || handle.version())
                .await
                .map_err(|e| e.to_string())?;
            Self::convert(result)
        })
    }

    fn cancel(&self, process_id: &str) {
        let _ = self.handle.cancel(process_id.to_string());
    }

    // run_ffmpeg は既定の Err のまま。Android の WebView は
    // Opus/FLAC 等もそのまま鳴らせるため変換自体が不要。
    // common_args も既定の空のまま。youtubedl-android が
    // QuickJS の --js-runtimes を自動で付けるので上書きしない。
}

fn start_server(config: AppConfig) -> Result<u16, String> {
    let listener = TcpListener::bind(("127.0.0.1", PREFERRED_PORT))
        .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
        .map_err(|e| format!("ローカルサーバーを bind できません: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    std::thread::Builder::new()
        .name("music-player-server".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio ランタイムを作れません");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener)
                    .expect("TcpListener を tokio 用に変換できません");
                let router = Router::new()
                    .route("/", get(|| async { Html(INDEX_HTML) }))
                    .merge(player_core::router(config));
                if let Err(e) = axum::serve(listener, router).await {
                    eprintln!("ローカルサーバーが終了しました: {e}");
                }
            });
        })
        .map_err(|e| format!("サーバースレッドを起動できません: {e}"))?;

    Ok(port)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();

    #[cfg(target_os = "android")]
    {
        builder = builder.plugin(tauri_plugin_ytdlp::init());
    }

    builder
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .map_err(|e| format!("データフォルダを特定できません: {e}"))?;
            std::fs::create_dir_all(&data_dir)?;

            let mut config = AppConfig::new(data_dir);
            #[cfg(not(target_os = "android"))]
            {
                config.ytdlp_path = Some(find_sidecar(app.handle(), "YTDLP_PATH", "yt-dlp"));
                config.ffmpeg_path = Some(find_sidecar(app.handle(), "FFMPEG_PATH", "ffmpeg"));
            }
            #[cfg(target_os = "android")]
            {
                use tauri_plugin_ytdlp::YtDlpExt;
                config = config.with_ytdlp_runner(std::sync::Arc::new(
                    AndroidYtDlpRunner {
                        handle: app.ytdlp().clone(),
                    },
                ));
            }

            let port = start_server(config)?;

            let url: tauri::Url = format!("http://127.0.0.1:{port}/")
                .parse()
                .expect("ローカルサーバーの URL が不正です");
            if let Some(window) = app.get_webview_window("main") {
                window.navigate(url)?;
                #[cfg(not(target_os = "android"))]
                {
                    window.show()?;
                    window.set_focus()?;
                }
            } else {
                // 設定に窓が無い場合の保険（通常は tauri.conf.json の main を使う）
                tauri::WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                    .title("Music Player")
                    .inner_size(1280.0, 900.0)
                    .min_inner_size(420.0, 640.0)
                    .build()?;
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("Music Player の起動に失敗しました");
}
