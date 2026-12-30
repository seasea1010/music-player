//! 歌詞取得クレート。
//!
//! Python版（disco-apple-player/player.py）の歌詞取得を移植したもの。
//! LRCLIB / Musixmatch / NetEase / Kugou / QQ Music / Kuwo / YouTube字幕 /
//! Genius / VocaDB系 / Uta-Net / J-Lyric.net / PetitLyrics / lyrics.ovh /
//! AZLyrics / Vagalume / Letras / YouTube概要欄 を並行に試し、
//! 同期歌詞を優先して返す。指定ソースで取れなければ他ソースへは切り替えず、
//! 結果なしを返す（指定を効かせるため）。
//! Whisper文字起こしは移植していない。

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

// ===== 公開型 =====

/// 歌詞を探す対象の曲。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrackInput {
    /// 動画タイトル等（必須）。
    pub title: String,
    /// 歌手名（分かれば）。
    #[serde(default)]
    pub artist: String,
    /// 曲名（分かれば。空なら title から推定する）。
    #[serde(default)]
    pub track: String,
    /// 再生時間（秒）。0 なら不明。
    #[serde(default)]
    pub duration: f64,
    /// YouTube の動画ID（字幕取得に使う）。
    #[serde(default)]
    pub video_id: Option<String>,
    /// YouTube 概要欄（概要欄歌詞に使う）。
    #[serde(default)]
    pub description: Option<String>,
}

/// 同期歌詞の1行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LyricLine {
    pub time: f64,
    pub text: String,
}

/// 歌詞取得結果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LyricsResult {
    /// 同期歌詞（無ければ空）。
    pub lines: Vec<LyricLine>,
    /// プレーン歌詞。
    pub plain: String,
    pub track: String,
    pub artist: String,
    /// 取得元（"LRCLIB" など）。
    pub provider: String,
}

/// YouTube字幕トラック。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptionTrack {
    /// "manual:ja" / "auto:ja" 形式。source に "captions:<id>" で渡す。
    pub id: String,
    pub name: String,
    pub lang: String,
    pub auto: bool,
}

// ===== 内部コンテキスト =====

#[derive(Debug, Clone)]
struct Ctx {
    title: String,
    artist: String,
    track: String,
    duration: f64,
    video_id: Option<String>,
    description: Option<String>,
}

fn cap_input(s: &str, max_chars: usize, keep_newlines: bool) -> String {
    s.chars()
        .filter(|c| {
            (!c.is_control() || (keep_newlines && *c == '\n'))
                && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

impl Ctx {
    fn from_input(input: &TrackInput) -> Self {
        // 外部送信量と処理量の上限。曲名・歌手名は300字、概要欄は2万字まで。
        let title = cap_input(&input.title, 300, false);
        let artist_in = cap_input(&input.artist, 300, false);
        let track_in = cap_input(&input.track, 300, false);
        let (artist, track) = lyrics_meta(&title, &artist_in, &track_in);
        Ctx {
            title,
            artist: cap_input(&artist, 300, false),
            track: cap_input(&track, 300, false),
            duration: if input.duration.is_finite() && input.duration > 0.0 {
                input.duration.min(6.0 * 3600.0)
            } else {
                0.0
            },
            video_id: input
                .video_id
                .clone()
                .filter(|v| valid_video_id(v)),
            description: input
                .description
                .as_deref()
                .map(|d| cap_input(d, 20_000, true))
                .filter(|d| !d.is_empty()),
        }
    }
    fn query_track_artist(&self) -> String {
        format!("{} {}", self.track, self.artist).trim().to_string()
    }
    fn query_artist_track(&self) -> String {
        format!("{} {}", self.artist, self.track).trim().to_string()
    }
}

// ===== 共通ヘルパー =====

/// プライベートIP・ループバック・内部ホスト名かどうか。
/// リダイレクト先や応答中URLが内部アドレスへ向いていたら開かないために使う。
/// 公開ホスト名がDNSで内部IPへ解決されるケース（DNSリバインディング）は
/// ここでは判定できない。
fn ipv4_is_internal(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_documentation()
        || o[0] == 0 // 0.0.0.0/8
        || (o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // ベンチマーク 198.18.0.0/15
        || o[0] >= 240 // 240.0.0.0/4（予約）
}

fn ipv6_is_internal(ip: std::net::Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return ipv4_is_internal(v4);
    }
    let seg = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
        || (seg[0] == 0x2001 && seg[1] == 0x0db8) // ドキュメント用
        || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0) // 100::/64 破棄専用
}

fn host_is_internal(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(&host);
    if host.is_empty() {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return ipv4_is_internal(ip);
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        return ipv6_is_internal(ip);
    }
    // ドットの無い単一ラベルや内部向けサフィックスは内部ホストとみなす
    !host.contains('.')
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host.ends_with(".intranet")
        || host.ends_with(".lan")
        || host.ends_with(".home.arpa")
        || host.ends_with(".corp")
        || host.ends_with(".home")
}

/// 外部送信先の許可リスト（ホストサフィックス）。初期URLもリダイレクト先も
/// ここ以外へは送らない。応答中URLやリダイレクトで未知の第三者・内部
/// アドレスへ曲情報やCookieが漏れる経路を塞ぐ。
const ALLOWED_HOST_SUFFIXES: &[&str] = &[
    "lrclib.net",
    "musixmatch.com",
    "music.163.com",
    "youtube.com",
    "googlevideo.com",
    "lyrics.ovh",
    "genius.com",
    "azlyrics.com",
    "kugou.com",
    "y.qq.com",
    "kuwo.cn",
    "vocadb.net",
    "touhoudb.com",
    "utaitedb.net",
    "uta-net.com",
    "j-lyric.net",
    "petitlyrics.com",
    "vagalume.com.br",
    "letras.mus.br",
];

fn host_allowed(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    !host_is_internal(&host)
        && ALLOWED_HOST_SUFFIXES
            .iter()
            .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

/// 送信前検証: https・許可ホスト・userinfo無し・標準ポートのみ。
/// 文字列分割ではなくURLパーサで判定する（バックスラッシュ等で
/// パーサと判定がずれる SSRF バイパスを防ぐ）。
fn validate_outgoing_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && matches!(parsed.port(), None | Some(443))
        && parsed.host_str().map(host_allowed).unwrap_or(false)
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .https_only(true)
            .user_agent(BROWSER_UA)
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            // https へのリダイレクトだけ追う（平文への格下げを防ぐ）
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.url().scheme() != "https" {
                    attempt.error("redirect to non-https blocked")
                } else if !attempt.url().username().is_empty()
                    || attempt.url().password().is_some()
                    || !matches!(attempt.url().port(), None | Some(443))
                    || !attempt.url().host_str().map(host_allowed).unwrap_or(false)
                {
                    // 許可リスト外（内部アドレス・未知の第三者）への
                    // リダイレクトを止める。Referer等の漏れも防ぐ。
                    attempt.error("redirect to non-allowlisted host blocked")
                } else if attempt.previous().len() >= 5 {
                    attempt.error("too many redirects")
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .unwrap_or_else(|_| {
                reqwest::Client::builder()
                    .https_only(true)
                    .timeout(Duration::from_secs(10))
                    .connect_timeout(Duration::from_secs(5))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .expect("HTTPクライアントを構築できない")
            })
    })
}

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

fn decode_bytes(
    bytes: &[u8],
    charset: Option<&str>,
    fallback: Option<&'static encoding_rs::Encoding>,
) -> String {
    if let Some(label) = charset {
        if let Some(enc) =
            encoding_rs::Encoding::for_label(label.trim().trim_matches('"').as_bytes())
        {
            return enc.decode(bytes).0.into_owned();
        }
    }
    if let Some((enc, _)) = encoding_rs::Encoding::for_bom(bytes) {
        return enc.decode(bytes).0.into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => fallback
            .unwrap_or(encoding_rs::SHIFT_JIS)
            .decode(bytes)
            .0
            .into_owned(),
    }
}

struct HttpResponse {
    body: String,
    /// Set-Cookie の name=value ペア（セッション引き継ぎ用）。
    cookies: Vec<(String, String)>,
}

async fn read_response(
    mut resp: reqwest::Response,
    fallback: Option<&'static encoding_rs::Encoding>,
) -> Option<HttpResponse> {
    if !resp.status().is_success() {
        return None;
    }
    if resp
        .content_length()
        .map(|n| n as usize > MAX_RESPONSE_BYTES)
        .unwrap_or(false)
    {
        return None;
    }
    let charset = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| {
            ct.split(';').skip(1).find_map(|part| {
                part.trim()
                    .strip_prefix("charset=")
                    .map(|c| c.to_string())
            })
        });
    let cookies: Vec<(String, String)> = resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| {
            let pair = v.split(';').next()?.trim();
            let (name, value) = pair.split_once('=')?;
            let (name, value) = (name.trim(), value.trim());
            // Cookieヘッダへそのまま戻すため、注入材料になる形は捨てる
            let name_ok = !name.is_empty()
                && name.len() <= 64
                && name.chars().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, '!' | '#' | '$' | '%' | '&' | '\'' | '*' | '+' | '-' | '.' | '^' | '_' | '`' | '|' | '~')
                });
            let value_ok = value.len() <= 1024
                && value
                    .chars()
                    .all(|c| ('!'..='~').contains(&c) && c != ';' && c != ',');
            (name_ok && value_ok).then(|| (name.to_string(), value.to_string()))
        })
        .take(20)
        .collect();
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(HttpResponse {
        body: decode_bytes(&bytes, charset.as_deref(), fallback),
        cookies,
    })
}

async fn http_get_full(
    url: &str,
    headers: &[(&str, &str)],
    fallback: Option<&'static encoding_rs::Encoding>,
) -> Option<HttpResponse> {
    if !validate_outgoing_url(url) {
        return None;
    }
    let mut req = client().get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    read_response(req.send().await.ok()?, fallback).await
}

async fn http_get(url: &str, headers: &[(&str, &str)]) -> Option<String> {
    http_get_enc(url, headers, None).await
}

async fn http_get_enc(
    url: &str,
    headers: &[(&str, &str)],
    fallback: Option<&'static encoding_rs::Encoding>,
) -> Option<String> {
    Some(http_get_full(url, headers, fallback).await?.body)
}

async fn http_post_form_full(
    url: &str,
    headers: &[(&str, &str)],
    form: &[(&str, &str)],
) -> Option<HttpResponse> {
    if !validate_outgoing_url(url) {
        return None;
    }
    let mut req = client()
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_encode(form));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    read_response(req.send().await.ok()?, None).await
}

async fn http_post_form(
    url: &str,
    headers: &[(&str, &str)],
    form: &[(&str, &str)],
) -> Option<String> {
    Some(http_post_form_full(url, headers, form).await?.body)
}

async fn http_post_json(url: &str, body: &Value) -> Option<Value> {
    if !validate_outgoing_url(url) {
        return None;
    }
    let resp = client()
        .post(url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .ok()?;
    let text = read_response(resp, None).await?.body;
    serde_json::from_str(&text).ok()
}

async fn http_json(url: &str, headers: &[(&str, &str)]) -> Option<Value> {
    serde_json::from_str(&http_get(url, headers).await?).ok()
}

/// 応答中URLを開く前の検証。https かつ許可ホスト（サフィックス一致）のみ。
fn url_allowed(url: &str, allowed_suffixes: &[&str]) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.port(), None | Some(443))
    {
        return false;
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    if host_is_internal(&host) {
        return false;
    }
    allowed_suffixes
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

fn cmp_f64(a: f64, b: f64) -> std::cmp::Ordering {
    a.total_cmp(&b)
}

/// スコアを1回だけ計算して降順ソート（比較のたびの再計算を避ける）。
fn sort_by_score_desc<T>(items: &mut Vec<T>, score: impl Fn(&T) -> f64) {
    let mut scored: Vec<(f64, usize)> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let v = score(item);
            (if v.is_finite() { v } else { f64::MIN }, i)
        })
        .collect();
    scored.sort_by(|a, b| cmp_f64(b.0, a.0));
    let mut taken: Vec<Option<T>> = items.drain(..).map(Some).collect();
    items.extend(scored.into_iter().map(|(_, i)| taken[i].take().unwrap()));
}

/// URLパーセントエンコード（quote 相当）。
fn enc(s: &str) -> String {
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

fn form_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v).replace("%20", "+")))
        .collect::<Vec<_>>()
        .join("&")
}

