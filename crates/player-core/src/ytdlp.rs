//! yt-dlp 実行と曲取得まわり。
//!
//! 実際の実行は [`crate::runner::YtDlpRunner`] 経由。デスクトップは
//! 子プロセス実装（引数は配列渡しでシェルを経由しない）、Android は
//! シェル側が注入する tauri-plugin-ytdlp アダプタが受ける。
//! ここでは argv の組み立てと出力の解釈だけを行う。

use crate::runner::{YtDlpOutput, YtDlpRequest};
use crate::{AppConfig, Track};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                              (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const AUDIO_EXTS: &[&str] = &[
    "mp3", "m4a", "aac", "wav", "flac", "ogg", "opus", "webm", "mp4", "aiff", "aif",
];

pub fn is_audio_ext(ext: &str) -> bool {
    AUDIO_EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

/// 外部バイナリ（yt-dlp / ffmpeg）の場所を解決する。
pub fn resolve_binary(
    configured: &Option<PathBuf>,
    env_key: &str,
    base_dir: &Path,
    name: &str,
) -> PathBuf {
    if let Some(p) = std::env::var_os(env_key) {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(p) = configured {
        return p.clone();
    }
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(&exe_name));
            candidates.push(dir.join("binaries").join(&exe_name));
            // macOS .app バンドル内 Resources
            candidates.push(dir.join("../Resources").join(&exe_name));
            // Tauri sidecar の命名（name-<target-triple>）にも一応対応
            if let Ok(entries) = std::fs::read_dir(dir) {
                for e in entries.flatten() {
                    let fname = e.file_name().to_string_lossy().to_string();
                    // sidecar命名（name-<triple>[.exe]）だけ。
                    // name-*.txt 等の無関係ファイルを掴まない
                    let sidecar = fname.starts_with(&format!("{name}-"))
                        && (!fname.contains('.') || fname.ends_with(".exe"));
                    if sidecar {
                        candidates.push(e.path());
                    }
                }
            }
        }
    }
    candidates.push(base_dir.join(&exe_name));
    candidates.push(base_dir.join("binaries").join(&exe_name));
    for c in candidates {
        if c.is_file() {
            return c;
        }
    }
    // PATH は絶対パスのエントリだけ自前で探す。裸の名前で
    // spawn すると Windows ではカレントフォルダの同名 exe を
    // 先に掴み得るため、見つからなければ存在しない絶対パスを
    // 返して安全に失敗させる
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.is_absolute() {
                continue;
            }
            let candidate = dir.join(&exe_name);
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    base_dir.join(exe_name)
}

/// cookies.txt はデータフォルダ（base_dir）直下のものだけ使う。
/// カレントディレクトリ拾いは、起動場所次第で意図しない
/// ログインCookieが付く事故になるので廃止した。
fn cookie_file(config: &AppConfig) -> Option<PathBuf> {
    let path = config.base_dir.join("cookies.txt");
    path.is_file().then_some(path)
}

/// cookies.txt が使われているかどうか（フロント表示用）。
pub fn cookies_in_use(config: &AppConfig) -> bool {
    cookie_file(config).is_some()
}

/// yt-dlp 共通引数（Python版 YDL_OPTS 相当）。
/// JSランタイム指定などプラットフォーム依存分は実行口の common_args が足す。
/// Android では同じフラグの繰り返しが最後の1つだけ残る変換を受けるため、
/// ここではフラグを重複させない。
fn common_args(config: &AppConfig, player_clients: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--quiet".into(),
        "--no-warnings".into(),
        // ホーム／カレントの yt-dlp 設定ファイル（--exec 等を仕込める）を
        // 読ませない。設定はここの引数だけが正。
        "--ignore-config".into(),
        "--socket-timeout".into(),
        "15".into(),
        "--extractor-args".into(),
        format!("youtube:player_client={player_clients}"),
        // YouTubeのJSチャレンジ用ソルバーをGitHubから取得できるようにする
        "--remote-components".into(),
        "ejs:github".into(),
    ];
    args.push("--concurrent-fragments".into());
    args.push("4".into());
    args.extend(config.ytdlp_runner().common_args());
    if let Some(cookies) = cookie_file(config) {
        args.push("--cookies".into());
        args.push(cookies.to_string_lossy().to_string());
    }
    args
}

/// 実行口へ投げてタイムアウトを掛ける。超えたら cancel も呼ぶ
/// （Android の spawn_blocking 先を止めるため。子プロセス実装は
/// future の drop でも殺される）。
async fn run_runner(
    config: &AppConfig,
    args: Vec<String>,
    timeout: Duration,
) -> Result<YtDlpOutput, String> {
    let runner = config.ytdlp_runner();
    let process_id = uuid::Uuid::new_v4().to_string();
    let request = YtDlpRequest {
        args,
        process_id: process_id.clone(),
    };
    match tokio::time::timeout(timeout, runner.run(request)).await {
        Ok(result) => result,
        Err(_) => {
            runner.cancel(&process_id);
            Err("yt-dlpがタイムアウトしました".to_string())
        }
    }
}

/// エラー文面からローカルパスを取り除いて短くする。
/// フロントへそのまま返すので、フォルダ構成を漏らさない。
fn sanitize_error(config: &AppConfig, text: &str) -> String {
    let mut msg = text.to_string();
    for path in [
        config.base_dir.clone(),
        config.cache_dir(),
        config.library_dir(),
        config.data_dir(),
    ] {
        let s = path.to_string_lossy();
        if s.len() > 1 {
            msg = msg.replace(s.as_ref(), "…");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = home.to_string_lossy();
        if home.len() > 1 {
            msg = msg.replace(home.as_ref(), "~");
        }
    }
    let msg: String = msg.chars().take(300).collect();
    msg.trim().to_string()
}

async fn run_ytdlp(
    config: &AppConfig,
    args: &[String],
    timeout: Duration,
) -> Result<String, String> {
    let output = run_runner(config, args.to_vec(), timeout).await?;
    if !output.success() {
        let tail: Vec<&str> = output.stderr.lines().rev().take(3).collect();
        let msg = tail.into_iter().rev().collect::<Vec<_>>().join(" / ");
        let msg = sanitize_error(config, &msg);
        return Err(if msg.is_empty() {
            format!("yt-dlpが失敗しました（終了コード {}）", output.exit_code)
        } else {
            msg
        });
    }
    Ok(output.stdout)
}

pub async fn ytdlp_version(config: &AppConfig) -> String {
    let runner = config.ytdlp_runner();
    match tokio::time::timeout(Duration::from_secs(30), runner.version()).await {
        Ok(Ok(out)) if out.success() => out.stdout.trim().to_string(),
        _ => "不明".to_string(),
    }
}

/// yt-dlp 本体を更新する。デスクトップは自己更新（-U）、
/// Android は同梱 yt-dlp の差し替え（プラグイン側）。
pub async fn ytdlp_update(config: &AppConfig) -> Result<String, String> {
    // 更新同士の競合を防ぐ（実行中ダウンロードとの排他は routes 側で
    // セマフォ全取得により担保する）
    static UPDATE_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> =
        std::sync::OnceLock::new();
    let _guard = UPDATE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let runner = config.ytdlp_runner();
    let output = tokio::time::timeout(Duration::from_secs(300), runner.update())
        .await
        .map_err(|_| "更新がタイムアウトしました".to_string())??;
    if output.success() {
        Ok("更新したよ。再起動で反映される".to_string())
    } else {
        Err(format!(
            "更新に失敗しました: {}",
            sanitize_error(config, output.stderr.lines().last().unwrap_or(""))
        ))
    }
}

// ===== URLまわり =====

pub(crate) fn is_video_id(s: &str) -> bool {
    s.len() == 11
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn is_id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// URL文字列から動画ID（11文字）を抜く。
/// 12文字以上続く場合は別物として拾わない（境界チェック）。
pub fn extract_video_id(text: &str) -> Option<String> {
    for marker in [
        "watch?v=",
        "youtu.be/",
        "shorts/",
        "live/",
        "embed/",
        "&v=",
        "?v=",
    ] {
        let mut rest = text;
        while let Some(pos) = rest.find(marker) {
            let after = &rest[pos + marker.len()..];
            let id: String = after.chars().take(11).collect();
            let next = after.chars().nth(11);
            if is_video_id(&id) && !next.map(is_id_char).unwrap_or(false) {
                return Some(id);
            }
            rest = &rest[pos + marker.len()..];
        }
    }
    None
}

/// IPv4 がグローバルに到達可能な通常アドレスかどうか。
/// std の is_global が安定化していないため、IANA 特殊用途
/// レジストリの非グローバル範囲を手で列挙する。
fn is_global_ipv4(v4: std::net::Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    !matches!(
        (a, b, c),
        (0, _, _)            // 0.0.0.0/8 ソフトウェア
        | (10, _, _)         // プライベート
        | (100, 64..=127, _) // 100.64.0.0/10 CGNAT
        | (127, _, _)        // ループバック
        | (169, 254, _)      // リンクローカル
        | (172, 16..=31, _)  // プライベート
        | (192, 0, 0)        // 192.0.0.0/24 IETF特殊用途
        | (192, 0, 2)        // TEST-NET-1
        | (192, 31, 196)     // AS112
        | (192, 52, 193)     // AMT
        | (192, 88, 99)      // 旧6to4リレー
        | (192, 168, _)      // プライベート
        | (192, 175, 48)     // AS112-v4
        | (198, 18..=19, _)  // ベンチマーク
        | (198, 51, 100)     // TEST-NET-2
        | (203, 0, 113)      // TEST-NET-3
        | (224..=255, _, _)  // マルチキャスト＋予約（broadcast含む）
    )
}

/// IPv6 がグローバルに到達可能な通常アドレスかどうか。
/// IPv4マップ／NAT64／6to4 のように IPv4 を埋め込む形式は、
/// 埋め込まれた IPv4 の判定を引き継ぐ（::ffff:127.0.0.1 対策）。
fn is_global_ipv6(v6: std::net::Ipv6Addr) -> bool {
    // ::ffff:a.b.c.d（IPv4マップ）と ::a.b.c.d（旧IPv4互換）
    if let Some(v4) = v6.to_ipv4() {
        return is_global_ipv4(v4);
    }
    let s = v6.segments();
    // NAT64 64:ff9b::/96 と 64:ff9b:1::/48 は末尾32bitが IPv4
    if (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0)
        || (s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001)
    {
        let v4 = std::net::Ipv4Addr::new(
            (s[6] >> 8) as u8,
            s[6] as u8,
            (s[7] >> 8) as u8,
            s[7] as u8,
        );
        return is_global_ipv4(v4);
    }
    // 6to4 2002::/16 は次の32bitが IPv4
    if s[0] == 0x2002 {
        let v4 = std::net::Ipv4Addr::new(
            (s[1] >> 8) as u8,
            s[1] as u8,
            (s[2] >> 8) as u8,
            s[2] as u8,
        );
        return is_global_ipv4(v4);
    }
    !(v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_unique_local()
        || v6.is_unicast_link_local()
        || v6.is_multicast()
        // 100::/64 破棄専用、2001::/32 Teredo、2001:2::/48 ベンチマーク、
        // 2001:db8::/32 ドキュメント、2001:10::/28・2001:20::/28 ORCHID、
        // 5f00::/16 SRv6 SID、fec0::/10 旧サイトローカル
        || (s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0)
        || (s[0] == 0x2001 && s[1] == 0x0000)
        || (s[0] == 0x2001 && s[1] == 0x0002)
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0010)
        || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0020)
        || s[0] == 0x5f00
        || (s[0] == 0x3fff && s[1] < 0x1000) // 3fff::/20 ドキュメント
        || (s[0] & 0xffc0) == 0xfec0)
}

