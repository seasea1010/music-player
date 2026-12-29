# Android で yt-dlp を使う構成

## 結論

Android でも yt-dlp 本体を使える。デスクトップの sidecar と同じ argv を渡す形にして、
実行経路だけプラットフォームで切り替える。

| プラットフォーム | yt-dlp の実行経路 |
|---|---|
| Windows / Mac | 同梱 sidecar バイナリ（`src-tauri/binaries/yt-dlp-<target-triple>`）を子プロセス実行 |
| Android | Tauri プラグイン → Kotlin → youtubedl-android（yt-dlp + Python 同梱）+ ffmpeg |

これで rustypipe 一本に頼らずに済む。検索・メタデータ・音声取得・字幕取得まで
全部 yt-dlp の argv で統一できる。

## 全体像

```
frontend/index.html（UI 無変更）
  │ fetch /api/*
  ▼
axum ローカルサーバー（127.0.0.1、別スレッド）  ← player-core::router
  │ YtDlpRunner::run(args)
  ├─ Windows/Mac: SidecarYtDlp（tokio::process::Command）
  └─ Android:     AndroidYtDlp
                    │ spawn_blocking
                    ▼
                  tauri-plugin-ytdlp（Rust: YtDlp::run）
                    │ run_mobile_plugin("run", …)
                    ▼
                  YtDlpPlugin.kt（@TauriPlugin / @Command）
                    ▼
                  youtubedl-android: YoutubeDL.execute(request, processId, callback)
                    + ffmpeg（変換・マージ用）
```

## 置き場所

- `src-tauri/` … Tauri シェル。サーバー起動と yt-dlp アダプタ（`src/lib.rs`）
- `plugins/tauri-plugin-ytdlp/` … Android 用プラグイン
  - `src/lib.rs` … Rust 側ハンドル `YtDlp<R>` とコマンド
  - `android/` … Kotlin ライブラリプロジェクト（`YtDlpPlugin.kt`）
  - `permissions/default.toml` … JS から呼ぶ場合の許可セット
- `crates/player-core/` … axum ルーター本体（別担当）

## player-core 側の口（実装済み）

`crates/player-core/src/runner.rs` に実行口 trait を実装済み。
デスクトップは子プロセス実装 `ProcessYtDlpRunner` が既定で、
Android は src-tauri の `AndroidYtDlpRunner`（プラグインハンドルを
spawn_blocking で呼ぶアダプタ）を `AppConfig::with_ytdlp_runner` で注入する。

```rust
pub struct YtDlpRequest {
    pub args: Vec<String>,      // yt-dlp の argv そのまま
    pub process_id: String,     // キャンセル用（destroyProcessById と対応）
}
pub struct YtDlpOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,         // 不明な場合は -1
}

pub trait YtDlpRunner: Send + Sync {
    fn run<'a>(&'a self, request: YtDlpRequest) -> YtDlpFuture<'a>;
    fn update<'a>(&'a self) -> YtDlpFuture<'a>;        // 既定: Err
    fn version<'a>(&'a self) -> YtDlpFuture<'a>;       // 既定: --version 実行
    fn cancel(&self, process_id: &str) {}              // 既定: 何もしない
    fn run_ffmpeg<'a>(&'a self, args: Vec<String>) -> YtDlpFuture<'a>; // 既定: Err
    fn common_args(&self) -> Vec<String> { Vec::new() } // プラットフォーム依存引数
}
```

要点:

- タイムアウトは player-core 側（`ytdlp.rs::run_runner`）で掛け、
  超えたら `cancel(process_id)` を呼ぶ。子プロセス実装は
  kill_on_drop でも殺されるが、Android はキャンセルが必須。
- `--js-runtimes deno/node` と `--impersonate` は
  `ProcessYtDlpRunner::common_args` だけが足す。Android は
  youtubedl-android が QuickJS の `--js-runtimes` を自動で付けるため、
  上書きしないよう空のままにする。
- ffmpeg 変換（`ensure_playable`）は `run_ffmpeg` 経由。
  Android アダプタは既定の Err のままで、変換せず元ファイルを使う
  （Android の WebView は Opus/FLAC 等もそのまま鳴らせる）。
- 同じフラグの繰り返しは Android 側で最後の1つだけ残るため、
  共通引数ではフラグを重複させていない。

## プラグインの Rust インターフェース

```rust
// plugins/tauri-plugin-ytdlp/src/lib.rs
pub struct RunResponse { pub stdout: String, pub stderr: String, pub exit_code: i32 }

impl<R: Runtime> YtDlp<R> {
    pub fn run(&self, args: Vec<String>, process_id: String)
        -> Result<RunResponse, String>;   // 同期ブロッキング。spawn_blocking で呼ぶ
    pub fn update(&self, channel: String) -> Result<RunResponse, String>; // stable 固定
    pub fn cancel(&self, process_id: String) -> Result<(), String>;
    pub fn version(&self) -> Result<RunResponse, String>;
}

pub trait YtDlpExt<R: Runtime> { fn ytdlp(&self) -> &YtDlp<R>; }
pub fn init<R: Runtime>() -> TauriPlugin<R>;
```

- JS からは呼べない（任意 argv 実行の露出を避けるため、
  Tauri コマンドと権限は全廃した）。入口は axum 側（Rust）の
  ハンドル経由のみ。
- 進捗は Kotlin 側から `"progress"` イベント
  （`{ processId, progress, eta, line }`）で流れる。
  UI に進捗を出す場合は JS の `addPluginListener('ytdlp', 'progress', …)` か、
  axum 側で SSE に中継する。現行 UI は進捗表示を持たないので未配線。