fn query_encode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn unescape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        if let Some(end) = tail.find(';').filter(|e| *e <= 10) {
            let entity = &tail[1..end];
            let decoded = match entity {
                "amp" => Some("&".to_string()),
                "lt" => Some("<".to_string()),
                "gt" => Some(">".to_string()),
                "quot" => Some("\"".to_string()),
                "apos" | "#39" => Some("'".to_string()),
                "nbsp" => Some(" ".to_string()),
                _ => {
                    if let Some(hex) = entity.strip_prefix("#x").or(entity.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16)
                            .ok()
                            .and_then(char::from_u32)
                            .map(|c| c.to_string())
                    } else if let Some(dec) = entity.strip_prefix('#') {
                        dec.parse::<u32>()
                            .ok()
                            .and_then(char::from_u32)
                            .map(|c| c.to_string())
                    } else {
                        None
                    }
                }
            };
            if let Some(d) = decoded {
                out.push_str(&d);
                rest = &tail[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

/// 開きタグにマッチする要素の内側を、入れ子を数えて取り出す。
/// 正規表現の非貪欲マッチだと入れ子 div の最初の閉じタグで切れてしまうため。
fn extract_elements(html: &str, open_re: &Regex, tag: &str) -> Vec<String> {
    let open_tag = Regex::new(&format!(r"(?i)<{tag}(\s|>|/>)")).unwrap();
    let close_tag = Regex::new(&format!(r"(?i)</{tag}\s*>")).unwrap();
    let mut out = Vec::new();
    // 悪意あるページで開きタグ大量×末尾走査の二乗時間にならないよう上限を付ける
    for m in open_re.find_iter(html).take(32) {
        let Some(tag_end_rel) = html[m.start()..].find('>') else {
            continue;
        };
        let inner_start = m.start() + tag_end_rel + 1;
        if html[m.start()..inner_start].ends_with("/>") {
            continue;
        }
        let mut depth = 1i32;
        let mut pos = inner_start;
        let mut inner_end = None;
        let scan_limit = html.len().min(inner_start.saturating_add(1_000_000));
        while pos < scan_limit {
            let mut limit = scan_limit;
            while limit > pos && !html.is_char_boundary(limit) {
                limit -= 1;
            }
            let next_open = open_tag.find(&html[pos..limit]).map(|mm| pos + mm.start());
            let next_close = close_tag.find(&html[pos..limit]).map(|mm| pos + mm.start());
            match (next_open, next_close) {
                (Some(o), Some(c)) if o < c => {
                    depth += 1;
                    pos = o + tag.len() + 1;
                }
                (_, Some(c)) => {
                    depth -= 1;
                    if depth == 0 {
                        inner_end = Some(c);
                        break;
                    }
                    pos = c + tag.len() + 2;
                }
                _ => break,
            }
        }
        if let Some(end) = inner_end {
            out.push(html[inner_start..end].to_string());
        }
        if out.len() >= 20 {
            break;
        }
    }
    out
}

fn strip_tags(fragment: &str) -> String {
    static DANGEROUS: OnceLock<Regex> = OnceLock::new();
    static DANGEROUS_UNCLOSED: OnceLock<Regex> = OnceLock::new();
    let dangerous = DANGEROUS.get_or_init(|| {
        Regex::new(r"(?is)<(script|style|noscript|iframe|object|embed|template|svg|math)\b[^>]*>.*?</(script|style|noscript|iframe|object|embed|template|svg|math)\s*>").unwrap()
    });
    let dangerous_unclosed = DANGEROUS_UNCLOSED.get_or_init(|| {
        Regex::new(r"(?is)<(script|style|noscript|iframe|object|embed|template|svg|math)\b[^>]*>.*$").unwrap()
    });
    let fragment_owned;
    let fragment = if dangerous.is_match(fragment) || dangerous_unclosed.is_match(fragment) {
        fragment_owned = dangerous_unclosed
            .replace_all(&dangerous.replace_all(fragment, " "), " ")
            .into_owned();
        &fragment_owned
    } else {
        fragment
    };
    static BR: OnceLock<Regex> = OnceLock::new();
    static CLOSE: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    let br = BR.get_or_init(|| Regex::new(r"(?i)<br\s*/?>").unwrap());
    let close = CLOSE.get_or_init(|| Regex::new(r"(?i)</(div|p|li)>").unwrap());
    let tag = TAG.get_or_init(|| Regex::new(r"<[^>]+>").unwrap());
    let s = br.replace_all(fragment, "\n");
    let s = close.replace_all(&s, "\n");
    unescape_html(&tag.replace_all(&s, ""))
}

/// 検索しやすいようにタイトルから飾りを外す。
/// 括弧の中身は「official / MV」等の飾りのときだけ外し、曲名の一部
/// （Remix 名や副題）は残す。アポストロフィやハイフンも壊さない。
fn clean_title(title: &str) -> String {
    static BRACKET: OnceLock<Regex> = OnceLock::new();
    static DECOR: OnceLock<Regex> = OnceLock::new();
    static SUFFIX: OnceLock<Regex> = OnceLock::new();
    static SPACE: OnceLock<Regex> = OnceLock::new();
    let bracket =
        BRACKET.get_or_init(|| Regex::new(r"[\[【(（]([^\]】)）]*)[\]】)）]").unwrap());
    let decor = DECOR.get_or_init(|| {
        Regex::new(r"(?i)official|music\s*video|lyric\s*video|\bmv\b|\bpv\b|audio|visualizer|remaster|hd|4k|full\s*ver|short\s*ver|teaser|trailer|歌ってみた|踊ってみた|弾いてみた|叩いてみた|cover\s*ver").unwrap()
    });
    let suffix = SUFFIX.get_or_init(|| {
        Regex::new(r"(?i)[\s\-–—|/]*(official\s*(music\s*)?(video|audio)|music\s*video|lyric\s*video|official\s*mv|\bmv\b|\bpv\b)\s*$").unwrap()
    });
    let space = SPACE.get_or_init(|| Regex::new(r"\s+").unwrap());
    let t = bracket.replace_all(title, |caps: &regex::Captures| {
        let inner = caps[1].trim();
        if inner.is_empty() || decor.is_match(inner) {
            " ".to_string()
        } else {
            format!(" {inner} ")
        }
    });
    let t = suffix.replace_all(&t, " ");
    static FEAT: OnceLock<Regex> = OnceLock::new();
    let feat = FEAT.get_or_init(|| {
        // "with" は曲名の一部（Stay With Me 等）なので除去対象にしない。
        // 語頭境界も要求し Defeat のような語を壊さない。
        Regex::new(r"(?i)[\s(\[]+(feat|ft|featuring)\.?\s+.+$").unwrap()
    });
    let t = feat.replace_all(&t, " ");
    let t = t.trim().trim_matches(['-', '–', '—', '|', '/']).trim();
    space.replace_all(t, " ").trim().to_string()
}

/// 同期歌詞（LRC形式）を [{time, text}, ...] に変換。
/// 複数タイムスタンプ・[offset:]・[mm:ss:xx] 形式に対応。
fn parse_lrc(text: &str) -> Vec<LyricLine> {
    static TAG: OnceLock<Regex> = OnceLock::new();
    static OFFSET: OnceLock<Regex> = OnceLock::new();
    let tag = TAG.get_or_init(|| Regex::new(r"\[(\d+):(\d{1,2})(?:[.:](\d{1,3}))?\]").unwrap());
    let offset_re =
        OFFSET.get_or_init(|| Regex::new(r"(?i)\[offset:\s*([+-]?\d+)\s*\]").unwrap());
    let offset_ms: f64 = offset_re
        .captures(text)
        .and_then(|c| c[1].parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .clamp(-60_000.0, 60_000.0);
    let mut lines = Vec::new();
    for raw in text.lines() {
        if lines.len() >= 5_000 {
            break;
        }
        let raw = raw.trim();
        let mut times = Vec::new();
        let mut rest = raw;
        while let Some(c) = tag.captures(rest) {
            if c.get(0).unwrap().start() != 0 {
                break;
            }
            let min: f64 = c[1].parse().unwrap_or(0.0);
            let sec: f64 = c[2].parse().unwrap_or(0.0);
            let frac: f64 = c
                .get(3)
                .map(|m| {
                    let digits = m.as_str();
                    let v: f64 = digits.parse().unwrap_or(0.0);
                    v / 10f64.powi(digits.len() as i32)
                })
                .unwrap_or(0.0);
            if sec < 60.0 {
                times.push((min * 60.0 + sec + frac - offset_ms / 1000.0).max(0.0));
            }
            rest = &rest[c.get(0).unwrap().end()..];
        }
        let body: String = rest.trim().chars().take(1_000).collect();
        // 1行に大量のタイムスタンプを付けて複製で膨らませる入力を止める
        for time in times.into_iter().take(16) {
            if lines.len() >= 5_000 {
                break;
            }
            lines.push(LyricLine {
                time,
                text: body.clone(),
            });
        }
    }
    lines.sort_by(|a, b| cmp_f64(a.time, b.time));
    lines
}

fn is_credit_line(text: &str) -> bool {
    static CREDIT: OnceLock<Regex> = OnceLock::new();
    let credit = CREDIT.get_or_init(|| {
        Regex::new(r"(?i)^[\[【(（]?\s*(作詞|作曲|編曲|制作|出品|演唱|歌手|原唱|翻唱|混音|母带|母帶|录音|錄音|和声|和聲|吉他|贝斯|貝斯|鼓|钢琴|鋼琴|弦乐|弦樂|监制|監製|企划|企劃|统筹|統籌|发行|發行|版权|版權|OP|ED|词|詞|曲|编曲|編曲|制作人|作词|作曲|编曲|演唱|プロデュース|lyrics?\s+by|written\s+by|composed\s+by|music\s+by|words\s+by|produced\s+by|arranged\s+by|performed\s+by|vocals?\s+by)\s*[:：]").unwrap()
    });
    credit.is_match(text.trim())
}

/// 同期歌詞の後片付け：空行・クレジット除去、重複排除、曲長超え除去。
fn clean_synced(lines: Vec<LyricLine>, duration: f64) -> Vec<LyricLine> {
    let mut out: Vec<LyricLine> = Vec::new();
    for ln in lines {
        let text: String = ln.text.trim().chars().take(1_000).collect();
        if text.is_empty() || is_credit_line(&text) {
            continue;
        }
        if !ln.time.is_finite() || ln.time < 0.0 {
            continue;
        }
        if duration > 0.0 && ln.time > duration + 30.0 {
            continue;
        }
        if out
            .last()
            .map(|l: &LyricLine| l.text == text && (l.time - ln.time).abs() < 0.01)
            .unwrap_or(false)
        {
            continue;
        }
        out.push(LyricLine {
            time: ln.time,
            text,
        });
        if out.len() >= 2000 {
            break;
        }
    }
    out
}

fn fold_char(c: char, out: &mut String) {
    // 全角英数→半角、カタカナ→ひらがな、アクセント付きラテン→素の文字
    let c = match c {
        '！'..='～' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
        'ァ'..='ヶ' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
        _ => c,
    };
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => out.push('e'),
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => out.push('i'),
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => out.push('o'),
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => out.push('u'),
        'ý' | 'ÿ' | 'ŷ' => out.push('y'),
        'ñ' | 'ń' | 'ņ' | 'ň' => out.push('n'),
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => out.push('c'),
        'ś' | 'ŝ' | 'ş' | 'š' => out.push('s'),
        'ź' | 'ż' | 'ž' => out.push('z'),
        'ŕ' | 'ř' => out.push('r'),
        'ĺ' | 'ļ' | 'ľ' | 'ł' => out.push('l'),
        'ğ' | 'ĝ' | 'ġ' | 'ģ' => out.push('g'),
        'ĥ' | 'ħ' => out.push('h'),
        'ĵ' => out.push('j'),
        'ķ' => out.push('k'),
        'ţ' | 'ť' | 'ŧ' => out.push('t'),
        'ď' | 'đ' | 'ð' => out.push('d'),
        'ß' => out.push_str("ss"),
        'æ' => out.push_str("ae"),
        'œ' => out.push_str("oe"),
        'þ' => out.push_str("th"),
        _ => {
            if c.is_alphanumeric() {
                out.push(c);
            }
        }
    }
}

fn norm_text(text: &str) -> String {
    let mut out = String::new();
    for c in text.to_lowercase().chars() {
        fold_char(c, &mut out);
    }
    out
}

/// difflib.SequenceMatcher.ratio() の近似（LCSベース）。
/// 部分一致でも即1.0にはせず、長さ比で割り引く（短い曲名の誤マッチ防止）。
fn similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = norm_text(a).chars().take(200).collect();
    let b: Vec<char> = norm_text(b).chars().take(200).collect();
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let (a_str, b_str): (String, String) = (a.iter().collect(), b.iter().collect());
    if a_str.contains(&b_str) || b_str.contains(&a_str) {
        let (short, long) = if a.len() < b.len() {
            (a.len(), b.len())
        } else {
            (b.len(), a.len())
        };
        if short <= 2 {
            return 0.4;
        }
        return 0.5 + 0.4 * (short as f64 / long as f64);
    }
    let mut prev = vec![0usize; b.len() + 1];
    let mut cur = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            cur[j] = if a[i - 1] == b[j - 1] {
                prev[j - 1] + 1
            } else {
                prev[j].max(cur[j - 1])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
        cur.iter_mut().for_each(|v| *v = 0);
    }
    2.0 * prev[b.len()] as f64 / (a.len() + b.len()) as f64
}

/// 候補の再生時間（秒）が対象と25秒超ずれていたら別曲・別バージョンとして
/// 全ソース共通で棄却する。どちらか不明なら時間では棄却しない。
fn duration_diff(ctx: &Ctx, cand_duration: Option<f64>) -> Option<f64> {
    let cand = cand_duration.filter(|d| d.is_finite() && *d > 0.0)?;
    if ctx.duration > 0.0 {
        Some((cand - ctx.duration).abs())
    } else {
        None
    }
}

fn duration_ok(ctx: &Ctx, cand_duration: Option<f64>) -> bool {
    duration_diff(ctx, cand_duration).map_or(true, |diff| diff <= 25.0)
}

/// "歌手 - 曲名" / "曲名 - 歌手" 形式を左右に割る。
fn split_dash(s: &str) -> Option<(String, String)> {
    static SEP: OnceLock<Regex> = OnceLock::new();
    let sep = SEP.get_or_init(|| Regex::new(r"\s[-–—]\s").unwrap());
    let parts: Vec<&str> = sep.splitn(s, 2).collect();
    if parts.len() == 2 && !parts[0].trim().is_empty() && !parts[1].trim().is_empty() {
        Some((parts[0].trim().to_string(), parts[1].trim().to_string()))
    } else {
        None
    }
}

/// 短い曲名（正規化後1〜2文字）に版違いの接尾辞が付いただけの候補か。
/// 例: 「愛」に対する「愛 Live」。「愛のうた」のような別曲は通さない。
fn short_title_variant(track: &str, cand_track: &str) -> bool {
    let t = norm_text(&clean_title(track));
    let c = norm_text(&clean_title(cand_track));
    if t.is_empty() || t.chars().count() > 2 {
        return false;
    }
    let Some(extra) = c.strip_prefix(&t) else {
        return false;
    };
    matches!(
        extra,
        "live" | "remix" | "ver" | "version" | "acoustic" | "instrumental"
            | "karaoke" | "cover" | "edit" | "mix" | "remaster" | "short"
            | "full" | "tv" | "size" | "movie" | "original" | "demo"
            | "reprise" | "らいぶ" | "りみっくす" | "ばーじょん"
            | "あこーすてぃっく" | "いんすと" | "からおけ" | "かばー"
    )
}

/// 1つの解釈（曲名・歌手の組同士）でのマッチ判定。
fn match_one(
    track: &str,
    artist: &str,
    cand_track: &str,
    cand_artist: &str,
    dur_diff: Option<f64>,
) -> bool {
    if dur_diff.map_or(false, |diff| diff > 25.0) {
        return false;
    }
    let title_sim = similarity(&clean_title(track), &clean_title(cand_track));
    let artist_known = !artist.is_empty() && !cand_artist.is_empty();
    let artist_sim = if artist_known {
        similarity(artist, cand_artist)
            .max(similarity(&clean_title(artist), &clean_title(cand_artist)))
    } else {
        0.0
    };
    // 曲名完全一致はローマ字/かな表記違いの歌手でも通す
    // （例: 転生林檎 / ピノキオピー 対 PinocchioP）。
    // ただし歌手が極端に違い、かつ時間差も大きいものは別曲として棄却する。
    if title_sim >= 0.95 {
        // 歌手極端不一致＋時間差25秒超は冒頭の足切りで棄却済み。
        // それ以内は表記違いとして通す（プレーン取りこぼし防止。
        // 転生林檎/PinocchioP・22秒差プレーン採用が前提条件）。
        return true;
    }
    // 短い曲名は類似度が低く出やすいので、歌手がしっかり一致し
    // 版違い接尾辞だけの候補はゲートを緩める。
    if artist_known && artist_sim >= 0.85 && short_title_variant(track, cand_track) {
        return true;
    }
    if title_sim < 0.55 {
        return false;
    }
    if !artist_known {
        return title_sim >= 0.8;
    }
    title_sim >= 0.8 && artist_sim >= 0.35
        || title_sim >= 0.65 && artist_sim >= 0.6
}

/// 候補が対象曲らしいかの足切り（候補の再生時間が分かる版）。
/// 歌手が分かっていても「歌手 - 曲名」形式の分割を両側で試し、
/// どちらの解釈でも一致すれば通す。
fn match_ok_dur(
    ctx: &Ctx,
    cand_track: &str,
    cand_artist: &str,
    cand_duration: Option<f64>,
) -> bool {
    if !duration_ok(ctx, cand_duration) {
        return false;
    }
    let dur_diff = duration_diff(ctx, cand_duration);
    // 対象側の解釈: そのまま / 曲名欄の分割 / タイトルの分割
    let mut ctx_pairs: Vec<(String, String)> =
        vec![(ctx.track.clone(), ctx.artist.clone())];
    if let Some((left, right)) = split_dash(&ctx.track) {
        ctx_pairs.push((right.clone(), left.clone()));
        ctx_pairs.push((left, right));
    }
    if let Some((left, right)) = split_dash(&clean_title(&ctx.title)) {
        // タイトル分割は、どちらかが既知の曲名・歌手に近いときだけ使う
        // （無関係なタイトル分割で誤マッチを増やさない）
        let related = [&left, &right].iter().any(|side| {
            similarity(side, &ctx.track) >= 0.5
                || (!ctx.artist.is_empty() && similarity(side, &ctx.artist) >= 0.5)
        });
        if related {
            ctx_pairs.push((right.clone(), left.clone()));
            ctx_pairs.push((left, right));
        }
    }
    // 候補側の解釈: そのまま / 曲名欄の分割
    let mut cand_pairs: Vec<(String, String)> =
        vec![(cand_track.to_string(), cand_artist.to_string())];
    if let Some((left, right)) = split_dash(cand_track) {
        cand_pairs.push((right.clone(), left.clone()));
        cand_pairs.push((left, right));
    }
    if ctx_pairs.iter().any(|(track, artist)| {
        cand_pairs.iter().any(|(ct, ca)| {
            match_one(track, artist, ct, ca, dur_diff)
        })
    }) {
        return true;
    }
    // 候補の曲名欄に「曲名 歌手名」が連結されている形式（Kugou等）
    if !ctx.artist.is_empty() {
        let combined = norm_text(cand_track);
        let track_norm = norm_text(&clean_title(&ctx.track));
        let artist_norm = norm_text(&ctx.artist);
        if track_norm.chars().count() >= 2
            && artist_norm.chars().count() >= 2
            && combined.contains(&track_norm)
            && combined.contains(&artist_norm)
        {
            return true;
        }
    }
    false
}

fn match_ok(ctx: &Ctx, cand_track: &str, cand_artist: &str) -> bool {
    match_ok_dur(ctx, cand_track, cand_artist, None)
}

/// 検索結果リンクのアンカーテキストでの検証。空アンカーは不採用。
/// `query_included_artist` は検索クエリに歌手を含めたソース用で、
/// アンカーが曲名だけでも中程度の曲名一致を許す
/// （match_ok の「曲名0.65＋歌手0.6」相当を検索側の歌手条件で代替）。
/// 戻り値は並び替え用スコア。不採用なら None。
fn anchor_match_score(
    ctx: &Ctx,
    anchor: &str,
    query_included_artist: bool,
) -> Option<f64> {
    let anchor = anchor.trim();
    if anchor.is_empty() {
        return None;
    }
    if match_ok(ctx, anchor, "") {
        let title_sim = similarity(&clean_title(&ctx.track), &clean_title(anchor));
        return Some(1.0 + title_sim);
    }
    let title_sim = similarity(&clean_title(&ctx.track), &clean_title(anchor));
    if query_included_artist && !ctx.artist.is_empty() && title_sim >= 0.65 {
        return Some(title_sim);
    }
    None
}

/// 歌手名・曲名の推定（Python版 _lyrics_meta 相当）。
fn lyrics_meta(title: &str, artist_in: &str, track_in: &str) -> (String, String) {
    let mut artist = artist_in.to_string();
    let mut track = track_in.to_string();
    if track.is_empty() {
        if let Some((left, right)) = split_dash(title) {
            if artist.is_empty() {
                artist = left;
                track = clean_title(&right);
            } else {
                // 歌手が分かっていてもタイトル分割を試す。
                // 歌手に近い側を歌手側とみなし、反対側を曲名にする。
                let left_sim = similarity(&artist, &left);
                let right_sim = similarity(&artist, &right);
                if left_sim >= 0.5 && left_sim >= right_sim {
                    track = clean_title(&right);
                } else if right_sim >= 0.5 {
                    track = clean_title(&left);
                } else {
                    track = clean_title(title);
                }
            }
        } else {
            track = clean_title(title);
        }
    }
    (artist, track)
}

/// 返却テキストの無害化。外部由来の歌詞・曲名に含まれるタグ様文字列
/// （実体参照デコードで生まれたもの含む）・制御文字・双方向制御文字を
/// 落とし、表示側が innerHTML 等へ入れても XSS 材料にならない形にする。
/// "<3" のようなタグでない "<" は残す。
fn sanitize_text(text: &str, multiline: bool, max_chars: usize) -> String {
    static TAG_LIKE: OnceLock<Regex> = OnceLock::new();
    let tag_like = TAG_LIKE.get_or_init(|| {
        Regex::new(r"(?s)<!--.*?-->|<![^>]*>|<\?[^>]*>|</?[a-zA-Z][^>]*>").unwrap()
    });
    let no_tags = tag_like.replace_all(text, "");
    no_tags
        .chars()
        .filter(|c| {
            (!c.is_control() || (multiline && *c == '\n'))
                && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}')
        })
        .take(max_chars)
        .collect()
}