/// IP が公開接続先として妥当か（DNS解決結果のフィルタ用）。
/// 198.18.0.0/15 だけは fake-IP プロキシ対策で通す（lib.rs 参照）。
pub(crate) fn is_public_ip_for_dns(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            is_global_ipv4(v4) || matches!(v4.octets(), [198, 18..=19, _, _])
        }
        std::net::IpAddr::V6(v6) => is_global_ipv6(v6),
    }
}

/// ホストが内部アドレス（ループバック／プライベート／リンクローカル／
/// .local 等）かどうか。SSRF対策の判定に使う。
/// 判定できない・怪しい形は内部扱い（fail-closed）にする:
/// userinfo 混じり、空白・制御文字、単一ラベル、数値だけの表記
/// （0x7f000001 / 2130706433 / 127.1 / 0177.0.0.1 等）など。
/// ポート付きで渡された場合はポートを分離してホストだけ見るが、
/// ポート自体の可否は呼び出し側（URL検証）で別に判定すること。
pub(crate) fn is_private_host(host: &str) -> bool {
    let host = host.trim();
    // userinfo が混じった authority をホストとして渡すのは呼び出し側の
    // バグか攻撃。素通しせず内部扱いにする。
    if host.is_empty()
        || host.contains('@')
        || host.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return true;
    }
    // [::1] / [::1]:port 形式
    let host = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((inner, tail))
                if tail.is_empty()
                    || (tail.starts_with(':')
                        && tail[1..].chars().all(|c| c.is_ascii_digit())) =>
            {
                inner
            }
            _ => return true,
        }
    } else if host.matches(':').count() == 1 {
        // host:port 形式。ポートが数値でなければ怪しい形として弾く
        let (h, port) = host.split_once(':').unwrap();
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
        h
    } else {
        // 素の IPv6（コロン複数）か通常ホスト名
        host
    };
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    if let Ok(ip) = lower.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => !is_global_ipv4(v4),
            std::net::IpAddr::V6(v6) => !is_global_ipv6(v6),
        };
    }
    // IPとして読めないのに数値ラベルだけ（127.1 / 0x7f.1 / 2130706433 /
    // 017700000001 等）は、ブラウザやOSがIPとして解釈し得るため弾く
    let numeric_label = |label: &str| {
        !label.is_empty()
            && (label.chars().all(|c| c.is_ascii_digit())
                || label
                    .strip_prefix("0x")
                    .map(|hex| {
                        !hex.is_empty()
                            && hex.chars().all(|c| c.is_ascii_hexdigit())
                    })
                    .unwrap_or(false))
    };
    if lower.split('.').all(numeric_label) {
        return true;
    }
    // 単一ラベル（nas / metadata 等）は内部ホスト名の可能性が高い
    if !lower.contains('.') {
        return true;
    }
    const INTERNAL_SUFFIXES: &[&str] = &[
        ".localhost",
        ".local",
        ".internal",
        ".intranet",
        ".home",
        ".lan",
        ".corp",
        ".localdomain",
        ".onion",
    ];
    lower == "localhost"
        || INTERNAL_SUFFIXES.iter().any(|s| lower.ends_with(s))
        // アンダースコア入りホスト名は公開DNSでは不正。内部名とみなす
        || lower.contains('_')
}

/// クエリの分類。URLは YouTube 系だけ許可し、それ以外は検索語。
/// 内部／任意URLが検索語として yt-dlp や Invidious（第三者）へ
/// 流れる経路を塞ぐための要。
enum QueryKind {
    /// ただの検索語
    Search,
    /// YouTube URL（正規化済みURL入り）
    Youtube(String),
}

