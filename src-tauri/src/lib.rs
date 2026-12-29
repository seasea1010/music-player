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

use axum::{http::header, response::Html, routing::get, Router};
use player_core::AppConfig;
use tauri::{Manager, WebviewUrl};

/// frontend/index.html をそのまま埋め込む（UI 無変更）。
const INDEX_HTML: &str = include_str!("../../frontend/index.html");

/// UI ページの Content-Security-Policy。
///
/// tauri.conf.json の `app.security.csp` と同じ内容にしておくこと。
/// あちらは Tauri が自前で配信するページ（navigate 前の初期表示）にしか
/// 効かず、127.0.0.1 の axum から配信する本番ページには届かないため、
/// `/` の応答ヘッダでも同じポリシーを付ける（こちらが本命）。
///
/// 中身の根拠（frontend/index.html を確認済み）:
/// - インライン script / style / style 属性 / onerror 属性があるので
///   script-src・style-src に 'unsafe-inline' が要る
/// - サムネイルは https の外部画像と data: のプレースホルダ画像
/// - 音声は同一オリジンの /media、fetch も同一オリジンの /api のみ
///   （blob: はプレイリスト書き出しのダウンロード用だけで、
///   media / img には使われていない）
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

/// localStorage の origin を安定させるため固定ポートを優先し、
/// 埋まっていたら空きポートにフォールバックする。
const PREFERRED_PORT: u16 = 17654;

/// sidecar バイナリの場所を探す。
///
/// デバッグビルド:
/// 1. 環境変数（開発用）
/// 2. 同梱候補（下記）
/// 3. PATH 上の名前そのまま
///
/// リリースビルド: 同梱候補だけを見る。環境変数と PATH への
/// フォールバックは無効（任意の実行ファイルを掴ませないため）。
/// 同梱が見つからなければ、存在しない同梱パスをそのまま返す。
/// `None` にすると player-core 側が環境変数→実行ファイル周辺→
/// データフォルダ→PATH の順で探し直してしまうので、ここで
/// `Some(存在しないパス)` を渡して探索を止め、実行時のエラー文面に
/// そのパスが出る形にする。
///
/// 同梱候補（externalBin の配置先は実行ファイルと同じフォルダ。
/// リソースフォルダ側も念のため見る）:
/// - リソースフォルダの binaries/<name>(.exe)
/// - リソースフォルダ直下
/// - 実行ファイルと同じフォルダ
#[cfg(not(target_os = "android"))]
fn find_sidecar(app: &tauri::AppHandle, env_key: &str, name: &str) -> PathBuf {
    #[cfg(debug_assertions)]
    if let Ok(path) = std::env::var(env_key) {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = env_key;

    let file_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(resource_dir) = app.path().resource_dir() {
        candidates.push(resource_dir.join("binaries").join(&file_name));
        candidates.push(resource_dir.join(&file_name));
    }
    let exe_dir_candidate = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(&file_name)));
    if let Some(candidate) = &exe_dir_candidate {
        candidates.push(candidate.clone());
    }
    for candidate in &candidates {
        if candidate.is_file() {
            return candidate.clone();
        }
    }

    #[cfg(debug_assertions)]
    {
        PathBuf::from(file_name)
    }
    #[cfg(not(debug_assertions))]
    {
        // externalBin の正規の配置先（実行ファイルの隣）を「あるべき場所」
        // として返す。取れなければ候補の先頭、それも無ければ名前だけ。
        let expected = exe_dir_candidate
            .or_else(|| candidates.into_iter().next())
            .unwrap_or_else(|| PathBuf::from(&file_name));
        eprintln!(
            "同梱の {name} が見つかりません: {} \
             （リリースビルドでは環境変数 {env_key} と PATH にはフォールバックしません）",
            expected.display()
        );
        expected
    }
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

    // ランタイム生成と tokio 用変換はスレッドに入る前に済ませる。
    // スレッド内で expect すると、窓だけ開いてサーバーが死んでいる
    // 状態を setup 側で検知できないため。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("tokio ランタイムを作れません: {e}"))?;
    // from_std はリアクタ登録のためランタイム文脈が要るので enter してから変換する
    let listener = {
        let _guard = runtime.enter();
        tokio::net::TcpListener::from_std(listener)
            .map_err(|e| format!("TcpListener を tokio 用に変換できません: {e}"))?
    };

    std::thread::Builder::new()
        .name("music-player-server".to_string())
        .spawn(move || {
            runtime.block_on(async move {
                let router = Router::new()
                    .route(
                        "/",
                        get(|| async {
                            (
                                [(header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY)],
                                Html(INDEX_HTML),
                            )
                        }),
                    )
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
                // リリースでは環境変数での差し替えを無効化する。
                // player-core 側の解決は設定パスより環境変数を先に見るため、
                // ここで消しておかないと find_sidecar 側だけ止めても効かない。
                #[cfg(not(debug_assertions))]
                {
                    std::env::remove_var("YTDLP_PATH");
                    std::env::remove_var("FFMPEG_PATH");
                }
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
                // Android は tauri.android.conf.json で visible: true にしてある
                // （モバイルでは visible が無視されるという話もあるが、
                // 効く環境で真っ暗にならないための保険として show も呼ぶ。
                // モバイルでは未対応でエラーになり得るので結果は捨てる）
                #[cfg(target_os = "android")]
                {
                    let _ = window.show();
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