fn sanitize_result(mut r: LyricsResult) -> LyricsResult {
    r.plain = sanitize_text(&r.plain, true, 50_000);
    r.track = sanitize_text(&r.track, false, 300);
    r.artist = sanitize_text(&r.artist, false, 300);
    r.provider = sanitize_text(&r.provider, false, 100);
    for line in &mut r.lines {
        line.text = sanitize_text(&line.text, false, 1_000);
    }
    r.lines.retain(|l| !l.text.trim().is_empty());
    r
}

fn plain_result(text: &str, track: &str, artist: &str, provider: &str) -> Option<LyricsResult> {
    // ここでは unescape しない（呼び出し側で済んでいる。二重デコード防止）
    let lines: Vec<String> = text
        .lines()
        .map(|l| l.trim().chars().take(1_000).collect::<String>())
        .filter(|l| !l.is_empty() && !is_credit_line(l))
        .take(500)
        .collect();
    let chars: usize = lines.iter().map(|l| l.chars().count()).sum();
    if lines.len() < 3 || chars < 60 {
        return None;
    }
    Some(LyricsResult {
        lines: Vec::new(),
        plain: lines.join("\n").chars().take(50_000).collect(),
        track: track.to_string(),
        artist: artist.to_string(),
        provider: provider.to_string(),
    })
}

fn lrc_result(
    lrc: &str,
    track: &str,
    artist: &str,
    provider: &str,
    duration: f64,
) -> Option<LyricsResult> {
    let lines = clean_synced(parse_lrc(lrc), duration);
    if lines.len() < 4 {
        return None;
    }
    Some(LyricsResult {
        plain: lines
            .iter()
            .map(|ln| ln.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        lines,
        track: track.to_string(),
        artist: artist.to_string(),
        provider: provider.to_string(),
    })
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    if input.len() > 2_000_000 {
        return None;
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::new();
    for chunk in clean.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        let mut acc: u32 = 0;
        let mut n = 0;
        for &c in chunk {
            if c == b'=' {
                break;
            }
            acc = (acc << 6) | val(c)?;
            n += 1;
        }
        match n {
            2 => out.push((acc >> 4) as u8),
            3 => {
                out.push((acc >> 10) as u8);
                out.push((acc >> 2) as u8);
            }
            4 => {
                out.push((acc >> 16) as u8);
                out.push((acc >> 8) as u8);
                out.push(acc as u8);
            }
            _ => return None,
        }
    }
    Some(out)
}

// JSON ナビゲーション用ヘルパー
fn jstr(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}
fn jf64(v: &Value, key: &str) -> f64 {
    let n = match v.get(key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    };
    if n.is_finite() {
        n
    } else {
        0.0
    }
}
fn jarr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}
fn jbool(v: &Value, key: &str) -> bool {
    // Musixmatch 等は真偽を整数 1/0 や文字列 "1" で返す
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Some(Value::String(s)) => matches!(s.trim(), "1" | "true" | "True" | "TRUE" | "yes"),
        _ => false,
    }
}

// ===== LRCLIB =====

async fn lrclib_get(path: &str, params: &[(&str, &str)]) -> Option<Value> {
    let url = format!("https://lrclib.net{path}?{}", query_encode(params));
    http_json(&url, &[("User-Agent", "Disco-Apple (Discord music bot)")]).await
}

/// LRCLIB候補1件を結果化する。時間差の棄却は同期歌詞中心:
/// 25秒超は候補ごと棄却、20秒超は同期歌詞だけ捨てて
/// プレーンが正しければプレーンで採用する（取りこぼし防止）。
fn lrclib_candidate_result(ctx: &Ctx, c: &Value) -> Option<LyricsResult> {
    if !match_ok_dur(
        ctx,
        &jstr(c, "trackName"),
        &jstr(c, "artistName"),
        Some(jf64(c, "duration")),
    ) {
        return None;
    }
    let diff = duration_diff(ctx, Some(jf64(c, "duration"))).unwrap_or(0.0);
    let lines = if diff > 20.0 {
        Vec::new()
    } else {
        clean_synced(parse_lrc(&jstr(c, "syncedLyrics")), ctx.duration)
    };
    let plain = jstr(c, "plainLyrics")
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !is_credit_line(l))
        .collect::<Vec<_>>()
        .join("\n");
    if lines.len() < 4 && plain.chars().count() < 60 {
        return None;
    }
    Some(LyricsResult {
        plain: if plain.is_empty() {
            lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            plain
        },
        lines: if lines.len() >= 4 { lines } else { Vec::new() },
        track: jstr(c, "trackName"),
        artist: jstr(c, "artistName"),
        provider: "LRCLIB".to_string(),
    })
}

async fn fetch_lrclib(ctx: Ctx) -> Option<LyricsResult> {
    let mut candidates: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |items: Vec<Value>, candidates: &mut Vec<Value>| {
        for c in items.into_iter().take(100) {
            if candidates.len() >= 100 {
                break;
            }
            if !c.is_object() {
                continue;
            }
            let key = match c.get("id") {
                Some(id) if !id.is_null() => id.to_string(),
                _ => format!(
                    "{}|{}|{}",
                    jstr(&c, "trackName"),
                    jstr(&c, "artistName"),
                    jf64(&c, "duration")
                ),
            };
            if seen.contains(&key) {
                continue;
            }
            if !jstr(&c, "syncedLyrics").is_empty() || !jstr(&c, "plainLyrics").is_empty() {
                seen.insert(key);
                candidates.push(c);
            }
        }
    };

    if !ctx.artist.is_empty() && !ctx.track.is_empty() {
        let mut params = vec![
            ("track_name", ctx.track.as_str()),
            ("artist_name", ctx.artist.as_str()),
        ];
        let dur = (ctx.duration as i64).to_string();
        if ctx.duration > 0.0 {
            params.push(("duration", dur.as_str()));
        }
        if let Some(item) = lrclib_get("/api/get", &params).await {
            add(vec![item], &mut candidates);
        }
    }
    let cleaned = clean_title(&ctx.title);
    let mut queries: Vec<String> = Vec::new();
    if !ctx.artist.is_empty() && !ctx.track.is_empty() {
        queries.push(format!("{} {}", ctx.artist, ctx.track));
    }
    queries.push(cleaned.clone());
    if !ctx.track.is_empty() && !queries.contains(&ctx.track) {
        queries.push(ctx.track.clone());
    }
    static SEP: OnceLock<Regex> = OnceLock::new();
    let sep = SEP.get_or_init(|| Regex::new(r"\s[-–—]\s").unwrap());
    for part in sep.split(&cleaned) {
        let part = part.trim().to_string();
        if !part.is_empty() && !queries.contains(&part) {
            queries.push(part);
        }
    }
    queries.retain(|q| !q.is_empty());
    queries.dedup();
    // 直列検索は最大3クエリまで（プライバシーと速度）
    queries.truncate(3);
    for query in &queries {
        if let Some(Value::Array(items)) = lrclib_get("/api/search", &[("q", query)]).await {
            add(items, &mut candidates);
        }
    }
    candidates.truncate(50);
    if candidates.is_empty() {
        return None;
    }
    let score = |c: &Value| -> f64 {
        let diff = duration_diff(&ctx, Some(jf64(c, "duration"))).unwrap_or(0.0);
        let title_sim = similarity(&clean_title(&ctx.track), &clean_title(&jstr(c, "trackName")))
            .max(similarity(&cleaned, &jstr(c, "trackName")));
        let artist_sim = if ctx.artist.is_empty() {
            0.5
        } else {
            similarity(&ctx.artist, &jstr(c, "artistName"))
        };
        let synced = !jstr(c, "syncedLyrics").is_empty();
        let has_plain = jstr(c, "plainLyrics").chars().count() >= 60;
        let bad_synced = synced && diff > 20.0;
        // プレーンとして使える候補は時間差ペナルティを軽くし、
        // 同期歌詞のタイミングずれだけで正解プレーンを沈めない。
        let diff_penalty = if has_plain {
            diff.min(25.0) * 0.5
        } else {
            diff.min(60.0) * 1.5
        };
        title_sim * 50.0 + artist_sim * 30.0 - diff_penalty
            + if synced && !bad_synced { 15.0 } else { 0.0 }
            - if bad_synced && !has_plain { 40.0 } else { 0.0 }
    };
    sort_by_score_desc(&mut candidates, &score);
    // 足切りを通り、実際に使える最上位候補を採用する。
    // 上位が同期歌詞だけ＋時間差大で使えなくても次の候補を試す。
    candidates
        .iter()
        .find_map(|c| lrclib_candidate_result(&ctx, c))
}

