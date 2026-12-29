# API互換チェック表（Python版 → Rust版）

フロント `frontend/index.html` とRust側は以下を全部満たすこと。
共通: 成功は `{"ok":true, ...}`、失敗は HTTP 400（送信元違反のみ403）で
`{"ok":false,"error":"日本語メッセージ"}`。フロントの `api()` は `ok` が偽なら
`error` を例外として投げる。全メソッドで Host が
`127.0.0.1`/`localhost`/`[::1]` 以外なら403（`/` のフロント配信も含む）、
Origin がある場合はローカルOrigin以外403。さらに `/` 以外は起動時
ランダムトークン必須で、サーバーがHTML配信時に meta へ埋め込み、
フロントは `X-Music-Player-Token` ヘッダで送る（メディア取得と
sendBeacon だけクエリ `token=` 併用）。

## エンドポイント（全16）

- [ ] `GET /` — index.html を `text/html; charset=utf-8` で返す（Host検証＋トークン埋め込み＋CSP＋no-store）
- [ ] `POST /api/resolve` — req `{query:str, playlist:bool}`。
      resp `{ok, tracks:[Track], name:str}`（単曲時 name=""、プレイリスト時は
      プレイリスト名・最大200曲・未ダウンロードTrack可）。
      `playlist:true` または query に `list=` を含み `watch?v=` を含まない場合は
      プレイリスト扱い。空queryは400「曲名かURLを入力してね」
- [ ] `POST /api/prepare` — req `{track:Track}`。resp `{ok, track:Track}`。
      track.file が実在すればそのまま返す。無ければ track.url（無ければ title）で
      再取得してダウンロード済みTrackを返す。フロントは結果を元Trackに
      マージし uid を保持する
- [ ] `GET /api/search?q=` — resp `{ok, tracks:[Track]}` 最大12件、未ダウンロード可。
      空qは `{ok,tracks:[]}`（エラーにしない）
- [ ] `GET /api/suggest?q=` — resp `{ok, items:[{title,url}]}` 最大6件。
      空q・http始まり・失敗時は全部 `{ok,items:[]}`（エラーにしない）
- [ ] `POST /api/lyrics` — req `{track:Track, source:str}`。
      source は `auto` / `lrclib` / `musixmatch` / `netease` / `kugou` / `qq` /
      `kuwo` / `genius` / `vocadb` / `utanet` / `jlyric` / `petitlyrics` /
      `lyricsovh` / `azlyrics` / `vagalume` / `letras` / `description` /
      `captions:<字幕ID>`。resp `{ok, lyrics:{status:"ok"|"notfound",
      lines:[{time:float秒,text:str}], plain:str, provider:str,
      captions:[{id:str,name:str}]}}`。見つからなくても200で status=notfound。
      指定ソース失敗時は全ソースへフォールバック
- [ ] `POST /api/sponsorblock` — req `{video_id:str}`。
      resp `{ok, segments:[{start:float,end:float,category:str}]}`。
      video_id が11文字形式でない・取得失敗時は `segments:[]`（エラーにしない）
- [ ] `POST /api/upload` — multipart/form-data、フィールド名 `files`（複数可）。
      拡張子 .mp3/.m4a/.aac/.wav/.flac/.ogg/.opus/.webm/.mp4/.aiff/.aif のみ、
      1ファイル1GBまで。libraryへ保存（鳴らない形式は変換）。
      resp `{ok, tracks:[Track]}`。対象ファイル無しは400
- [ ] `GET /media/{area}/{name}` — area は `cache` か `library` のみ（他は404）。
      **Rangeリクエスト対応必須**（シーク・206 Partial Content）。
      `Cache-Control: no-cache`。name は basename 化してパストラバーサル防止
- [ ] `GET /api/state` — resp `{ok, state:object|null}`。未保存・破損時は null
      （破損ファイルは .broken へ退避）
- [ ] `POST /api/state` — req `{state:object}`。resp `{ok}`。
      アトミック書き込み（tmp→rename）。sendBeacon でも来る（Content-Typeは
      application/json の Blob）。state が object でなければ400
