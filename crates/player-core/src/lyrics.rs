//! 歌詞取得。実装本体は `player-lyrics` クレートで、ここは
//! フロントエンド向けJSON（Python版 `fetch_lyrics_for` の戻り値）への変換だけ行う。

use player_lyrics::TrackInput;
use serde_json::{json, Value};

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
            .unwrap_or(0.0),
        video_id: {
            let id = s("video_id");
            if id.is_empty() {
                None
            } else {
                Some(id)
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
pub async fn fetch_lyrics(track: &Value, source: &str) -> Result<Value, String> {
    let input = track_input(track);
    let has_video = input.video_id.is_some();
    let (result, captions) = tokio::join!(
        player_lyrics::fetch_lyrics(&input, source),
        async {
            if has_video {
                player_lyrics::list_caption_tracks(&input).await
            } else {
                Vec::new()
            }
        }
    );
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
pub async fn list_captions(track: &Value) -> Value {
    let input = track_input(track);
    let tracks = player_lyrics::list_caption_tracks(&input).await;
    serde_json::to_value(&tracks).unwrap_or_else(|_| json!([]))
}