// ===== Musixmatch =====

static MUSIXMATCH_TOKEN: tokio::sync::Mutex<Option<String>> =
    tokio::sync::Mutex::const_new(None);

async fn musixmatch_token(force_refresh: bool) -> Option<String> {
    if !force_refresh {
        let guard = MUSIXMATCH_TOKEN.lock().await;
        if let Some(t) = guard.as_ref() {
            return Some(t.clone());
        }
    }
    // ロックを保持せずに取得（他の取得を直列化しない）
    let data = http_json(
        "https://apic-desktop.musixmatch.com/ws/1.1/token.get?user_language=en&app_id=web-desktop-app-v1.0",
        &[],
    )
    .await?;
    if data
        .pointer("/message/header/status_code")
        .and_then(|v| v.as_i64())
        != Some(200)
    {
        return None;
    }
    let t = data
        .pointer("/message/body/user_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    // 全ゼロトークンはIP制限等で無効化された状態。検索が無関係な結果を返すので使わない
    if t.is_empty() || t.chars().all(|c| c == '0') {
        return None;
    }
    let mut guard = MUSIXMATCH_TOKEN.lock().await;
    if force_refresh || guard.is_none() {
        *guard = Some(t.clone());
        Some(t)
    } else {
        guard.clone()
    }
}

async fn musixmatch_get(path: &str, params: &[(&str, &str)]) -> Option<Value> {
    for attempt in 0..2 {
        let token = musixmatch_token(attempt > 0).await?;
        let mut all: Vec<(&str, &str)> = params.to_vec();
        all.push(("app_id", "web-desktop-app-v1.0"));
        all.push(("usertoken", &token));
        let url = format!(
            "https://apic-desktop.musixmatch.com/ws/1.1/{path}?{}",
            query_encode(&all)
        );
        let data = http_json(&url, &[]).await?;
        let status = data
            .pointer("/message/header/status_code")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        match status {
            200 => return Some(data),
            // トークン失効: キャッシュを捨てて1回だけ再取得
            401 | 403 if attempt == 0 => {
                let mut guard = MUSIXMATCH_TOKEN.lock().await;
                if guard.as_deref() == Some(token.as_str()) {
                    *guard = None;
                }
            }
            _ => return None,
        }
    }
    None
}

async fn fetch_musixmatch(ctx: Ctx) -> Option<LyricsResult> {
    let mut params = vec![("q_track", ctx.track.as_str()), ("page_size", "10")];
    if !ctx.artist.is_empty() {
        params.push(("q_artist", ctx.artist.as_str()));
    }
    let data = musixmatch_get("track.search", &params).await?;
    let mut tracks: Vec<Value> = data
        .pointer("/message/body/track_list")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|t| t.get("track").cloned())
                .collect()
        })
        .unwrap_or_default();
    tracks.truncate(50);
    tracks.retain(|t| jbool(t, "has_subtitles") || jbool(t, "has_lyrics"));
    tracks.retain(|t| {
        match_ok_dur(
            &ctx,
            &jstr(t, "track_name"),
            &jstr(t, "artist_name"),
            Some(jf64(t, "track_length")),
        )
    });
    if tracks.is_empty() {
        return None;
    }
    let score = |tr: &Value| -> f64 {
        let diff = duration_diff(&ctx, Some(jf64(tr, "track_length"))).unwrap_or(0.0);
        similarity(&ctx.track, &jstr(tr, "track_name")) * 50.0
            + if ctx.artist.is_empty() {
                15.0
            } else {
                similarity(&ctx.artist, &jstr(tr, "artist_name")) * 30.0
            }
            - diff.min(60.0) * 1.5
            + if jbool(tr, "has_subtitles") { 15.0 } else { 0.0 }
    };
    sort_by_score_desc(&mut tracks, &score);
    let best = tracks.first()?.clone();
    let track_id = best
        .get("track_id")
        .map(|v| match v {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            _ => String::new(),
        })
        .unwrap_or_default();
    let mut lines = Vec::new();
    let mut plain = String::new();
    if jbool(&best, "has_subtitles") {
        if let Some(sub) =
            musixmatch_get("track.subtitle.get", &[("track_id", &track_id)]).await
        {
            let body = sub
                .pointer("/message/body/subtitle/subtitle_body")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            lines = clean_synced(parse_lrc(body), ctx.duration);
        }
    }
    if lines.is_empty() && jbool(&best, "has_lyrics") {
        if let Some(lyr) = musixmatch_get("track.lyrics.get", &[("track_id", &track_id)]).await {
            let body = lyr
                .pointer("/message/body/lyrics/lyrics_body")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            plain = body.split("*******").next().unwrap_or("").trim().to_string();
        }
    }
    if lines.len() < 4 {
        lines.clear();
    }
    if lines.is_empty() && plain.chars().count() < 60 {
        return None;
    }
    Some(LyricsResult {
        plain: if plain.is_empty() {
            lines
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            plain
        },
        lines,
        track: jstr(&best, "track_name"),
        artist: jstr(&best, "artist_name"),
        provider: "Musixmatch".to_string(),
    })
}

// ===== NetEase =====

