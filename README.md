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

### 再生・取得

- **ストリーム即再生＋裏ダウンロード**: 曲を選ぶとダウンロード完了を
  待たずにストリーム再生を始め、裏でキャッシュへダウンロードする。
  ダウンロードが終わったら再生位置を保ったままキャッシュ再生へ
  切り替える。ストリームが失敗したらダウンロード完了を待って
  キャッシュ再生へフォールバックする。
- YouTube URL / 検索 / プレイリスト追加、ローカルファイル取り込み。
- **Spotify URL 取り込み**: 検索欄に `open.spotify.com` の URL
  （曲／アルバム／プレイリスト）を貼ると、公開埋め込みページから
  曲一覧（最大50曲）を読み取り、各曲を YouTube で検索して
  キューに追加する。Spotify 公式 API は使っていない
  （下の「認証が必要で未対応」参照）。
- キュー（並び替え・シャッフル・リピート・重複削除・名前順ソート）、
  次の曲の先読み、終わったら関連曲、ラジオ、共有リンク、
  ダウンロード保存（ピン留め）。
- **Apple Music 式クロスフェード**: なし／自動／2・4・6・8・12秒。
  自動は曲の長さで 2〜6 秒に切り替わる。フェードは等パワー
  （sin/cos）カーブで、曲間でも音量が凹まない。
- A-Bリピート、スリープタイマー、SponsorBlock、長い無音スキップ、
  音量正規化、速度・ピッチ・ナイトコア。

### 検索

- **検索フィルタ**: すべて／曲／アーティスト／アルバム／
  プレイリストのチップで絞り込める。
- **アーティスト検索**: 再生中・リスト中のアーティスト名を
  クリックすると、そのアーティストで検索できる。
- 検索候補（入力中の文字を送信する。設定でオフ可）と検索履歴。

### 歌詞・字幕

- 歌詞17ソース並行取得＋字幕＋概要欄、同期歌詞優先。
  ソースは手動でも切り替えられる。
- **歌詞タイミングの rAF 同期**: `requestAnimationFrame` で
  再生位置に追従して現在行をハイライト・スクロールする。
  ±0.5秒のタイミング調整付き。
- **字幕トラック選択**: 字幕ソース選択時に、動画の字幕トラック
  （言語）一覧から使うトラックを選べる。
- **歌詞翻訳**: 歌詞の下に翻訳を併記できる
  （日本語／English／한국어／简体中文／繁體中文）。
  翻訳は Google 翻訳の非公式エンドポイント経由で、
  失敗時は原文のみ表示する。

### 音質・出力

- 10バンドEQとプリセット、左右バランス。
- **出力デバイス最適化**: 出力先に合わせて EQ 補正を掛ける
  プリセット（そのまま／EarPods／FS-BTHD01／AirPods／
  カナル型イヤホン／ヘッドホン／スピーカー／車載／テレビ／
  スマホ本体／ノートPC内蔵）。EarPods は低域補強＋高域の刺さり
  抑制、FS-BTHD01 は低音の締め＋高音の籠もり補正、といった
  機種特性に合わせた補正を入れてある。
- **空間オーディオ風処理**: 生成インパルス応答の残響＋
  左右クロスフィード遅延でステレオ音源に立体感を付ける
  （強さ調整付き）。**真の Dolby Atmos デコードではなく**、
  Atmos 音源の再生やヘッドトラッキングには対応していない。

### ライブラリ

- お気に入り・履歴（最近聴いた曲）・よく聴く曲・
  スマートプレイリスト・プレイリスト。
- **プレイリスト自動アイコン**: プレイリスト名のキーワードから
  アイコンを自動で選ぶ（手動変更・自動に戻すも可）。
  スマートプレイリストは収録曲のサムネイル4枚コラージュ表示。
- **履歴から外す**: 「最近聴いた曲」の各曲を履歴から個別に
  外せる（再生履歴の保存自体も設定でオフ可）。
- テーマ／アクセント設定、プライバシー設定
  （検索候補・履歴保存・歌詞自動取得・先読みのオン／オフ）、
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
- **認証が必要で未対応のもの**（正直に明記）:
  - **Spotify 公式 API**: OAuth 認証（アプリ登録＋ユーザー認可）が
    必要なため未対応。Spotify URL 取り込みは公式 API ではなく
    公開埋め込みページの読み取りで、非公開プレイリストや
    ライブラリ連携はできない。仕様変更で壊れる可能性もある。
  - **Apple Music の歌詞・カタログ**: MusicKit の開発者トークン
    （Apple Developer Program 加入）とユーザー認証が必要なため
    未対応。Apple Music 式クロスフェードや空間オーディオ風処理は
    挙動の再現・近似であって、Apple Music 本体の音源・歌詞・
    Dolby Atmos 音源は再生できない。
  - **YouTube のログイン必須コンテンツ**: 年齢制限・メンバー限定・
    非公開動画など、ログインが要るものは取得できない
    （アカウント連携は入れていない）。
  - 歌詞翻訳の Google 翻訳も公式 API ではなく非公式
    エンドポイント経由のため、レート制限や仕様変更で
    使えなくなることがある。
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
