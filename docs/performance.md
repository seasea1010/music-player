# 先読み・体感速度設計（Music Player Rust版）

現行 `frontend/index.html` と `docs/api-contract.md`（APIは無変更前提）に沿った、
実装手順レベルの設計。新しいエンドポイントは増やさず、既存の
`/api/prepare` `/api/suggest` `/api/search` `/api/lyrics` `/media/...` の
呼び方・タイミング・キャッシュだけで体感を上げる。

## 0. 現状の棚卸し（2026-12-30 時点の frontend）

| 項目 | 現状 | 問題 |
|---|---|---|
| 次曲プリフェッチ | `preloadNext()` は次曲に `file` がある時だけ `<audio id="preloadAudio">` に src を入れる | 未ダウンロードの次曲（検索・プレイリスト追加直後が大半）は曲切替時に `/api/prepare` のダウンロード待ちが丸ごと発生する |
| prepare の二重呼び | `prepareTrack()` は `file` があっても必ず `/api/prepare` を1回（失敗したらもう1回）叩く | キャッシュ済みでも毎回往復。契約上 prepare は「file 実在ならそのまま返す」ので結果は同じ |
| 検索候補 | `suggest()` は 350ms デバウンスのみ | キャッシュ無し・AbortController 無し・古い応答が新しい入力を上書きし得る（stale 応答ガード無し）。同じ文字列を打ち直すたび再取得 |
| 検索・関連曲 | `searchAll()` / `loadRelated()` は毎回 `/api/search` | 同じクエリの再検索、同じアーティストの関連曲で毎回 yt-dlp 検索が走る。`loadRelated` は曲が変わるたび無条件実行 |
| サムネイル | `renderTrackList()` は `<img src>` を即時読み込み、`width/height` 無し | リスト描画のたび全件取得（ブラウザキャッシュ任せ）、レイアウトシフト、画面外画像も取得 |
| 歌詞 | `loadLyrics()` は再生開始後に現在曲だけ取得 | 取得に数秒〜十数秒かかる間「取得中…」。次曲の歌詞は曲が変わってから取得開始 |
| 起動 | `init()` が `await loadState()` の後に初めて `renderAll()` | `/api/state` の応答まで真っ白／空の画面。テーマ適用も後なので一瞬デフォルト色が見える |
| キュー描画 | `renderQueue()` は毎回 innerHTML 全再構築＋リスナー再登録 | 200曲キューで再生開始・削除のたび全再描画。体感は軽いが Android WebView では効く |

## 1. 目標値（体感の合格ライン）

- 起動: 窓が開いてから **100ms 以内に骨格（スケルトン＋前回テーマ）**、前回キュー表示は state 取得後すぐ（localStorage 先行表示で実質即時）。
- 曲切替: プリフェッチ済みなら **クリック／曲終了から音が出るまで 300ms 以内**（ダウンロード待ちゼロ）。
- 検索候補: 入力停止から **150ms 以内に表示**（キャッシュ命中時は即時、未命中はサーバー応答次第だが古い候補を残してちらつかせない）。
- 歌詞: プリフェッチ済みの次曲では **曲切替と同時に表示**。未取得でも現在曲の再生開始と並行に取得が走っていること。
- 無駄な通信: 同じクエリ・同じ曲に対する `/api/search` `/api/suggest` `/api/lyrics` `/api/prepare` の重複実行をフロント側で潰す（in-flight 共有＋短期キャッシュ）。

## 2. 共通基盤（先にこれを入れる）

### 2.1 in-flight 共有と短期キャッシュ

```js
// key -> {at, promise|value}
const inflight = new Map();
function dedupe(key, fn){
  if(inflight.has(key)) return inflight.get(key);
  const p = Promise.resolve().then(fn).finally(()=>inflight.delete(key));
  inflight.set(key, p);
  return p;
}
class TtlCache {
  constructor(max=100){ this.map=new Map(); this.max=max; }
  get(k){ const e=this.map.get(k);
    if(!e || Date.now()-e.at>e.ttl){ this.map.delete(k); return null; }
    this.map.delete(k); this.map.set(k,e); return e.value; } // LRU
  set(k,v,ttl=5*60*1000){ this.map.delete(k);
    this.map.set(k,{at:Date.now(),value:v,ttl});
    while(this.map.size>this.max) this.map.delete(this.map.keys().next().value); }
}
```

- キャッシュはメモリのみ（localStorage に入れない。state の肥大化と陳腐化を避ける）。
- キーは正規化する: クエリは `trim().toLowerCase()`、曲は `trackKey(t)`（video_id 優先）。

