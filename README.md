# Music Player（Rust版）

Windows / Mac / Android 共通で動く音楽プレイヤー。
Python版「Disco-Apple」独立プレイヤーの書き直しで、UI（HTML/CSS/JS）は
そのまま引き継ぎ、バックエンドを Rust + Tauri 2 に置き換えたもの。

## 構成

```
frontend/index.html          UI 本体（単一ファイル、Apple Music × Spotify 風）
src-tauri/                   Tauri 2 シェル。アプリ内 axum サーバーを
                             127.0.0.1 で起動し、WebView で UI を開く
crates/player-core/          API ルーター（検索・取得・キャッシュ・配信・状態保存）
crates/player-lyrics/        歌詞取得（17ソース並行、同期歌詞優先）
plugins/tauri-plugin-ytdlp/  Android 用 yt-dlp プラグイン（Kotlin）
assets/                      アプリアイコンの原本（SVG + PNG + 生成スクリプト）
scripts/                     yt-dlp / ffmpeg 取得、Python版からの移行ツール
docs/                        API契約、yt-dlp同梱、Android、移行、性能設計
.github/workflows/build.yml  Windows / Mac / Android の並行ビルド
```

- 曲取得は全プラットフォーム **yt-dlp** が主経路。
  Windows / Mac は同梱 sidecar（yt-dlp と ffmpeg の両方）、
  Android は youtubedl-android
  （Python + yt-dlp + ffmpeg を APK に同梱するライブラリ）。
  ffmpeg は Mac の WKWebView で鳴らない Opus 等を AAC へ変換するために使う。
- ローカルサーバーは `127.0.0.1` のみで待ち受け、全メソッドで Host
  チェック、Origin チェックに加え、起動時ランダムトークン
  （HTML埋め込み→APIヘッダ照合）で Origin無しの他プロセスからの
  操作も弾く。音声配信は Range 対応。
  UI には CSP（Content-Security-Policy）を付け、Tauri の
  capability は最小限（フロントは Tauri API を使わない）。
- データは OS 標準のアプリデータフォルダ配下
  （`app.seasea.musicplayer`）に `data/` `library/` `.cache/` を作る。

## 機能

YouTube URL / 検索 / プレイリスト追加、ローカルファイル取り込み、
キュー（並び替え・シャッフル・リピート）、10バンドEQとプリセット、
速度・ピッチ・ナイトコア、歌詞17ソース＋字幕＋概要欄（同期表示）、
SponsorBlock、A-Bリピート、スリープタイマー、クロスフェード、
お気に入り・履歴・よく聴く曲・プレイリスト、テーマ／アクセント設定、
状態の自動保存と復元。

## ビルド

前提: Rust 1.101.0（Actions と同じピン留め）、
Tauri CLI 2.13.1（`cargo install tauri-cli --version "=2.13.1" --locked`）。
依存は `src-tauri/Cargo.lock` で固定し、`--locked` でビルドする。

### Windows / Mac

yt-dlp と ffmpeg の sidecar を先に取得する
（どちらもバージョンをピン留めし、SHA256 検証付き）。

```bash
# Mac / Linux
./scripts/fetch-ytdlp.sh
./scripts/fetch-ffmpeg.sh
# Windows (PowerShell)
.\scripts\fetch-ytdlp.ps1
.\scripts\fetch-ffmpeg.ps1
```

```bash
cd src-tauri
cargo tauri build --locked
```

- ffmpeg の取得元: Windows は yt-dlp 公式の FFmpeg-Builds
  （GPL ビルド）、Mac は Martin Riedl の静的ビルド（9.0.2）。
  どちらも GPL 系のため、公開配布時はライセンス条件の確認が要る
  （下の「既知の制約」参照）。
- Mac: GitHub Actions のビルドでは .app と同梱 sidecar
  （yt-dlp / ffmpeg）に ad-hoc 署名（`codesign --force --deep --sign -`）
  を入れて署名検証してから DMG 化する。これで未署名＋検疫マーク時の
  「"Music Player" は壊れているため開けません」は出なくなる。
  ただし Developer ID 署名＋公証ではないため、ダウンロード直後は
  Gatekeeper の「開発元を確認できないため開けません」警告は出る。
  自分用は、アプリを右クリック→「開く」で一度許可するか、
  検疫マーク除去（`xattr -dr com.apple.quarantine <app>`）で回避する。
  警告自体を消すには Apple Developer Program
  （年99ドル）の Developer ID 署名＋公証が必要。
- Windows: 署名していないビルドは SmartScreen 警告が出る
  （「WindowsによってPCが保護されました」）。「詳細情報」→「実行」で
  起動できる。WebView2 が必要（Windows 11 は標準搭載）。