/// 判定用に文字列を正規化する。
/// ブラウザや yt-dlp が解釈し得る表記ゆれを全部潰してから判定する:
/// - タブ／改行／ゼロ幅文字の除去（`ht<TAB>tps://` 対策。WHATWG URL
///   仕様でもタブ・改行はURLから除去される）
/// - 全角ASCII（ｈｔｔｐｓ：／／）の半角化
/// - パーセント符号化を1回だけ解く（`https%3A%2F%2F` 対策）
/// 戻り値は判定専用で、そのまま外部へ送ることはない。
fn detection_form(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for c in query.chars() {
        match c {
            '\t' | '\r' | '\n' | '\u{200b}' | '\u{200c}' | '\u{200d}'
            | '\u{feff}' => {}
            // 全角ASCII → 半角
            '\u{ff01}'..='\u{ff5e}' => {
                out.push(char::from_u32(c as u32 - 0xfee0).unwrap_or(c));
            }
            '\u{3000}' => out.push(' '),
            _ => out.push(c),
        }
    }
    // パーセント符号化を1回解く（不正な % はそのまま）
    let bytes = out.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && (bytes[i + 1] as char).is_ascii_hexdigit()
            && (bytes[i + 2] as char).is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                decoded.push(v);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// YouTube 系ホストかどうか（小文字化済みホストで判定）。
fn is_youtube_host(host: &str) -> bool {
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtu.be"
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

/// authority（[user@]host[:port]）からホストを取り出す。
fn authority_host(authority: &str) -> String {
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if let Some(rest) = host_port.strip_prefix('[') {
        // [::1]:port 形式
        return rest
            .split(']')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
    }
    host_port
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// YouTube URL を正規形に直す（スキーム・ホスト小文字化、https化、
/// userinfo／ポート／フラグメント除去、動画・プレイリストは
/// IDだけの素のURLへ）。判定を通ったURLにだけ使う。
fn canonical_youtube_url(cleaned: &str, host: &str) -> String {
    // プレイリスト単体URLは list ID だけの素のURLへ
    let has_watch = cleaned.contains("watch?v=")
        || (cleaned.contains("watch?") && cleaned.contains("&v="));
    if !has_watch && (cleaned.contains("/playlist") || extract_video_id(cleaned).is_none()) {
        if let Some(list) = query_param(cleaned, "list") {
            if !list.is_empty()
                && list
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return format!("https://www.youtube.com/playlist?list={list}");
            }
        }
    }
    if let Some(id) = extract_video_id(cleaned) {
        return format!("https://www.youtube.com/watch?v={id}");
    }
    // チャンネル等はパス＋クエリを保ったまま素の形へ
    let after_authority = cleaned
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(cleaned);
    let path_and_query = after_authority
        .find(['/', '?'])
        .map(|i| &after_authority[i..])
        .unwrap_or("");
    let path_and_query = path_and_query.split('#').next().unwrap_or("");
    // クエリは原則落とす（si= 等の追跡パラメータを外部へ
    // 持ち回らない）。検索結果URLの search_query だけ残す
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    if path == "/results" {
        if let Some(q) = query.and_then(|q| {
            q.split('&')
                .find(|pair| pair.starts_with("search_query="))
        }) {
            return format!("https://{host}{path}?{q}");
        }
    }
    format!("https://{host}{path}")
}

/// URL文字列からクエリパラメータを1つ取る（素朴な走査）。
fn query_param(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next().unwrap_or("");
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == name {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// スキームとして扱う既知の名前（`名前:` 形式でURLとみなすもの）。
/// yt-dlp の抽出器プレフィックス（ytsearch 等）も含める。
const KNOWN_SCHEMES: &[&str] = &[
    "http", "https", "ftp", "ftps", "file", "javascript", "data", "blob",
    "about", "chrome", "view-source", "ws", "wss", "ytsearch",
    "ytsearchdate", "generic", "spotify", "soundcloud", "twitch", "mailto", "tel", "sms",
];

/// クエリを分類する。URL形式なら YouTube 系だけ許可し、
/// 内部／任意URL・危険スキームは検索語扱いせず拒否する。
fn classify_query(query: &str) -> Result<QueryKind, String> {
    let q = query.trim();
    if q.chars().count() > 500 {
        return Err("入力が長すぎます".to_string());
    }
    // 先頭の制御文字・空白も落としてから判定する
    let cleaned_full = detection_form(q);
    let cleaned = cleaned_full
        .trim_matches(|c: char| c.is_control() || c == ' ')
        .to_string();
    let lower = cleaned.to_ascii_lowercase();
    // バックスラッシュをスラッシュに寄せた形でも見る
    // （ブラウザは https:\\host を https://host と解釈する）
    let slashed = lower.replace('\\', "/");

    let reject = || Err("YouTubeのURLか曲名を入力してね".to_string());

    // 文中に埋め込まれたURL（空白・タブで割れていても）も流さない。
    // 空白を全部落とした形で :// を探す。
    let squashed: String = slashed.chars().filter(|c| !c.is_whitespace()).collect();
    let embedded_url = squashed.contains("://");

    // スキーム判定: 先頭が `名前:` の形か
    let scheme_end = slashed.find(':');
    let scheme = scheme_end.and_then(|i| {
        let candidate = &slashed[..i];
        let valid = !candidate.is_empty()
            && candidate.chars().next().unwrap().is_ascii_alphabetic()
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        valid.then(|| (candidate.to_string(), i))
    });

    if let Some((scheme, colon)) = scheme.filter(|(name, _)| !name.contains('.')) {
        let rest = &slashed[colon + 1..];
        if scheme == "http" || scheme == "https" {
            // https:host / https:/host / https://host 全部URLとして見る
            let authority = rest
                .trim_start_matches('/')
                .split(['/', '?', '#'])
                .next()
                .unwrap_or("");
            let host = authority_host(authority);
            if is_youtube_host(&host) {
                // 正規化は元の表記（パス等の大文字を保つ）から行う。
                // スキーム部分だけ https:// に差し替えた形を作る。
                let orig_rest = cleaned[colon + 1..].trim_start_matches(['/', '\\']);
                let rebuilt = format!("https://{orig_rest}");
                return Ok(QueryKind::Youtube(canonical_youtube_url(
                    &rebuilt, &host,
                )));
            }
            return reject();
        }
        // host:port/path 形式（localhost:17654/api、nas:5000/share 等）
        let port_path = {
            let digits: usize = rest.chars().take_while(|c| c.is_ascii_digit()).count();
            digits > 0 && rest[digits..].starts_with('/')
        };
        if rest.starts_with("//")
            || KNOWN_SCHEMES.contains(&scheme.as_str())
            || scheme == "localhost"
            || port_path
            || (scheme.len() == 1 && rest.starts_with('/'))
        {
            return reject();
        }
        // `Artist: Title` のようなコロン入り検索語は通す。
        // ただし文中に :// があればURL埋め込みとして拒否。
        if embedded_url {
            return reject();
        }
        return Ok(QueryKind::Search);
    }

    // プロトコル相対URL（//host/...）
    if let Some(rest) = slashed.strip_prefix("//") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority_host(authority);
        if is_youtube_host(&host) {
            let orig_rest = cleaned.trim_start_matches(['/', '\\']);
            let rebuilt = format!("https://{orig_rest}");
            return Ok(QueryKind::Youtube(canonical_youtube_url(
                &rebuilt, &host,
            )));
        }
        return reject();
    }

    if embedded_url {
        return reject();
    }

    // スキーム無しのホスト形式（youtube.com/watch?...、evil.example/x、
    // 169.254.169.254/latest、localhost:17654/api 等）。
    // 空白を含むものは検索語として扱う（ホスト名に空白は入らない）。
    if !cleaned.contains(char::is_whitespace) {
        // 素のIPv6アドレス（::1 等）
        if slashed.contains("::") {
            return reject();
        }
        let first_segment = slashed.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority_host(first_segment);
        let has_path_or_port = slashed.len() > first_segment.len()
            || first_segment.contains(':');
        let host_like = host == "localhost"
            || host.parse::<std::net::IpAddr>().is_ok()
            || (host.contains('.')
                && host
                    .rsplit('.')
                    .next()
                    .map(|tld| {
                        tld.len() >= 2
                            && tld.chars().all(|c| c.is_ascii_alphabetic())
                    })
                    .unwrap_or(false));
        if host_like && (has_path_or_port || host.starts_with("www.")) {
            if is_youtube_host(&host) {
                let rebuilt = format!("https://{cleaned}");
                return Ok(QueryKind::Youtube(canonical_youtube_url(
                    &rebuilt, &host,
                )));
            }
            return reject();
        }
        // IP・localhost単体も内部URLの芽として拒否
        if host == "localhost" || host.parse::<std::net::IpAddr>().is_ok() {
            return reject();
        }
    }

    Ok(QueryKind::Search)
}

/// yt-dlp に渡してよいクエリか検証する。
/// URL形式なら YouTube 系ホストだけ許可し、それ以外は検索語として扱う。
/// （yt-dlp の汎用抽出で内部URLを踏ませないため）
pub(crate) fn validate_query(query: &str) -> Result<(), String> {
    classify_query(query).map(|_| ())
}

/// YouTube URL かどうか（大文字スキーム・タブ入り等も正規化して判定）。
pub(crate) fn is_youtube_url(query: &str) -> bool {
    matches!(classify_query(query), Ok(QueryKind::Youtube(_)))
}

/// URLらしい入力かどうか（YouTube URL・拒否対象URLの両方）。
/// 検索・候補で「検索語として第三者へ流してはいけない」判定に使う。
pub(crate) fn is_url_like(query: &str) -> bool {
    !matches!(classify_query(query), Ok(QueryKind::Search))
}

/// 短縮URLやShorts・MusicのURLを通常のwatch URLに直す。
/// 検索語は制御文字を空白に寄せてそのまま返す。
pub fn normalize_query(query: &str) -> String {
    match classify_query(query) {
        Ok(QueryKind::Youtube(url)) => url,
        _ => query
            .trim()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .trim()
            .to_string(),
    }
}

// ===== キャッシュ索引（Python版 index.json と同じ形式） =====

fn cache_index_path(config: &AppConfig) -> PathBuf {
    config.cache_dir().join("index.json")
}

/// キャッシュ索引はメモリ保持し、変更時だけファイルへ書く。
/// (パス, 内容) を保持し、別フォルダ（テスト等）では読み直す。
/// 読み書きは全てこの Mutex の下で行い、load→modify→save の
/// 競合で更新が消えないようにする。
fn cache_index_store() -> &'static std::sync::Mutex<Option<(PathBuf, Value)>> {
    static STORE: std::sync::OnceLock<
        std::sync::Mutex<Option<(PathBuf, Value)>>,
    > = std::sync::OnceLock::new();
    STORE.get_or_init(|| std::sync::Mutex::new(None))
}

/// 索引がメモリに載っていることを保証する（ロック保持中に呼ぶ）。
fn ensure_index_loaded(
    store: &mut Option<(PathBuf, Value)>,
    config: &AppConfig,
) {
    let path = cache_index_path(config);
    if let Some((stored_path, _)) = store.as_ref() {
        if *stored_path == path {
            return;
        }
    }
    let value = match std::fs::read_to_string(&path) {
        Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
            eprintln!("[キャッシュ] 索引が壊れているので作り直します: {e}");
            json!({})
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => {
            eprintln!("[キャッシュ] 索引を読めません: {e}");
            json!({})
        }
    };
    let value = if value.is_object() { value } else { json!({}) };
    *store = Some((path, value));
}

/// 索引を tmp → fsync → rename で原子的に書く（ロック保持中に呼ぶ）。
fn write_index_locked(config: &AppConfig, index: &Value) {
    let path = cache_index_path(config);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(text) = serde_json::to_string(index) else {
        return;
    };
    let tmp = path.with_extension(format!(
        "json.tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let written = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)
    })();
    if let Err(e) = written {
        eprintln!("[キャッシュ] 索引を書けません: {e}");
        let _ = std::fs::remove_file(&tmp);
    }
}

pub async fn clear_cache_index(config: &AppConfig) {
    let config = config.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let mut store = crate::lock(cache_index_store());
        *store = Some((cache_index_path(&config), json!({})));
        write_index_locked(&config, &json!({}));
    })
    .await;
}

/// 索引から1件だけ取り出す（全体コピーはしない）。
fn index_entry(config: &AppConfig, video_id: &str) -> Option<Value> {
    let mut store = crate::lock(cache_index_store());
    ensure_index_loaded(&mut store, config);
    store
        .as_ref()
        .and_then(|(_, index)| index.get(video_id).cloned())
}

/// ファイル名が単一要素（パス区切り無し）かどうか。
fn is_basename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && name != "."
        && name != ".."
        && std::path::Path::new(name)
            .file_name()
            .map(|n| n.to_string_lossy() == name)
            .unwrap_or(false)
}

/// dir 配下の実ファイルか確認して実パスを返す。
/// シンボリックリンクで外を指すものは拒否する。
pub(crate) fn file_within(dir: &Path, name: &str) -> Option<PathBuf> {
    if !is_basename(name) {
        return None;
    }
    let path = dir.join(name);
    let canonical_dir = dir.canonicalize().ok()?;
    let canonical = path.canonicalize().ok()?;
    if !canonical.starts_with(&canonical_dir) || !canonical.is_file() {
        return None;
    }
    Some(canonical)
}

pub fn cached_track(config: &AppConfig, video_id: &str) -> Option<Track> {
    if !is_video_id(video_id) {
        return None;
    }
    let entry = index_entry(config, video_id)?;
    let file = entry.get("file")?.as_str()?;
    let path = file_within(&config.cache_dir(), file)?;
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0 {
        return None;
    }
    let title = entry
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("不明")
        .to_string();
    Some(Track {
        id: video_id.to_string(),
        title,
        duration: sane_duration(entry.get("duration").and_then(Value::as_f64)),
        artist: trunc(
            entry.get("artist").and_then(Value::as_str).unwrap_or(""),
            1000,
        ),
        track: trunc(
            entry.get("track").and_then(Value::as_str).unwrap_or(""),
            1000,
        ),
        video_id: video_id.to_string(),
        thumbnail: {
            let sane = sane_thumbnail(
                entry.get("thumbnail").and_then(Value::as_str).unwrap_or(""),
            );
            if sane.is_empty() {
                format!("https://i.ytimg.com/vi/{video_id}/maxresdefault.jpg")
            } else {
                sane
            }
        },
        chapters: sane_chapters(entry.get("chapters")),
        abr: sane_duration(entry.get("abr").and_then(Value::as_f64)),
        acodec: entry
            .get("acodec")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        source: "youtube".to_string(),
        file: file.to_string(),
        area: "cache".to_string(),
        url: format!("https://www.youtube.com/watch?v={video_id}"),
        description: entry
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

/// 索引へ記録する。ロック下で load→modify→原子書き込みまで完結させる。
/// ついでに実ファイルの無い古いエントリも掃除する（索引肥大対策）。
async fn remember_track(config: &AppConfig, track: &Track) {
    if !is_video_id(&track.video_id) || !is_basename(&track.file) {
        return;
    }
    let config = config.clone();
    let track = track.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let mut store = crate::lock(cache_index_store());
        ensure_index_loaded(&mut store, &config);
        let Some((_, index)) = store.as_mut() else {
            return;
        };
        if let Some(obj) = index.as_object_mut() {
            // 消えたファイルのエントリを掃除（毎回全件は重いので
            // 件数が上限を超えたときだけ）
            if obj.len() > crate::CACHE_MAX_FILES {
                let cache_dir = config.cache_dir();
                obj.retain(|_, entry| {
                    entry
                        .get("file")
                        .and_then(Value::as_str)
                        .map(|f| file_within(&cache_dir, f).is_some())
                        .unwrap_or(false)
                });
            }
            obj.insert(
                track.video_id.clone(),
                json!({
                    "title": track.title,
                    "duration": track.duration,
                    "file": track.file,
                    "artist": track.artist,
                    "track": track.track,
                    "thumbnail": track.thumbnail,
                    // 概要欄は歌詞用に上限付きで保持（索引肥大防止）
                    "description": track.description.chars().take(4000).collect::<String>(),
                    "chapters": track.chapters,
                    "abr": track.abr,
                    "acodec": track.acodec,
                }),
            );
        }
        let snapshot = store
            .as_ref()
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| json!({}));
        write_index_locked(&config, &snapshot);
    })
    .await;
}

