//! Android で yt-dlp を実行するための Tauri プラグイン。
//!
//! 実体は Kotlin 側（android/ 配下の `YtDlpPlugin`）で、
//! youtubedl-android（yt-dlp + Python 同梱）+ ffmpeg を呼ぶ。
//! デスクトップでは sidecar バイナリを使うため、このプラグインは
//! スタブ（呼ぶとエラー）としてだけコンパイルされる。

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
    /// yt-dlp の argv そのまま（最後の引数が URL の想定）。
    pub args: Vec<String>,
    /// キャンセル用 ID。空文字なら Kotlin 側で採番する。
    pub process_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateArgs {
    /// "stable" か "nightly"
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
#[derive(Clone)]
pub struct YtDlp<R: Runtime> {
    #[cfg(target_os = "android")]
    handle: PluginHandle<R>,
    #[cfg(not(target_os = "android"))]
    _marker: std::marker::PhantomData<R>,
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

    /// 同梱 yt-dlp 本体を更新する（Android のみ）。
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
                .run_mobile_plugin::<_, serde_json::Value>(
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

#[tauri::command]
async fn run<R: Runtime>(
    app: tauri::AppHandle<R>,
    args: Vec<String>,
    process_id: String,
) -> Result<RunResponse, String> {
    let handle = app.ytdlp().clone();
    tauri::async_runtime::spawn_blocking(move || handle.run(args, process_id))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn update<R: Runtime>(
    app: tauri::AppHandle<R>,
    channel: String,
) -> Result<RunResponse, String> {
    let handle = app.ytdlp().clone();
    tauri::async_runtime::spawn_blocking(move || handle.update(channel))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel<R: Runtime>(app: tauri::AppHandle<R>, process_id: String) -> Result<(), String> {
    app.ytdlp().cancel(process_id)
}

#[tauri::command]
async fn version<R: Runtime>(app: tauri::AppHandle<R>) -> Result<RunResponse, String> {
    let handle = app.ytdlp().clone();
    tauri::async_runtime::spawn_blocking(move || handle.version())
        .await
        .map_err(|e| e.to_string())?
}

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("ytdlp")
        .invoke_handler(tauri::generate_handler![run, update, cancel, version])
        .setup(|app, api| {
            #[cfg(target_os = "android")]
            let handle = api.register_android_plugin(
                "app.seasea.musicplayer.ytdlp",
                "YtDlpPlugin",
            )?;
            #[cfg(not(target_os = "android"))]
            let _ = &api;

            app.manage(YtDlp::<R> {
                #[cfg(target_os = "android")]
                handle,
                #[cfg(not(target_os = "android"))]
                _marker: std::marker::PhantomData,
            });
            Ok(())
        })
        .build()
}
