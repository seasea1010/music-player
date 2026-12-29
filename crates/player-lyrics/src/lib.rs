//! 歌詞取得クレート。
//!
//! Python版（disco-apple-player/player.py）の歌詞取得を移植したもの。
//! LRCLIB / Musixmatch / NetEase / Kugou / QQ Music / Kuwo / YouTube字幕 /
//! Genius / VocaDB系 / Uta-Net / J-Lyric.net / PetitLyrics / lyrics.ovh /
//! AZLyrics / Vagalume / Letras / YouTube概要欄 を並行に試し、
//! 同期歌詞を優先して返す。指定ソースで取れなければ全ソースに切り替える。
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

impl Ctx {
    fn from_input(input: &TrackInput) -> Self {
        let (artist, track) = lyrics_meta(&input.title, &input.artist, &input.track);
        Ctx {
            title: input.title.clone(),
            artist,
            track,
            duration: input.duration,
            video_id: input.video_id.clone().filter(|v| !v.is_empty()),
            description: input.description.clone(),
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

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(BROWSER_UA)
            .timeout(Duration::from_secs(12))
            .build()
            .unwrap_or_default()
    })
}

fn decode_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::SHIFT_JIS.decode(bytes).0.into_owned(),
    }
}

async fn http_get(url: &str, headers: &[(&str, &str)]) -> Option<String> {
    let mut req = client().get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    Some(decode_bytes(&bytes))
}

async fn http_post_form(
    url: &str,
    headers: &[(&str, &str)],
    form: &[(&str, &str)],
) -> Option<String> {
    let mut req = client()
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form_encode(form));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    Some(decode_bytes(&bytes))
}

async fn http_json(url: &str, headers: &[(&str, &str)]) -> Option<Value> {
    serde_json::from_str(&http_get(url, headers).await?).ok()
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

fn strip_tags(fragment: &str) -> String {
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
fn clean_title(title: &str) -> String {
    static BRACKET: OnceLock<Regex> = OnceLock::new();
    static SUFFIX: OnceLock<Regex> = OnceLock::new();
    static SPACE: OnceLock<Regex> = OnceLock::new();
    let bracket =
        BRACKET.get_or_init(|| Regex::new(r"[\[【(（][^\]】)）]*[\]】)）]").unwrap());
    let suffix = SUFFIX.get_or_init(|| {
        Regex::new(r"(?i)\b(feat\.?|ft\.?|official|mv|music video|lyric video)\b.*$").unwrap()
    });
    let space = SPACE.get_or_init(|| Regex::new(r"\s+").unwrap());
    let t = bracket.replace_all(title, " ");
    let t = suffix.replace_all(&t, " ");
    let t = t.replace(['\'', '"', '-'], " ");
    space.replace_all(&t, " ").trim().to_string()
}

/// 同期歌詞（LRC形式）を [{time, text}, ...] に変換。
fn parse_lrc(text: &str) -> Vec<LyricLine> {
    static LRC: OnceLock<Regex> = OnceLock::new();
    let re = LRC.get_or_init(|| Regex::new(r"\[(\d+):(\d+(?:\.\d+)?)\](.*)").unwrap());
    let mut lines = Vec::new();
    for raw in text.lines() {
        if let Some(c) = re.captures(raw.trim()) {
            let min: f64 = c[1].parse().unwrap_or(0.0);
            let sec: f64 = c[2].parse().unwrap_or(0.0);
            lines.push(LyricLine {
                time: min * 60.0 + sec,
                text: c[3].trim().to_string(),
            });
        }
    }
    lines.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap());
    lines
}

fn norm_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|c| {
            c.is_ascii_alphanumeric()
                || ('ぁ'..='ん').contains(c)
                || ('ァ'..='ヶ').contains(c)
                || ('一'..='龠').contains(c)
        })
        .collect()
}

