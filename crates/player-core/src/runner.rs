//! yt-dlp / ffmpeg の実行口（プラットフォーム抽象化）。
//!
//! デスクトップ（Windows / Mac）は同梱 sidecar バイナリを子プロセス実行する
//! [`ProcessYtDlpRunner`] が既定。Android では子プロセス実行ができないため、
//! シェル側（src-tauri）が tauri-plugin-ytdlp のハンドルを包んだ実装を
//! [`crate::AppConfig::ytdlp_runner`] へ注入する。
//! どちらも yt-dlp の argv をそのまま受け取り、標準出力・標準エラー・
//! 終了コードを返す形に揃えてあるので、呼び出し側（`ytdlp.rs`）は
//! プラットフォームを意識しない。
//!
//! タイムアウトは呼び出し側で `tokio::time::timeout` を掛け、
//! 超えたら [`YtDlpRunner::cancel`] を呼ぶ。子プロセス実装は
//! future の drop で子が殺される（kill_on_drop）ため cancel は不要だが、
//! Android 実装は spawn_blocking の向こうで動き続けるので
//! process_id 指定のキャンセルが必須になる。

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;

use crate::ytdlp::resolve_binary;
use crate::AppConfig;

/// yt-dlp 実行リクエスト。
#[derive(Debug, Clone)]
pub struct YtDlpRequest {
    /// yt-dlp の argv そのまま。最後の引数が URL（または検索ターゲット）の想定。
    ///
    /// 注意: Android 側（youtubedl-android）は同じフラグの繰り返しを
    /// 最後の1つだけ残す形に変換するため、argv を組み立てる側で
    /// フラグを重複させないこと。プラットフォーム依存の引数は
    /// [`YtDlpRunner::common_args`] に寄せてある。
    pub args: Vec<String>,
    /// キャンセル用 ID（Android の destroyProcessById と対応）。
    pub process_id: String,
}

/// yt-dlp / ffmpeg 実行結果。
#[derive(Debug, Clone)]
pub struct YtDlpOutput {
    pub stdout: String,
    pub stderr: String,
    /// 終了コード。シグナル終了・例外など不明な場合は -1。
    pub exit_code: i32,
}

impl YtDlpOutput {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
}

pub type YtDlpFuture<'a> =
    Pin<Box<dyn Future<Output = Result<YtDlpOutput, String>> + Send + 'a>>;

/// yt-dlp の実行口。デスクトップは [`ProcessYtDlpRunner`]、
/// Android は src-tauri 側のアダプタが実装する。
pub trait YtDlpRunner: Send + Sync {
    /// yt-dlp を実行する。終了コード非0でも `Ok` で返し、
    /// エラー文面への変換は呼び出し側が行う。
    /// `Err` は「実行そのものができなかった」場合だけ。
    fn run<'a>(&'a self, request: YtDlpRequest) -> YtDlpFuture<'a>;

    /// yt-dlp 本体の更新。対応していない実行口は `Err` を返す。
    fn update<'a>(&'a self) -> YtDlpFuture<'a> {
        Box::pin(async { Err("この環境ではyt-dlpの更新に対応していません".to_string()) })
    }

    /// バージョン文字列の取得（`--version` 相当）。
    fn version<'a>(&'a self) -> YtDlpFuture<'a> {
        self.run(YtDlpRequest {
            args: vec!["--version".to_string()],
            process_id: uuid::Uuid::new_v4().to_string(),
        })
    }

    /// 実行中のプロセスを止める。子プロセス実装では不要（dropで殺される）。
    fn cancel(&self, _process_id: &str) {}

    /// ffmpeg を実行する（再生できない形式の変換用）。
    /// 対応していない実行口は `Err` を返し、呼び出し側は変換を諦めて
    /// 元ファイルのまま使う（Android の WebView は Opus/FLAC 等も
    /// そのまま鳴らせるため、変換自体が不要）。
    fn run_ffmpeg<'a>(&'a self, _args: Vec<String>) -> YtDlpFuture<'a> {
        Box::pin(async { Err("この環境ではffmpeg変換に対応していません".to_string()) })
    }

    /// プラットフォーム依存の共通引数（JSランタイム指定など）。
    ///
    /// 既定は空。Android では youtubedl-android が QuickJS の
    /// `--js-runtimes` を自動で付けるため、ここで deno/node を
    /// 指定すると上書きして壊れる。デスクトップ実装だけが
    /// deno/node を足す。
    fn common_args(&self) -> Vec<String> {
        Vec::new()
    }
}

/// デスクトップ用: 同梱 sidecar（または PATH 上の）yt-dlp / ffmpeg を
/// 子プロセス実行する。引数は必ず配列で渡す（シェル経由なし）。
#[derive(Debug, Clone)]
pub struct ProcessYtDlpRunner {
    pub base_dir: PathBuf,
    pub ytdlp_path: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
}

impl ProcessYtDlpRunner {
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            base_dir: config.base_dir.clone(),
            ytdlp_path: config.ytdlp_path.clone(),
            ffmpeg_path: config.ffmpeg_path.clone(),
        }
    }

    fn ytdlp_bin(&self) -> PathBuf {
        // 更新済み yt-dlp（データフォルダ側）があればそちらを優先する。
        // 同梱 sidecar は署名・書き込み不可の問題があるので書き換えない。
        let updated = self
            .base_dir
            .join("bin")
            .join(if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" });
        if updated.is_file() {
            return updated;
        }
        resolve_binary(&self.ytdlp_path, "YTDLP_PATH", &self.base_dir, "yt-dlp")
    }

    fn ffmpeg_bin(&self) -> PathBuf {
        resolve_binary(&self.ffmpeg_path, "FFMPEG_PATH", &self.base_dir, "ffmpeg")
    }
}

