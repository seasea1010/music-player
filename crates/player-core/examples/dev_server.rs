// 開発用: TauriなしでAPI+フロントをローカル確認する
// `/` の配信・Host検証・起動時トークン埋め込みは player-core 側
// （router_with_frontend）が Tauri シェルと共通でやる。
use player_core::{router_with_frontend, AppConfig};
use std::path::PathBuf;

#[tokio::main]
async fn main() {
    let base = std::env::var("PLAYER_BASE").unwrap_or_else(|_| "/tmp/music-player-dev".into());
    let mut config = AppConfig::new(PathBuf::from(base));
    if let Ok(p) = std::env::var("YTDLP_PATH") { config.ytdlp_path = Some(PathBuf::from(p)); }
    let html = include_str!("../../../frontend/index.html");
    let app = router_with_frontend(config, html);
    let addr: std::net::SocketAddr = std::env::var("PLAYER_ADDR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| "127.0.0.1:17654".parse().unwrap());
    println!("http://{addr}/");
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