async fn fetch_netease(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_track_artist();
    let raw = http_post_form(
        "https://music.163.com/api/cloudsearch/pc",
        &[("Referer", "https://music.163.com/")],
        &[
            ("s", &query),
            ("type", "1"),
            ("limit", "10"),
            ("offset", "0"),
        ],
    )
    .await?;
    let data: Value = serde_json::from_str(&raw).ok()?;
    let artists_of = |song: &Value| -> String {
        jarr(song, "ar")
            .iter()
            .map(|a| jstr(a, "name"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut songs: Vec<Value> = data
        .pointer("/result/songs")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    songs.truncate(50);
    songs.retain(|song| {
        match_ok_dur(
            &ctx,
            &jstr(song, "name"),
            &artists_of(song),
            Some(jf64(song, "dt") / 1000.0),
        )
    });
    if songs.is_empty() {
        return None;
    }
    let score = |song: &Value| -> f64 {
        let diff = duration_diff(&ctx, Some(jf64(song, "dt") / 1000.0)).unwrap_or(0.0);
        similarity(&ctx.track, &jstr(song, "name")) * 50.0
            + if ctx.artist.is_empty() {
                15.0
            } else {
                similarity(&ctx.artist, &artists_of(song)) * 30.0
            }
            - diff.min(60.0) * 1.5
            - if jstr(song, "name").to_lowercase().contains("instrumental") {
                20.0
            } else {
                0.0
            }
    };
    sort_by_score_desc(&mut songs, &score);
    for song in songs.iter().take(3) {
        let id = song
            .get("id")
            .map(|v| match v {
                Value::Number(n) => n.to_string(),
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let url = format!("https://music.163.com/api/song/lyric?id={id}&lv=1&kv=1&tv=-1");
        let Some(lyric_data) = http_json(&url, &[("Referer", "https://music.163.com/")]).await
        else {
            continue;
        };
        let lrc = lyric_data
            .pointer("/lrc/lyric")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let lines = clean_synced(parse_lrc(lrc), ctx.duration);
        if lines.len() >= 4 {
            let artists = jarr(song, "ar")
                .iter()
                .map(|a| jstr(a, "name"))
                .collect::<Vec<_>>()
                .join(", ");
            return Some(LyricsResult {
                plain: lines
                    .iter()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                lines,
                track: jstr(song, "name"),
                artist: artists,
                provider: "NetEase".to_string(),
            });
        }
    }
    None
}

// ===== YouTube字幕 =====

struct CaptionSource {
    track: CaptionTrack,
    base_url: String,
    /// 同一言語・同一種別が複数あるときの品質順位（小さいほど優先）。
    quality: (u8, u8),
}

fn lang_display_name(lang: &str, fallback: &str) -> String {
    let names: &[(&str, &str)] = &[
        ("ja", "日本語"),
        ("en", "英語"),
        ("ko", "韓国語"),
        ("zh-Hans", "中国語（簡体）"),
        ("zh-Hant", "中国語（繁体）"),
        ("zh", "中国語"),
        ("es", "スペイン語"),
        ("fr", "フランス語"),
        ("de", "ドイツ語"),
        ("pt", "ポルトガル語"),
        ("pt-BR", "ポルトガル語（ブラジル）"),
        ("ru", "ロシア語"),
        ("id", "インドネシア語"),
        ("th", "タイ語"),
        ("vi", "ベトナム語"),
        ("it", "イタリア語"),
        ("nl", "オランダ語"),
        ("pl", "ポーランド語"),
        ("tr", "トルコ語"),
        ("ar", "アラビア語"),
        ("hi", "ヒンディー語"),
    ];
    for (code, name) in names {
        if lang == *code {
            return name.to_string();
        }
    }
    let base = lang.split('-').next().unwrap_or(lang);
    if lang.ends_with("-orig") {
        for (code, name) in names {
            if base == *code {
                return name.to_string();
            }
        }
    }
    if fallback.is_empty() {
        lang.to_string()
    } else {
        fallback.to_string()
    }
}

/// watchページから captionTracks 配列を取り出す。
fn valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}


/// Innertube player APIから字幕トラックを取得（watchページが弾かれた時の予備）。
async fn caption_sources_innertube(video_id: &str) -> Vec<CaptionSource> {
    let body = serde_json::json!({
        "context": {"client": {
            "clientName": "WEB",
            "clientVersion": "2.20241201.00.00",
            "hl": "ja", "gl": "JP"
        }},
        "videoId": video_id
    });
    let Some(data) = http_post_json(
        "https://www.youtube.com/youtubei/v1/player?prettyPrint=false",
        &body,
    )
    .await
    else {
        return Vec::new();
    };
    let items = data
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    parse_caption_items_impl(items)
}

async fn caption_sources(video_id: &str) -> Vec<CaptionSource> {
    if !valid_video_id(video_id) {
        return Vec::new();
    }
    let url = format!("https://www.youtube.com/watch?v={}", enc(video_id));
    let Some(page) = http_get(
        &url,
        &[
            ("Accept-Language", "ja,en;q=0.8"),
            ("Cookie", "CONSENT=YES+cb.20240101-00-p0.en+FX+667"),
        ],
    )
    .await
    else {
        return caption_sources_innertube(video_id).await;
    };
    let Some(start) = page.find("\"captionTracks\":") else {
        return caption_sources_innertube(video_id).await;
    };
    let rest = &page[start + "\"captionTracks\":".len()..];
    let Some(arr_start) = rest.find('[') else {
        return caption_sources_innertube(video_id).await;
    };
    // 対応する ] までを走査
    let bytes = rest.as_bytes();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut escaped = false;
    let mut end = None;
    for i in arr_start..bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '[' | '{' => depth += 1,
            ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(i + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(end) = end else {
        return caption_sources_innertube(video_id).await;
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&rest[arr_start..end]) else {
        return caption_sources_innertube(video_id).await;
    };
    // captionTracks が空配列・全件除外でも Innertube 予備を試す
    let sources = parse_caption_items_impl(items);
    if sources.is_empty() {
        return caption_sources_innertube(video_id).await;
    }
    sources
}

fn parse_caption_items_impl(items: Vec<Value>) -> Vec<CaptionSource> {
    let mut sources = Vec::new();
    for item in items.into_iter().take(200) {
        let lang = jstr(&item, "languageCode");
        if lang.is_empty() || lang == "live_chat" {
            continue;
        }
        let auto = jstr(&item, "kind") == "asr";
        // 自動生成は翻訳が大量にあるので日本語・英語・原語だけに絞る
        if auto && !(lang.starts_with("ja") || lang.starts_with("en") || lang.ends_with("-orig"))
        {
            continue;
        }
        let fallback = item
            .pointer("/name/simpleText")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                item.pointer("/name/runs")
                    .and_then(|v| v.as_array())
                    .map(|runs| {
                        runs.iter()
                            .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
                            .collect::<String>()
                    })
            })
            .unwrap_or_default();
        // baseUrl が空・許可外のトラックは一覧にも取得にも出さない
        let base_url = jstr(&item, "baseUrl");
        if base_url.is_empty()
            || !url_allowed(&base_url, &["youtube.com", "googlevideo.com"])
        {
            continue;
        }
        let mut name = lang_display_name(&lang, &fallback);
        if auto {
            name = format!("{name}（自動生成）");
        }
        // 同言語・同種別が複数ある場合、手動は vssId ".<lang>" の
        // 本来トラックを、自動は "a.<lang>" を優先する。
        let vss = jstr(&item, "vssId");
        let vss_rank = if !auto && vss == format!(".{lang}") {
            0
        } else if !auto && vss.starts_with('.') {
            1
        } else if auto && vss == format!("a.{lang}") {
            0
        } else if vss.is_empty() {
            2
        } else {
            3
        };
        let quality = (vss_rank, if jbool(&item, "isTranslatable") { 0 } else { 1 });
        sources.push(CaptionSource {
            track: CaptionTrack {
                id: format!("{}:{lang}", if auto { "auto" } else { "manual" }),
                name,
                lang,
                auto,
            },
            base_url,
            quality,
        });
    }
    // 日本語手動 > 日本語自動 > 英語手動 > 英語自動 > 他言語手動 > 他言語自動。
    // 同グループ内では言語コードが素のもの（ja / en）を地域付きより優先し、
    // 同一IDの重複は品質順位の良い方を残す。
    fn caption_rank(s: &CaptionSource) -> (u8, u8, (u8, u8), String) {
        let lang = s.track.lang.as_str();
        let group = match (lang.starts_with("ja"), lang.starts_with("en"), s.track.auto) {
            (true, _, false) => 0,
            (true, _, true) => 1,
            (_, true, false) => 2,
            (_, true, true) => 3,
            (_, _, false) => 4,
            (_, _, true) => 5,
        };
        let variant = if !lang.contains('-') {
            0
        } else if matches!(lang, "ja-JP" | "en-US" | "en-GB") || lang.ends_with("-orig") {
            1
        } else {
            2
        };
        (group, variant, s.quality, s.track.name.clone())
    }
    sources.sort_by(|a, b| caption_rank(a).cmp(&caption_rank(b)));
    let mut seen = HashSet::new();
    sources.retain(|s| seen.insert(s.track.id.clone()));
    sources
}

/// 字幕トラック一覧をYouTubeメニューの表示名で返す。
pub async fn list_caption_tracks(track: &TrackInput) -> Vec<CaptionTrack> {
    let Some(video_id) = track.video_id.as_deref().filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    let sources = tokio::time::timeout(Duration::from_secs(15), caption_sources(video_id))
        .await
        .unwrap_or_default();
    sources
        .into_iter()
        .map(|s| {
            let mut t = s.track;
            t.name = sanitize_text(&t.name, false, 100);
            t.lang = sanitize_text(&t.lang, false, 20);
            t.id = sanitize_text(&t.id, false, 40);
            t
        })
        .collect()
}

fn parse_json3_captions(data: &Value) -> Vec<LyricLine> {
    static SPACE: OnceLock<Regex> = OnceLock::new();
    let space = SPACE.get_or_init(|| Regex::new(r"\s+").unwrap());
    let mut lines: Vec<LyricLine> = Vec::new();
    for event in jarr(data, "events") {
        let text: String = jarr(event, "segs")
            .iter()
            .map(|seg| jstr(seg, "utf8"))
            .collect();
        let text = space.replace_all(text.trim(), " ").trim().to_string();
        if text.is_empty()
            || text.chars().count() > 500
            || matches!(text.as_str(), "[音楽]" | "[Music]" | "[Applause]" | "[拍手]")
        {
            continue;
        }
        let time = jf64(event, "tStartMs") / 1000.0;
        if !time.is_finite() || time < 0.0 {
            continue;
        }
        if let Some(last) = lines.last_mut() {
            if last.text == text {
                continue;
            }
            // ロールアップ字幕（前の行に継ぎ足していく形式）は1行にまとめる
            if time - last.time < 3.0 && text.starts_with(last.text.as_str()) {
                last.text = text;
                continue;
            }
            if time - last.time < 3.0 && last.text.starts_with(text.as_str()) {
                continue;
            }
        }
        lines.push(LyricLine { time, text });
        if lines.len() >= 2000 {
            break;
        }
    }
    lines.sort_by(|a, b| cmp_f64(a.time, b.time));
    lines
}

/// 字幕トラックの選択。指定IDが無ければ同言語（基本言語一致）の
/// 手動トラックを優先して代替する（言語コード表記が変わった場合等）。
fn select_caption_sources<'a>(
    sources: &'a [CaptionSource],
    track_id: Option<&str>,
) -> Vec<&'a CaptionSource> {
    let Some(id) = track_id else {
        return sources.iter().collect();
    };
    let exact: Vec<&CaptionSource> =
        sources.iter().filter(|s| s.track.id == id).collect();
    if !exact.is_empty() {
        return exact;
    }
    let Some((_kind, lang)) = id.split_once(':') else {
        return Vec::new();
    };
    let base = lang.split('-').next().unwrap_or(lang);
    let mut same_lang: Vec<&CaptionSource> = sources
        .iter()
        .filter(|s| s.track.lang.split('-').next().unwrap_or(&s.track.lang) == base)
        .collect();
    // 手動を自動より優先（元の優先順は保つ）
    same_lang.sort_by_key(|s| s.track.auto);
    same_lang
}

async fn fetch_captions(ctx: &Ctx, track_id: Option<&str>) -> Option<LyricsResult> {
    let video_id = ctx.video_id.as_deref()?;
    let sources = caption_sources(video_id).await;
    if sources.is_empty() {
        return None;
    }
    // sources は言語優先順にソート済み。指定時はそのトラック
    // （無ければ同言語の手動トラックで代替）。
    let ordered = select_caption_sources(&sources, track_id);
    // 字幕トラックを無制限に開かない
    for source in ordered.into_iter().take(4) {
        if source.base_url.is_empty()
            || !url_allowed(&source.base_url, &["youtube.com", "googlevideo.com"])
        {
            continue;
        }
        let sep = if source.base_url.contains('?') {
            "&"
        } else {
            "?"
        };
        let url = format!("{}{sep}fmt=json3", source.base_url);
        let Some(data) = http_json(&url, &[]).await else {
            continue;
        };
        let lines = clean_synced(parse_json3_captions(&data), ctx.duration);
        if lines.len() >= 4 {
            return Some(LyricsResult {
                plain: lines
                    .iter()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                lines,
                track: ctx.title.clone(),
                artist: format!("YouTube字幕（{}）", source.track.name),
                provider: "YouTube字幕".to_string(),
            });
        }
    }
    None
}

async fn fetch_captions_auto(ctx: Ctx) -> Option<LyricsResult> {
    fetch_captions(&ctx, None).await
}

// ===== lyrics.ovh =====

async fn fetch_lyrics_ovh(ctx: Ctx) -> Option<LyricsResult> {
    // 歌手・曲名の完全指定で引くAPIで、応答に曲メタデータが無く
    // 候補検証はできない。指定自体が match_ok 相当の条件になるため、
    // 歌手・曲名の両方が無い場合は引かない。
    if ctx.artist.is_empty() || ctx.track.is_empty() {
        return None;
    }
    let url = format!(
        "https://api.lyrics.ovh/v1/{}/{}",
        enc(&ctx.artist),
        enc(&ctx.track)
    );
    let data = http_json(&url, &[]).await?;
    plain_result(&jstr(&data, "lyrics"), &ctx.track, &ctx.artist, "lyrics.ovh")
}

// ===== Genius =====

async fn fetch_genius(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_artist_track();
    let url = format!("https://genius.com/api/search/multi?q={}", enc(&query));
    let data = http_json(&url, &[]).await?;
    let mut hits: Vec<Value> = Vec::new();
    for section in data
        .pointer("/response/sections")
        .and_then(|v| v.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
    {
        for hit in jarr(section, "hits") {
            if jstr(hit, "type") == "song" {
                if let Some(result) = hit.get("result") {
                    hits.push(result.clone());
                }
            }
        }
    }
    hits.truncate(50);
    hits.retain(|h| match_ok(&ctx, &jstr(h, "title"), &jstr(h, "artist_names")));
    sort_by_score_desc(&mut hits, |h| {
        similarity(&ctx.track, &jstr(h, "title")) * 50.0
            + similarity(&ctx.artist, &jstr(h, "artist_names")) * 30.0
    });
    for best in hits.iter().take(3) {
        let song_url = jstr(best, "url");
        if !url_allowed(&song_url, &["genius.com"]) {
            continue;
        }
        let Some(page) = http_get(&song_url, &[]).await else {
            continue;
        };
        static CONTAINER: OnceLock<Regex> = OnceLock::new();
        static CONTAINER2: OnceLock<Regex> = OnceLock::new();
        static BRACKET: OnceLock<Regex> = OnceLock::new();
        let container = CONTAINER.get_or_init(|| {
            Regex::new(r#"(?s)<div[^>]*data-lyrics-container="true"[^>]*>"#).unwrap()
        });
        let container2 = CONTAINER2.get_or_init(|| {
            Regex::new(r#"(?s)<div[^>]*class="[^"]*Lyrics__Container[^"]*"[^>]*>"#).unwrap()
        });
        let bracket = BRACKET.get_or_init(|| Regex::new(r"\[[^\]]{1,60}\]").unwrap());
        let mut parts: Vec<String> = extract_elements(&page, container, "div")
            .iter()
            .map(|inner| strip_tags(inner))
            .collect();
        if parts.is_empty() {
            parts = extract_elements(&page, container2, "div")
                .iter()
                .map(|inner| strip_tags(inner))
                .collect();
        }
        let joined = parts.join("\n");
        let text = bracket.replace_all(&joined, "");
        let title = jstr(best, "title");
        let artist = jstr(best, "artist_names");
        if let Some(result) = plain_result(
            &text,
            if title.is_empty() { &ctx.track } else { &title },
            if artist.is_empty() {
                &ctx.artist
            } else {
                &artist
            },
            "Genius",
        ) {
            return Some(result);
        }
    }
    None
}

// ===== AZLyrics =====

async fn fetch_azlyrics(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_artist_track();
    let page = http_get(
        &format!("https://search.azlyrics.com/search.php?q={}", enc(&query)),
        &[],
    )
    .await?;
    static LINK: OnceLock<Regex> = OnceLock::new();
    static BODY_OPEN: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*href="(https://www\.azlyrics\.com/lyrics/[^"]+)"[^>]*>(.*?)</a>"#)
            .unwrap()
    });
    let body_open = BODY_OPEN.get_or_init(|| {
        Regex::new(r"(?s)<!-- Usage of azlyrics\.com content.*?-->\s*<div[^>]*>").unwrap()
    });
    // 検索結果のアンカーテキスト（"Artist - Title" 形式）で検証してから開く
    let mut candidates: Vec<(f64, String)> = Vec::new();
    let mut seen = HashSet::new();
    for cap in link.captures_iter(&page).take(200) {
        let url = cap[1].to_string();
        if !seen.insert(url.clone()) {
            continue;
        }
        let anchor = strip_tags(&cap[2]);
        // アンカーは "Artist - Title" 形式。空アンカー・緩い一致は不採用。
        if let Some(score) = anchor_match_score(&ctx, anchor.trim(), false) {
            candidates.push((score, url));
        }
    }
    candidates.sort_by(|a, b| cmp_f64(b.0, a.0));
    for (_, url) in candidates.into_iter().take(3) {
        let Some(song_page) = http_get(&url, &[]).await else {
            continue;
        };
        // Usage コメント直後の div が歌詞本文。入れ子を数えて取り出す。
        let Some(m) = body_open.find(&song_page) else {
            continue;
        };
        let rest = &song_page[m.start()..];
        static DIV_OPEN: OnceLock<Regex> = OnceLock::new();
        let div_open = DIV_OPEN.get_or_init(|| Regex::new(r"(?s)<div[^>]*>").unwrap());
        if let Some(inner) = extract_elements(rest, div_open, "div").into_iter().next() {
            if let Some(result) =
                plain_result(&strip_tags(&inner), &ctx.track, &ctx.artist, "AZLyrics")
            {
                return Some(result);
            }
        }
    }
    None
}

// ===== Kugou =====

