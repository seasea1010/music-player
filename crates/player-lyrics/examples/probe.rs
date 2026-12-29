use player_lyrics::{fetch_lyrics, TrackInput};
use std::time::Instant;

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let jp = TrackInput {
            title: "YOASOBI「夜に駆ける」".into(),
            artist: "YOASOBI".into(),
            track: "夜に駆ける".into(),
            duration: 261.0,
            video_id: Some("x8VYWazR5mE".into()),
            description: None,
        };
        let en = TrackInput {
            title: "Rick Astley - Never Gonna Give You Up".into(),
            artist: "Rick Astley".into(),
            track: "Never Gonna Give You Up".into(),
            duration: 213.0,
            video_id: Some("dQw4w9WgXcQ".into()),
            description: None,
        };
        let only = std::env::args().nth(1);
        for src in [
            "musixmatch", "kugou", "kuwo", "qq", "netease", "vocadb", "petitlyrics", "jlyric",
            "utanet", "genius", "azlyrics", "lyricsovh", "vagalume", "letras", "captions-auto",
            "unknown-source",
        ] {
            if only.as_deref().map(|o| o != src).unwrap_or(false) { continue; }
            let t = Instant::now();
            let r = fetch_lyrics(&jp, src).await;
            match r {
                Some(r) => println!(
                    "{src:14} {:>5.1}s provider={} lines={} plain={}",
                    t.elapsed().as_secs_f64(),
                    r.provider,
                    r.lines.len(),
                    r.plain.chars().count()
                ),
                None => println!("{src:14} {:>5.1}s none", t.elapsed().as_secs_f64()),
            }
        }
        let only = std::env::args().nth(1);
        for src in ["musixmatch", "azlyrics", "genius", "lyricsovh"] {
            let t = Instant::now();
            let r = fetch_lyrics(&en, src).await;
            match r {
                Some(r) => println!(
                    "EN {src:11} {:>5.1}s provider={} lines={} plain={}",
                    t.elapsed().as_secs_f64(),
                    r.provider,
                    r.lines.len(),
                    r.plain.chars().count()
                ),
                None => println!("EN {src:11} {:>5.1}s none", t.elapsed().as_secs_f64()),
            }
        }
    });
}