/// difflib.SequenceMatcher.ratio() の近似（LCSベース）。
fn similarity(a: &str, b: &str) -> f64 {
    let a: Vec<char> = norm_text(a).chars().collect();
    let b: Vec<char> = norm_text(b).chars().collect();
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (a_str, b_str): (String, String) = (a.iter().collect(), b.iter().collect());
    if a_str.contains(&b_str) || b_str.contains(&a_str) {
        return 1.0;
    }
    // LCS 長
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

/// 歌手名・曲名の推定（Python版 _lyrics_meta 相当）。
fn lyrics_meta(title: &str, artist_in: &str, track_in: &str) -> (String, String) {
    let mut artist = artist_in.to_string();
    let mut track = track_in.to_string();
    if track.is_empty() {
        static SEP: OnceLock<Regex> = OnceLock::new();
        let sep = SEP.get_or_init(|| Regex::new(r"\s[-–—]\s").unwrap());
        let parts: Vec<&str> = sep.splitn(title, 2).collect();
        if artist.is_empty() && parts.len() == 2 {
            artist = parts[0].trim().to_string();
            track = clean_title(parts[1]);
        } else {
            track = clean_title(title);
        }
    }
    (artist, track)
}

fn plain_result(text: &str, track: &str, artist: &str, provider: &str) -> Option<LyricsResult> {
    let text = unescape_html(text);
    let text = text.trim();
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 4 || text.chars().count() < 80 {
        return None;
    }
    Some(LyricsResult {
        lines: Vec::new(),
        plain: lines.join("\n"),
        track: track.to_string(),
        artist: artist.to_string(),
        provider: provider.to_string(),
    })
}

fn lrc_result(lrc: &str, track: &str, artist: &str, provider: &str) -> Option<LyricsResult> {
    static CREDIT: OnceLock<Regex> = OnceLock::new();
    let credit =
        CREDIT.get_or_init(|| Regex::new(r"^(作詞|作曲|編曲|制作|出品|词|曲)").unwrap());
    let lines: Vec<LyricLine> = parse_lrc(lrc)
        .into_iter()
        .filter(|ln| !ln.text.is_empty() && !credit.is_match(&ln.text))
        .collect();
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
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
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
    v.get(key).and_then(|x| x.as_f64()).unwrap_or(0.0)
}
fn jarr<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}
fn jbool(v: &Value, key: &str) -> bool {
    v.get(key).and_then(|x| x.as_bool()).unwrap_or(false)
}

// ===== LRCLIB =====

async fn lrclib_get(path: &str, params: &[(&str, &str)]) -> Option<Value> {
    let url = format!("https://lrclib.net{path}?{}", query_encode(params));
    http_json(&url, &[("User-Agent", "Disco-Apple (Discord music bot)")]).await
}

