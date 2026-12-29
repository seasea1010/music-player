use player_lyrics::{fetch_lyrics, list_caption_tracks, TrackInput};

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let track = TrackInput {
            title: "YOASOBI「夜に駆ける」Official Music Video".to_string(),
            artist: "YOASOBI".to_string(),
            track: "夜に駆ける".to_string(),
            duration: 261.0,
            video_id: Some("x8VYWazR5mE".to_string()),
            description: None,
        };
        let caps = list_caption_tracks(&track).await;
        println!("captions: {:?}", caps.iter().map(|c| &c.id).collect::<Vec<_>>());
        match fetch_lyrics(&track, "auto").await {
            Some(r) => println!(
                "provider={} track={} artist={} lines={} plain_chars={}",
                r.provider,
                r.track,
                r.artist,
                r.lines.len(),
                r.plain.chars().count()
            ),
            None => println!("not found"),
        }
    });
}