- [ ] `GET /api/cache` — resp `{ok, cache_bytes:int, cache_count:int,
      library_bytes:int}`（cache_count は index.json を除くファイル数）
- [ ] `POST /api/cache/clear` — req `{}`。resp `{ok, removed:int}`。
      キャッシュ実ファイルと索引を消す。library は消さない
- [ ] `GET /api/version` — resp `{ok, python:str, yt_dlp:str, platform:str}`。
      フロントは `Python {python} ・ yt-dlp {yt_dlp}` と表示するので、
      Rust版でもフィールド名は維持するか、フロント表示を同時に変えること
- [ ] `POST /api/update-ytdlp` — req `{}`。resp `{ok, message:str}`。
      フロントは message をトースト表示し version を再取得する
- [ ] `POST /api/open-folder` — req `{name:"cache"|"library"|"data"|"app"}`。
      resp `{ok}`。不明な name は400。Androidでは未対応でも400で返せば
      フロントはトーストで済む

## Trackオブジェクト（全フィールド）

サーバーが返すTrackは以下を全部含むこと（欠けるとフロントが壊れる箇所あり）。

| フィールド | 型 | 備考 |
|---|---|---|
| id | str | video_id、ローカルは `local-<file>`、無ければsha1先頭16 |
| title | str | |
| duration | number | 秒。不明は0 |
| artist | str | 不明は"" |
| track | str | 曲名メタデータ。不明は""（歌詞検索に使う） |
| video_id | str | ローカル/不明は"" |
| thumbnail | str | URL。不明は"" |
| chapters | array | `[{start_time:number, title:str}]`。無ければ[] |
| abr | number | kbps。ダウンロード済みのみ、他は省略可（フロントは表示時のみ参照） |
| acodec | str | 同上 |
| source | str | `"youtube"` / `"local"` / `"file"` |
| file | str | キャッシュ/ライブラリ内のファイル名。未ダウンロードは"" |
| area | str | `"cache"` / `"library"` |
| url | str | 元URL（prepare再取得キー）。ローカルは"" |

フロント側で付くもの（サーバーは返さなくてよい）: `uid`（キュー内一意ID。
prepare結果マージ時にフロントが保持）。状態保存（state）の中のTrackは
uid付きでそのまま往復するので、stateは中身を解釈せず保存・返却すること。

## stateオブジェクト（フロント所有、サーバーは不透明に保存）

`{version:1, queue:[Track], currentIndex, favorites:[Track],
historyList:[Track], playlists:[{name,tracks:[Track]}...], playCounts:{key:int},
totalSeconds, repeatMode, shuffleOn, speed, eqMode, eqBands:[10],
volume, fadeSec, lyricsSource, lyricsOffset, pos,
settings:{normalize,sponsor,silence,visualizer,autoplayRelated,pan,
preservePitch,theme,accent,compact,blurBg,notify,lyricsSize,lyricsCenter,
restore,onTop}}`

## WebViewブリッジ（HTTP外）

- [ ] `window.pywebview.api.set_on_top(bool)` 相当（最前面）
- [ ] `window.pywebview.api.set_size(w,h)` 相当（窓サイズ）
  無ければフロントは「アプリ窓版だけだよ」と出すので、無くても壊れない

## 見落としやすい点

- search/suggest/sponsorblock/lyrics は「失敗しても200＋空」が仕様。
  エラーにすると検索候補や歌詞欄がうるさくなる
- prepare は「file実在チェック→無ければ再取得」の二段。キャッシュ削除後は
  フロントが file="" にするので再取得経路が必須
- resolve のプレイリスト判定は playlist フラグだけでなくURL文字列でも行う
- /media の Range と、area検証・basename化
- state POST は sendBeacon 経由でも来る（レスポンスは読まれない）
- version の `python` フィールド名
- upload は multipart の `files` 名固定・1GB上限・変換後ファイル名が変わる
