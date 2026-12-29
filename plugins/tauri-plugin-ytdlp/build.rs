const COMMANDS: &[&str] = &["run", "update", "cancel", "version"];

fn main() {
    tauri_plugin::Builder::new(COMMANDS)
        .android_path("android")
        .build();
}