## Kotlin 側の要点

`YtDlpPlugin.kt`:

- `load()` で `YoutubeDL.getInstance().init(context)` と
  `FFmpeg.getInstance().init(context)` を IO スレッドで実行。
  初回は同梱 Python の展開があるので、コマンド側は latch で完了を待つ。
- `run` は argv を `YoutubeDLRequest` に変換する。
  位置引数（URL や `ytsearch12:...` 等）は最後のものを
  コンストラクタへ渡し、`--` 以降は全部位置引数として保持する。
  `-f bestaudio` のようなペアは値を取る既知オプションの集合で判定する。
  `--exec` / `--config-location` / `--batch-file` 等の危険なオプションは
  拒否し、`-o` / `--cookies` の値はアプリ専用領域配下の場合だけ許可する。
- `execute(request, processId, callback)` の callback で進捗イベントを送る。
- 終了コード非0で例外が投げられる場合も、reject せず
  `exitCode = -1, stderr = 例外メッセージ` の応答として返す
  （Rust 側で一律に扱えるようにするため）。
- `update` は `updateYoutubeDL(context, UpdateChannel.STABLE)`（stable 固定）。
  同梱 yt-dlp 本体だけを差し替えられるので、YouTube 側の変更に
  アプリ更新なしで追従できる。
- `cancel` は `destroyProcessById(processId)`。

依存（`plugins/tauri-plugin-ytdlp/android/build.gradle.kts`）:

```kotlin
val youtubedlAndroid = "0.18.1"
implementation("io.github.junkfood02.youtubedl-android:library:$youtubedlAndroid")
implementation("io.github.junkfood02.youtubedl-android:ffmpeg:$youtubedlAndroid")
```

## `tauri android init` 後に必要な手当て

`src-tauri/gen/android/` は生成物なのでリポジトリに含めていない
（Actions でも毎回生成する）。生成直後に以下を当てる。
Actions ワークフローではスクリプトで自動適用している。

1. **legacy packaging**: アプリ側 `app/build.gradle.kts` の `android {}` に
   `packaging { jniLibs { useLegacyPackaging = true } }` を入れる
   （Manifest の `android:extractNativeLibs="true"` 相当。AGP 9 は Manifest への
   明示指定をエラーにするため、こちらで指定する）。
   youtubedl-android のネイティブライブラリ（Python / ffmpeg）を
   実行可能な形で展開するために必須。
2. **平文 HTTP の許可**: UI は `http://127.0.0.1:<port>/` を開くため、
   127.0.0.1 / localhost のみ平文を許可する networkSecurityConfig を
   `res/xml/network_security_config.xml` に用意し、`<application>` に
   `android:networkSecurityConfig="@xml/network_security_config"` を付ける。
   `android:usesCleartextTraffic` は生成テンプレートに既存の属性と
   重複して AAPT エラーになるため追加しない（全許可にもしない）。
3. **ABI フィルタ**: `app/build.gradle.kts` に
   `ndk { abiFilters += listOf("arm64-v8a") }`（配布用）。
   Python + ffmpeg 同梱で APK が大きくなるため、ABI ごとに分けるか
   arm64-v8a のみに絞るのが現実的。Flip 2 は arm64。
4. **保存先**: ダウンロード先はアプリ専用領域
   （`app_data_dir` 配下）を使う。Scoped Storage の制約を受けず、
   権限リクエストも不要。共有ストレージへは書かない。

## 既知の制約・注意点

- **ライセンス**: youtubedl-android は GPL-3.0。ffmpeg 同梱物も GPL 系。
  Android 版を配布する場合は GPL-3.0 の条件（ソース公開等）を満たす必要がある。
  自分用・友達配布の範囲でも、公開配布に広げる前に要確認。
- **APK サイズ**: Python + yt-dlp + ffmpeg で数十 MB 増える。
  ABI を arm64-v8a のみに絞って抑える。
- **同じフラグの繰り返し不可**: youtubedl-android のオプションは Map 保持のため、
  `--extractor-args` 等を複数回渡すと最後だけ残る。
  必要な場合は1つの値にまとめる（例: `--extractor-args "youtube:player_client=android,web"`）。
- **値が `-` で始まるオプション値**: Kotlin 側のペア判定で
  次トークンが `-` 始まりだと値として扱わない。
  負数や `-` 始まりのパスを値に渡す場合は要調整。
- **バックグラウンド再生**: WebView の `<audio>` は画面オフ・アプリ切替で
  止まる可能性がある。常用するなら MediaSession + Foreground Service の
  ネイティブ実装が別途必要（今回の雛形には含めていない）。
- **初回起動の遅さ**: Python 展開 + yt-dlp 起動で数秒かかる。
  検索・取得のたびにプロセス起動コストも乗る（デスクトップ sidecar も同様）。
- **更新チャンネル**: `update` は同梱 yt-dlp 本体のみ更新し、
  チャンネルは stable 固定（nightly 指定が来ても stable に丸める）。
  Python や ffmpeg はライブラリ更新（アプリ更新）が必要。

## 実機確認チェックリスト（Android）

- [ ] `cargo tauri android init` → 上記手当て → `cargo tauri android build --apk --debug`
- [ ] 起動して UI が表示される（127.0.0.1 の平文 HTTP が通る）
- [ ] 検索が返る（yt-dlp 初期化 + 実行が通る）
- [ ] 曲を取得して再生できる（ffmpeg 変換が必要な形式でも通る）
- [ ] 歌詞取得が表示される
- [ ] `/api/update-ytdlp` 相当で yt-dlp 更新が通る
- [ ] 画面オフ・アプリ切替で再生がどうなるか確認