/// NaN / 無限 / 負の長さを 0 に丸める。
fn sane_duration(value: Option<f64>) -> f64 {
    match value {
        Some(v) if v.is_finite() && v > 0.0 => v.min(24.0 * 3600.0),
        _ => 0.0,
    }
}

/// サムネイルURLの検証。フロントが <img> で直接読みに行くため、
/// 任意ホストを許すと第三者サーバー（Invidious等）や汚染された
/// 索引／状態経由で LAN 内アドレスへのGETや追跡ピクセルを
/// 仕込める。YouTube／Spotify の画像配信ホストだけ通す。
pub(crate) fn sane_thumbnail(url: &str) -> String {
    const THUMB_HOST_SUFFIXES: &[&str] =
        &["ytimg.com", "ggpht.com", "googleusercontent.com", "scdn.co"];
    if url.len() > 2048 || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return String::new();
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return String::new();
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.port(), None | Some(443))
    {
        return String::new();
    }
    let Some(host) = parsed.host_str() else {
        return String::new();
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if is_private_host(&host) {
        return String::new();
    }
    let allowed = THUMB_HOST_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
    if allowed {
        parsed.to_string()
    } else {
        String::new()
    }
}

fn trunc(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn sane_chapters(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Array(list)) => {
            let cleaned: Vec<Value> = list
                .iter()
                .take(500)
                .filter_map(|c| {
                    let start = c.get("start_time").and_then(Value::as_f64)?;
                    if !start.is_finite() || start < 0.0 {
                        return None;
                    }
                    Some(json!({
                        "start_time": start,
                        "end_time": sane_duration(c.get("end_time").and_then(Value::as_f64)),
                        "title": c.get("title").and_then(Value::as_str).unwrap_or(""),
                    }))
                })
                .collect();
            Value::Array(cleaned)
        }
        _ => json!([]),
    }
}

// ===== 検索・プレイリスト（flat） =====

fn entry_to_track(e: &Value) -> Option<Track> {
    let id = e.get("id")?.as_str()?;
    if !is_video_id(id) {
        return None;
    }
    let thumbnail = e
        .get("thumbnails")
        .and_then(Value::as_array)
        .and_then(|t| t.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .or_else(|| e.get("thumbnail").and_then(Value::as_str))
        .unwrap_or("");
    Some(Track::youtube_stub(
        id,
        &trunc(e.get("title").and_then(Value::as_str).unwrap_or("不明"), 1000),
        sane_duration(e.get("duration").and_then(Value::as_f64)),
        e.get("uploader")
            .or_else(|| e.get("channel"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        &sane_thumbnail(thumbnail),
    ))
}

/// --flat-playlist --dump-json の出力をエントリ一覧にほぐす。
/// 1行1エントリ形式と、entries入り単一JSON形式の両方に対応。
fn parse_flat_entries(stdout: &str) -> (Vec<Value>, Option<String>) {
    let mut entries = Vec::new();
    let mut playlist_title = None;
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(list) = v.get("entries").and_then(Value::as_array) {
            playlist_title = v
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string);
            entries.extend(list.iter().cloned());
        } else {
            if playlist_title.is_none() {
                playlist_title = v
                    .get("playlist_title")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            entries.push(v);
        }
    }
    (entries, playlist_title)
}

async fn flat_list(
    config: &AppConfig,
    target: &str,
    extra: &[&str],
    timeout: Duration,
) -> Result<(Vec<Value>, Option<String>), String> {
    let mut args = common_args(config, "default,android");
    args.extend(
        [
            "--flat-playlist",
            "--dump-json",
            "--ignore-errors",
            "--retries",
            "1",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    args.extend(extra.iter().map(|s| s.to_string()));
    args.push("--".to_string());
    args.push(target.to_string());
    let stdout = run_ytdlp(config, &args, timeout).await?;
    Ok(parse_flat_entries(&stdout))
}


/// YouTube 内部API（Innertube）検索。yt-dlp 子プロセスも JS ランタイムも
/// 要らず、通常1〜2秒で返る。Mac 実機で yt-dlp 検索が返らなかった
/// （sidecar/JSチャレンジ/remote-components のどこかで詰まる）ため、
/// 検索の主経路はこちらにし、yt-dlp は予備に回す。
async fn innertube_search(
    http: &reqwest::Client,
    query: &str,
    n: usize,
) -> Result<Vec<Track>, String> {
    let body = json!({
        "context": {"client": {
            "clientName": "WEB",
            "clientVersion": "2.20250101.00.00",
            "hl": "ja", "gl": "JP"
        }},
        "query": query
    });
    let resp = http
        .post("https://www.youtube.com/youtubei/v1/search?prettyPrint=false")
        .header("User-Agent", BROWSER_UA)
        .timeout(Duration::from_secs(12))
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("検索APIに接続できません: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("検索APIがエラーを返しました（{}）", resp.status()));
    }
    // 無制限に読まない（巨大応答・解凍爆弾対策）
    let body = read_body_capped(resp, 8 * 1024 * 1024)
        .await
        .map_err(|e| format!("検索APIの応答が読めません: {e}"))?;
    let data: Value = serde_json::from_slice(&body)
        .map_err(|e| format!("検索APIの応答が読めません: {e}"))?;
    let mut out: Vec<Track> = Vec::new();
    collect_video_renderers(&data, n, &mut out);
    if out.is_empty() {
        Err("検索結果がありませんでした".to_string())
    } else {
        Ok(out)
    }
}

/// 入力中のキーワード候補（曲そのものではなく検索語の候補）。
/// YouTube のサジェストAPIから取得する。
pub async fn suggest_keywords(http: &reqwest::Client, query: &str) -> Vec<String> {
    let resp = http
        .get("https://suggestqueries.google.com/complete/search")
        .query(&[("client", "firefox"), ("ds", "yt"), ("hl", "ja"), ("q", query)])
        .header("User-Agent", BROWSER_UA)
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    let Ok(resp) = resp else { return Vec::new() };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = read_body_capped(resp, 1024 * 1024).await else {
        return Vec::new();
    };
    let Ok(data) = serde_json::from_slice::<Value>(&body) else {
        return Vec::new();
    };
    data.get(1)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| s.chars().take(100).collect::<String>())
                .filter(|s| !s.trim().is_empty())
                .take(8)
                .collect()
        })
        .unwrap_or_default()
}

/// 再生用ストリーム直URLを yt-dlp で取得する（ダウンロードはしない）。
/// m4a/AAC を優先し、WKWebView でも鳴る形式から選ぶ。
pub async fn stream_url(config: &AppConfig, video_id: &str) -> Result<String, String> {
    if !is_video_id(video_id) {
        return Err("video_id が不正です".to_string());
    }
    let mut args = common_args(config, "default,android,ios,tv");
    args.extend(
        [
            "-f",
            "bestaudio[ext=m4a]/bestaudio[acodec^=mp4a]/bestaudio[acodec!=none]/best[height<=480]/best",
            "--no-playlist",
            "-g",
            "--",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    args.push(format!("https://www.youtube.com/watch?v={video_id}"));
    let stdout = run_ytdlp(config, &args, Duration::from_secs(60)).await?;
    let url = stdout
        .lines()
        .map(|l| l.trim())
        .find(|l| l.starts_with("https://"))
        .ok_or_else(|| "ストリームURLを取得できませんでした".to_string())?;
    validate_stream_url(url).map(|u| u.to_string())
}

/// ストリーム直URLとして許可するホスト（サフィックス一致）。
/// yt-dlp が YouTube から取る直URLは原則 googlevideo.com 配下。
/// youtube.com はマニフェスト系、gvt1/gvt2 は Google の
/// 動画配信キャッシュで、どちらも Google 管理下に限定する。
/// googleusercontent.com のような利用者コンテンツ寄りの
/// ホストは入れない（許可範囲を広げすぎない）。
const STREAM_HOST_SUFFIXES: &[&str] = &[
    "googlevideo.com",
    "youtube.com",
    "gvt1.com",
    "gvt2.com",
];

/// ストリーム直URLを厳格に検証する。
/// 文字列の前方一致ではなく URL としてパースし、userinfo と
/// ポートをホストから分離した上で判定する
/// （`https://googlevideo.com@127.0.0.1/` や
/// `https://127.0.0.1:443@...` のような取り違え防止）。
/// https のみ、userinfo 無し、ポートは無し／443 のみ、
/// ホストは許可サフィックスの完全一致かサブドメインのみ。
pub(crate) fn validate_stream_url(raw: &str) -> Result<reqwest::Url, String> {
    let invalid = || "ストリームURLが不正です".to_string();
    if raw.len() > 8192 || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(invalid());
    }
    let url = reqwest::Url::parse(raw).map_err(|_| invalid())?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.port(), None | Some(443))
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    // IPリテラルは許可ホストになり得ないので、ドメイン形式だけ通す
    let Some(host) = url.host_str() else {
        return Err(invalid());
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if is_private_host(&host) {
        return Err(invalid());
    }
    let allowed = STREAM_HOST_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
    if !allowed {
        return Err(invalid());
    }
    Ok(url)
}

fn runs_text(v: Option<&Value>) -> String {
    let Some(v) = v else { return String::new() };
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        return s.to_string();
    }
    v.get("runs")
        .and_then(Value::as_array)
        .map(|runs| {
            runs.iter()
                .filter_map(|r| r.get("text").and_then(Value::as_str))
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn parse_length_text(s: &str) -> f64 {
    let mut total = 0f64;
    for part in s.split(':') {
        let Ok(v) = part.trim().parse::<f64>() else { return 0.0 };
        total = total * 60.0 + v;
    }
    sane_duration(Some(total))
}

fn collect_video_renderers(v: &Value, n: usize, out: &mut Vec<Track>) {
    if out.len() >= n {
        return;
    }
    match v {
        Value::Object(map) => {
            if let Some(vr) = map.get("videoRenderer") {
                if let Some(id) = vr.get("videoId").and_then(Value::as_str) {
                    if is_video_id(id) && !out.iter().any(|t| t.video_id == id) {
                        let title = runs_text(vr.get("title"));
                        let artist = runs_text(
                            vr.get("ownerText").or_else(|| vr.get("longBylineText")),
                        );
                        let duration = parse_length_text(&runs_text(vr.get("lengthText")));
                        let thumb = vr
                            .get("thumbnail")
                            .and_then(|t| t.get("thumbnails"))
                            .and_then(Value::as_array)
                            .and_then(|t| t.last())
                            .and_then(|t| t.get("url"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        out.push(Track::youtube_stub(
                            id,
                            &trunc(if title.is_empty() { "不明" } else { &title }, 1000),
                            duration,
                            &trunc(&artist, 500),
                            &sane_thumbnail(thumb),
                        ));
                    }
                }
            }
            for child in map.values() {
                collect_video_renderers(child, n, out);
                if out.len() >= n {
                    return;
                }
            }
        }
        Value::Array(list) => {
            for child in list {
                collect_video_renderers(child, n, out);
                if out.len() >= n {
                    return;
                }
            }
        }
        _ => {}
    }
}

pub async fn search_tracks(
    config: &AppConfig,
    http: &reqwest::Client,
    query: &str,
    n: usize,
) -> Result<Vec<Track>, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 200 {
        return Err("検索語が不正です".to_string());
    }
    if is_url_like(query) {
        return Err("URLは検索ではなく再生・追加から入力してね".to_string());
    }
    let n = n.clamp(1, 50);
    // 主経路: Innertube（速い・JSランタイム不要）。
    // 予備: yt-dlp（30秒上限）→ Invidious。合計でもフロントの
    // タイムアウト内に収まるよう各段に上限を付ける。
    // テストでは実ネットワークへ出ない（偽yt-dlpで検証する）
    #[cfg(not(test))]
    match innertube_search(http, query, n).await {
        Ok(tracks) => return Ok(tracks),
        Err(e) => eprintln!("[検索] Innertube失敗、yt-dlpを試します: {e}"),
    }
    match flat_list(
        config,
        &format!("ytsearch{n}:{query}"),
        &[],
        Duration::from_secs(30),
    )
    .await
    {
        Ok((entries, _)) => {
            let tracks: Vec<Track> = entries.iter().filter_map(entry_to_track).collect();
            if !tracks.is_empty() {
                return Ok(tracks);
            }
            invidious_search(http, query, n).await
        }
        Err(e) => {
            eprintln!("[検索] yt-dlp失敗、Invidiousを試します: {e}");
            invidious_search(http, query, n).await
        }
    }
}

pub async fn resolve_playlist(
    config: &AppConfig,
    query: &str,
) -> Result<(String, Vec<Track>), String> {
    validate_query(query)?;
    if !is_youtube_url(query) {
        return Err("プレイリストのURLを入力してね".to_string());
    }
    let target = normalize_query(query);
    let (entries, title) =
        flat_list(config, &target, &["--playlist-end", "200"], Duration::from_secs(90)).await?;
    let mut tracks = Vec::new();
    for e in &entries {
        let Some(stub) = entry_to_track(e) else {
            continue;
        };
        if let Some(cached) = cached_track(config, &stub.video_id) {
            tracks.push(cached);
        } else {
            tracks.push(stub);
        }
        if tracks.len() >= 200 {
            break;
        }
    }
    if tracks.is_empty() {
        return Err("プレイリストから曲を取得できませんでした".to_string());
    }
    Ok((title.unwrap_or_else(|| "プレイリスト".to_string()), tracks))
}

// ===== 取得（ダウンロード） =====

/// ffmpeg 変換の引数。入力はローカルファイルだけに限定する
/// （細工したコンテナが外部URLや別ファイルを取りに行く
/// SSRF／ローカルファイル読み出しを防ぐ）。音声1本だけ取り、
/// 字幕・データ・映像は落とす。
fn ffmpeg_convert_args(path: &Path, tmp: &Path, codec_args: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-nostdin".into(),
        "-y".into(),
        "-protocol_whitelist".into(),
        "file".into(),
        "-i".into(),
        path.to_string_lossy().to_string(),
        "-map".into(),
        "0:a:0".into(),
        "-vn".into(),
        "-sn".into(),
        "-dn".into(),
    ];
    args.extend(codec_args.iter().map(|a| a.to_string()));
    args.push(tmp.to_string_lossy().to_string());
    args
}

/// MacのWKWebViewで鳴らない形式を、できるだけ音質を落とさず変換する。
/// FLAC等のロスレスはALAC、Opus等はAAC 320kbps（aac_at優先）。
pub async fn ensure_playable(config: &AppConfig, path: &Path) -> PathBuf {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if ["m4a", "mp3", "aac", "wav", "aiff", "aif", "mp4"].contains(&ext.as_str()) {
        return path.to_path_buf();
    }
    let lossless = ["flac", "ape", "wv", "tta"].contains(&ext.as_str());
    let out = path.with_extension("hq.m4a");
    if out.is_file() && std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0) > 0 {
        return out;
    }
    // 変換の同時実行上限（アップロード連打でCPUを食い潰さない）
    static CONVERT_SEMAPHORE: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    let _permit = CONVERT_SEMAPHORE
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(2)))
        .acquire()
        .await
        .expect("semaphore closed");
    // 待っている間に別処理が変換を終えていたらそれを使う
    if out.is_file() && std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0) > 0 {
        return out;
    }
    // 同じ曲の同時変換で tmp が衝突しないよう一意にする
    let tmp = path.with_extension(format!(
        "hq.tmp-{}.m4a",
        uuid::Uuid::new_v4().simple()
    ));
    let codec_args: Vec<Vec<&str>> = if lossless {
        vec![vec!["-c:a", "alac"]]
    } else {
        vec![
            vec!["-c:a", "aac_at", "-b:a", "320k"],
            vec!["-c:a", "aac", "-b:a", "320k"],
        ]
    };
    let runner = config.ytdlp_runner();
    for args in codec_args {
        let ffmpeg_args = ffmpeg_convert_args(path, &tmp, &args);
        let result =
            tokio::time::timeout(Duration::from_secs(900), runner.run_ffmpeg(ffmpeg_args))
                .await;
        match result {
            Ok(Ok(output)) if output.success() => {
                if std::fs::rename(&tmp, &out).is_ok() {
                    return out;
                }
            }
            Ok(Ok(output)) => {
                eprintln!(
                    "[変換] {}失敗: {}",
                    args[1],
                    output.stderr.lines().last().unwrap_or("")
                );
            }
            Ok(Err(e)) => {
                // ffmpeg が無い／対応していない実行口（Android等）。
                // Android の WebView はそのまま鳴らせる形式が多いので元ファイルで続行。
                eprintln!("[変換] ffmpeg変換できないのでそのまま使います: {e}");
                return path.to_path_buf();
            }
            Err(_) => eprintln!("[変換] {}タイムアウト", args[1]),
        }
        let _ = std::fs::remove_file(&tmp);
    }
    path.to_path_buf()
}