async fn fetch_kugou(ctx: Ctx) -> Option<LyricsResult> {
    // mobilecdn の曲検索は HTTPS で空応答になるため、歌詞候補検索
    // (krcs.kugou.com, HTTPS可) をキーワードで直接叩く。
    let query = ctx.query_track_artist();
    let dur_ms = if ctx.duration > 0.0 {
        (ctx.duration * 1000.0) as i64
    } else {
        0
    };
    let cand_url = format!(
        "https://krcs.kugou.com/search?ver=1&man=yes&client=mobi&keyword={}&duration={dur_ms}",
        enc(&query)
    );
    let cand = http_json(&cand_url, &[]).await?;
    let mut candidates: Vec<Value> =
        jarr(&cand, "candidates").iter().take(50).cloned().collect();
    candidates.retain(|c| {
        // song フィールドは "曲名 歌手名" 連結形式のことがある
        // （match_ok_dur が分割・連結の両方を試す）。時間差25秒超も棄却。
        match_ok_dur(
            &ctx,
            &jstr(c, "song"),
            &jstr(c, "singer"),
            Some(jf64(c, "duration") / 1000.0),
        )
    });
    sort_by_score_desc(&mut candidates, |c| {
        let song = jstr(c, "song");
        let diff = duration_diff(&ctx, Some(jf64(c, "duration") / 1000.0)).unwrap_or(0.0);
        similarity(&ctx.track, &song) * 50.0 + similarity(&query, &song) * 30.0
            - diff.min(60.0) * 1.5
    });
    for c in candidates.iter().take(3) {
        let id = c
            .get("id")
            .map(|v| match v {
                Value::Number(n) => n.to_string(),
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let dl_url = format!(
            "https://lyrics.kugou.com/download?ver=1&client=pc&fmt=lrc&charset=utf8&id={}&accesskey={}",
            enc(&id),
            enc(&jstr(c, "accesskey"))
        );
        let Some(dl) = http_json(&dl_url, &[]).await else {
            continue;
        };
        let Some(bytes) = base64_decode(&jstr(&dl, "content")) else {
            continue;
        };
        let lrc = String::from_utf8_lossy(&bytes);
        if let Some(result) = lrc_result(&lrc, &ctx.track, &ctx.artist, "Kugou", ctx.duration) {
            return Some(result);
        }
    }
    None
}

// ===== QQ Music =====

async fn fetch_qq(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_track_artist();
    // 同じ検索を繰り返し送らない（外部送信の最小化）
    let url = format!(
        "https://c.y.qq.com/splcloud/fcgi-bin/smartbox_new.fcg?format=json&key={}",
        enc(&query)
    );
    let mut songs: Vec<Value> = match http_json(&url, &[("Referer", "https://y.qq.com/")]).await {
        Some(data) => data
            .pointer("/data/song/itemlist")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().take(50).cloned().collect())
            .unwrap_or_default(),
        None => Vec::new(),
    };
    songs.retain(|s| match_ok(&ctx, &jstr(s, "name"), &jstr(s, "singer")));
    if songs.is_empty() {
        return None;
    }
    sort_by_score_desc(&mut songs, |s| {
        similarity(&ctx.track, &jstr(s, "name")) * 50.0
            + similarity(&ctx.artist, &jstr(s, "singer")) * 30.0
    });
    for song in songs.iter().take(3) {
        let url = format!(
            "https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg?format=json&nobase64=1&g_tk=5381&songmid={}",
            enc(&jstr(song, "mid"))
        );
        let Some(lyric) =
            http_json(&url, &[("Referer", "https://y.qq.com/portal/player.html")]).await
        else {
            continue;
        };
        let name = jstr(song, "name");
        let singer = jstr(song, "singer");
        if let Some(result) = lrc_result(
            &unescape_html(&jstr(&lyric, "lyric")),
            if name.is_empty() { &ctx.track } else { &name },
            if singer.is_empty() {
                &ctx.artist
            } else {
                &singer
            },
            "QQ Music",
            ctx.duration,
        ) {
            return Some(result);
        }
    }
    None
}

// ===== Kuwo =====

/// Kuwo検索の疑似JSON（単引用符）を、アポストロフィ入り文字列でも
/// 壊れないようフィールド単位で抜き出す。
fn parse_kuwo_search(raw: &str) -> Vec<Value> {
    if let Ok(data) = serde_json::from_str::<Value>(raw) {
        return jarr(&data, "abslist").to_vec();
    }
    fn field(obj: &str, key: &str) -> String {
        // 'KEY':'value' / "KEY":"value" のどちらでも。\' と \" はエスケープとして扱う。
        for quote in ['\'', '"'] {
            let pat = format!("{quote}{key}{quote}\\s*:\\s*{quote}((?:[^\\\\{quote}]|\\\\.)*){quote}");
            if let Ok(re) = Regex::new(&pat) {
                if let Some(c) = re.captures(obj) {
                    return c[1]
                        .replace("\\'", "'")
                        .replace("\\\"", "\"")
                        .replace("\\\\", "\\");
                }
            }
        }
        String::new()
    }
    let mut songs = Vec::new();
    // abslist の各オブジェクトらしき塊に分ける
    for chunk in raw.split("},{").take(50) {
        let name = field(chunk, "SONGNAME");
        if name.is_empty() {
            continue;
        }
        songs.push(serde_json::json!({
            "SONGNAME": name,
            "ARTIST": field(chunk, "ARTIST"),
            "MUSICRID": field(chunk, "MUSICRID"),
            "DURATION": field(chunk, "DURATION"),
        }));
        if songs.len() >= 10 {
            break;
        }
    }
    songs
}

async fn fetch_kuwo(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_track_artist();
    let raw = http_get(
        &format!(
            "https://search.kuwo.cn/r.s?all={}&ft=music&itemset=web_2013&client=kt&pn=0&rn=10&rformat=json&encoding=utf8",
            enc(&query)
        ),
        &[],
    )
    .await?;
    let mut songs = parse_kuwo_search(&raw);
    songs.retain(|s| {
        match_ok_dur(
            &ctx,
            &jstr(s, "SONGNAME"),
            &jstr(s, "ARTIST"),
            Some(jf64(s, "DURATION")),
        )
    });
    if songs.is_empty() {
        return None;
    }
    sort_by_score_desc(&mut songs, |s| {
        similarity(&ctx.track, &jstr(s, "SONGNAME")) * 50.0
            + similarity(&ctx.artist, &jstr(s, "ARTIST")) * 30.0
    });
    // 歌詞エンドポイントは死んでいることが多いので試行は2件までで早期に諦める
    for song in songs.iter().take(2) {
        let music_id = jstr(song, "MUSICRID").replace("MUSIC_", "");
        if music_id.is_empty() || !music_id.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some(info) = http_json(
            &format!(
                "https://m.kuwo.cn/newh5/singles/songinfoandlrc?musicId={}",
                enc(&music_id)
            ),
            &[],
        )
        .await
        else {
            continue;
        };
        if info.get("data").map(|d| d.is_null()).unwrap_or(true) {
            continue;
        }
        let lrclist = info
            .pointer("/data/lrclist")
            .and_then(|v| v.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[]);
        let lines: Vec<LyricLine> = lrclist
            .iter()
            .take(2_000)
            .filter_map(|item| {
                let text = jstr(item, "lineLyric").trim().to_string();
                if text.is_empty() {
                    None
                } else {
                    let time = item
                        .get("time")
                        .and_then(|v| match v {
                            Value::Number(n) => n.as_f64(),
                            Value::String(s) => s.parse().ok(),
                            _ => None,
                        })
                        .filter(|t| t.is_finite() && *t >= 0.0)
                        .unwrap_or(0.0);
                    Some(LyricLine { time, text })
                }
            })
            .collect();
        let lines = clean_synced(lines, ctx.duration);
        if lines.len() >= 4 {
            let name = jstr(song, "SONGNAME");
            let artist = jstr(song, "ARTIST");
            return Some(LyricsResult {
                plain: lines
                    .iter()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                lines,
                track: if name.is_empty() {
                    ctx.track.clone()
                } else {
                    name
                },
                artist: if artist.is_empty() {
                    ctx.artist.clone()
                } else {
                    artist
                },
                provider: "Kuwo".to_string(),
            });
        }
    }
    None
}

// ===== VocaDB系 =====

async fn fetch_vocadb(ctx: Ctx) -> Option<LyricsResult> {
    for (base, provider) in [
        ("https://vocadb.net", "VocaDB"),
        ("https://touhoudb.com", "TouhouDB"),
        ("https://utaitedb.net", "UtaiteDB"),
    ] {
        let url = format!(
            "{base}/api/songs?query={}&fields=Lyrics,Names,Artists&maxResults=10&getTotalCount=false&nameMatchMode=Exact&sort=RatingScore",
            enc(&ctx.track)
        );
        // 1サイト6秒まで（直列3サイトで長引かせない）
        let Ok(Some(data)) =
            tokio::time::timeout(Duration::from_secs(6), http_json(&url, &[])).await
        else {
            continue;
        };
        let mut songs: Vec<(f64, &Value)> = jarr(&data, "items")
            .iter()
            .take(50)
            .map(|song| {
                let mut names = vec![jstr(song, "name")];
                for n in jarr(song, "names").iter().take(20) {
                    names.push(jstr(n, "value"));
                }
                let best_sim = names
                    .iter()
                    .map(|n| similarity(&ctx.track, n))
                    .fold(0.0f64, f64::max);
                (best_sim, song)
            })
            .collect();
        songs.sort_by(|a, b| cmp_f64(b.0, a.0));
        for (title_sim, song) in songs {
            // 歌手確認（Artists が取れている場合）
            let artist_names: Vec<String> = jarr(song, "artists")
                .iter()
                .take(20)
                .flat_map(|a| {
                    [
                        jstr(a, "name"),
                        a.pointer("/artist/name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ]
                })
                .filter(|n| !n.is_empty())
                .collect();
            // 名前（別名含む）×歌手のどれかの組が match_ok 相当を通ること。
            // lengthSeconds が分かれば時間差25秒超も棄却する。
            let mut names = vec![jstr(song, "name")];
            for n in jarr(song, "names").iter().take(20) {
                names.push(jstr(n, "value"));
            }
            let cand_duration = Some(jf64(song, "lengthSeconds"));
            let passes = names.iter().any(|name| {
                if artist_names.is_empty() {
                    match_ok_dur(&ctx, name, "", cand_duration)
                } else {
                    artist_names
                        .iter()
                        .any(|a| match_ok_dur(&ctx, name, a, cand_duration))
                }
            });
            if !passes {
                continue;
            }
            let artist_sim = artist_names
                .iter()
                .map(|n| similarity(&ctx.artist, n))
                .fold(0.0f64, f64::max);
            let mut lyrics: Vec<&Value> =
                jarr(song, "lyrics").iter().take(20).collect();
            lyrics.sort_by_key(|ly| {
                (
                    if jstr(ly, "translationType") == "Original" {
                        0
                    } else {
                        1
                    },
                    if jarr(ly, "cultureCodes")
                        .iter()
                        .any(|c| c.as_str() == Some("ja"))
                    {
                        0
                    } else {
                        1
                    },
                )
            });
            for lyric in lyrics {
                let is_original = jstr(lyric, "translationType") == "Original";
                // 英訳等の翻訳歌詞は、曲名がほぼ一致し歌手も合うときだけ
                if !is_original && !(title_sim >= 0.85 && artist_sim >= 0.6) {
                    continue;
                }
                if let Some(result) =
                    plain_result(&jstr(lyric, "value"), &jstr(song, "name"), &ctx.artist, provider)
                {
                    return Some(result);
                }
            }
        }
    }
    None
}

/// 検索結果リンク（href, アンカーテキスト）を match_ok 相当で検証して
/// 上位を返す。空アンカーはURLスラッグで代用せず不採用。
fn validated_links(
    page: &str,
    link_re: &Regex,
    ctx: &Ctx,
    href_prefix: &str,
    query_included_artist: bool,
) -> Vec<String> {
    let mut candidates: Vec<(f64, String)> = Vec::new();
    let mut seen = HashSet::new();
    for cap in link_re.captures_iter(page).take(200) {
        let href = cap[1].to_string();
        if !seen.insert(href.clone()) {
            continue;
        }
        let anchor = strip_tags(cap.get(2).map(|m| m.as_str()).unwrap_or(""));
        if let Some(score) = anchor_match_score(ctx, anchor.trim(), query_included_artist) {
            candidates.push((score, format!("{href_prefix}{href}")));
        }
    }
    candidates.sort_by(|a, b| cmp_f64(b.0, a.0));
    candidates.into_iter().take(3).map(|(_, u)| u).collect()
}

// ===== Uta-Net =====

async fn fetch_utanet(ctx: Ctx) -> Option<LyricsResult> {
    let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode(&ctx.track);
    let keyword: String = sjis
        .iter()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (*b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    let page = http_get_enc(
        &format!(
            "https://www.uta-net.com/user/ichiran.html?Aselect=2&Bselect=3&Keyword={keyword}"
        ),
        &[],
        Some(encoding_rs::SHIFT_JIS),
    )
    .await?;
    static LINK: OnceLock<Regex> = OnceLock::new();
    static BODY: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*href="(/song/\d+/)"[^>]*>(.*?)</a>"#).unwrap()
    });
    let body =
        BODY.get_or_init(|| Regex::new(r#"(?s)<div[^>]*id="kashi_area"[^>]*>"#).unwrap());
    // 検証を通った上位3件まで（無制限に開かない）
    for url in validated_links(&page, link, &ctx, "https://www.uta-net.com", false) {
        let Some(song_page) =
            http_get_enc(&url, &[], Some(encoding_rs::SHIFT_JIS)).await
        else {
            continue;
        };
        if let Some(inner) = extract_elements(&song_page, body, "div").into_iter().next() {
            if let Some(result) =
                plain_result(&strip_tags(&inner), &ctx.track, &ctx.artist, "Uta-Net")
            {
                return Some(result);
            }
        }
    }
    None
}

// ===== J-Lyric.net =====

async fn fetch_jlyric(ctx: Ctx) -> Option<LyricsResult> {
    let page = http_get_enc(
        &format!(
            "https://j-lyric.net/search.php?kt={}&ka={}",
            enc(&ctx.track),
            enc(&ctx.artist)
        ),
        &[],
        Some(encoding_rs::EUC_JP),
    )
    .await?;
    static LINK: OnceLock<Regex> = OnceLock::new();
    static BODY: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*href="(https://j-lyric\.net/artist/[^"]+)"[^>]*>(.*?)</a>"#)
            .unwrap()
    });
    let body = BODY.get_or_init(|| {
        Regex::new(r#"(?s)<p[^>]*(?:id|class)="Lyric"[^>]*>"#).unwrap()
    });
    for url in validated_links(&page, link, &ctx, "", true) {
        let Some(song_page) = http_get_enc(&url, &[], Some(encoding_rs::EUC_JP)).await else {
            continue;
        };
        if let Some(inner) = extract_elements(&song_page, body, "p").into_iter().next() {
            if let Some(result) =
                plain_result(&strip_tags(&inner), &ctx.track, &ctx.artist, "J-Lyric.net")
            {
                return Some(result);
            }
        }
    }
    None
}

// ===== PetitLyrics =====

fn cookie_header(cookies: &[(String, String)]) -> String {
    cookies
        .iter()
        .map(|(n, v)| format!("{n}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn merge_cookies(jar: &mut Vec<(String, String)>, new: Vec<(String, String)>) {
    for (name, value) in new {
        if jar.len() >= 20 && !jar.iter().any(|(n, _)| *n == name) {
            continue;
        }
        if let Some(existing) = jar.iter_mut().find(|(n, _)| *n == name) {
            existing.1 = value;
        } else {
            jar.push((name, value));
        }
    }
}

async fn fetch_petitlyrics(ctx: Ctx) -> Option<LyricsResult> {
    // セッションCookieを検索→曲ページ→AJAX へ引き継ぐ
    let search = http_get_full(
        &format!(
            "https://petitlyrics.com/search_lyrics?title={}&artist={}",
            enc(&ctx.track),
            enc(&ctx.artist)
        ),
        &[],
        None,
    )
    .await?;
    let mut jar = search.cookies;
    static LINK: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*href="/lyrics/(\d+)"[^>]*>(.*?)</a>"#).unwrap()
    });
    // IDとアンカーテキストで検証
    let mut candidates: Vec<(f64, String)> = Vec::new();
    let mut seen = HashSet::new();
    for cap in link.captures_iter(&search.body).take(200) {
        let id = cap[1].to_string();
        if !seen.insert(id.clone()) {
            continue;
        }
        let anchor = strip_tags(&cap[2]);
        // 検索は曲名＋歌手。空アンカーは不採用、閾値は match_ok 相当。
        if let Some(score) = anchor_match_score(&ctx, anchor.trim(), true) {
            candidates.push((score, id));
        }
    }
    candidates.sort_by(|a, b| cmp_f64(b.0, a.0));
    for (_, lyrics_id) in candidates.into_iter().take(3) {
        let referer = format!("https://petitlyrics.com/lyrics/{lyrics_id}");
        // 曲ページを一度開いてCookieを揃える
        let cookie = cookie_header(&jar);
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if !cookie.is_empty() {
            headers.push(("Cookie", &cookie));
        }
        if let Some(page) = http_get_full(&referer, &headers, None).await {
            merge_cookies(&mut jar, page.cookies);
        }
        for _ in 0..2 {
            let cookie = cookie_header(&jar);
            let mut headers: Vec<(&str, &str)> = vec![
                ("Referer", &referer),
                ("X-Requested-With", "XMLHttpRequest"),
            ];
            if !cookie.is_empty() {
                headers.push(("Cookie", &cookie));
            }
            let Some(resp) = http_post_form_full(
                "https://petitlyrics.com/com/get_lyrics.ajax",
                &headers,
                &[("lyrics_id", &lyrics_id)],
            )
            .await
            else {
                continue;
            };
            merge_cookies(&mut jar, resp.cookies);
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&resp.body) else {
                continue;
            };
            let lines: Vec<String> = items
                .iter()
                .take(500)
                .map(|item| {
                    let encoded = jstr(item, "lyrics");
                    match base64_decode(&encoded) {
                        Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                        None => encoded,
                    }
                })
                .collect();
            if let Some(result) =
                plain_result(&lines.join("\n"), &ctx.track, &ctx.artist, "PetitLyrics")
            {
                return Some(result);
            }
        }
    }
    None
}

// ===== Vagalume =====

async fn fetch_vagalume(ctx: Ctx) -> Option<LyricsResult> {
    if ctx.artist.is_empty() || ctx.track.is_empty() {
        return None;
    }
    let url = format!(
        "https://api.vagalume.com.br/search.php?{}",
        query_encode(&[
            ("art", &ctx.artist),
            ("mus", &ctx.track),
            ("apikey", "demo"),
        ])
    );
    let data = http_json(&url, &[]).await?;
    let art_name = data
        .pointer("/art/name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if art_name.is_empty() {
        return None;
    }
    for mus in jarr(&data, "mus").iter().take(20) {
        let name = jstr(mus, "name");
        if name.is_empty() || !match_ok(&ctx, &name, art_name) {
            continue;
        }
        if let Some(result) = plain_result(&jstr(mus, "text"), &ctx.track, &ctx.artist, "Vagalume")
        {
            return Some(result);
        }
    }
    None
}