### 2.2 優先度と同時実行数の制御

プリフェッチ系は「今の再生・今の操作」を絶対に邪魔しない。

- 同時実行: prepare（ダウンロード）は **最大2本**（現在曲＋次曲）。歌詞は最大2本。suggest/search は各1本（古いものは Abort）。
- `navigator.connection?.saveData` が真、または `effectiveType` が `2g/slow-2g` の時はプリフェッチを止める（Android のモバイル回線対策）。
- タブ／窓が非表示（`document.hidden`）でも再生中の次曲プリフェッチは続ける（バックグラウンド再生のため）。ただし検索候補・サムネイル先読みは止める。

### 2.3 prepare の無駄往復を消す

`prepareTrack()` を以下に変える。契約上、file 実在時の prepare は恒等変換なので、
フロントで file がある曲はそのまま使ってよい。キャッシュ削除後は
フロントが `file=""` にする既存仕様があるため、再取得経路は保たれる。

```js
const prepareInflight = new Map(); // trackKey -> Promise<Track>
function prepareTrack(t){
  if(t.file) return Promise.resolve(t);
  const k = trackKey(t);
  if(!prepareInflight.has(k)){
    prepareInflight.set(k,
      api('/api/prepare',{track:t})
        .then(d=>Object.assign({},t,d.track,{uid:t.uid}))
        .finally(()=>prepareInflight.delete(k)));
  }
  return prepareInflight.get(k);
}
```

注意: サーバー側キャッシュだけ消えてフロントの `file` が残っているケース
（cache/clear はフロントが file を空にする前提。外部要因で消えた場合は
`/media` が 404 になる）への保険として、audio の `error` イベントで
404 相当を検知したら `file=""` にして1回だけ prepare し直す経路を残す。

## 3. 次曲プリフェッチ

### 3.1 何を・いつ先読みするか

対象は「次に再生される可能性が高い順」に最大2曲:

1. 順再生: `queue[currentIndex+1]`（repeat=all で末尾なら先頭）。
2. シャッフル時: 次曲が確定しないので、未ダウンロード曲をランダムに1曲だけ先読み
   （外れてもキャッシュに残るので無駄にはならない。ただし回線節約のため1曲まで）。
3. repeat=one: 先読み不要（同じ曲）。代わりに歌詞・関連曲だけ進める。
4. autoplayRelated で関連曲が次になる場合: `relatedTracks[0]` も候補に入れる。

タイミング:

- 再生開始直後（`playAt` の末尾、`preloadNext()` の置き換え）。
- 現在曲の残りが **45秒** を切った時点（`timeupdate` で1回だけ）— 再生開始直後に
  回線が混んでいた場合のリトライ兼、ダウンロード完了の最終確認。
- キュー操作（追加・並び替え・削除・シャッフル切替）の後、次曲が変わったら再評価。

### 3.2 実装手順

```js
let prefetchToken = 0;
async function prefetchNext(){
  const token = ++prefetchToken;
  const targets = nextCandidates();        // 上記 1〜4 の順で最大2曲
  for(const t of targets){
    if(token !== prefetchToken) return;    // キューが変わったら打ち切り
    if(saveData()) return;
    try{
      const prepared = await prepareTrack(t);   // 未ダウンロードならここで取得
      // キュー内の実体へ file 等を反映（uid で特定）
      const i = queue.findIndex(x=>x.uid===t.uid);
      if(i>=0 && !queue[i].file){ queue[i]=Object.assign({},queue[i],prepared); renderQueue(); saveState(); }
      // 音声の先頭バッファも温める（次曲1曲目だけ）
      if(t===targets[0]) warmAudio(prepared);
      prefetchLyrics(prepared);            // 4章
    }catch(e){ /* 先読み失敗は黙る。本再生時に通常経路で再試行される */ }
  }
}
function warmAudio(t){
  const el = $('preloadAudio');
  const url = mediaUrl(t);
  if(el.dataset.src === url) return;
  el.dataset.src = url; el.src = url; el.load();
}
```

- `prepareTrack` の in-flight 共有（2.3）により、本再生が先読みと競合しても
  ダウンロードは1本に合流する。これが一番大事。
- 先読みで得た Track は必ずキュー実体へマージして `saveState()` する
  （次回起動時も file 付きで復元され、即再生できる）。
- ダウンロード失敗はトーストもエラー表示もしない（本再生時に初めて知らせる）。
  ただし同じ曲で3回連続失敗したら、その曲の先読みをセッション内では止める
  （失敗ループで回線を食わない）。