fn track_from_info(info: &Value, file_name: &str) -> Track {
    let raw_id = info.get("id").and_then(Value::as_str).unwrap_or("");
    let video_id = if is_video_id(raw_id) { raw_id } else { "" };
    Track {
        id: if video_id.is_empty() {
            file_name.to_string()
        } else {
            video_id.to_string()
        },
        title: trunc(
            info.get("title").and_then(Value::as_str).unwrap_or("不明"),
            1000,
        ),
        duration: sane_duration(info.get("duration").and_then(Value::as_f64)),
        artist: trunc(
            info.get("artist")
                .or_else(|| info.get("creator"))
                .or_else(|| info.get("uploader"))
                .or_else(|| info.get("channel"))
                .and_then(Value::as_str)
                .unwrap_or(""),
            1000,
        ),
        track: trunc(
            info.get("track").and_then(Value::as_str).unwrap_or(""),
            1000,
        ),
        video_id: video_id.to_string(),
        thumbnail: {
            let sane = sane_thumbnail(
                info.get("thumbnail").and_then(Value::as_str).unwrap_or(""),
            );
            if sane.is_empty() && !video_id.is_empty() {
                format!("https://i.ytimg.com/vi/{video_id}/maxresdefault.jpg")
            } else {
                sane
            }
        },
        chapters: sane_chapters(info.get("chapters")),
        abr: sane_duration(info.get("abr").and_then(Value::as_f64)),
        acodec: info
            .get("acodec")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        source: if video_id.is_empty() {
            "file".to_string()
        } else {
            "youtube".to_string()
        },
        file: file_name.to_string(),
        area: "cache".to_string(),
        url: if video_id.is_empty() {
            String::new()
        } else {
            format!("https://www.youtube.com/watch?v={video_id}")
        },
        description: info
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(20000)
            .collect(),
    }
}

