# yt-dlp 同梱（パッケージング）

Windows / Mac は公式 yt-dlp バイナリを Tauri sidecar として同梱し、
Android は youtubedl-android（yt-dlp + Python + ffmpeg 同梱ライブラリ）を使う。
実行経路の全体像は [android-ytdlp.md](android-ytdlp.md) を参照。
この文書は「どのバージョンを、どう取得・検証・更新するか」を決める。

確認日: 2026-12-30

## 採用バージョン（ピン留め）

| 対象 | 採用 | 根拠 |
|---|---|---|
| yt-dlp（Win/Mac sidecar） | **2026.12.12**（stable） | 2026-12-13 公開の最新 stable。stable は概ね月次、nightly は変更のあった日に出る。YouTube 抽出まわりの修正（player JS / EJS）が入った 2026.12.06 の直後のメンテナンス版 |
| youtubedl-android | **0.18.1** | Maven Central の最新（2025-11-16 公開）。公式 README の導入例も 0.18.1。同梱 yt-dlp は 2025.11.12、QuickJS 同梱 |
| Android 内 yt-dlp 更新チャンネル | **STABLE 固定** | アプリ内更新で最新 stable（確認時点で 2026.12.12）まで上げられることが実例で確認されている。nightly は使わない（プラグイン側で stable に丸める） |

- yt-dlp リリース: https://github.com/yt-dlp/yt-dlp/releases/tag/2026.11.23
  （2026.12.12 が最新であることはリリース一覧で確認。stable/nightly/master の
  3チャンネル制で、nightly は yt-dlp-nightly-builds 側）
- youtubedl-android: https://mvnrepository.com/artifact/io.github.junkfood02.youtubedl-android/library
  （0.18.1 が最新。次点 0.18.0 は 2025-09-28）
- Tauri sidecar 命名規則: https://tauri.app/develop/sidecar/

バージョンは「最新を自動で取る」ではなくピン留めする。理由は再現性と、
yt-dlp の更新で argv の挙動が変わったときに気付けるようにするため。
上げる手順は末尾の「更新手順」。

## Windows / Mac: sidecar 取得

取得スクリプトが公式リリースからダウンロードし、公式の `SHA2-256SUMS` と
SHA256 を照合してから配置する。不一致なら失敗して配置しない。

```bash
# Mac / Linux / GitHub Actions (ubuntu/macos)
scripts/fetch-ytdlp.sh                 # ホストの triple 分だけ
scripts/fetch-ytdlp.sh --all-desktop   # Win x64/ARM64 + Mac 両 arch
scripts/fetch-ytdlp.sh --target universal-apple-darwin
scripts/fetch-ytdlp.sh --verify-gpg    # SHA2-256SUMS の GPG 署名も検証
```

```powershell
# Windows
powershell -ExecutionPolicy Bypass -File scripts\fetch-ytdlp.ps1
powershell -ExecutionPolicy Bypass -File scripts\fetch-ytdlp.ps1 -AllDesktop
```

配置先は `src-tauri/binaries/`、ファイル名は Tauri の externalBin 規則どおり
`yt-dlp-<target-triple>[.exe]`（`.exe` は triple の後ろ）。
`tauri.windows.conf.json` / `tauri.macos.conf.json` の
`"externalBin": ["binaries/yt-dlp", "binaries/ffmpeg"]` はそのままでよい。

| triple | 公式アセット | 配置名 | 備考 |
|---|---|---|---|
| `x86_64-pc-windows-msvc` | `yt-dlp.exe` | `yt-dlp-x86_64-pc-windows-msvc.exe` | Win10+ x64、約22.6MB |
| `aarch64-pc-windows-msvc` | `yt-dlp_arm64.exe` | `yt-dlp-aarch64-pc-windows-msvc.exe` | Win11 ARM64、約21.8MB |
| `aarch64-apple-darwin` | `yt-dlp_macos` | `yt-dlp-aarch64-apple-darwin` | universal（10.15+）、約36.2MB |
| `x86_64-apple-darwin` | `yt-dlp_macos` | `yt-dlp-x86_64-apple-darwin` | 同じ universal 実体を両名で配置 |
| `x86_64-unknown-linux-gnu` | `yt-dlp_linux` | `yt-dlp-x86_64-unknown-linux-gnu` | 開発・検証用（配布対象外） |
| `aarch64-unknown-linux-gnu` | `yt-dlp_linux_aarch64` | `yt-dlp-aarch64-unknown-linux-gnu` | 同上 |

注意点:

- **Mac は universal 1本**。`tauri build --target universal-apple-darwin` は
  両 arch 分の sidecar ファイル存在を要求するので、スクリプトは同じ実体を
  両方の名前で置く（`--target universal-apple-darwin` で両方入る）。
