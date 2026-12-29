// 開発用: TauriなしでAPI+フロントをローカル確認する
use axum::{response::Html, routing::get};
use player_core::{router, AppConfig};
use std::path::PathBuf;

#[tokio::main]
async fn main() {
    let base = std::env::var("PLAYER_BASE").unwrap_or_else(|_| "/tmp/music-player-dev".into());
    let mut config = AppConfig::new(PathBuf::from(base));
    if let Ok(p) = std::env::var("YTDLP_PATH") { config.ytdlp_path = Some(PathBuf::from(p)); }
    let html = include_str!("../../../frontend/index.html");
    let app = router(config).route("/", get(move || async move { Html(html) }));
    let addr: std::net::SocketAddr = "127.0.0.1:17654".parse().unwrap();
    println!("http://{addr}/");
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