- プレイリスト一括追加（最大200曲）直後に全曲先読みはしない。次曲＋その次まで。
  残りは再生が進むにつれて順に先読みされる。

### 3.3 サーバー側（Rust）の受け皿

- `/api/prepare` は同一 track（video_id / url）に対する同時リクエストを
  サーバー側でも合流させる（Mutex＋進行中マップ）。フロントの dedupe が
  効かない経路（再起動直後など）でも二重ダウンロードしない。
- ダウンロードは `.part` 等の一時名で書き、完了後に rename してから
  Track を返す（途中で切れたファイルを file として返さない）。
- `/media` は Range 対応済み前提。`Cache-Control: no-cache` の契約は維持しつつ、
  `ETag`（ファイルサイズ＋更新時刻）を付けると WebView の再検証が軽くなる。
  契約に無いヘッダー追加は互換性を壊さない。

## 4. 歌詞の先行取得

### 4.1 方針

- 現在曲: 再生開始と同時に取得（現行通り）。ただしキャッシュ命中時は即表示。
- 次曲: 3章のプリフェッチ完了後（または並行で）に歌詞も先読みし、
  メモリキャッシュへ入れる。曲切替時はキャッシュから即描画し、
  「取得中…」を出さない。
- キー: `trackKey(t) + '|' + lyricsSource`。ソースを変えたら別キー。
  `captions:<id>` 指定も同様。
- TTL: セッション内は無期限でよい（歌詞は変わらない）。ただし
  `status:"notfound"` は **10分** で失効させる（後から字幕が付く・
  ソース側の一時障害で空だったケースを拾うため）。
- 上限: 50曲分（LRU）。1曲分の lines は数KBなのでメモリ影響は小さい。

### 4.2 実装手順

```js
const lyricsCache = new TtlCache(50);
function lyricsKey(t){ return trackKey(t)+'|'+lyricsSource; }
function fetchLyrics(t){
  const k = lyricsKey(t);
  const hit = lyricsCache.get(k);
  if(hit) return Promise.resolve(hit);
  return dedupe('lyrics:'+k, async()=>{
    const d = await api('/api/lyrics',{track:t,source:lyricsSource});
    // ok はセッション内無期限、notfound は10分だけ保持する
    lyricsCache.set(k, d.lyrics, d.lyrics.status==='ok' ? Infinity : 10*60*1000);
    return d.lyrics;
  });
}
```



- `loadLyrics()` は `fetchLyrics(current())` を使う形に置き換え、
  既存の `lyricsRequest` 世代ガードは維持する（古い応答で上書きしない）。
- 先読みは `prefetchLyrics(t){ fetchLyrics(t).catch(()=>{}); }` の一行でよい。
  失敗しても本表示時に再取得される（in-flight が消えているため）。
- 歌詞ソース切替時は現在曲だけ即再取得し、次曲の先読みも新しいソースで
  やり直す（古いソースのキャッシュは残してよい。戻した時に即表示できる）。

## 5. 検索候補のデバウンス／キャッシュ

現行 350ms は「入力が止まってから候補が出るまで」が長く感じる。
以下で 120ms デバウンス＋キャッシュ即時表示にする。

### 5.1 仕様

- デバウンス: **120ms**。ただし IME 変換中（`compositionstart`〜`compositionend`）は
  発火させず、確定後に1回だけ実行する（日本語入力で候補が暴れるのを防ぐ）。
- 最小文字数: 現行通り2文字未満・`http` 始まりは出さない。
- キャッシュ: 正規化クエリ → items、TTL **5分**、上限50件。
  命中時はデバウンス無しで即表示する（打ち直し・削除で戻った時が速い）。
- 前方一致の流用: キャッシュに `yoas` の結果があり入力が `yoasobi` なら、
  まず前方の候補を薄く表示したまま裏で取得し、届いたら差し替える
  （ちらつき防止。実装が重ければ省略可、優先度は低）。
- stale ガード＋Abort: 世代番号を持ち、古い応答は捨てる。
  さらに `AbortController` で前リクエストを実際に切る。