- **`yt-dlp_macos.zip` は使わない**。あちらは自動更新なしの未パッケージ版。
  sidecar には単体実行ファイルの `yt-dlp_macos` を使う。
- 既に同じバージョン・同じハッシュのファイルがあれば再ダウンロードしない
  （CI キャッシュと相性がいい）。強制再取得は `--force` / `-Force`。
- バイナリ自体はリポジトリに入れない（`.gitignore` 対象想定）。
  ローカル開発でもビルド前にスクリプトを1回回す。
- Mac 配布時は sidecar も署名・公証の対象になる。Tauri のバンドラが
  アプリ本体と一緒に署名するので、取得したバイナリを手で書き換えないこと
  （書き換えると署名が壊れる）。自己署名運用の間は Gatekeeper 警告は
  アプリ本体側の話として従来どおり。

### デスクトップでの yt-dlp 更新方針

sidecar の自己更新（`yt-dlp -U`）は**使わない**。

- インストール先（Program Files / .app 内）は書き込み不可・署名対象のため、
  自己更新は失敗するか署名を壊す。
- 代わりに、アプリ更新のたびにピン留めバージョンを上げる。
  YouTube 側の変更で急に壊れた場合の逃げ道として、将来
  「アプリデータフォルダへ yt-dlp をダウンロードしてそちらを優先実行する」
  方式を足す余地はある（その場合も SHA2-256SUMS 照合を必須にする）。
  現時点では未実装で、まずはアプリ更新で追従する。

## Windows / Mac: ffmpeg sidecar 取得

Mac の WKWebView で鳴らない Opus 等を AAC へ変換するため、ffmpeg も
sidecar 同梱する（PATH 頼みにしない）。取得は
`scripts/fetch-ffmpeg.sh` / `scripts/fetch-ffmpeg.ps1` で、
バージョンと SHA256 をスクリプト内にピン留めして検証する。

| triple | 取得元 | 備考 |
|---|---|---|
| `x86_64-pc-windows-msvc` | yt-dlp/FFmpeg-Builds `autobuild-2026-12-27-19-04` の win64-gpl zip | GPL 静的ビルド。zip 内 `bin/ffmpeg.exe` のみ取り出す |
| `aarch64-pc-windows-msvc` | 同 winarm64-gpl zip | 同上 |
| `aarch64-apple-darwin` | Martin Riedl 静的ビルド 9.0.2 (arm64) | zip 内 `ffmpeg` のみ |
| `x86_64-apple-darwin` | Martin Riedl 静的ビルド 9.0.2 (amd64) | 同上 |
| `x86_64-unknown-linux-gnu` | yt-dlp/FFmpeg-Builds linux64-gpl tar.xz | 開発・検証用 |

- どちらも GPL 系。公開配布時はソース公開等の条件確認が必須。
- Windows 版 zip は約200MBあるが、同梱するのは `ffmpeg.exe` 1本だけ。
- Mac 版で `aac_at`（AudioToolbox）が使えるかは未確認。
  使えない場合は player-core が通常の `aac` エンコーダへ自動で落ちる。
- 上げるときはスクリプト内の URL と SHA256 をセットで更新し、
  変換（Opus→AAC、FLAC→ALAC）を実機確認してから配布する。

## Android: youtubedl-android

### 依存

`plugins/tauri-plugin-ytdlp/android/build.gradle.kts` に既に入っている形が正。

```kotlin
val youtubedlAndroid = "0.18.1"
implementation("io.github.junkfood02.youtubedl-android:library:$youtubedlAndroid")
implementation("io.github.junkfood02.youtubedl-android:ffmpeg:$youtubedlAndroid")
// aria2c は入れない（高速化より APK サイズと複雑さを優先。必要になったら追加）
```

- `library` = yt-dlp + Python 3.11 系 + QuickJS 同梱。`ffmpeg` = 変換・マージ用。
- ライセンスは GPL-3.0（ffmpeg 同梱物も GPL 系）。公開配布に広げる前に
  ソース公開等の条件確認が必須（android-ytdlp.md にも記載）。
- APK は Python + ffmpeg 分で数十MB増える。配布は arm64-v8a のみに絞るのが
  現実的（プラグイン側は arm64-v8a / armeabi-v7a / x86_64 を許可しているが、
  アプリ側 `abiFilters` で最終的に絞る。Flip 2 は arm64）。

### 初期化

プラグイン `YtDlpPlugin.load()` で IO スレッド実行済みの形が正。

```kotlin
YoutubeDL.getInstance().init(context)   // 同梱 Python の展開を含む
FFmpeg.getInstance().init(context)
```