/// stdout の保持上限。プレイリスト200件の dump-json でも収まる大きさ。
const MAX_STDOUT_BYTES: usize = 64 * 1024 * 1024;
/// stderr は末尾だけ保持する（エラー文面は末尾に出る）。
const MAX_STDERR_BYTES: usize = 1024 * 1024;

/// 子プロセス一式（孫の ffmpeg / deno 含む）を確実に殺すためのガード。
/// future がタイムアウトで drop されたときに発動する。
struct ProcessGroupGuard {
    pid: Option<u32>,
}

impl ProcessGroupGuard {
    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        let Some(pid) = self.pid else { return };
        #[cfg(unix)]
        {
            // プロセスグループごと SIGKILL（負のPID指定）
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(not(any(unix, windows)))]
        let _ = pid;
    }
}

/// パイプを最後まで読みつつ、保持量だけ上限で切る。
/// `keep_tail` なら末尾、`false` なら先頭を保持する。
async fn read_capped<R>(mut reader: R, cap: usize, keep_tail: bool) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if keep_tail {
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > cap {
                        let excess = buf.len() - cap;
                        buf.drain(..excess);
                    }
                } else if buf.len() < cap {
                    let take = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                }
                // 上限を超えた分は読み捨てる（パイプ詰まり防止）
            }
        }
    }
    buf
}

async fn run_process(
    bin: PathBuf,
    args: Vec<String>,
    label: &str,
    capture_stdout: bool,
) -> Result<YtDlpOutput, String> {
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(if capture_stdout {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // 孫プロセス（yt-dlp が起動する ffmpeg / deno）ごと殺せるよう
    // 独立したプロセスグループで起動する
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    // 環境変数のプロキシを拾うとYouTubeに弾かれることがあるので外す
    for key in [
        "http_proxy",
        "https_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "all_proxy",
        "ALL_PROXY",
    ] {
        cmd.env_remove(key);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{label}を実行できません: {e}"))?;
    let mut guard = ProcessGroupGuard { pid: child.id() };
    let stdout_task = child.stdout.take().map(|out| {
        tokio::spawn(read_capped(out, MAX_STDOUT_BYTES, false))
    });
    let stderr_task = child
        .stderr
        .take()
        .map(|err| tokio::spawn(read_capped(err, MAX_STDERR_BYTES, true)));
    let status = child
        .wait()
        .await
        .map_err(|e| format!("{label}の終了待ちに失敗しました: {e}"))?;
    let stdout = match stdout_task {
        Some(task) => task.await.unwrap_or_default(),
        None => Vec::new(),
    };
    let stderr = match stderr_task {
        Some(task) => task.await.unwrap_or_default(),
        None => Vec::new(),
    };
    guard.disarm();
    Ok(YtDlpOutput {
        stdout: String::from_utf8_lossy(&stdout).to_string(),
        stderr: String::from_utf8_lossy(&stderr).to_string(),
        exit_code: status.code().unwrap_or(-1),
    })
}

impl YtDlpRunner for ProcessYtDlpRunner {
    fn run<'a>(&'a self, request: YtDlpRequest) -> YtDlpFuture<'a> {
        let bin = self.ytdlp_bin();
        Box::pin(async move { run_process(bin, request.args, "yt-dlp", true).await })
    }

    fn update<'a>(&'a self) -> YtDlpFuture<'a> {
        let base_dir = self.base_dir.clone();
        let current = self.ytdlp_bin();
        Box::pin(async move {
            // 同梱 sidecar を直接書き換えると Mac の署名が壊れたり
            // Program Files 配下で書けなかったりするので、更新は
            // データフォルダ側（base_dir/bin/）のコピーに対して行う。
            let bin_dir = base_dir.join("bin");
            let target = bin_dir.join(if cfg!(windows) {
                "yt-dlp.exe"
            } else {
                "yt-dlp"
            });
            if current != target {
                tokio::fs::create_dir_all(&bin_dir)
                    .await
                    .map_err(|e| format!("更新先フォルダを作れません: {e}"))?;
                // PATH 上の yt-dlp は場所が特定できないのでコピーできない
                if !current.is_file() {
                    return Err(
                        "yt-dlpの場所が特定できないため更新できません".to_string()
                    );
                }
                tokio::fs::copy(&current, &target)
                    .await
                    .map_err(|e| format!("yt-dlpをコピーできません: {e}"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = tokio::fs::set_permissions(
                        &target,
                        std::fs::Permissions::from_mode(0o755),
                    )
                    .await;
                }
            }
            run_process(target, vec!["-U".to_string()], "yt-dlp", true).await
        })
    }

    fn run_ffmpeg<'a>(&'a self, args: Vec<String>) -> YtDlpFuture<'a> {
        let bin = self.ffmpeg_bin();
        Box::pin(async move { run_process(bin, args, "ffmpeg", false).await })
    }

    fn common_args(&self) -> Vec<String> {
        let mut args: Vec<String> = vec![
            // YouTubeのJSチャレンジ用。どちらか入っていれば使われる
            "--js-runtimes".into(),
            "deno".into(),
            "--js-runtimes".into(),
            "node".into(),
        ];
        // curl_cffi同梱ビルドならChromeのTLS指紋で接続できる（SSL切断対策）。
        // 使えないビルドだと即エラーになるので環境変数で明示したときだけ付ける。
        if std::env::var("YTDLP_IMPERSONATE").is_ok_and(|v| v == "1" || v == "chrome") {
            args.push("--impersonate".into());
            args.push("chrome".into());
        }
        args
    }
}
