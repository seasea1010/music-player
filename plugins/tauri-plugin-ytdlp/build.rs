// JS から呼べるコマンドは無い。入口は Rust 内部の YtDlp ハンドルだけ。
// 空でも tauri_plugin::Builder は通る（コマンド権限の自動生成を
// スキップするだけ）。permissions/default.toml も空にしてある。
const COMMANDS: &[&str] = &[];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .android_path("android")
        .build();
}