- 初回は展開に数秒かかる。コマンド側は latch で完了を待つ（実装済み）。
- アプリ側 `app/build.gradle.kts` に `packaging { jniLibs { useLegacyPackaging = true } }` が必須
  （Manifest の `extractNativeLibs="true"` 相当。AGP 9 は Manifest 明示をエラーにする）
  （ネイティブライブラリを実行可能な形で展開するため）。
  `tauri android init` 後の手当てとして android-ytdlp.md に記載済み。

### 実行

```kotlin
val request = YoutubeDLRequest(url)
request.addOption("-f", "bestaudio[ext=m4a]/bestaudio")
request.addOption("--no-playlist")
request.addOption("-o", outputTemplate)   // アプリ専用領域の絶対パス
val response = YoutubeDL.getInstance().execute(request, processId) { progress, eta, line ->
    // 進捗コールバック
}
// response.out / response.err / response.exitCode
// キャンセル: YoutubeDL.getInstance().destroyProcessById(processId)
```

制約（プラグイン実装で吸収済み／呼び出し側で守ること）:

- オプションは Map 保持のため**同じフラグの繰り返しは最後の1つだけ残る**。
  `--extractor-args` 等は1つの値にまとめる。
- 終了コード非0で例外が投げられることがある。プラグインは reject せず
  `exitCode=-1` の応答として返す。
- curl_cffi（Chrome 指紋の impersonate）は Android では使えない。
  デスクトップで `--impersonate` を使う argv を Android にそのまま流さない。
- JS チャレンジ解決は同梱 QuickJS が自動で使われる（ライブラリが
  `--js-runtimes quickjs:...` を付ける）。JIT が無いため YouTube の
  初回解析が十数秒かかる場合がある。検索・取得の UI 側で
  「取得中」表示を切らさないこと。
- ダウンロード先はアプリ専用領域（`app_data_dir` 配下）。Scoped Storage の
  権限リクエストは不要で、共有ストレージへは書かない。

### 更新

同梱 yt-dlp 本体だけはアプリ更新なしで差し替えられる。

```kotlin
YoutubeDL.getInstance().updateYoutubeDL(context, YoutubeDL.UpdateChannel.STABLE)
// チャンネルは stable 固定（nightly は使わない）
```

運用方針:

1. **初回起動時（初期化完了後）に STABLE へ1回更新する。**
   同梱版は 2025.11.12 と古めなので、最初の検索・取得の前に
   最新 stable に上げておくのが安全。失敗しても同梱版で続行できるよう、
   更新失敗は致命的にしない。
2. 設定画面の「yt-dlpを更新」ボタンから手動更新もできるようにする
   （プラグインの `update` コマンド実装済み。既定 STABLE）。
3. チャンネルは STABLE 固定。NIGHTLY は使わない
   （検証なしの実行コード差し替えを避けるため）。
4. Python / ffmpeg / QuickJS 自体はライブラリ更新（= アプリ更新）でしか
   上がらない。youtubedl-android の新版が出たら依存バージョンを上げて
   実機確認する。

## 更新手順（ピン留めを上げるとき）

### yt-dlp（デスクトップ）

1. https://github.com/yt-dlp/yt-dlp/releases で最新 stable を確認する。
2. `scripts/fetch-ytdlp.sh` の `DEFAULT_VERSION` と
   `scripts/fetch-ytdlp.ps1` の既定値、本文書の採用バージョン表を同じ値に更新する。
3. `scripts/fetch-ytdlp.sh --all-desktop --force` で取得し直し、
   SHA256 照合が通ることを確認する。
4. 検索・曲取得・字幕取得を実機（Win/Mac）で確認してから配布する。
   yt-dlp は argv の既定挙動が変わることがあるので、ここを省略しない。

### youtubedl-android

1. https://mvnrepository.com/artifact/io.github.junkfood02.youtubedl-android/library
   で最新版を確認する。
2. `plugins/tauri-plugin-ytdlp/android/build.gradle.kts` の
   `youtubedlAndroid` と本文書の表を更新する。
3. Android 実機で初期化・検索・取得・更新（STABLE）が通ることを確認する。
   特に同梱 Python / QuickJS のバージョンが上がった場合は初回展開と
   解析速度を見る。

## 検証済み事項

- `fetch-ytdlp.sh` は Linux triple で実取得し、SHA2-256SUMS 照合・
  配置・`--version` 実行（2026.12.12）・2回目の skip まで確認済み
  （2026-12-30、検証用に /tmp へ配置して削除）。
- `fetch-ytdlp.ps1` は ASCII + CRLF で作成。Windows 実機での実行は未確認。
- Android 実機での初期化・取得・更新は未確認（android-ytdlp.md の
  チェックリスト参照）。
