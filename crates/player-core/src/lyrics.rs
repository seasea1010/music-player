//! 歌詞取得。実装本体は `player-lyrics` クレートで、ここは
//! フロントエンド向けJSON（Python版 `fetch_lyrics_for` の戻り値）への変換だけ行う。

use player_lyrics::TrackInput;
use serde_json::{json, Value};
use std::time::Duration;

fn track_input(track: &Value) -> TrackInput {
    let s = |key: &str| {
        track
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(1000)
            .collect::<String>()
    };
    TrackInput {
        title: s("title"),
        artist: s("artist"),
        track: s("track"),
        duration: track
            .get("duration")
            .and_then(Value::as_f64)
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| d.min(24.0 * 3600.0))
            .unwrap_or(0.0),
        video_id: {
            // 検証済みIDだけ外部取得へ渡す
            let id = s("video_id");
            if crate::ytdlp::is_video_id(&id) {
                Some(id)
            } else {
                None
            }
        },
        description: {
            let d: String = track
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(20000)
                .collect();
            if d.is_empty() {
                None
            } else {
                Some(d)
            }
        },
    }
}

/// 歌詞を取得して、Python版と同じ形のJSONで返す。
/// `{ status: "ok"|"notfound", lines, plain, track, artist, provider, captions }`
///
/// 字幕一覧は歌詞取得と並行に走らせるが、歌詞が返った時点で
/// まだ終わっていなければ短い猶予だけ待って打ち切る
/// （字幕一覧の遅さで歌詞応答全体を遅くしない）。
/// 字幕が要る場合はフロントが /api/captions を別途叩ける。
pub async fn fetch_lyrics(track: &Value, source: &str) -> Result<Value, String> {
    let input = track_input(track);
    // 字幕一覧は別taskで並行実行（入力は複製して所有させる）
    // 字幕一覧は要るときだけ取りに行く（歌詞ソース指定時は
    // YouTubeへの余分な照会をしない）
    let want_captions = source == "auto" || source.starts_with("captions");
    let mut captions_task = if want_captions && input.video_id.is_some() {
        let captions_input = track_input(track);
        Some(tokio::spawn(async move {
            player_lyrics::list_caption_tracks(&captions_input).await
        }))
    } else {
        None
    };
    let result = player_lyrics::fetch_lyrics(&input, source).await;
    let captions = match captions_task.as_mut() {
        Some(task) => {
            match tokio::time::timeout(Duration::from_millis(1000), task).await {
                Ok(Ok(tracks)) => tracks,
                _ => {
                    if let Some(task) = captions_task.take() {
                        task.abort();
                    }
                    Vec::new()
                }
            }
        }
        None => Vec::new(),
    };
    let captions = serde_json::to_value(&captions).unwrap_or_else(|_| json!([]));
    match result {
        Some(r) => Ok(json!({
            "status": "ok",
            "lines": r.lines,
            "plain": r.plain,
            "track": r.track,
            "artist": r.artist,
            "provider": r.provider,
            "captions": captions,
        })),
        None => Ok(json!({
            "status": "notfound",
            "lines": [],
            "plain": "",
            "captions": captions,
        })),
    }
}

/// YouTube字幕トラック一覧をJSONで返す。
/// タイムアウト時は `None`（呼び出し側でネガティブキャッシュに
/// 入れず、次回また試せるようにするため）。
pub async fn list_captions(track: &Value) -> Option<Value> {
    let input = track_input(track);
    if input.video_id.is_none() {
        return Some(json!([]));
    }
    let tracks = tokio::time::timeout(
        Duration::from_secs(20),
        player_lyrics::list_caption_tracks(&input),
    )
    .await
    .ok()?;
    Some(serde_json::to_value(&tracks).unwrap_or_else(|_| json!([])))
}
