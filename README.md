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
scripts/                     yt-dlp 取得、Python版からの移行ツール
docs/                        API契約、yt-dlp同梱、Android、移行、性能設計
.github/workflows/build.yml  Windows / Mac / Android の並行ビルド
```

- 曲取得は全プラットフォーム **yt-dlp** が主経路。
  Windows / Mac は同梱 sidecar、Android は youtubedl-android
  （Python + yt-dlp + ffmpeg を APK に同梱するライブラリ）。
- ローカルサーバーは `127.0.0.1` のみで待ち受け、POST には Origin
  チェックがある。音声配信は Range 対応。
- データは OS 標準のアプリデータフォルダ配下
  （`app.seasea.musicplayer`）に `data/` `library/` `.cache/` を作る。
  環境変数 `MUSIC_PLAYER_DIR` で場所を変えられる。

## 機能

YouTube URL / 検索 / プレイリスト追加、ローカルファイル取り込み、
キュー（並び替え・シャッフル・リピート）、10バンドEQとプリセット、
速度・ピッチ・ナイトコア、歌詞17ソース＋字幕＋概要欄（同期表示）、
SponsorBlock、A-Bリピート、スリープタイマー、クロスフェード、
お気に入り・履歴・よく聴く曲・プレイリスト、テーマ／アクセント設定、
状態の自動保存と復元。

## ビルド

前提: Rust stable、Tauri CLI 2（`cargo install tauri-cli --version "^2" --locked`）。

### Windows / Mac

yt-dlp sidecar を先に取得する（SHA256 検証付き）。

```bash
# Mac / Linux
./scripts/fetch-ytdlp.sh
# Windows (PowerShell)
.\scripts\fetch-ytdlp.ps1
```

```bash
cd src-tauri
cargo tauri build
```

- Mac: Developer ID 署名＋公証をしていないビルドは Gatekeeper 警告が出る。
  自分用は検疫マーク除去（`xattr -dr com.apple.quarantine <app>`）で回避。
- Windows: WebView2 が必要（Windows 11 は標準搭載）。

### Android

前提: JDK 17、Android SDK / NDK、Rust の `aarch64-linux-android` ターゲット。

```bash
cd src-tauri
cargo tauri android init   # 初回のみ。gen/android が生成される
cargo tauri android build --apk --target aarch64
```

`gen/android` 生成後に必要な手当て（Manifest の
`extractNativeLibs` / `usesCleartextTraffic`、arm64-v8a の abiFilters）は
`.github/workflows/build.yml` の android ジョブが自動で行う。
手元ビルドでも同じ手当てが要る。詳細は `docs/android-ytdlp.md`。

### GitHub Actions

push / 手動実行で、Linux の cargo check、Windows x64、
Mac（Apple Silicon / Intel）、Android arm64 APK（デバッグ署名）を
並行ビルドして Artifact に上げる。

### release プロファイル

`src-tauri/Cargo.toml` で opt-level 3 / LTO fat / codegen-units 1 /
strip を有効化。panic は unwind のまま（Android では Rust が cdylib
として JNI から呼ばれるため、abort だと回復可能なエラーでも
プロセスごと落ちる。安定優先の判断）。

## Python版からの移行

キュー・お気に入り・プレイリスト・履歴・設定・ローカルファイル・
キャッシュを引き継げる。`data/state.json` の形式は共通。

```bash
python3 scripts/migrate_from_python.py --dry-run  # まず確認
python3 scripts/migrate_from_python.py            # 実行
```

既存ファイルは上書きせず、元データも消さない。詳細は `docs/migration.md`。

## 既知の制約

- **ライセンス**: Android 版が使う youtubedl-android と同梱 ffmpeg は
  GPL-3.0 系。Android 版を公開配布する場合は GPL-3.0 の条件
  （ソース公開等）を満たす必要がある。自分用・友達配布の範囲を超える
  前に要確認（`docs/android-ytdlp.md` / `docs/ytdlp-packaging.md`）。
- **Android の yt-dlp 実行口**: プラグイン側（Kotlin）は用意済みだが、
  player-core 側の実行抽象化が未了のため、現時点では Android で
  曲取得が完結しない。必要な変更は `docs/android-ytdlp.md` 参照。
- **APK サイズ**: Python + yt-dlp + ffmpeg 同梱で数十 MB 増える。
  arm64-v8a のみに絞って抑えている。
- **バックグラウンド再生**: WebView の `<audio>` は画面オフ・
  アプリ切替で止まる可能性がある（Android）。
- **Whisper 文字起こし**: Python版の最終手段だった歌詞文字起こしは
  Rust版には未移植。歌詞は17ソース＋字幕＋概要欄まで。
- **yt-dlp の更新**: デスクトップは sidecar 自己更新を使わず、
  アプリ更新時にピン留めバージョンを上げる運用
  （`docs/ytdlp-packaging.md`）。Android は初回起動時に
  STABLE チャンネルへ1回更新する。
- 歌詞ソースは外部サイト依存のため、回線や IP によって
  一部がブロックされることがある（並行取得＋フォールバックで吸収）。