```js
let suggestTimer=null, suggestSeq=0, suggestAbort=null, composing=false;
const suggestCache = new TtlCache(50);
$('q').addEventListener('compositionstart',()=>composing=true);
$('q').addEventListener('compositionend',()=>{ composing=false; suggest(); });
function suggest(){
  clearTimeout(suggestTimer);
  const q = $('q').value.trim();
  if(q.length<2 || q.startsWith('http')){ hideSuggestions(); return; }
  const key = q.toLowerCase();
  const hit = suggestCache.get(key);
  if(hit){ showSuggestions(hit); return; }        // 即時表示
  if(composing) return;
  suggestTimer = setTimeout(async()=>{
    const seq = ++suggestSeq;
    suggestAbort?.abort();
    suggestAbort = new AbortController();
    try{
      const r = await fetch('/api/suggest?q='+encodeURIComponent(q),
                            {signal:suggestAbort.signal});
      const d = await r.json();
      if(seq!==suggestSeq) return;                  // 古い応答を捨てる
      suggestCache.set(key, d.items||[]);
      if($('q').value.trim().toLowerCase()===key) showSuggestions(d.items||[]);
    }catch(e){ /* Abort含め黙る。候補は前回表示のまま */ }
  },120);
}
```

- 候補が空の結果もキャッシュする（同じ文字列で何度も叩かない）。
  ただし失敗（例外）はキャッシュしない。
- 候補表示中に入力が変わったら、即座に消さず「前回の候補を残したまま」
  次の結果で差し替える。消すのは2文字未満・URL・フォーカス外れ・選択時のみ。

### 5.2 検索本体・関連曲も同じ型に

- `searchAll()`: クエリ正規化キーで TTL 5分キャッシュ＋in-flight 共有。
  検索ボタン連打・同じ語の再検索を即時にする。
- `loadRelated()`: キーは現在曲の `video_id`（無ければアーティスト名）。
  TTL 30分。同じアーティストの曲が続くプレイリストで毎回検索しない。
  さらに、関連曲の取得は再生開始の **2秒後** に遅らせる
  （現在曲の prepare／歌詞と回線を取り合わない。`requestIdleCallback`
  があればそれ、無ければ `setTimeout(...,2000)`）。

## 6. サムネイル遅延読み込み

`renderTrackList()` の `<img>` を以下に変える。

```js
'<img src="'+esc(t.thumbnail)+'" alt="" loading="lazy" decoding="async"'
+' width="56" height="56" referrerpolicy="no-referrer" onerror="this.remove()">'
```

- `loading="lazy"`: 画面外（履歴・ランキング・プレイリスト下部）の画像を
  スクロール接近まで取得しない。キューは現行通りサムネイル無しでよい
  （描画が軽い。付けるなら同じ lazy を必須にする）。
- `width/height`（実寸は CSS の表示サイズに合わせる）: レイアウトシフト防止。
  CSS 側は `aspect-ratio:1; object-fit:cover` で正方形に切り抜く
  （YouTube サムネイルは 16:9 なので、そのまま出すと行の高さが揃わない）。
- `decoding="async"`: デコードでメインスレッドを止めない。
- 再生中カードの大サムネイル（`#thumb`）は逆に `loading="eager"` のまま。
  次曲のサムネイルはプリフェッチ時に `new Image().src = t.thumbnail` で
  1枚だけ温める（曲切替時のジャケット表示が即時になる）。
- 失敗した画像は `onerror` で要素ごと消し、プレースホルダー
  （グラデーション＋音符）の背景が見える形にする。壊れた画像アイコンを出さない。
- URL の解像度: リスト表示は小さいので、YouTube の `hqdefault` 等が
  返ってきている場合は `mqdefault`（320×180）へ落としてよい。
  ただし URL 形式が保証されないため、文字列置換は
  `i.ytimg.com/vi/<id>/` を含む場合だけに限定する。

## 7. 起動時の即時表示（スケルトン）

### 7.1 現状の問題

`init()` が `await loadState()` → `renderAll()` の順なので、
state 取得（ローカルサーバー往復＋JSON パース）まで空画面。
テーマ・アクセント適用もその後で、色が一瞬跳ねる。

### 7.2 手順

1. **テーマの先行適用**: `saveState()` のたびに
   `localStorage.setItem('mp-theme', theme+'|'+accent)` のような小さいキーも書く。
   HTML の `<head>` 内インラインスクリプト（描画前）でそれを読み、
   `document.body.dataset.theme` と CSS 変数を即適用する。
   本体スクリプトの読み込みを待たない。
2. **スケルトン描画**: 本体スクリプト冒頭（`init` の await より前）で
   キュー・ライブラリ・再生中カードにスケルトン（灰色ブロック＋
   `aria-busy="true"`）を入れる。CSS のみで作り、画像やアニメーションは
   `prefers-reduced-motion` で止める。