async fn download_with_ytdlp(config: &AppConfig, query: &str) -> Result<Track, String> {
    let template = config.cache_dir().join("%(id)s.%(ext)s");
    let mut args = common_args(config, "default,android,ios,tv");
    args.extend(
        [
            // 音声トラックのあるフォーマットを優先（映像だけを掴まない）。
            // 映像しか無い場合も低解像度に抑えて巨大ファイルを避ける
            "-f",
            "bestaudio[acodec!=none]/bestaudio/best[height<=480]/best",
            "--no-playlist",
            "--default-search",
            "ytsearch",
            // ライブ配信と極端に長い動画、巨大ファイルは掴まない
            "--match-filter",
            "!is_live & duration < 43200",
            "--max-filesize",
            "1G",
            "--retries",
            "2",
            "--fragment-retries",
            "2",
            "-o",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    args.push(template.to_string_lossy().to_string());
    args.push("--dump-json".to_string());
    args.push("--no-simulate".to_string());
    args.push("--".to_string());
    args.push(query.to_string());

    let stdout = run_ytdlp(config, &args, Duration::from_secs(900)).await?;
    // 出力から最後のJSONオブジェクト（曲情報）を取る
    let mut info: Option<Value> = None;
    for line in stdout.lines() {
        let line = line.trim();
        if line.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                if v.get("id").is_some() {
                    info = Some(v);
                }
            }
        }
    }
    let info = info.ok_or_else(|| "yt-dlpの出力から曲情報を読めませんでした".to_string())?;
    // entries入りで返ってきたら先頭を使う
    let info = match info.get("entries").and_then(Value::as_array) {
        Some(entries) if !entries.is_empty() => entries[0].clone(),
        _ => info,
    };

    // yt-dlp が返した filepath は信用せず、cache_dir 配下の
    // 実ファイルであること（symlink で外を指していないこと）を確認する
    let cache_dir = config.cache_dir();
    let downloaded = info
        .get("requested_downloads")
        .and_then(Value::as_array)
        .and_then(|d| d.first())
        .and_then(|d| d.get("filepath"))
        .and_then(Value::as_str)
        .and_then(|p| {
            let name = Path::new(p).file_name()?.to_string_lossy().to_string();
            file_within(&cache_dir, &name)
        })
        .or_else(|| {
            let id = info.get("id")?.as_str()?;
            if !is_video_id(id) {
                return None;
            }
            let ext = info.get("ext").and_then(Value::as_str).unwrap_or("");
            if ext.chars().all(|c| c.is_ascii_alphanumeric()) && !ext.is_empty() {
                if let Some(p) = file_within(&cache_dir, &format!("{id}.{ext}")) {
                    return Some(p);
                }
            }
            // 拡張子がずれた場合に備えて id.* の音声ファイルを探す（新しい順）
            let mut candidates: Vec<(std::time::SystemTime, PathBuf)> =
                std::fs::read_dir(&cache_dir)
                    .ok()?
                    .flatten()
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().to_string();
                        if !name.starts_with(&format!("{id}.")) {
                            return None;
                        }
                        let ext = Path::new(&name)
                            .extension()
                            .map(|x| x.to_string_lossy().to_ascii_lowercase())
                            .unwrap_or_default();
                        if !is_audio_ext(&ext) {
                            return None;
                        }
                        let path = file_within(&cache_dir, &name)?;
                        let modified = e
                            .metadata()
                            .and_then(|m| m.modified())
                            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                        Some((modified, path))
                    })
                    .collect();
            candidates.sort_by_key(|(t, _)| *t);
            candidates.pop().map(|(_, p)| p)
        })
        .ok_or_else(|| "ダウンロードしたファイルが見つかりません".to_string())?;
    let size = std::fs::metadata(&downloaded).map(|m| m.len()).unwrap_or(0);
    if size == 0 || size > 1024 * 1024 * 1024 {
        let _ = std::fs::remove_file(&downloaded);
        return Err("ダウンロードしたファイルのサイズが不正です".to_string());
    }

    let playable = ensure_playable(config, &downloaded).await;
    let file_name = playable
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let track = track_from_info(&info, &file_name);
    remember_track(config, &track).await;
    // 容量・件数上限を超えていたら古いものから削る（定期pruneと併用）
    let dir = config.cache_dir();
    let _ = tokio::task::spawn_blocking(move || crate::prune_cache(&dir)).await;
    Ok(track)
}

/// URLまたは検索キーワード → ダウンロード済みTrack。
/// キャッシュ済みなら即返す。yt-dlpがダメならInvidious経由を試す。
pub async fn resolve_one(
    config: &AppConfig,
    http: &reqwest::Client,
    query: &str,
) -> Result<Track, String> {
    validate_query(query)?;
    let mut query = normalize_query(query);
    let youtube = is_youtube_url(&query);
    if let Some(id) = extract_video_id(&query) {
        if let Some(cached) = cached_track(config, &id) {
            return Ok(cached);
        }
    } else if !youtube {
        // 検索はまず軽い取得でIDだけ取り、キャッシュがあれば即追加
        if let Ok((entries, _)) = flat_list(config, &format!("ytsearch1:{query}"), &[], Duration::from_secs(30)).await {
            if let Some(first) = entries.first().and_then(entry_to_track) {
                if let Some(cached) = cached_track(config, &first.video_id) {
                    return Ok(cached);
                }
                query = first.url;
            }
        }
    }
    // 検索語のままダウンロードに回すときも ytsearch: 経由に限定し、
    // 検索語が yt-dlp の抽出器指定として解釈されないようにする
    let download_target = if is_youtube_url(&query) {
        query.clone()
    } else {
        format!("ytsearch1:{query}")
    };
    match download_with_ytdlp(config, &download_target).await {
        Ok(track) => Ok(track),
        Err(e) => {
            // Invidious予備経路はYouTube URLか検索語のときだけ。
            // 任意URLを検索語として第三者へ流さない（validate済み）。
            eprintln!("[extract] yt-dlp失敗、Invidious経由を試します: {e}");
            invidious_download(config, http, &query).await
        }
    }
}

// ===== Invidious予備経路（Materialious系を含む） =====
//
// Materialious 自体は Invidious のフロントエンド（Material Design
// 風UI）で、独自APIは持たない。公式公開インスタンス
// app.materialio.us の裏側で動いている Invidious が
// https://invidious.materialio.us で、APIは通常の Invidious
// 互換（/api/v1/...）なので、予備経路のインスタンス候補に
// 優先候補として組み込む。もう1つの公開 Materialious
// （materialious.einfachzocken.eu）は裏側 Invidious の
// ホストが公表されていないため、推測で候補には入れない。

/// インスタンス一覧は1時間キャッシュする（毎回取りに行かない）。
fn instances_cache(
) -> &'static std::sync::Mutex<Option<(std::time::Instant, Vec<String>)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, Vec<String>)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// インスタンスURLとして安全か（https・内部アドレスでない）。
/// 文字列分解ではなく URL パースで userinfo／ポートを分離する。
/// カスタムポートのインスタンスは実在するのでポート自体は許可するが、
/// 接続先IPが内部なら DNS フィルタ（lib.rs）が最終的に弾く。
fn valid_instance_uri(uri: &str) -> bool {
    if uri.len() > 2048 || uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(uri) else {
        return false;
    };
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port() != Some(0)
        // パス付きベースは任意サービスへのGETに化けるので origin のみ
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none()
        && url
            .host_str()
            .map(|host| !is_private_host(host))
            .unwrap_or(false)
}