// ===== Letras =====

async fn fetch_letras(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_artist_track();
    let page = http_get(
        &format!("https://www.letras.mus.br/?q={}", enc(&query)),
        &[],
    )
    .await?;
    static LINK: OnceLock<Regex> = OnceLock::new();
    static BODY: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| {
        Regex::new(r#"(?s)<a[^>]*href="(https://www\.letras\.mus\.br/[^"]+/)"[^>]*>(.*?)</a>"#)
            .unwrap()
    });
    let body = BODY.get_or_init(|| {
        Regex::new(r#"(?s)<div[^>]*class="[^"]*lyric-original[^"]*"[^>]*>"#).unwrap()
    });
    for url in validated_links(&page, link, &ctx, "", true) {
        if url.contains("/busca") {
            continue;
        }
        let Some(song_page) = http_get(&url, &[]).await else {
            continue;
        };
        if let Some(inner) = extract_elements(&song_page, body, "div").into_iter().next() {
            if let Some(result) =
                plain_result(&strip_tags(&inner), &ctx.track, &ctx.artist, "Letras")
            {
                return Some(result);
            }
        }
    }
    None
}

// ===== YouTube概要欄 =====

async fn fetch_description(ctx: Ctx) -> Option<LyricsResult> {
    let description = ctx.description.as_deref()?;
    static TIMESTAMP: OnceLock<Regex> = OnceLock::new();
    let timestamp =
        TIMESTAMP.get_or_init(|| Regex::new(r"^\d{1,2}:\d{2}(:\d{2})?\b").unwrap());
    let raw_lines: Vec<&str> = description
        .lines()
        .take(1_000)
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if raw_lines.is_empty() {
        return None;
    }
    let lines: Vec<&str> = raw_lines
        .iter()
        .copied()
        .filter(|l| {
            !l.contains("http")
                && !l.starts_with('#')
                && !l.starts_with('@')
                && !timestamp.is_match(l)
                && !is_credit_line(l)
                && !l.contains("チャンネル登録")
                && !l.to_lowercase().contains("subscribe")
        })
        .collect();
    // 概要欄の宣伝文を歌詞と誤認しないための品質条件
    let total_chars: usize = lines.iter().map(|l| l.chars().count()).sum();
    let unique: HashSet<&str> = lines.iter().copied().collect();
    let long_enough = lines.iter().filter(|l| l.chars().count() >= 5).count();
    if lines.len() < 8
        || total_chars < 200
        || long_enough * 2 < lines.len()
        || unique.len() * 2 < lines.len()
        || lines.len() * 2 < raw_lines.len()
    {
        return None;
    }
    Some(LyricsResult {
        lines: Vec::new(),
        plain: lines.join("\n"),
        track: ctx.title.clone(),
        artist: "概要欄".to_string(),
        provider: "YouTube概要欄".to_string(),
    })
}

// ===== 全ソース並行取得 =====

type ProviderFn = fn(Ctx) -> Pin<Box<dyn Future<Output = Option<LyricsResult>> + Send>>;

fn providers() -> Vec<(&'static str, &'static str, ProviderFn)> {
    vec![
        ("lrclib", "LRCLIB", |c| Box::pin(fetch_lrclib(c))),
        ("musixmatch", "Musixmatch", |c| Box::pin(fetch_musixmatch(c))),
        ("netease", "NetEase", |c| Box::pin(fetch_netease(c))),
        ("kugou", "Kugou", |c| Box::pin(fetch_kugou(c))),
        ("qq", "QQ Music", |c| Box::pin(fetch_qq(c))),
        ("kuwo", "Kuwo", |c| Box::pin(fetch_kuwo(c))),
        ("captions-auto", "YouTube字幕", |c| {
            Box::pin(fetch_captions_auto(c))
        }),
        ("genius", "Genius", |c| Box::pin(fetch_genius(c))),
        ("vocadb", "VocaDB", |c| Box::pin(fetch_vocadb(c))),
        ("utanet", "Uta-Net", |c| Box::pin(fetch_utanet(c))),
        ("jlyric", "J-Lyric.net", |c| Box::pin(fetch_jlyric(c))),
        ("petitlyrics", "PetitLyrics", |c| {
            Box::pin(fetch_petitlyrics(c))
        }),
        ("lyricsovh", "lyrics.ovh", |c| Box::pin(fetch_lyrics_ovh(c))),
        ("azlyrics", "AZLyrics", |c| Box::pin(fetch_azlyrics(c))),
        ("vagalume", "Vagalume", |c| Box::pin(fetch_vagalume(c))),
        ("letras", "Letras", |c| Box::pin(fetch_letras(c))),
        ("description", "YouTube概要欄", |c| {
            Box::pin(fetch_description(c))
        }),
    ]
}

/// 日本語・英語以外の字幕か（翻訳字幕の可能性が高く歌詞として弱い）。
fn is_other_lang_caption(r: &LyricsResult) -> bool {
    r.provider == "YouTube字幕"
        && !r.artist.contains("日本語")
        && !r.artist.contains("英語")
}

/// 段階取得を打ち切ってよい同期歌詞か。他言語字幕だけでは打ち切らず、
/// プレーン歌詞を探しに第2段階へ進む。
fn is_good_synced(r: &LyricsResult) -> bool {
    !r.lines.is_empty() && !is_other_lang_caption(r)
}

/// 結果の品質スコア。カテゴリ順位が必ず効くよう段差を大きく取る:
/// 同期歌詞(100) > プレーン(50) > 他言語字幕(40) > 概要欄(10)。
/// 同カテゴリ内ではプロバイダ優先度、次に行数で比べる。
fn result_score(priority: usize, r: &LyricsResult) -> f64 {
    let base = if is_good_synced(r) {
        100.0
    } else if r.provider == "YouTube概要欄" {
        10.0
    } else if is_other_lang_caption(r) {
        40.0
    } else {
        50.0
    };
    base + priority as f64 * 0.1 + r.lines.len().min(60) as f64 * 0.01
}

/// 段階取得：まず同期歌詞が取れやすい上位ソース（＋ローカルの概要欄）だけに
/// 送り、同期歌詞が取れたら残りのソースには送らない（プライバシー）。
/// 上位で取れなければ残り全ソースへ広げる。
async fn fetch_all(ctx: &Ctx) -> Option<LyricsResult> {
    const TIER1: &[&str] = &[
        "lrclib",
        "musixmatch",
        "netease",
        "qq",
        "kugou",
        "captions-auto",
        "description",
    ];
    let started = Instant::now();
    let overall_deadline = started + Duration::from_secs(18);
    let mut results: Vec<(usize, LyricsResult)> = Vec::new();

    // 優先度は providers() の並び順そのもの。段階分けで付け直すと
    // 概要欄が第2段階のプレーンより上位になる等の不整合が出るため、
    // 元の順位を持ち回る。
    let list = providers();
    let total = list.len();
    let indexed: Vec<(usize, &'static str, &'static str, ProviderFn)> = list
        .into_iter()
        .enumerate()
        .map(|(index, (id, name, func))| (total - index, id, name, func))
        .collect();
    let (tier1, tier2): (Vec<_>, Vec<_>) =
        indexed.into_iter().partition(|(_, id, _, _)| TIER1.contains(id));

    // --- 第1段階 ---
    let mut set = tokio::task::JoinSet::new();
    for (priority, id, _name, func) in tier1 {
        let mut ctx = ctx.clone();
        // 使わない情報は持ち回らない（概要欄はローカル取得専用、動画IDは字幕専用）
        if id != "description" {
            ctx.description = None;
        }
        if id != "captions-auto" {
            ctx.video_id = None;
        }
        set.spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(12), func(ctx))
                .await
                .ok()
                .flatten();
            (priority, result)
        });
    }
    let tier1_deadline = started + Duration::from_secs(6);
    let mut first_synced_at: Option<Instant> = None;
    while !set.is_empty() {
        // 次の判定時刻（同期取得後2.5秒 / 第1段階6秒 / 全体18秒）までだけ待つ
        let mut wake = tier1_deadline.min(overall_deadline);
        if let Some(t) = first_synced_at {
            wake = wake.min(t + Duration::from_millis(2500));
        }
        let wait = wake.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            break;
        }
        match tokio::time::timeout(wait, set.join_next()).await {
            Ok(Some(Ok((priority, Some(result))))) => {
                if is_good_synced(&result) && first_synced_at.is_none() {
                    first_synced_at = Some(Instant::now());
                }
                results.push((priority, result));
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    set.abort_all();
    // 良い同期歌詞が取れていれば残りには送らない。
    // 他言語字幕・概要欄・プレーンだけなら第2段階で上位を探す。
    if results.iter().any(|(_, r)| is_good_synced(r)) {
        return results
            .into_iter()
            .max_by(|(pa, a), (pb, b)| cmp_f64(result_score(*pa, a), result_score(*pb, b)))
            .map(|(_, r)| r);
    }
    if Instant::now() >= overall_deadline {
        return results
            .into_iter()
            .max_by(|(pa, a), (pb, b)| cmp_f64(result_score(*pa, a), result_score(*pb, b)))
            .map(|(_, r)| r);
    }

    // --- 第2段階 ---
    let tier2_started = Instant::now();
    let mut first_plain_at: Option<Instant> = if results.is_empty() {
        None
    } else {
        Some(tier2_started)
    };
    let mut set = tokio::task::JoinSet::new();
    for (priority, id, _name, func) in tier2 {
        let mut ctx = ctx.clone();
        if id != "description" {
            ctx.description = None;
        }
        if id != "captions-auto" {
            ctx.video_id = None;
        }
        set.spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(12), func(ctx))
                .await
                .ok()
                .flatten();
            (priority, result)
        });
    }
    let mut first_synced_at: Option<Instant> = None;
    while !set.is_empty() {
        let mut wake = overall_deadline;
        if let Some(t) = first_synced_at {
            wake = wake.min(t + Duration::from_secs(4));
        } else if let Some(t) = first_plain_at {
            // プレーンしか無い場合も全体18秒までは待たない
            wake = wake.min(t + Duration::from_secs(8));
        }
        let wait = wake.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            break;
        }
        match tokio::time::timeout(wait, set.join_next()).await {
            Ok(Some(Ok((priority, Some(result))))) => {
                if is_good_synced(&result) {
                    if first_synced_at.is_none() {
                        first_synced_at = Some(Instant::now());
                    }
                } else if first_plain_at.is_none() {
                    first_plain_at = Some(Instant::now());
                }
                results.push((priority, result));
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    set.abort_all();
    results
        .into_iter()
        .max_by(|(pa, a), (pb, b)| cmp_f64(result_score(*pa, a), result_score(*pb, b)))
        .map(|(_, r)| r)
}

/// 歌詞を取得する。
///
/// `source` は "auto"、プロバイダID（"lrclib" / "musixmatch" / "netease" /
/// "kugou" / "qq" / "kuwo" / "captions-auto" / "genius" / "vocadb" /
/// "utanet" / "jlyric" / "petitlyrics" / "lyricsovh" / "azlyrics" /
/// "vagalume" / "letras" / "description"）、または字幕指定
/// "captions:<manual:ja 等>"。指定ソースで取れなければ他ソースへは
/// 切り替えず結果なしを返す。不明な指定も結果なし。
pub async fn fetch_lyrics(track: &TrackInput, source: &str) -> Option<LyricsResult> {
    let ctx = Ctx::from_input(track);
    if ctx.track.is_empty() && ctx.title.is_empty() {
        return None;
    }
    if let Some(caption_id) = source.strip_prefix("captions:") {
        // "manual:ja" / "auto:en-orig" 形式以外は不明ソースとしてエラー
        let valid = caption_id
            .split_once(':')
            .map(|(kind, lang)| {
                matches!(kind, "manual" | "auto")
                    && !lang.is_empty()
                    && lang.len() <= 20
                    && lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            })
            .unwrap_or(false);
        if !valid {
            return None;
        }
        let mut ctx = ctx.clone();
        ctx.description = None;
        if let Ok(Some(result)) = tokio::time::timeout(
            Duration::from_secs(20),
            fetch_captions(&ctx, Some(caption_id)),
        )
        .await
        {
            return Some(sanitize_result(result));
        }
        return None;
    }
    if source != "auto" && !source.is_empty() {
        let found = providers().into_iter().find(|(id, _, _)| *id == source);
        match found {
            Some((id, _name, func)) => {
                let mut ctx = ctx.clone();
                if id != "description" {
                    ctx.description = None;
                }
                if id != "captions-auto" {
                    ctx.video_id = None;
                }
                // 指定ソース経路にも全体タイムアウト。
                // 失敗しても他ソースへ落とさない（切替が効かない原因になるため）。
                if let Ok(Some(result)) =
                    tokio::time::timeout(Duration::from_secs(20), func(ctx)).await
                {
                    return Some(sanitize_result(result));
                }
                return None;
            }
            // 不明なsourceは黙って全ソース取得にせずエラー扱い
            None => return None,
        }
    }
    fetch_all(&ctx).await.map(sanitize_result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jbool_numeric() {
        let v = serde_json::json!({"a": 1, "b": 0, "c": "1", "d": true, "e": "0"});
        assert!(jbool(&v, "a"));
        assert!(!jbool(&v, "b"));
        assert!(jbool(&v, "c"));
        assert!(jbool(&v, "d"));
        assert!(!jbool(&v, "e"));
        assert!(!jbool(&v, "missing"));
    }

    #[test]
    fn lrc_multi_timestamp_offset_and_colon() {
        let lines = parse_lrc("[offset:+500]\n[00:10.00][00:20.00]hello\n[00:30:50]world\n[ti:Title]\n[00:40.00]\n");
        assert_eq!(lines.len(), 4);
        assert!((lines[0].time - 9.5).abs() < 0.001);
        assert!((lines[1].time - 19.5).abs() < 0.001);
        assert!((lines[2].time - 30.0).abs() < 0.001); // 30.5 - 0.5
        assert_eq!(lines[0].text, "hello");
        let cleaned = clean_synced(lines, 25.0);
        assert_eq!(cleaned.len(), 3); // 空行を除去（曲長+30秒までは許容）
        let over = clean_synced(parse_lrc("[00:10.00]a\n[02:00.00]b\n"), 60.0);
        assert_eq!(over.len(), 1); // 曲長を大きく超える行を除去
    }

    #[test]
    fn similarity_containment_and_scripts() {
        assert!(similarity("愛", "愛のうたロングバージョン") < 0.6);
        assert_eq!(similarity("夜に駆ける", "夜に駆ける"), 1.0);
        assert!(similarity("사랑해", "사랑해") > 0.99);
        assert!(similarity("Beyoncé", "Beyonce") > 0.99);
        assert!(similarity("カタカナ", "かたかな") > 0.99);
        assert!(similarity("ＹＯＡＳＯＢＩ", "YOASOBI") > 0.99);
    }

    #[test]
    fn clean_title_keeps_meaningful_brackets() {
        assert_eq!(clean_title("Song (Remix)"), "Song Remix");
        assert_eq!(clean_title("Song (Official Music Video)"), "Song");
        assert_eq!(clean_title("Don't Stop - Official MV"), "Don't Stop");
        assert_eq!(clean_title("曲名【Official Video】"), "曲名");
        // with は曲名の一部なので消さない / feat は消す / 語中は壊さない
        assert_eq!(clean_title("Stay With Me"), "Stay With Me");
        assert_eq!(clean_title("Song feat. Someone"), "Song");
        assert_eq!(clean_title("Song (feat. Someone)"), "Song");
        assert_eq!(clean_title("Defeat Me"), "Defeat Me");
    }

    #[test]
    fn base64_urlsafe() {
        // "hello?" の base64url は aGVsbG8_ （標準は aGVsbG8/）
        assert_eq!(base64_decode("aGVsbG8_").unwrap(), b"hello?");
        assert_eq!(base64_decode("aGVsbG8/").unwrap(), b"hello?");
        assert_eq!(base64_decode("aGk").unwrap(), b"hi");
        assert!(base64_decode("a").is_none());
    }

    #[test]
    fn kuwo_pseudo_json_apostrophe() {
        let raw = "{'abslist':[{'SONGNAME':'Don\\'t Stop','ARTIST':'O\\'Neil','MUSICRID':'MUSIC_123'},{'SONGNAME':'Next','ARTIST':'A','MUSICRID':'MUSIC_456'}]}";
        let songs = parse_kuwo_search(raw);
        assert_eq!(songs.len(), 2);
        assert_eq!(jstr(&songs[0], "SONGNAME"), "Don't Stop");
        assert_eq!(jstr(&songs[0], "MUSICRID"), "MUSIC_123");
    }

    #[test]
    fn extract_nested_div() {
        let html = r#"<div class="lyric-original"><p>one</p><div><p>two</p></div><p>three</p></div><div>after</div>"#;
        let re = Regex::new(r#"<div[^>]*class="[^"]*lyric-original[^"]*"[^>]*>"#).unwrap();
        let inners = extract_elements(html, &re, "div");
        assert_eq!(inners.len(), 1);
        assert!(inners[0].contains("three"));
        assert!(!inners[0].contains("after"));
    }

    #[test]
    fn url_validation() {
        assert!(url_allowed("https://genius.com/song-lyrics", &["genius.com"]));
        assert!(url_allowed("https://www.genius.com/x", &["genius.com"]));
        assert!(!url_allowed("https://genius.com.evil.example/x", &["genius.com"]));
        assert!(!url_allowed("http://genius.com/x", &["genius.com"]));
        assert!(!url_allowed("https://evil@genius.com@evil.example/x", &["genius.com"]));
    }

    #[test]
    fn match_ok_rules() {
        let ctx = Ctx {
            title: String::new(),
            artist: "YOASOBI".to_string(),
            track: "夜に駆ける".to_string(),
            duration: 0.0,
            video_id: None,
            description: None,
        };
        assert!(match_ok(&ctx, "夜に駆ける", "YOASOBI"));
        assert!(match_ok(&ctx, "夜に駆ける", "よあそび")); // 曲名一致なら歌手表記違いOK
        assert!(!match_ok(&ctx, "夜に駆ける2", "別人")); // 中程度+歌手不一致
        assert!(!match_ok(&ctx, "全然違う曲", "YOASOBI")); // 同じ歌手の別曲
    }

    fn ctx_of(title: &str, artist: &str, track: &str, duration: f64) -> Ctx {
        Ctx {
            title: title.to_string(),
            artist: artist.to_string(),
            track: track.to_string(),
            duration,
            video_id: None,
            description: None,
        }
    }

    #[test]
    fn tensei_ringo_premise() {
        // 転生林檎（ピノキオピー）: 曲名完全一致なら歌手のローマ字表記でも通る
        let ctx = ctx_of("転生林檎", "ピノキオピー", "転生林檎", 214.0);
        assert!(match_ok_dur(&ctx, "転生林檎", "PinocchioP", Some(212.0)));
        assert!(match_ok_dur(&ctx, "転生林檎", "ピノキオピー", Some(214.0)));
        assert!(match_ok(&ctx, "転生林檎", "PinocchioP"));
        // 歌手極端不一致＋時間差大は棄却、25秒超は歌手一致でも棄却
        assert!(!match_ok_dur(&ctx, "転生林檎", "別人バンド", Some(240.0)));
        assert!(!match_ok_dur(&ctx, "転生林檎", "ピノキオピー", Some(245.0)));
        // タイトル分割（歌手が分かっていても）
        let (artist, track) = lyrics_meta("ピノキオピー - 転生林檎", "ピノキオピー", "");
        assert_eq!(artist, "ピノキオピー");
        assert_eq!(track, "転生林檎");
        let (_, track2) = lyrics_meta("転生林檎 - ピノキオピー", "ピノキオピー", "");
        assert_eq!(track2, "転生林檎");
    }

    #[test]
    fn match_split_and_short_title() {
        // 歌手があっても「歌手 - 曲名」分割を両側で試す
        let ctx = ctx_of("YOASOBI - 夜に駆ける", "YOASOBI", "YOASOBI - 夜に駆ける", 0.0);
        assert!(match_ok(&ctx, "夜に駆ける", "YOASOBI"));
        let ctx2 = ctx_of("夜に駆ける", "YOASOBI", "夜に駆ける", 0.0);
        assert!(match_ok(&ctx2, "YOASOBI - 夜に駆ける", ""));
        assert!(match_ok(&ctx2, "夜に駆ける - YOASOBI", ""));
        // 短い曲名は歌手一致時に版違い接尾辞を許すが、別曲は許さない
        let short = ctx_of("愛", "歌手A", "愛", 0.0);
        assert!(match_ok(&short, "愛 Live", "歌手A"));
        assert!(!match_ok(&short, "愛 Live", "別人B"));
        assert!(!match_ok(&short, "愛のうた", "歌手A"));
    }

    #[test]
    fn anchor_validation() {
        let ctx = ctx_of("夜に駆ける", "YOASOBI", "夜に駆ける", 0.0);
        assert!(anchor_match_score(&ctx, "", true).is_none()); // 空アンカー不採用
        assert!(anchor_match_score(&ctx, "   ", false).is_none());
        assert!(anchor_match_score(&ctx, "夜に駆ける", false).is_some());
        assert!(anchor_match_score(&ctx, "YOASOBI - 夜に駆ける", false).is_some());
        assert!(anchor_match_score(&ctx, "全然違う曲", true).is_none());
        assert!(anchor_match_score(&ctx, "夜に駆けるっぽい何か", false).is_none());
    }

    #[test]
    fn lrclib_plain_survives_synced_timing() {
        let ctx = ctx_of("転生林檎", "ピノキオピー", "転生林檎", 214.0);
        let plain = "あ".repeat(80);
        let cand = serde_json::json!({
            "trackName": "転生林檎", "artistName": "PinocchioP",
            "duration": 236.0, // 22秒差: 同期は捨てるがプレーンは採用
            "syncedLyrics": "[00:01.00]a\n[00:02.00]b\n[00:03.00]c\n[00:04.00]d",
            "plainLyrics": plain,
        });
        let result = lrclib_candidate_result(&ctx, &cand).unwrap();
        assert!(result.lines.is_empty());
        assert!(!result.plain.is_empty());
        // 25秒超はプレーンでも棄却
        let mut far = cand.clone();
        far["duration"] = serde_json::json!(245.0);
        assert!(lrclib_candidate_result(&ctx, &far).is_none());
        // 同期だけ＋時間差大は不採用（次の候補へ回すため）
        let mut synced_only = cand.clone();
        synced_only["plainLyrics"] = serde_json::json!("");
        assert!(lrclib_candidate_result(&ctx, &synced_only).is_none());
    }

    #[test]
    fn result_score_categories() {
        let mk = |provider: &str, artist: &str, lines: usize| LyricsResult {
            lines: (0..lines)
                .map(|i| LyricLine { time: i as f64, text: "x".to_string() })
                .collect(),
            plain: "x".to_string(),
            track: "t".to_string(),
            artist: artist.to_string(),
            provider: provider.to_string(),
        };
        let plain = mk("Genius", "a", 0);
        let other_caption = mk("YouTube字幕", "YouTube字幕（韓国語）", 60);
        let ja_caption = mk("YouTube字幕", "YouTube字幕（日本語）", 10);
        let description = mk("YouTube概要欄", "概要欄", 0);
        // 他言語字幕はプレーンより下、概要欄は最下位
        assert!(result_score(17, &other_caption) < result_score(1, &plain));
        assert!(result_score(17, &description) < result_score(1, &plain));
        assert!(result_score(17, &description) < result_score(1, &other_caption));
        // 日本語字幕の同期はプレーンより上
        assert!(result_score(1, &ja_caption) > result_score(17, &plain));
        assert!(is_good_synced(&ja_caption));
        assert!(!is_good_synced(&other_caption));
    }

    #[test]
    fn internal_host_detection() {
        for host in [
            "127.0.0.1", "10.0.0.1", "172.16.0.1", "192.168.1.1",
            "169.254.1.1", "100.64.0.1", "0.0.0.0", "[::1]",
            "[fe80::1]", "[fd00::1]", "[::ffff:127.0.0.1]",
            "localhost", "foo.localhost", "nas.local", "metadata.google.internal",
            "intranet", "",
        ] {
            assert!(host_is_internal(host), "{host}");
        }
        for host in ["genius.com", "www.youtube.com", "8.8.8.8", "[2606:4700:4700::1111]"] {
            assert!(!host_is_internal(host), "{host}");
        }
        assert!(!url_allowed("https://127.0.0.1/x", &["127.0.0.1"]));
    }

    #[test]
    fn caption_parse_and_select() {
        let items = vec![
            // baseUrl 空は除外
            serde_json::json!({"languageCode":"ja","kind":"","baseUrl":"","vssId":".ja"}),
            // 同一ID重複: vssId ".ja" の本来トラックを優先
            serde_json::json!({"languageCode":"ja","kind":"","baseUrl":"https://www.youtube.com/api/timedtext?v=1","vssId":"x.ja"}),
            serde_json::json!({"languageCode":"ja","kind":"","baseUrl":"https://www.youtube.com/api/timedtext?v=2","vssId":".ja"}),
            serde_json::json!({"languageCode":"ja","kind":"asr","baseUrl":"https://www.youtube.com/api/timedtext?v=3","vssId":"a.ja"}),
            serde_json::json!({"languageCode":"en","kind":"","baseUrl":"https://www.youtube.com/api/timedtext?v=4","vssId":".en"}),
        ];
        let sources = parse_caption_items_impl(items);
        assert_eq!(sources.len(), 3);
        assert_eq!(sources[0].track.id, "manual:ja");
        assert!(sources[0].base_url.contains("v=2"));
        // 指定IDが無ければ同言語の手動トラックで代替
        let selected = select_caption_sources(&sources, Some("manual:ja-JP"));
        assert_eq!(selected[0].track.id, "manual:ja");
        let selected_auto = select_caption_sources(&sources, Some("auto:en-orig"));
        assert_eq!(selected_auto[0].track.id, "manual:en");
        assert!(select_caption_sources(&sources, Some("manual:ko")).is_empty());
    }

    #[test]
    fn url_allowed_parser_bypasses_blocked() {
        // バックスラッシュでパーサと文字列判定がずれる形
        assert!(!url_allowed(r"https://evil.example\@genius.com/", &["genius.com"]));
        assert!(!url_allowed("https://user@genius.com/x", &["genius.com"]));
        assert!(!url_allowed("https://genius.com:8443/x", &["genius.com"]));
        assert!(url_allowed("https://genius.com:443/x", &["genius.com"]));
        assert!(!validate_outgoing_url("https://evil.example/x"));
        assert!(!validate_outgoing_url("http://genius.com/x"));
        assert!(validate_outgoing_url("https://genius.com/x"));
        assert!(validate_outgoing_url("https://apic-desktop.musixmatch.com/ws/1.1/x"));
        assert!(!validate_outgoing_url("https://musixmatch.com.evil.example/x"));
    }

    #[test]
    fn sanitize_and_strip_tags_remove_xss_material() {
        let html = "<div><script>alert(1)</script><style>x{}</style>hello &lt;img src=x onerror=alert(1)&gt;<br>world</div>";
        let text = strip_tags(html);
        assert!(!text.contains("alert(1)</script>"));
        assert!(!text.contains("<script"));
        let clean = sanitize_text(&text, true, 10_000);
        assert!(!clean.contains("<img"), "{clean}");
        assert!(clean.contains("hello"));
        assert_eq!(sanitize_text("a <3 b\u{202e}c\u{0}d", false, 100), "a <3 bcd");
        assert_eq!(
            sanitize_text("<i>word</i> <!-- c -->end", false, 100),
            "word end"
        );
    }

    #[test]
    fn lrc_timestamp_flood_capped() {
        let mut lrc = String::new();
        for i in 0..1_000 {
            lrc.push_str(&format!("[00:{:02}.00]", i % 60));
        }
        lrc.push_str("body");
        let lines = parse_lrc(&lrc);
        assert!(lines.len() <= 16);
    }

    #[test]
    fn input_caps_applied() {
        let input = TrackInput {
            title: "あ".repeat(1_000),
            artist: "b".repeat(1_000),
            track: "c".repeat(1_000),
            duration: 100.0,
            video_id: Some("not valid!!".to_string()),
            description: Some("d".repeat(100_000)),
        };
        let ctx = Ctx::from_input(&input);
        assert!(ctx.title.chars().count() <= 300);
        assert!(ctx.artist.chars().count() <= 300);
        assert!(ctx.track.chars().count() <= 300);
        assert!(ctx.video_id.is_none());
        assert!(ctx.description.unwrap().chars().count() <= 20_000);
    }
}