3. **localStorage 先行表示**: `loadState()` はまず localStorage の
   state で描画し（同期的・即時）、その後 `/api/state` を取得して
   差分があれば再描画する。現行はサーバー優先→localStorage フォールバック
   なので順序を入れ替える。両者は通常同一内容（saveState が両方へ書く）ため、
   二重描画のコストは小さい。サーバー側が新しい場合だけ上書きする判定は、
   state に保存時刻 `savedAt` を足すと確実（state はフロント所有で
   サーバーは不透明保存なので、フィールド追加は契約を壊さない）。
4. **後回し初期化**: `refreshCache()` / `refreshVersion()` は
   `requestIdleCallback`（無ければ 500ms 遅延）へ。起動直後の
   メインスレッドと回線を、キュー描画と現在曲のメタデータ取得に譲る。
5. 現在曲の復元は現行通り自動再生しない。ただし `audio.preload='metadata'`
   で長さだけ先に取り、シークバーと残り時間を即表示する
   （`loadedmetadata` 待ちの空白を消す）。

### 7.3 スケルトンの最小 CSS

```css
.skel{border-radius:12px;background:linear-gradient(100deg,
  var(--surface2) 40%,var(--hover) 50%,var(--surface2) 60%);
  background-size:200% 100%;animation:skel 1.2s infinite}
@keyframes skel{to{background-position:-200% 0}}
@media (prefers-reduced-motion:reduce){.skel{animation:none}}
```

行スケルトンは実リストと同じ高さ（サムネイル56px＋余白）にし、
実データ差し替え時の跳ねを無くす。表示は最大でも state 取得までで、
取得失敗時は空状態表示へ落とす（スケルトンを残さない）。

## 8. 描画まわりの軽量化（ついでに効くもの）

- `renderQueue()` の全再構築は、200曲でも実測で問題になるまでは維持でよい。
  ただし再生開始のたびに呼ばれる `renderAll()` のうち、変わっていない
  ライブラリ・プレイリストまで再描画している点は削れる:
  `renderAll()` を「再生開始用（now＋queue）」と「全体用」に分ける。
- `timeupdate` での歌詞行探索は線形走査。行数が多い曲でも数百行なので
  実害は小さいが、二分探索に変えると Android の低速端末で安定する。
  あわせて、アクティブ行が変わった時だけ DOM クラスを付け替える
  （現行は毎回全行を querySelectorAll している）。
- ビジュアライザーは `document.hidden` の間 `requestAnimationFrame` を止める。

## 9. 実装順序と確認方法

優先度順（上から入れるほど体感が変わる）:

1. prepare の無駄往復削除＋in-flight 共有（2.3）— 全操作が速くなる。
2. 次曲プリフェッチ（3章）— 曲切替の待ちが消える。
3. 歌詞キャッシュ＋次曲先読み（4章）。
4. 候補の 120ms＋キャッシュ＋stale ガード（5章）。
5. 起動スケルトン＋テーマ先行＋localStorage 先行表示（7章）。
6. サムネイル lazy＋寸法指定（6章）。
7. 描画の微最適化（8章）。

確認（手動でよい、数値で見る）:

- プレイリスト追加→1曲目再生中に次曲の prepare が走り、曲終了時に
  無音区間なく次曲が始まること（開発者ツールの Network で
  `/api/prepare` が再生中に完了していること）。
- 同じ検索語を2回検索し、2回目に `/api/search` が飛ばないこと。
- 候補入力を速く打ち替えて、古い候補が後から上書きしないこと。
- 履歴タブを開いた直後、画面外サムネイルの取得が走っていないこと。
- 再起動直後、テーマ色の跳ねと真っ白画面が無いこと。
- 回線を切った状態で先読み失敗がトーストを出さず、本再生時のみ
  エラーになること。

## 10. やらないこと（性能のために壊さない）

- API 契約の変更（新エンドポイント・レスポンス形式変更）はしない。
  サーバー側キャッシュ（search/suggest 結果の短期保持）は契約内で可能だが、
  フロント側キャッシュで足りる間は入れない（二重キャッシュの陳腐化を避ける）。
- 全曲一括プリフェッチはしない（回線・容量・yt-dlp への負荷）。
- 歌詞・検索結果の永続キャッシュ（localStorage/ファイル）はしない。
  陳腐化と state 肥大化の割に、セッション内キャッシュで体感は足りる。
- 先読み失敗をユーザーに見せない。見せるのは本再生・本操作の失敗だけ。