### Android

前提: JDK 17、Android SDK / NDK、Rust の `aarch64-linux-android` ターゲット。

```bash
cd src-tauri
cargo tauri android init   # 初回のみ。gen/android が生成される
cargo tauri android build --apk --target aarch64
```

`gen/android` 生成後に必要な手当て（Manifest の
legacy packaging（`useLegacyPackaging`）、127.0.0.1 / localhost のみ平文 HTTP を許可する
networkSecurityConfig、arm64-v8a の abiFilters、adaptive アイコン）は
`.github/workflows/build.yml` の android ジョブが自動で行う。
手元ビルドでも同じ手当てが要る。詳細は `docs/android-ytdlp.md`。
なお `usesCleartextTraffic` は属性が重複すると AAPT エラーになるため
追加せず、平文許可は networkSecurityConfig 側だけで行う。

### GitHub Actions

push / 手動実行で、Linux の cargo check、Windows x64、
Mac（Apple Silicon / Intel）、Android arm64 APK を
並行ビルドして Artifact に上げる。Artifact 名は次のとおり。

- `music-player-windows-x64`（NSIS インストーラー + MSI）
- `music-player-mac-arm64`（Apple Silicon 向け DMG + .app.zip）
- `music-player-mac-x64`（Intel 向け DMG + .app.zip）
- `music-player-android-arm64`（デバッグ署名 APK）
Actions 本体・Rust・Tauri CLI・yt-dlp・ffmpeg はすべて
バージョン（と SHA256）をピン留めしてある。

**Android の APK はデバッグ署名で、動作確認用。**
デバッグ鍵は誰でも作れるため配布物の真正性保証にはならない。
配布する場合はリリース署名（鍵は GitHub Secrets 管理）へ切り替えること。

### release プロファイル

`src-tauri/Cargo.toml` で opt-level 3 / LTO fat / codegen-units 1 /
strip を有効化。panic は unwind のまま（Android では Rust が cdylib
として JNI から呼ばれるため、abort だと回復可能なエラーでも
プロセスごと落ちる。安定優先の判断）。

## Python版からの移行

キュー・お気に入り・プレイリスト・履歴・設定・ローカルファイル・
キャッシュを引き継げる。`data/state.json` の形式は共通。
**移行は Rust版の初回起動前に行うこと**（初回起動で空の状態ファイルが
作られると、既存ファイルとしてスキップされる）。

```bash
python3 scripts/migrate_from_python.py --dry-run  # まず確認
python3 scripts/migrate_from_python.py            # 実行
```

既存ファイルは上書きせず、元データも消さない。詳細は `docs/migration.md`。

## 既知の制約

- **ライセンス**: youtubedl-android と同梱 ffmpeg（Android / Windows /
  Mac すべて）は GPL-3.0 系。公開配布する場合は GPL-3.0 の条件
  （ソース公開等）を満たす必要がある。自分用・友達配布の範囲を超える
  前に要確認（`docs/android-ytdlp.md` / `docs/ytdlp-packaging.md`）。
- **Android の yt-dlp 実行口**: プラグイン（Kotlin）と player-core の
  実行抽象化は配線済みだが、実機での検索・取得・更新・キャンセルは
  未確認。チェックリストは `docs/android-ytdlp.md` 参照。
- **APK サイズ**: Python + yt-dlp + ffmpeg 同梱で数十 MB 増える。
  arm64-v8a のみに絞って抑えている。
- **バックグラウンド再生**: WebView の `<audio>` は画面オフ・
  アプリ切替で止まる可能性がある（Android）。
- **Whisper 文字起こし**: Python版の最終手段だった歌詞文字起こしは
  Rust版には未移植。歌詞は17ソース＋字幕＋概要欄まで。
- **yt-dlp の更新**: チャンネルは **stable 固定**（nightly は使わない）。
  デスクトップは sidecar 自己更新（`-U`）を使わず、アプリ更新時に
  ピン留めバージョンを上げ、取得時に SHA256 を検証する運用
  （`docs/ytdlp-packaging.md`）。同梱 sidecar を自己更新すると
  Mac の署名が壊れる／書き込み不可の場所で失敗するため。
  Android は youtubedl-android の更新機能で stable へ上げるが、
  アプリ側での署名・ハッシュ検証は無い（ライブラリ任せ）ため、
  更新は手動ボタンから明示的に行う前提。検証付き更新に寄せる場合は
  公式 `SHA2-256SUMS` との照合を入れてから有効化すること。
- 歌詞ソースは外部サイト依存のため、回線や IP によって
  一部がブロックされることがある（並行取得＋フォールバックで吸収）。