async fn fetch_lrclib(ctx: Ctx) -> Option<LyricsResult> {
    let mut candidates: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |items: Vec<Value>, candidates: &mut Vec<Value>| {
        for c in items {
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
    for query in &queries {
        if let Some(Value::Array(items)) = lrclib_get("/api/search", &[("q", query)]).await {
            add(items, &mut candidates);
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let score = |c: &Value| -> f64 {
        let diff = if ctx.duration > 0.0 {
            (jf64(c, "duration") - ctx.duration).abs()
        } else {
            0.0
        };
        let title_sim = similarity(&ctx.track, &jstr(c, "trackName"))
            .max(similarity(&cleaned, &jstr(c, "trackName")));
        let artist_sim = if ctx.artist.is_empty() {
            0.5
        } else {
            similarity(&ctx.artist, &jstr(c, "artistName"))
        };
        let synced = !jstr(c, "syncedLyrics").is_empty();
        let bad_synced = synced && ctx.duration > 0.0 && diff > 20.0;
        title_sim * 50.0 + artist_sim * 30.0 - diff.min(60.0) * 1.5
            + if synced && !bad_synced { 15.0 } else { 0.0 }
            - if bad_synced { 40.0 } else { 0.0 }
    };
    let best = candidates
        .iter()
        .max_by(|a, b| score(a).partial_cmp(&score(b)).unwrap())?;
    let lines = parse_lrc(&jstr(best, "syncedLyrics"));
    let plain = jstr(best, "plainLyrics");
    if lines.is_empty() && plain.is_empty() {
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
        track: jstr(best, "trackName"),
        artist: jstr(best, "artistName"),
        provider: "LRCLIB".to_string(),
    })
}

// ===== Musixmatch =====

async fn musixmatch_get(path: &str, params: &[(&str, &str)]) -> Option<Value> {
    static TOKEN: tokio::sync::Mutex<Option<String>> = tokio::sync::Mutex::const_new(None);
    let token = {
        let mut guard = TOKEN.lock().await;
        if guard.is_none() {
            let data = http_json(
                "https://apic-desktop.musixmatch.com/ws/1.1/token.get\
                 ?user_language=en&app_id=web-desktop-app-v1.0",
                &[],
            )
            .await?;
            let t = data
                .pointer("/message/body/user_token")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if t.is_empty() {
                return None;
            }
            *guard = Some(t);
        }
        guard.clone().unwrap()
    };
    let mut all: Vec<(&str, &str)> = params.to_vec();
    all.push(("app_id", "web-desktop-app-v1.0"));
    all.push(("usertoken", &token));
    let url = format!(
        "https://apic-desktop.musixmatch.com/ws/1.1/{path}?{}",
        query_encode(&all)
    );
    http_json(&url, &[]).await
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
    tracks.retain(|t| jbool(t, "has_subtitles") || jbool(t, "has_lyrics"));
    tracks.retain(|t| {
        similarity(&ctx.track, &jstr(t, "track_name")) >= 0.5
            || (!ctx.artist.is_empty()
                && similarity(&ctx.artist, &jstr(t, "artist_name")) >= 0.5)
    });
    if tracks.is_empty() {
        return None;
    }
    let score = |tr: &Value| -> f64 {
        let diff = if ctx.duration > 0.0 {
            (jf64(tr, "track_length") - ctx.duration).abs()
        } else {
            0.0
        };
        similarity(&ctx.track, &jstr(tr, "track_name")) * 50.0
            + if ctx.artist.is_empty() {
                15.0
            } else {
                similarity(&ctx.artist, &jstr(tr, "artist_name")) * 30.0
            }
            - diff.min(60.0) * 1.5
            + if jbool(tr, "has_subtitles") { 15.0 } else { 0.0 }
    };
    let best = tracks
        .iter()
        .max_by(|a, b| score(a).partial_cmp(&score(b)).unwrap())?
        .clone();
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
            lines = parse_lrc(body);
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
    if lines.is_empty() && plain.is_empty() {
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
    songs.retain(|song| {
        similarity(&ctx.track, &jstr(song, "name")) >= 0.4
            || (!ctx.artist.is_empty() && similarity(&ctx.artist, &artists_of(song)) >= 0.5)
    });
    if songs.is_empty() {
        return None;
    }
    let score = |song: &Value| -> f64 {
        let diff = if ctx.duration > 0.0 {
            (jf64(song, "dt") / 1000.0 - ctx.duration).abs()
        } else {
            0.0
        };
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
    songs.sort_by(|a, b| score(b).partial_cmp(&score(a)).unwrap());
    static CREDIT: OnceLock<Regex> = OnceLock::new();
    let credit = CREDIT.get_or_init(|| Regex::new(r"^(作詞|作曲|編曲|制作|出品)").unwrap());
    for song in songs.iter().take(3) {
        let id = song
            .get("id")
            .map(|v| match v {
                Value::Number(n) => n.to_string(),
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let url = format!("https://music.163.com/api/song/lyric?id={id}&lv=1&kv=1&tv=-1");
        let Some(lyric_data) =
            http_json(&url, &[("Referer", "https://music.163.com/")]).await
        else {
            continue;
        };
        let lrc = lyric_data
            .pointer("/lrc/lyric")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let lines: Vec<LyricLine> = parse_lrc(lrc)
            .into_iter()
            .filter(|ln| !credit.is_match(&ln.text))
            .collect();
        if !lines.is_empty() {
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
async fn caption_sources(video_id: &str) -> Vec<CaptionSource> {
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
        return Vec::new();
    };
    let Some(start) = page.find("\"captionTracks\":") else {
        return Vec::new();
    };
    let rest = &page[start + "\"captionTracks\":".len()..];
    let Some(arr_start) = rest.find('[') else {
        return Vec::new();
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
        return Vec::new();
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&rest[arr_start..end]) else {
        return Vec::new();
    };
    let mut sources = Vec::new();
    for item in items {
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
        let mut name = lang_display_name(&lang, &fallback);
        if auto {
            name = format!("{name}（自動生成）");
        }
        sources.push(CaptionSource {
            track: CaptionTrack {
                id: format!("{}:{lang}", if auto { "auto" } else { "manual" }),
                name,
                lang,
                auto,
            },
            base_url: jstr(&item, "baseUrl"),
        });
    }
    // 日本語を先頭に、手動を自動より前に
    sources.sort_by(|a, b| {
        a.track
            .auto
            .cmp(&b.track.auto)
            .then(
                (!a.track.lang.starts_with("ja")).cmp(&(!b.track.lang.starts_with("ja"))),
            )
            .then(a.track.name.cmp(&b.track.name))
    });
    let mut seen = HashSet::new();
    sources.retain(|s| seen.insert(s.track.name.clone()));
    sources
}

/// 字幕トラック一覧をYouTubeメニューの表示名で返す。
pub async fn list_caption_tracks(track: &TrackInput) -> Vec<CaptionTrack> {
    let Some(video_id) = track.video_id.as_deref().filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    caption_sources(video_id)
        .await
        .into_iter()
        .map(|s| s.track)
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
        let text = space.replace_all(text.trim(), " ").to_string();
        if text.is_empty() || text == "[音楽]" || text == "[Music]" {
            continue;
        }
        if lines.last().map(|l| l.text == text).unwrap_or(false) {
            continue;
        }
        lines.push(LyricLine {
            time: jf64(event, "tStartMs") / 1000.0,
            text,
        });
    }
    lines
}

async fn fetch_captions(ctx: &Ctx, track_id: Option<&str>) -> Option<LyricsResult> {
    let video_id = ctx.video_id.as_deref()?;
    let sources = caption_sources(video_id).await;
    if sources.is_empty() {
        return None;
    }
    let mut ordered: Vec<&CaptionSource> = Vec::new();
    if let Some(id) = track_id {
        ordered.extend(sources.iter().filter(|s| s.track.id == id));
    } else {
        for auto in [false, true] {
            for lang in ["ja", "ja-orig", "en", "en-orig"] {
                ordered.extend(
                    sources
                        .iter()
                        .filter(|s| s.track.auto == auto && s.track.lang == lang),
                );
            }
        }
        ordered.extend(sources.iter());
    }
    let mut tried = HashSet::new();
    for source in ordered {
        if !tried.insert(source.track.id.clone()) || source.base_url.is_empty() {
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
        let lines = parse_json3_captions(&data);
        if !lines.is_empty() {
            return Some(LyricsResult {
                plain: lines
                    .iter()
                    .map(|l| l.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                lines,
                track: ctx.title.clone(),
                artist: "YouTube字幕".to_string(),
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
    hits.retain(|h| similarity(&ctx.track, &jstr(h, "title")) >= 0.35);
    let best = hits
        .iter()
        .max_by(|a, b| {
            let sa = similarity(&ctx.track, &jstr(a, "title")) * 50.0
                + similarity(&ctx.artist, &jstr(a, "artist_names")) * 30.0;
            let sb = similarity(&ctx.track, &jstr(b, "title")) * 50.0
                + similarity(&ctx.artist, &jstr(b, "artist_names")) * 30.0;
            sa.partial_cmp(&sb).unwrap()
        })?
        .clone();
    let page = http_get(&jstr(&best, "url"), &[]).await?;
    static CONTAINER: OnceLock<Regex> = OnceLock::new();
    static CONTAINER2: OnceLock<Regex> = OnceLock::new();
    static BRACKET: OnceLock<Regex> = OnceLock::new();
    let container = CONTAINER
        .get_or_init(|| Regex::new(r#"(?s)data-lyrics-container="true"[^>]*>(.*?)</div>"#).unwrap());
    let container2 = CONTAINER2.get_or_init(|| {
        Regex::new(r#"(?s)<div[^>]*class="[^"]*Lyrics__Container[^"]*"[^>]*>(.*?)</div>"#)
            .unwrap()
    });
    let bracket = BRACKET.get_or_init(|| Regex::new(r"\[.*?\]").unwrap());
    let mut parts: Vec<String> = container
        .captures_iter(&page)
        .map(|c| strip_tags(&c[1]))
        .collect();
    if parts.is_empty() {
        parts = container2
            .captures_iter(&page)
            .map(|c| strip_tags(&c[1]))
            .collect();
    }
    let joined = parts.join("\n");
    let text = bracket.replace_all(&joined, "");
    let title = jstr(&best, "title");
    let artist = jstr(&best, "artist_names");
    plain_result(
        &text,
        if title.is_empty() { &ctx.track } else { &title },
        if artist.is_empty() {
            &ctx.artist
        } else {
            &artist
        },
        "Genius",
    )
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
    static BODY: OnceLock<Regex> = OnceLock::new();
    let link =
        LINK.get_or_init(|| Regex::new(r#"href="(https://www\.azlyrics\.com/lyrics/[^"]+)""#).unwrap());
    let body = BODY.get_or_init(|| {
        Regex::new(r"(?s)<!-- Usage of azlyrics\.com content.*?-->(.*?)</div>").unwrap()
    });
    let url = link.captures(&page)?[1].to_string();
    let song_page = http_get(&url, &[]).await?;
    let m = body.captures(&song_page)?;
    plain_result(&strip_tags(&m[1]), &ctx.track, &ctx.artist, "AZLyrics")
}

// ===== Kugou =====

async fn fetch_kugou(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_track_artist();
    let url = format!(
        "http://mobilecdn.kugou.com/api/v3/search/song?format=json&keyword={}&page=1&pagesize=10",
        enc(&query)
    );
    let data = http_json(&url, &[]).await?;
    let mut songs: Vec<Value> = data
        .pointer("/data/info")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    songs.retain(|s| similarity(&ctx.track, &jstr(s, "songname")) >= 0.35);
    if songs.is_empty() {
        return None;
    }
    songs.sort_by(|a, b| {
        let score = |s: &Value| {
            similarity(&ctx.track, &jstr(s, "songname")) * 50.0
                + similarity(&ctx.artist, &jstr(s, "singername")) * 30.0
                - if ctx.duration > 0.0 {
                    (jf64(s, "duration") - ctx.duration).abs()
                } else {
                    0.0
                }
        };
        score(b).partial_cmp(&score(a)).unwrap()
    });
    for song in songs.iter().take(3) {
        let dur_ms = ((if ctx.duration > 0.0 {
            ctx.duration
        } else {
            jf64(song, "duration")
        }) * 1000.0) as i64;
        let cand_url = format!(
            "http://krcs.kugou.com/search?ver=1&man=yes&client=mobi&keyword={}&duration={dur_ms}&hash={}",
            enc(&query),
            enc(&jstr(song, "hash"))
        );
        let Some(cand) = http_json(&cand_url, &[]).await else {
            continue;
        };
        for c in jarr(&cand, "candidates").iter().take(2) {
            let id = c
                .get("id")
                .map(|v| match v {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            let dl_url = format!(
                "http://lyrics.kugou.com/download?ver=1&client=pc&fmt=lrc&charset=utf8&id={}&accesskey={}",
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
            let name = jstr(song, "songname");
            let singer = jstr(song, "singername");
            if let Some(result) = lrc_result(
                &lrc,
                if name.is_empty() { &ctx.track } else { &name },
                if singer.is_empty() {
                    &ctx.artist
                } else {
                    &singer
                },
                "Kugou",
            ) {
                return Some(result);
            }
        }
    }
    None
}

// ===== QQ Music =====

async fn fetch_qq(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_track_artist();
    let mut songs: Vec<Value> = Vec::new();
    for _ in 0..2 {
        let url = format!(
            "https://c.y.qq.com/splcloud/fcgi-bin/smartbox_new.fcg?format=json&key={}",
            enc(&query)
        );
        if let Some(data) = http_json(&url, &[("Referer", "https://y.qq.com/")]).await {
            songs = data
                .pointer("/data/song/itemlist")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if !songs.is_empty() {
                break;
            }
        }
    }
    songs.retain(|s| similarity(&ctx.track, &jstr(s, "name")) >= 0.35);
    if songs.is_empty() {
        return None;
    }
    songs.sort_by(|a, b| {
        let score = |s: &Value| {
            similarity(&ctx.track, &jstr(s, "name")) * 50.0
                + similarity(&ctx.artist, &jstr(s, "singer")) * 30.0
        };
        score(b).partial_cmp(&score(a)).unwrap()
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
        ) {
            return Some(result);
        }
    }
    None
}

// ===== Kuwo =====

async fn fetch_kuwo(ctx: Ctx) -> Option<LyricsResult> {
    let query = ctx.query_track_artist();
    let raw = http_get(
        &format!(
            "http://search.kuwo.cn/r.s?all={}&ft=music&itemset=web_2013&client=kt&pn=0&rn=10&rformat=json&encoding=utf8",
            enc(&query)
        ),
        &[],
    )
    .await?;
    let data: Value = serde_json::from_str(&raw)
        .or_else(|_| serde_json::from_str(&raw.replace('\'', "\"")))
        .ok()?;
    let mut songs: Vec<Value> = jarr(&data, "abslist").to_vec();
    songs.retain(|s| similarity(&ctx.track, &jstr(s, "SONGNAME")) >= 0.35);
    if songs.is_empty() {
        return None;
    }
    songs.sort_by(|a, b| {
        let score = |s: &Value| {
            similarity(&ctx.track, &jstr(s, "SONGNAME")) * 50.0
                + similarity(&ctx.artist, &jstr(s, "ARTIST")) * 30.0
        };
        score(b).partial_cmp(&score(a)).unwrap()
    });
    for song in songs.iter().take(3) {
        let music_id = jstr(song, "MUSICRID").replace("MUSIC_", "");
        if music_id.is_empty() {
            continue;
        }
        let Some(info) = http_json(
            &format!("http://m.kuwo.cn/newh5/singles/songinfoandlrc?musicId={}", enc(&music_id)),
            &[],
        )
        .await
        else {
            continue;
        };
        let lrclist = info
            .pointer("/data/lrclist")
            .and_then(|v| v.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[]);
        let lines: Vec<LyricLine> = lrclist
            .iter()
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
                        .unwrap_or(0.0);
                    Some(LyricLine { time, text })
                }
            })
            .collect();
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
                track: if name.is_empty() { ctx.track.clone() } else { name },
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
            "{base}/api/songs?query={}&fields=Lyrics,Names&maxResults=10&getTotalCount=false&nameMatchMode=Exact&sort=RatingScore",
            enc(&ctx.track)
        );
        let Some(data) = http_json(&url, &[]).await else {
            continue;
        };
        for song in jarr(&data, "items") {
            let mut names = vec![jstr(song, "name")];
            for n in jarr(song, "names") {
                names.push(jstr(n, "value"));
            }
            let best_sim = names
                .iter()
                .map(|n| similarity(&ctx.track, n))
                .fold(0.0f64, f64::max);
            if best_sim < 0.4 {
                continue;
            }
            let mut lyrics: Vec<&Value> = jarr(song, "lyrics").iter().collect();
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
    let page = http_get(
        &format!(
            "https://www.uta-net.com/user/ichiran.html?Aselect=2&Bselect=3&Keyword={keyword}"
        ),
        &[],
    )
    .await?;
    static LINK: OnceLock<Regex> = OnceLock::new();
    static BODY: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| Regex::new(r#"href="(/song/\d+/)"#).unwrap());
    let body =
        BODY.get_or_init(|| Regex::new(r#"(?s)id="kashi_area"[^>]*>(.*?)</div>"#).unwrap());
    let mut seen = HashSet::new();
    for cap in link.captures_iter(&page) {
        let href = cap[1].to_string();
        if !seen.insert(href.clone()) {
            continue;
        }
        let Some(song_page) = http_get(&format!("https://www.uta-net.com{href}"), &[]).await
        else {
            continue;
        };
        if let Some(m) = body.captures(&song_page) {
            if let Some(result) =
                plain_result(&strip_tags(&m[1]), &ctx.track, &ctx.artist, "Uta-Net")
            {
                return Some(result);
            }
        }
    }
    None
}

// ===== J-Lyric.net =====

async fn fetch_jlyric(ctx: Ctx) -> Option<LyricsResult> {
    let page = http_get(
        &format!(
            "https://j-lyric.net/search.php?kt={}&ka={}",
            enc(&ctx.track),
            enc(&ctx.artist)
        ),
        &[],
    )
    .await?;
    static LINK: OnceLock<Regex> = OnceLock::new();
    static BODY: OnceLock<Regex> = OnceLock::new();
    let link = LINK
        .get_or_init(|| Regex::new(r#"href="(https://j-lyric\.net/artist/[^"]+)""#).unwrap());
    let body = BODY.get_or_init(|| {
        Regex::new(r#"(?s)<p[^>]*(?:id|class)="Lyric"[^>]*>(.+?)</p>"#).unwrap()
    });
    let mut seen = HashSet::new();
    let mut count = 0;
    for cap in link.captures_iter(&page) {
        let href = cap[1].to_string();
        if !seen.insert(href.clone()) {
            continue;
        }
        count += 1;
        if count > 3 {
            break;
        }
        let Some(song_page) = http_get(&href, &[]).await else {
            continue;
        };
        if let Some(m) = body.captures(&song_page) {
            if let Some(result) =
                plain_result(&strip_tags(&m[1]), &ctx.track, &ctx.artist, "J-Lyric.net")
            {
                return Some(result);
            }
        }
    }
    None
}

// ===== PetitLyrics =====

async fn fetch_petitlyrics(ctx: Ctx) -> Option<LyricsResult> {
    let page = http_get(
        &format!(
            "https://petitlyrics.com/search_lyrics?title={}&artist={}",
            enc(&ctx.track),
            enc(&ctx.artist)
        ),
        &[],
    )
    .await?;
    static LINK: OnceLock<Regex> = OnceLock::new();
    let link = LINK.get_or_init(|| Regex::new(r#"href="/lyrics/(\d+)""#).unwrap());
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for cap in link.captures_iter(&page) {
        let id = cap[1].to_string();
        if seen.insert(id.clone()) {
            ids.push(id);
        }
        if ids.len() >= 3 {
            break;
        }
    }
    for lyrics_id in ids {
        for _ in 0..2 {
            let referer = format!("https://petitlyrics.com/lyrics/{lyrics_id}");
            let Some(raw) = http_post_form(
                "https://petitlyrics.com/com/get_lyrics.ajax",
                &[
                    ("Referer", &referer),
                    ("X-Requested-With", "XMLHttpRequest"),
                ],
                &[("lyrics_id", &lyrics_id)],
            )
            .await
            else {
                continue;
            };
            let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let lines: Vec<String> = items
                .iter()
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
    let mus = jarr(&data, "mus");
    if let Some(first) = mus.first() {
        return plain_result(&jstr(first, "text"), &ctx.track, &ctx.artist, "Vagalume");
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
    let link = LINK
        .get_or_init(|| Regex::new(r#"href="(https://www\.letras\.mus\.br/[^"]+/)"#).unwrap());
    let body = BODY.get_or_init(|| {
        Regex::new(r#"(?s)<div class="lyric-original">(.+?)</div>\s*</div>"#).unwrap()
    });
    let mut seen = HashSet::new();
    let mut count = 0;
    for cap in link.captures_iter(&page) {
        let href = cap[1].to_string();
        if href.contains("/busca") || !seen.insert(href.clone()) {
            continue;
        }
        count += 1;
        if count > 3 {
            break;
        }
        let Some(song_page) = http_get(&href, &[]).await else {
            continue;
        };
        if let Some(m) = body.captures(&song_page) {
            if let Some(result) =
                plain_result(&strip_tags(&m[1]), &ctx.track, &ctx.artist, "Letras")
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
    let lines: Vec<&str> = description
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.contains("http"))
        .collect();
    if lines.len() >= 8 {
        return Some(LyricsResult {
            lines: Vec::new(),
            plain: lines.join("\n"),
            track: ctx.title.clone(),
            artist: "概要欄".to_string(),
            provider: "YouTube概要欄".to_string(),
        });
    }
    None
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

async fn fetch_all(ctx: &Ctx) -> Option<LyricsResult> {
    let list = providers();
    let total = list.len();
    let mut set = tokio::task::JoinSet::new();
    for (index, (_id, _name, func)) in list.into_iter().enumerate() {
        let priority = total - index;
        let ctx = ctx.clone();
        set.spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(25), func(ctx))
                .await
                .ok()
                .flatten();
            (priority, result)
        });
    }
    let started = Instant::now();
    let mut results: Vec<(usize, LyricsResult)> = Vec::new();
    while !set.is_empty() {
        let remaining = Duration::from_secs(25).saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, set.join_next()).await {
            Ok(Some(Ok((priority, Some(result))))) => results.push((priority, result)),
            Ok(Some(_)) => {}
            _ => break,
        }
        // 同期歌詞が取れていて5秒待ったら、遅いソースは切り上げる
        if results.iter().any(|(_, r)| !r.lines.is_empty())
            && started.elapsed() > Duration::from_secs(5)
        {
            break;
        }
        if started.elapsed() > Duration::from_secs(18) {
            break;
        }
    }
    set.abort_all();
    results
        .into_iter()
        .max_by(|(pa, a), (pb, b)| {
            let score = |priority: usize, r: &LyricsResult| {
                (if r.lines.is_empty() { 0.0 } else { 100.0 })
                    + priority as f64
                    + r.lines.len().min(60) as f64 * 0.1
            };
            score(*pa, a).partial_cmp(&score(*pb, b)).unwrap()
        })
        .map(|(_, r)| r)
}

/// 歌詞を取得する。
///
/// `source` は "auto"、プロバイダID（"lrclib" / "musixmatch" / "netease" /
/// "kugou" / "qq" / "kuwo" / "captions-auto" / "genius" / "vocadb" /
/// "utanet" / "jlyric" / "petitlyrics" / "lyricsovh" / "azlyrics" /
/// "vagalume" / "letras" / "description"）、または字幕指定
/// "captions:<manual:ja 等>"。指定ソースで取れなければ全ソースに切り替える。
pub async fn fetch_lyrics(track: &TrackInput, source: &str) -> Option<LyricsResult> {
    let ctx = Ctx::from_input(track);
    if let Some(caption_id) = source.strip_prefix("captions:") {
        if let Some(result) = fetch_captions(&ctx, Some(caption_id)).await {
            return Some(result);
        }
        return fetch_all(&ctx).await;
    }
    if source != "auto" && !source.is_empty() {
        for (id, _name, func) in providers() {
            if id == source {
                if let Some(result) = func(ctx.clone()).await {
                    return Some(result);
                }
                break;
            }
        }
    }
    fetch_all(&ctx).await
}