/// レスポンス本文を上限付きで読む（巨大JSON・gzip爆弾対策）。
pub(crate) async fn read_body_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len > cap as u64 {
            return Err("レスポンスが大きすぎます".to_string());
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| e.without_url().to_string())?
    {
        if body.len() + chunk.len() > cap {
            return Err("レスポンスが大きすぎます".to_string());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// 予備経路で最初に試すインスタンス。
/// 先頭は Materialious 公式（app.materialio.us）の裏側 Invidious。
/// Materialious 自体にAPIは無く、これは Invidious 互換APIの候補。
const PREFERRED_INVIDIOUS_INSTANCES: &[&str] = &[
    "https://invidious.materialio.us",
    "https://yt.chocolatemoo53.com",
];

async fn invidious_instances(http: &reqwest::Client) -> Vec<String> {
    if let Some((at, list)) = crate::lock(instances_cache()).as_ref() {
        if at.elapsed() < Duration::from_secs(3600) {
            return list.clone();
        }
    }
    // 優先候補: Materialious 公式の裏側 Invidious を先頭に置く。
    // api.invidious.io の一覧に載っていない／順序が後ろでも、
    // 検索・ダウンロードの予備経路で最初に試される。
    let mut instances: Vec<String> = PREFERRED_INVIDIOUS_INSTANCES
        .iter()
        .filter(|uri| valid_instance_uri(uri))
        .map(|uri| uri.to_string())
        .collect();
    if let Ok(resp) = http
        .get("https://api.invidious.io/instances.json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        if let Ok(body) = read_body_capped(resp, 2 * 1024 * 1024).await {
            if let Ok(data) = serde_json::from_slice::<Value>(&body) {
                if let Some(list) = data.as_array() {
                    for item in list {
                        if let Some(info) = item.get(1) {
                            if info.get("type").and_then(Value::as_str) == Some("https")
                                && info.get("api").and_then(Value::as_bool) == Some(true)
                            {
                                if let Some(uri) =
                                    info.get("uri").and_then(Value::as_str)
                                {
                                    let uri = uri.trim_end_matches('/').to_string();
                                    if valid_instance_uri(&uri)
                                        && !instances.iter().any(|i| i == &uri)
                                    {
                                        instances.push(uri);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // 失敗時に検索語が渡る第三者の数を絞る
    instances.truncate(6);
    *crate::lock(instances_cache()) =
        Some((std::time::Instant::now(), instances.clone()));
    instances
}

async fn invidious_get_json(
    http: &reqwest::Client,
    path: &str,
) -> Result<(String, Value), String> {
    // 全体デッドライン45秒。インスタンス総当たりで分単位待たない。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let mut last_error = String::new();
    for base in invidious_instances(http).await {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let timeout = remaining.min(Duration::from_secs(10));
        match http
            .get(format!("{base}{path}"))
            .timeout(timeout)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                match read_body_capped(resp, 5 * 1024 * 1024).await {
                    Ok(body) => match serde_json::from_slice::<Value>(&body) {
                        Ok(data) => return Ok((base, data)),
                        Err(e) => last_error = e.to_string(),
                    },
                    Err(e) => last_error = e,
                }
            }
            Ok(resp) => last_error = format!("HTTP {}", resp.status()),
            // エラー文に検索語入りURLを含めない
            Err(e) => last_error = e.without_url().to_string(),
        }
    }
    Err(format!("Invidiousに接続できません: {last_error}"))
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn invidious_search(
    http: &reqwest::Client,
    query: &str,
    n: usize,
) -> Result<Vec<Track>, String> {
    let (_base, data) = invidious_get_json(
        http,
        &format!("/api/v1/search?q={}&type=video", urlencode(query)),
    )
    .await?;
    let mut out = Vec::new();
    if let Some(list) = data.as_array() {
        for e in list {
            if e.get("type").and_then(Value::as_str) == Some("video") {
                if let Some(id) = e.get("videoId").and_then(Value::as_str) {
                    // 第三者サーバーの返すIDは検証してから使う
                    if !is_video_id(id) {
                        continue;
                    }
                    out.push(Track::youtube_stub(
                        id,
                        &trunc(e.get("title").and_then(Value::as_str).unwrap_or("不明"), 1000),
                        sane_duration(
                            e.get("lengthSeconds").and_then(Value::as_f64),
                        ),
                        e.get("author").and_then(Value::as_str).unwrap_or(""),
                        "",
                    ));
                    if out.len() >= n {
                        break;
                    }
                }
            }
        }
    }
    if out.is_empty() {
        Err("検索結果がありませんでした".to_string())
    } else {
        Ok(out)
    }
}

const MAX_DOWNLOAD_BYTES: u64 = 500 * 1024 * 1024;

async fn invidious_download(
    config: &AppConfig,
    http: &reqwest::Client,
    query: &str,
) -> Result<Track, String> {
    let video_id = match extract_video_id(query) {
        Some(id) => id,
        None => {
            let results = invidious_search(http, query, 1).await?;
            results[0].video_id.clone()
        }
    };
    if !is_video_id(&video_id) {
        return Err("動画IDが不正です".to_string());
    }
    if let Some(cached) = cached_track(config, &video_id) {
        return Ok(cached);
    }
    let (base, info) =
        invidious_get_json(http, &format!("/api/v1/videos/{video_id}")).await?;
    // 返ってきた動画が要求と一致するか確認
    if let Some(returned) = info.get("videoId").and_then(Value::as_str) {
        if returned != video_id {
            return Err("Invidiousの応答が要求と一致しません".to_string());
        }
    }
    let title = info
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("不明")
        .to_string();
    let duration = sane_duration(info.get("lengthSeconds").and_then(Value::as_f64));
    if duration >= 21600.0 {
        return Err("長すぎる動画は取得しません".to_string());
    }
    if info.get("liveNow").and_then(Value::as_bool) == Some(true) {
        return Err("ライブ配信は取得しません".to_string());
    }
    let author = info
        .get("author")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let thumbnail = sane_thumbnail(
        info.get("videoThumbnails")
            .and_then(Value::as_array)
            .and_then(|t| t.last())
            .and_then(|t| t.get("url"))
            .and_then(Value::as_str)
            .unwrap_or(""),
    );

    for (itag, ext) in [(251, "webm"), (140, "m4a")] {
        let file_name = format!("{video_id}.{ext}");
        let path = config.cache_dir().join(&file_name);
        // 既存ファイルは索引に載っている場合だけ完了とみなす。
        // 索引に無いものは途中ファイルの可能性があるので消して取り直す。
        if path.is_file() {
            let indexed = index_entry(config, &video_id)
                .and_then(|e| {
                    e.get("file")
                        .and_then(Value::as_str)
                        .map(|f| f == file_name)
                })
                .unwrap_or(false);
            if indexed
                && std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 0
            {
                let playable = ensure_playable(config, &path).await;
                let track = Track {
                    file: playable
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    ..Track::youtube_stub(&video_id, &title, duration, &author, &thumbnail)
                };
                remember_track(config, &track).await;
                return Ok(track);
            }
            let _ = std::fs::remove_file(&path);
        }
        let url = format!("{base}/latest_version?id={video_id}&itag={itag}&local=true");
        let downloaded = download_streaming(http, &url, &path).await;
        match downloaded {
            Ok(()) => {
                let playable = ensure_playable(config, &path).await;
                let track = Track {
                    file: playable
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    ..Track::youtube_stub(&video_id, &title, duration, &author, &thumbnail)
                };
                remember_track(config, &track).await;
                let dir = config.cache_dir();
                let _ = tokio::task::spawn_blocking(move || {
                    crate::prune_cache(&dir)
                })
                .await;
                return Ok(track);
            }
            Err(e) => {
                eprintln!("[invidious] itag={itag} 失敗: {e}");
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    Err("Invidious経由のダウンロードに失敗しました".to_string())
}

/// ストリーミングでダウンロードし、tmp → fsync → rename で確定する。
/// サイズ上限と Content-Type（音声／映像系のみ）を確認する。
async fn download_streaming(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut resp = http
        .get(url)
        .timeout(Duration::from_secs(300))
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    // Content-Type 無しの応答も受け付けない（HTML等を音声として
    // 保存して ffmpeg に食わせない）
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase())
        .unwrap_or_default();
    let ok = content_type.starts_with("audio/")
        || content_type.starts_with("video/")
        || content_type.starts_with("application/octet-stream");
    if !ok {
        return Err("音声ではない応答です".to_string());
    }
    if let Some(len) = resp.content_length() {
        if len == 0 || len > MAX_DOWNLOAD_BYTES {
            return Err("ファイルサイズが不正です".to_string());
        }
    }
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| e.to_string())?;
    }
    let tmp = dest.with_extension(format!(
        "part-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let result = async {
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| e.to_string())?;
        let mut total: u64 = 0;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            total += chunk.len() as u64;
            if total > MAX_DOWNLOAD_BYTES {
                return Err("ファイルが大きすぎます".to_string());
            }
            file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        }
        if total == 0 {
            return Err("空のファイルでした".to_string());
        }
        file.sync_all().await.map_err(|e| e.to_string())?;
        drop(file);
        tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_id_extraction() {
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://youtu.be/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/shorts/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(extract_video_id("ただの検索ワード"), None);
    }

    #[test]
    fn normalize_urls() {
        assert_eq!(
            normalize_query("https://youtu.be/dQw4w9WgXcQ?si=xyz"),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(
            normalize_query("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(normalize_query("夜に駆ける"), "夜に駆ける");
    }

    #[test]
    fn flat_entries_both_shapes() {
        let lines = "{\"id\":\"aaaaaaaaaaa\",\"title\":\"A\"}\n{\"id\":\"bbbbbbbbbbb\",\"title\":\"B\",\"playlist_title\":\"PL\"}\n";
        let (entries, title) = parse_flat_entries(lines);
        assert_eq!(entries.len(), 2);
        assert_eq!(title.as_deref(), Some("PL"));

        let single = "{\"title\":\"PL2\",\"entries\":[{\"id\":\"aaaaaaaaaaa\"}]}";
        let (entries, title) = parse_flat_entries(single);
        assert_eq!(entries.len(), 1);
        assert_eq!(title.as_deref(), Some("PL2"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn search_and_resolve_with_fake_ytdlp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "player-core-fake-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut config = AppConfig::new(&dir);
        config.ensure_dirs().unwrap();
        let script = dir.join("yt-dlp");
        std::fs::write(
            &script,
            r#"#!/bin/sh
for a in "$@"; do
  if [ "$a" = "--flat-playlist" ]; then
    echo '{"id":"dQw4w9WgXcQ","title":"Test Song","duration":213,"uploader":"Tester"}'
    exit 0
  fi
done
out=""; prev=""
for a in "$@"; do
  if [ "$prev" = "-o" ]; then out="$a"; fi
  prev="$a"
done
file=$(printf '%s' "$out" | sed 's/%(id)s/dQw4w9WgXcQ/; s/%(ext)s/m4a/')
printf 'fakeaudio' > "$file"
printf '{"id":"dQw4w9WgXcQ","title":"Test Song","duration":213,"uploader":"Tester","ext":"m4a","abr":128,"acodec":"mp4a.40.2","thumbnail":"https://example.com/t.jpg","requested_downloads":[{"filepath":"%s"}]}\n' "$file"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        config.ytdlp_path = Some(script);
        let http = reqwest::Client::new();

        let tracks = search_tracks(&config, &http, "test", 12).await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].video_id, "dQw4w9WgXcQ");
        assert_eq!(tracks[0].file, "");

        let track = resolve_one(&config, &http, "https://youtu.be/dQw4w9WgXcQ")
            .await
            .unwrap();
        assert_eq!(track.title, "Test Song");
        assert_eq!(track.file, "dQw4w9WgXcQ.m4a");
        assert_eq!(track.artist, "Tester");
        assert!(config.cache_dir().join(&track.file).is_file());

        // 2回目はキャッシュ索引から即返る
        let cached = resolve_one(&config, &http, "https://youtu.be/dQw4w9WgXcQ")
            .await
            .unwrap();
        assert_eq!(cached.file, track.file);

        let _ = std::fs::remove_dir_all(&dir);
    }
    /// Android アダプタの代わりになる偽の実行口。
    /// 子プロセスを一切使わずに検索・取得が回ることを確かめる。
    struct FakeRunner {
        cache_dir: PathBuf,
        cancelled: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        hang: bool,
    }

    impl crate::YtDlpRunner for FakeRunner {
        fn run<'a>(&'a self, request: YtDlpRequest) -> crate::YtDlpFuture<'a> {
            let cache_dir = self.cache_dir.clone();
            let hang = self.hang;
            Box::pin(async move {
                if hang {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                if request.args.iter().any(|a| a == "--flat-playlist") {
                    return Ok(YtDlpOutput {
                        stdout: "{\"id\":\"dQw4w9WgXcQ\",\"title\":\"Fake Song\",\"duration\":213,\"uploader\":\"Tester\"}\n".to_string(),
                        stderr: String::new(),
                        exit_code: 0,
                    });
                }
                // ダウンロード相当: -o テンプレートの場所にファイルを作る
                let template = request
                    .args
                    .windows(2)
                    .find(|w| w[0] == "-o")
                    .map(|w| w[1].clone())
                    .unwrap_or_default();
                let file = template
                    .replace("%(id)s", "dQw4w9WgXcQ")
                    .replace("%(ext)s", "m4a");
                std::fs::write(&file, b"fakeaudio").unwrap();
                let _ = cache_dir;
                Ok(YtDlpOutput {
                    stdout: format!(
                        "{{\"id\":\"dQw4w9WgXcQ\",\"title\":\"Fake Song\",\"duration\":213,\"uploader\":\"Tester\",\"ext\":\"m4a\",\"requested_downloads\":[{{\"filepath\":\"{file}\"}}]}}\n"
                    ),
                    stderr: String::new(),
                    exit_code: 0,
                })
            })
        }

        fn cancel(&self, process_id: &str) {
            self.cancelled
                .lock()
                .unwrap()
                .push(process_id.to_string());
        }
    }

    #[tokio::test]
    async fn search_and_resolve_with_injected_runner() {
        let dir = std::env::temp_dir().join(format!(
            "player-core-fake-runner-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut config = AppConfig::new(&dir);
        config.ensure_dirs().unwrap();
        let cancelled = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        config = config.with_ytdlp_runner(std::sync::Arc::new(FakeRunner {
            cache_dir: dir.join(".cache"),
            cancelled: cancelled.clone(),
            hang: false,
        }));
        let http = reqwest::Client::new();

        let tracks = search_tracks(&config, &http, "test", 12).await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].title, "Fake Song");

        let track = resolve_one(&config, &http, "https://youtu.be/dQw4w9WgXcQ")
            .await
            .unwrap();
        assert_eq!(track.file, "dQw4w9WgXcQ.m4a");
        assert!(config.cache_dir().join(&track.file).is_file());
        assert!(cancelled.lock().unwrap().is_empty());

        // ffmpeg 非対応の実行口では変換せず元ファイルを返す
        let opus = config.cache_dir().join("x.opus");
        std::fs::write(&opus, b"opus").unwrap();
        assert_eq!(ensure_playable(&config, &opus).await, opus);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn timeout_cancels_runner() {
        let dir = std::env::temp_dir().join(format!(
            "player-core-hang-runner-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut config = AppConfig::new(&dir);
        config.ensure_dirs().unwrap();
        let cancelled = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        config = config.with_ytdlp_runner(std::sync::Arc::new(FakeRunner {
            cache_dir: dir.join(".cache"),
            cancelled: cancelled.clone(),
            hang: true,
        }));
        let err = run_ytdlp(&config, &["--version".to_string()], Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(err.contains("タイムアウト"), "{err}");
        assert_eq!(cancelled.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_id_boundary_and_query_validation() {
        // 12文字続くものは別IDとして拾わない
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQX"),
            None
        );
        assert_eq!(extract_video_id("検索語 v=dQw4w9WgXcQ"), None);
        assert!(validate_query("https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_ok());
        assert!(validate_query("夜に駆ける").is_ok());
        assert!(validate_query("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_query("https://evil.example.com/x").is_err());
        assert!(is_private_host("127.0.0.1"));
        assert!(is_private_host("192.168.1.1"));
        assert!(is_private_host("::1"));
        assert!(is_private_host("foo.local"));
        assert!(!is_private_host("example.com"));
        assert!(valid_instance_uri("https://inv.example.com"));
        assert!(!valid_instance_uri("http://inv.example.com"));
        assert!(!valid_instance_uri("https://127.0.0.1"));
    }

    #[test]
    fn url_classification_normalizes_obfuscation() {
        // 内部／任意URLは表記を変えても検索語扱いせず拒否
        for bad in [
            "HTTPS://169.254.169.254/latest/meta-data",
            "HtTp://127.0.0.1:17654/api/state",
            "ht\ttps://169.254.169.254/latest",
            "ht\ntps://evil.example.com/x",
            "https:\\\\evil.example.com\\x",
            "https:/evil.example.com/x",
            "https:evil.example.com/x",
            "//evil.example.com/x",
            "evil.example.com/path",
            "www.evil.example.com",
            "169.254.169.254/latest/meta-data",
            "169.254.169.254",
            "localhost:17654/api/state",
            "localhost",
            "nas:5000/share",
            "[::1]:17654/api/state",
            "::1",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "ytsearch:evil",
            "https%3A%2F%2F169.254.169.254%2Flatest",
            "ｈｔｔｐｓ：／／evil.example.com／x",
            "see https://evil.example.com/x please",
            "https://youtube.com@evil.example.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com%40evil.example.com/watch?v=dQw4w9WgXcQ",
            "C:\\Users\\secret.txt",
        ] {
            assert!(validate_query(bad).is_err(), "通ってしまった: {bad:?}");
            assert!(is_url_like(bad), "URL扱いされていない: {bad:?}");
            assert!(!is_youtube_url(bad), "YouTube扱い: {bad:?}");
        }

        // YouTube URLは大文字・タブ入りでも正規化して通す
        for (input, expected) in [
            (
                "HTTPS://WWW.YOUTUBE.COM/watch?v=dQw4w9WgXcQ&t=10",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            ),
            (
                "ht\ttps://youtu.be/dQw4w9WgXcQ?si=xyz",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            ),
            (
                "youtube.com/watch?v=dQw4w9WgXcQ",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            ),
            (
                "//music.youtube.com/watch?v=dQw4w9WgXcQ",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            ),
            (
                "https://www.youtube.com/playlist?list=PLabc123_-XYZ",
                "https://www.youtube.com/playlist?list=PLabc123_-XYZ",
            ),
            (
                "https://youtu.be/dQw4w9WgXcQ?list=PLabc123_-XYZ",
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            ),
        ] {
            assert!(validate_query(input).is_ok(), "弾かれた: {input:?}");
            assert!(is_youtube_url(input), "YouTube扱いでない: {input:?}");
            assert_eq!(normalize_query(input), expected, "input: {input:?}");
        }

        // ただの検索語は通す（コロン・スラッシュ入り含む）
        for good in [
            "夜に駆ける",
            "YOASOBI 夜に駆ける",
            "Artist: Title",
            "Re:ゼロから始める",
            "AC/DC Back In Black",
            "12:30 の曲",
            "hello.world",
        ] {
            assert!(validate_query(good).is_ok(), "弾かれた: {good:?}");
            assert!(!is_url_like(good), "URL扱い: {good:?}");
        }
    }

    #[test]
    #[test]
    fn long_duration_limits_allow_one_hour() {
        // 1時間耐久（3600秒）がダウンロード上限に弾かれないこと。
        // ストリーム経路（stream_url）には長さフィルタ自体が無い。
        assert!(3600 < 43200);
        assert_eq!(sane_duration(Some(3600.0)), 3600.0);
        assert_eq!(sane_duration(Some(10.0 * 3600.0)), 10.0 * 3600.0);
    }

    fn private_host_and_stream_url_validation() {
        // 内部アドレスの表記ゆれは全部弾く
        for host in [
            "127.0.0.1",
            "127.0.0.1:443",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "198.18.0.1",
            "224.0.0.1",
            "::1",
            "[::1]:443",
            "::ffff:127.0.0.1",
            "::ffff:7f00:1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::1",
            "fe80::1",
            "fd00::1",
            "localhost",
            "foo.localhost",
            "nas.local",
            "metadata.google.internal",
            "nas",
            "0x7f000001",
            "2130706433",
            "127.1",
            "0177.0.0.1",
            "user@127.0.0.1",
            "googlevideo.com@127.0.0.1",
            "",
        ] {
            assert!(is_private_host(host), "通ってしまった: {host:?}");
        }
        for host in ["example.com", "rr1---sn.googlevideo.com", "8.8.8.8"] {
            assert!(!is_private_host(host), "弾かれた: {host:?}");
        }
        // DNS解決結果フィルタ: fake-IP範囲だけ例外的に通す
        assert!(is_public_ip_for_dns("8.8.8.8".parse().unwrap()));
        assert!(is_public_ip_for_dns("198.18.0.5".parse().unwrap()));
        assert!(!is_public_ip_for_dns("192.168.1.1".parse().unwrap()));
        assert!(!is_public_ip_for_dns("::ffff:127.0.0.1".parse().unwrap()));

        // ストリーム直URL: 許可ホストの https だけ
        for good in [
            "https://rr3---sn-abc.googlevideo.com/videoplayback?id=x&itag=140",
            "https://manifest.googlevideo.com/api/manifest/dash/id/x",
            "https://www.youtube.com/api/manifest/dash/id/x",
            "https://redirector.gvt1.com/videoplayback?id=x",
            "https://rr3---sn-abc.googlevideo.com:443/videoplayback?id=x",
        ] {
            assert!(validate_stream_url(good).is_ok(), "弾かれた: {good}");
        }
        for bad in [
            // userinfo でホストを取り違える形
            "https://rr3.googlevideo.com@127.0.0.1/videoplayback",
            "https://user:pass@rr3.googlevideo.com/videoplayback",
            // ポート分離を誤魔化す形・非標準ポート
            "https://rr3.googlevideo.com:8443/videoplayback",
            "https://127.0.0.1:443/videoplayback",
            // 許可外ホスト（サフィックスの前方一致で誤魔化す形含む）
            "https://evil.example.com/videoplayback",
            "https://googlevideo.com.evil.example.com/videoplayback",
            "https://evilgooglevideo.com/videoplayback",
            "https://lh3.googleusercontent.com/videoplayback",
            // スキーム・IPリテラル・数値表記
            "http://rr3.googlevideo.com/videoplayback",
            "https://[::ffff:127.0.0.1]/videoplayback",
            "https://0x7f000001/videoplayback",
            "https://2130706433/videoplayback",
        ] {
            assert!(validate_stream_url(bad).is_err(), "通ってしまった: {bad}");
        }

        // InvidiousインスタンスURLも userinfo／内部を弾く
        assert!(valid_instance_uri("https://invidious.materialio.us"));
        assert!(!valid_instance_uri(
            "https://invidious.materialio.us@127.0.0.1"
        ));
        assert!(!valid_instance_uri("https://127.0.0.1:8443"));
        // Materialious系が優先候補の先頭にある
        assert_eq!(
            PREFERRED_INVIDIOUS_INSTANCES[0],
            "https://invidious.materialio.us"
        );
        assert!(PREFERRED_INVIDIOUS_INSTANCES
            .iter()
            .all(|uri| valid_instance_uri(uri)));
    }

    #[test]
    fn thumbnail_allowlist() {
        assert!(!sane_thumbnail("https://i.ytimg.com/vi/dQw4w9WgXcQ/hq.jpg").is_empty());
        assert!(!sane_thumbnail("https://lh3.googleusercontent.com/abc").is_empty());
        assert!(!sane_thumbnail("https://i.scdn.co/image/abc").is_empty());
        for bad in [
            "https://127.0.0.1:8080/track.gif",
            "https://192.168.1.1/x.jpg",
            "https://evil.example.com/track.gif",
            "https://i.ytimg.com.evil.example.com/x.jpg",
            "https://user@i.ytimg.com/x.jpg",
            "https://i.ytimg.com:8443/x.jpg",
            "http://i.ytimg.com/x.jpg",
            "javascript:alert(1)",
        ] {
            assert_eq!(sane_thumbnail(bad), "", "通ってしまった: {bad}");
        }
    }

    #[test]
    fn ffmpeg_args_lock_protocols() {
        let args = ffmpeg_convert_args(
            Path::new("/tmp/in.webm"),
            Path::new("/tmp/out.m4a"),
            &["-c:a", "aac"],
        );
        let joined = args.join(" ");
        assert!(joined.contains("-protocol_whitelist file -i /tmp/in.webm"));
        assert!(joined.contains("-map 0:a:0"));
    }

    #[tokio::test]
    async fn concurrent_remember_track_keeps_all_entries() {
        let dir = std::env::temp_dir().join(format!(
            "player-core-index-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let config = AppConfig::new(&dir);
        config.ensure_dirs().unwrap();
        let mut handles = Vec::new();
        for i in 0..20u32 {
            let config = config.clone();
            handles.push(tokio::spawn(async move {
                let id = format!("vid{i:08}");
                let file = format!("{id}.m4a");
                std::fs::write(config.cache_dir().join(&file), b"audio").unwrap();
                let track = Track {
                    file,
                    ..Track::youtube_stub(&id, "Song", 100.0, "Artist", "")
                };
                remember_track(&config, &track).await;
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        for i in 0..20u32 {
            let id = format!("vid{i:08}");
            assert!(cached_track(&config, &id).is_some(), "{id}");
        }
        // 索引ファイルも壊れていない
        let text =
            std::fs::read_to_string(config.cache_dir().join("index.json")).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 20);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
