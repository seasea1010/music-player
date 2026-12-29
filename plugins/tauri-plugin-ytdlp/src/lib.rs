//! Android で yt-dlp を実行するための Tauri プラグイン。
//!
//! 実体は Kotlin 側（android/ 配下の `YtDlpPlugin`）で、
//! youtubedl-android（yt-dlp + Python 同梱）+ ffmpeg を呼ぶ。
//! デスクトップでは sidecar バイナリを使うため、このプラグインは
//! スタブ（呼ぶとエラー）としてだけコンパイルされる。
//!
//! WebView の JS からは呼べない。`#[tauri::command]` は置かず、
//! build.rs の COMMANDS と permissions も空にしてある。
//! 入口は Rust 内部の [`YtDlp`] ハンドルだけ。

use serde::{Deserialize, Serialize};
use tauri::{
    plugin::{Builder, TauriPlugin},
    Manager, Runtime,
};

#[cfg(target_os = "android")]
use tauri::plugin::PluginHandle;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunArgs {
    /// yt-dlp の argv そのまま。位置引数は URL でも
    /// `ytsearch12:...` のような検索ターゲットでもよい。
    pub args: Vec<String>,
    /// キャンセル用 ID。空文字なら Kotlin 側で採番する。
    pub process_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateArgs {
    /// 更新チャンネル。Kotlin 側で stable 固定に丸められる
    /// （"nightly" を渡しても stable になる）。
    pub channel: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelArgs {
    pub process_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResponse {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

/// プラグインのハンドル。Clone して axum 側のタスクへ渡せる。
/// derive(Clone) だと R: Clone まで要求されてしまう（Wry は Clone でない）ため手書きする。
pub struct YtDlp<R: Runtime> {
    #[cfg(target_os = "android")]
    handle: std::sync::Arc<PluginHandle<R>>,
    #[cfg(not(target_os = "android"))]
    _marker: std::marker::PhantomData<fn() -> R>,
}

impl<R: Runtime> Clone for YtDlp<R> {
    fn clone(&self) -> Self {
        Self {
            #[cfg(target_os = "android")]
            handle: self.handle.clone(),
            #[cfg(not(target_os = "android"))]
            _marker: std::marker::PhantomData,
        }
    }
}

impl<R: Runtime> YtDlp<R> {
    /// yt-dlp を実行して標準出力・標準エラー・終了コードを返す。
    /// Android では同期ブロッキング呼び出しになるため、
    /// 呼び出し側で spawn_blocking 等に逃がすこと。
    pub fn run(&self, args: Vec<String>, process_id: String) -> Result<RunResponse, String> {
        #[cfg(target_os = "android")]
        {
            self.handle
                .run_mobile_plugin(
                    "run",
                    RunArgs { args, process_id },
                )
                .map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = (args, process_id);
            Err("このプラットフォームでは sidecar yt-dlp を使ってください".to_string())
        }
    }

    /// 同梱 yt-dlp 本体を stable チャンネルで更新する（Android のみ）。
    /// `channel` に "nightly" を渡しても stable に丸められる。
    pub fn update(&self, channel: String) -> Result<RunResponse, String> {
        #[cfg(target_os = "android")]
        {
            self.handle
                .run_mobile_plugin("update", UpdateArgs { channel })
                .map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = channel;
            Err("このプラットフォームでは sidecar yt-dlp を使ってください".to_string())
        }
    }

    /// 実行中の yt-dlp プロセスを止める（Android のみ）。
    pub fn cancel(&self, process_id: String) -> Result<(), String> {
        #[cfg(target_os = "android")]
        {
            self.handle
                .run_mobile_plugin::<serde_json::Value>(
                    "cancel",
                    CancelArgs { process_id },
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = process_id;
            Ok(())
        }
    }

    /// yt-dlp のバージョン文字列（Android のみ）。
    pub fn version(&self) -> Result<RunResponse, String> {
        #[cfg(target_os = "android")]
        {
            self.handle
                .run_mobile_plugin("version", ())
                .map_err(|e| e.to_string())
        }
        #[cfg(not(target_os = "android"))]
        {
            Err("このプラットフォームでは sidecar yt-dlp を使ってください".to_string())
        }
    }
}

/// `app.ytdlp()` でハンドルを取るための拡張トレイト。
pub trait YtDlpExt<R: Runtime> {
    fn ytdlp(&self) -> &YtDlp<R>;
}

impl<R: Runtime, T: Manager<R>> YtDlpExt<R> for T {
    fn ytdlp(&self) -> &YtDlp<R> {
        self.state::<YtDlp<R>>().inner()
    }
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    // invoke_handler は付けない。Builder の既定ハンドラは常に
    // 「未処理」を返すので、JS から plugin:ytdlp|run 等を呼んでも
    // 実行されない（ACL 側でもコマンドが定義されていない）。
    // Kotlin の @Command は run_mobile_plugin 経由でのみ届く。
    Builder::new("ytdlp")
        .setup(|app, api| {
            #[cfg(target_os = "android")]
            let handle = api.register_android_plugin("app.seasea.musicplayer.ytdlp", "YtDlpPlugin")?;
            #[cfg(not(target_os = "android"))]
            let _ = &api;

            app.manage(YtDlp::<R> {
                #[cfg(target_os = "android")]
                handle: std::sync::Arc::new(handle),
                #[cfg(not(target_os = "android"))]
                _marker: std::marker::PhantomData,
            });
            Ok(())
        })
        .build()
}
