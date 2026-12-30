// ============================================================
// AetherYT - Rust Core v1.0.4
//
// Kenapa v1.0.3 error "Video source empty":
// rusty_ytdl 0.7.4 masih bisa baca metadata, tapi URL stream
// yang dikembalikan YouTube sekarang kosong (SABR / PO token).
// Jadi extractor lama dibuang total, diganti InnerTube langsung:
//
//   1. VISIONOS 1.02      -> URL langsung, tanpa PO token,
//                            tanpa JS solver (tidak ada n/sig)
//   2. IOS_PRODUCER       -> cadangan, termasuk video made-for-kids
//   3. VISIONOS 1.04      -> cadangan terakhir
//
// visitorData diambil dari /youtubei/v1/visitor_id dan dikirim
// balik di context.client.visitorData + header X-Goog-Visitor-Id.
// Tanpa itu VISIONOS langsung kena "Sign in to confirm you're
// not a bot".
//
// Video H.264 dan audio AAC datang terpisah (adaptive), diunduh
// per potongan 8 MiB pakai Range, lalu digabung jadi MP4
// progresif di sini (tanpa ffmpeg, tanpa re-encode).
// Muxer mendukung MP4 progresif dan fragmented MP4 (moof/trun).
//
// Semua panic ditangkap catch_unwind di thread ber-stack 8MB,
// diubah jadi pesan error JSON. Tidak ada unwrap di jalur JNI.
// ============================================================
use jni::objects::{JObject, JString};
use jni::sys::{jboolean, jstring};
use jni::JNIEnv;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::runtime::Runtime;

// ------------------------------------------------------------
// Runtime + panic guard
// ------------------------------------------------------------
fn runtime() -> Result<&'static Runtime, String> {
    static RT: OnceLock<Option<Runtime>> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .ok()
    })
    .as_ref()
    .ok_or_else(|| "Gagal membuat Tokio runtime".to_string())
}

fn panic_msg(e: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = e.downcast_ref::<&str>() {
        format!("Rust panic: {}", s)
    } else if let Some(s) = e.downcast_ref::<String>() {
        format!("Rust panic: {}", s)
    } else {
        "Rust panic (tidak diketahui)".to_string()
    }
}

fn run_async<F, T>(fut: F) -> Result<T, String>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("aetheryt-rust".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let rt = runtime()?;
                Ok::<T, String>(rt.block_on(fut))
            }))
        })
        .map_err(|e| format!("Gagal membuat thread Rust: {}", e))?;
    match handle.join() {
        Ok(Ok(result)) => result,
        Ok(Err(panic)) => Err(panic_msg(panic)),
        Err(panic) => Err(panic_msg(panic)),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

// ------------------------------------------------------------
// JSON hasil untuk Kotlin (format sama seperti versi lama)
// ------------------------------------------------------------
#[derive(Serialize)]
struct FormatInfo {
    itag: u64,
    label: String,
    height: Option<u64>,
    fps: Option<u64>,
    has_audio: bool,
    has_video: bool,
    bitrate: u64,
    audio_bitrate: Option<u64>,
    content_length: Option<String>,
}
#[derive(Serialize)]
struct InfoResult {
    ok: bool,
    error: String,
    title: String,
    author: String,
    duration_seconds: String,
    views: String,
    thumbnail: String,
    video_id: String,
    description: String,
    formats: Vec<FormatInfo>,
}
#[derive(Serialize)]
struct DownloadResult {
    ok: bool,
    error: String,
    path: String,
    title: String,
}

fn err_info(e: String) -> String {
    serde_json::to_string(&InfoResult {
        ok: false,
        error: e,
        title: String::new(),
        author: String::new(),
        duration_seconds: String::new(),
        views: String::new(),
        thumbnail: String::new(),
        video_id: String::new(),
        description: String::new(),
        formats: vec![],
    })
    .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"serialize error\"}".into())
}
fn err_download(e: String) -> String {
    serde_json::to_string(&DownloadResult {
        ok: false,
        error: e,
        path: String::new(),
        title: String::new(),
    })
    .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"serialize error\"}".into())
}
fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if "\\/:*?\"<>|".contains(c) || (c as u32) < 32 {
                '_'
            } else {
                c
            }
        })
        .collect();
    let s: String = s.trim().chars().take(90).collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        "video".to_string()
    } else {
        s
    }
}
fn jstr(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s).map(|v| v.into()).unwrap_or_default()
}
fn to_jstring(env: &mut JNIEnv, s: String) -> jstring {
    env.new_string(s)
        .map(|v| v.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

// ------------------------------------------------------------
// Ambil video ID dari link / teks share
// ------------------------------------------------------------
fn take_id(s: &str) -> Option<String> {
    let cand: String = s
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if cand.len() >= 11 {
        Some(cand[..11].to_string())
    } else {
        None
    }
}

fn extract_video_id(input: &str) -> Option<String> {
    for token in input.split_whitespace() {
        let token = token.trim_matches(|c| "<>\"'()[]{}".contains(c));
        if token.len() == 11
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Some(token.to_string());
        }
        if !token.contains("youtu") {
            continue;
        }
        for marker in [
            "youtu.be/",
            "/shorts/",
            "/live/",
            "/embed/",
            "/v/",
            "watch?v=",
            "&v=",
            "?v=",
        ] {
            if let Some(pos) = token.find(marker) {
                if let Some(id) = take_id(&token[pos + marker.len()..]) {
                    return Some(id);
                }
            }
        }
    }
    None
}

// ------------------------------------------------------------
// InnerTube client
// ------------------------------------------------------------
#[derive(Clone, Copy)]
struct ClientCfg {
    name: &'static str,
    client_name: &'static str,
    version: &'static str,
    id: &'static str,
    ua: &'static str,
    device_make: &'static str,
    device_model: &'static str,
    os_name: &'static str,
    os_version: &'static str,
}

const CLIENTS: &[ClientCfg] = &[
    ClientCfg {
        name: "visionos",
        client_name: "VISIONOS",
        version: "1.02",
        id: "101",
        ua: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 \
             (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
        device_make: "Apple",
        device_model: "RealityDevice17,1",
        os_name: "visionOS",
        os_version: "26.5.23O471",
    },
    ClientCfg {
        name: "ios_producer",
        client_name: "IOS_PRODUCER",
        version: "0.147.945",
        id: "92",
        ua: "com.google.ios.youtubeproducer/0.147.945 \
             (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        device_make: "Apple",
        device_model: "iPhone16,2",
        os_name: "iPhone",
        os_version: "18.3.2.22D82",
    },
    ClientCfg {
        name: "visionos104",
        client_name: "VISIONOS",
        version: "1.04",
        id: "101",
        ua: "com.google.visionos.youtube/1.04 \
             (RealityDevice17,1; U; CPU visionOS 26_6_0 like Mac OS X; US)",
        device_make: "Apple",
        device_model: "RealityDevice17,1",
        os_name: "visionOS",
        os_version: "26.6.0",
    },
];

#[derive(Clone)]
struct Format {
    itag: u64,
    mime: String,
    codecs: String,
    url: String,
    muxed: bool,
    height: Option<u64>,
    fps: Option<u64>,
    bitrate: u64,
    content_length: Option<u64>,
    quality_label: Option<String>,
    is_drc: bool,
    is_vb: bool,
    audio_display: Option<String>,
    audio_default: bool,
    audio_auto_dubbed: bool,
    xtags: Option<String>,
}
impl Format {
    fn is_avc1_video(&self) -> bool {
        !self.muxed && self.mime == "video/mp4" && self.codecs.contains("avc1")
    }
    fn is_aac_audio(&self) -> bool {
        !self.muxed && self.mime == "audio/mp4" && self.codecs.contains("mp4a")
    }
    fn is_muxed_mp4(&self) -> bool {
        self.muxed && self.mime == "video/mp4" && self.codecs.contains("avc1")
    }
    fn usable(&self) -> bool {
        self.is_avc1_video() || self.is_aac_audio() || self.is_muxed_mp4()
    }
}

#[derive(Clone)]
struct PlayerData {
    title: String,
    author: String,
    duration_seconds: String,
    views: String,
    thumbnail: String,
    description: String,
    formats: Vec<Format>,
    client_index: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum ErrKind {
    Bot,
    RateLimit,
    Retryable,
    Other,
}
struct PlayerError {
    kind: ErrKind,
    msg: String,
}
impl PlayerError {
    fn new(kind: ErrKind, msg: String) -> Self {
        PlayerError { kind, msg }
    }
    fn other(msg: String) -> Self {
        PlayerError::new(ErrKind::Other, msg)
    }
}

fn http_client() -> Result<reqwest::Client, String> {
    static HTTP: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(180))
            .build()
            .ok()
    })
    .clone()
    .ok_or_else(|| "Gagal membuat HTTP client".to_string())
}

fn make_cpn() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos ^ ((std::process::id() as u64) << 32) ^ n.wrapping_mul(0x9E3779B97F4A7C15);
    if x == 0 {
        x = 0x2545F4914F6CDD1D;
    }
    const ALPH: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(16);
    for _ in 0..16 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push(ALPH[(x % 64) as usize] as char);
    }
    out
}

// ------------------------------------------------------------
// visitorData
// ------------------------------------------------------------
fn visitor_cache() -> &'static Mutex<Option<String>> {
    static CACHE: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

async fn fetch_visitor_id(http: &reqwest::Client) -> Option<String> {
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20250213.05.00",
                "hl": "en",
                "gl": "US",
                "timeZone": "UTC",
                "utcOffsetMinutes": 0
            },
            "user": {"lockedSafetyMode": false}
        }
    });
    let resp = http
        .post("https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false")
        .header("X-YouTube-Client-Name", "1")
        .header("X-YouTube-Client-Version", "2.20250213.05.00")
        .header("Origin", "https://www.youtube.com")
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:128.0) Gecko/20100101 Firefox/128.0",
        )
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.5")
        .header(reqwest::header::COOKIE, "SOCS=CAE=")
        .timeout(Duration::from_secs(20))
        .json(&body)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    root["responseContext"]["visitorData"]
        .as_str()
        .map(|s| s.to_string())
}

async fn get_visitor(http: &reqwest::Client, force: bool) -> Option<String> {
    if !force {
        if let Some(v) = lock(visitor_cache()).clone() {
            return Some(v);
        }
    }
    if let Some(v) = fetch_visitor_id(http).await {
        *lock(visitor_cache()) = Some(v.clone());
        return Some(v);
    }
    lock(visitor_cache()).clone()
}

// ------------------------------------------------------------
// Player request + parsing
// ------------------------------------------------------------
async fn player_once(
    http: &reqwest::Client,
    cfg: &ClientCfg,
    video_id: &str,
    visitor: Option<&str>,
) -> Result<Value, PlayerError> {
    let mut client = serde_json::Map::new();
    client.insert("clientName".into(), json!(cfg.client_name));
    client.insert("clientVersion".into(), json!(cfg.version));
    client.insert("deviceMake".into(), json!(cfg.device_make));
    client.insert("deviceModel".into(), json!(cfg.device_model));
    client.insert("osName".into(), json!(cfg.os_name));
    client.insert("osVersion".into(), json!(cfg.os_version));
    client.insert("userAgent".into(), json!(cfg.ua));
    client.insert("hl".into(), json!("en"));
    client.insert("gl".into(), json!("US"));
    client.insert("timeZone".into(), json!("UTC"));
    client.insert("utcOffsetMinutes".into(), json!(0));
    if let Some(v) = visitor {
        client.insert("visitorData".into(), json!(v));
    }
    let body = json!({
        "context": {
            "client": Value::Object(client),
            "user": {"lockedSafetyMode": false}
        },
        "videoId": video_id,
        "cpn": make_cpn(),
        "playbackContext": {
            "contentPlaybackContext": {"html5Preference": "HTML5_PREF_WANTS"}
        },
        "contentCheckOk": true,
        "racyCheckOk": true
    });
    let mut req = http
        .post("https://www.youtube.com/youtubei/v1/player?prettyPrint=false")
        .header("X-YouTube-Client-Name", cfg.id)
        .header("X-YouTube-Client-Version", cfg.version)
        .header("Origin", "https://www.youtube.com")
        .header(reqwest::header::USER_AGENT, cfg.ua)
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.5")
        .timeout(Duration::from_secs(30))
        .json(&body);
    if let Some(v) = visitor {
        req = req.header("X-Goog-Visitor-Id", v);
    }
    let resp = req.send().await.map_err(|e| {
        if e.is_timeout() {
            PlayerError::new(
                ErrKind::Retryable,
                "Koneksi ke YouTube timeout. Cek internet lalu coba lagi.".into(),
            )
        } else {
            PlayerError::new(
                ErrKind::Retryable,
                format!("Koneksi ke YouTube gagal: {}", e),
            )
        }
    })?;
    let status = resp.status();
    if status.as_u16() == 429 {
        return Err(PlayerError::new(
            ErrKind::RateLimit,
            "YouTube membatasi request (HTTP 429). Tunggu beberapa menit, jangan tekan berulang."
                .into(),
        ));
    }
    if status.is_server_error() {
        return Err(PlayerError::new(
            ErrKind::Retryable,
            format!("Server YouTube error (HTTP {})", status.as_u16()),
        ));
    }
    if !status.is_success() {
        return Err(PlayerError::other(format!(
            "YouTube menolak request (HTTP {})",
            status.as_u16()
        )));
    }
    let text = resp.text().await.map_err(|e| {
        PlayerError::new(
            ErrKind::Retryable,
            format!("Gagal membaca respons YouTube: {}", e),
        )
    })?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|_| PlayerError::other("Respons YouTube tidak bisa dibaca".into()))?;
    if let Some(v) = root["responseContext"]["visitorData"].as_str() {
        if !v.is_empty() {
            *lock(visitor_cache()) = Some(v.to_string());
        }
    }
    Ok(root)
}

fn rich_text(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(s) = v["simpleText"].as_str() {
        return s.to_string();
    }
    if let Some(runs) = v["runs"].as_array() {
        let mut out = String::new();
        for r in runs {
            if let Some(t) = r["text"].as_str() {
                out.push_str(t);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    if let Some(s) = v["content"].as_str() {
        return s.to_string();
    }
    String::new()
}

fn value_to_string(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        s.to_string()
    } else if let Some(n) = v.as_u64() {
        n.to_string()
    } else if let Some(n) = v.as_i64() {
        n.to_string()
    } else {
        String::new()
    }
}

fn value_to_u64(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        Some(n)
    } else if let Some(s) = v.as_str() {
        s.parse::<u64>().ok()
    } else {
        None
    }
}

fn parse_formats(root: &Value, duration_sec: u64) -> Vec<Format> {
    let mut out = Vec::new();
    let streaming = &root["streamingData"];
    for (key, muxed) in [("adaptiveFormats", false), ("formats", true)] {
        let arr = match streaming[key].as_array() {
            Some(a) => a,
            None => continue,
        };
        for f in arr {
            let url = match f["url"].as_str() {
                Some(u) if !u.is_empty() => u.to_string(),
                _ => continue, // SABR / signatureCipher: tidak bisa dipakai
            };
            if let Some(drm) = f["drmFamilies"].as_array() {
                if !drm.is_empty() {
                    continue;
                }
            }
            if f["type"].as_str() == Some("FORMAT_STREAM_TYPE_OTF") {
                continue;
            }
            if !f["targetDurationSec"].is_null() {
                continue; // format live
            }
            let itag = value_to_u64(&f["itag"]).unwrap_or(0);
            if itag == 22 || itag == 17 {
                continue;
            }
            if duration_sec > 0 {
                if let Some(approx) = value_to_u64(&f["approxDurationMs"]) {
                    if approx > 0 && approx < duration_sec * 500 {
                        continue; // kemungkinan rusak / terpotong
                    }
                }
            }
            let mime_full = f["mimeType"].as_str().unwrap_or("");
            let mime = mime_full
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let mut codecs = String::new();
            if let Some(pos) = mime_full.find("codecs=") {
                codecs = mime_full[pos + 7..]
                    .trim()
                    .trim_matches('"')
                    .to_string();
            }
            let bitrate = value_to_u64(&f["averageBitrate"])
                .or_else(|| value_to_u64(&f["bitrate"]))
                .unwrap_or(0);
            let mut content_length = value_to_u64(&f["contentLength"]);
            if content_length.is_none() {
                for part in url.split('&') {
                    if let Some(v) = part.strip_prefix("clen=") {
                        content_length = v.parse::<u64>().ok();
                        break;
                    }
                }
            }
            let track = &f["audioTrack"];
            out.push(Format {
                itag,
                mime,
                codecs,
                url,
                muxed,
                height: value_to_u64(&f["height"]),
                fps: value_to_u64(&f["fps"]),
                bitrate,
                content_length,
                quality_label: f["qualityLabel"].as_str().map(|s| s.to_string()),
                is_drc: f["isDrc"].as_bool().unwrap_or(false),
                is_vb: f["isVb"].as_bool().unwrap_or(false),
                audio_display: track["displayName"].as_str().map(|s| s.to_string()),
                audio_default: track["audioIsDefault"].as_bool().unwrap_or(false),
                audio_auto_dubbed: track["isAutoDubbed"].as_bool().unwrap_or(false),
                xtags: f["xtags"].as_str().map(|s| s.to_string()),
            });
        }
    }
    out
}

fn parse_player(
    root: &Value,
    client_index: usize,
    video_id: &str,
) -> Result<PlayerData, PlayerError> {
    let ps = &root["playabilityStatus"];
    let status = ps["status"].as_str().unwrap_or("");
    if status != "OK" {
        let mut reason = rich_text(&ps["reason"]);
        let renderer = &ps["errorScreen"]["playerErrorMessageRenderer"];
        let r2 = rich_text(&renderer["reason"]);
        if !r2.is_empty() {
            reason = r2;
        }
        let sub = rich_text(&renderer["subreason"]);
        if !sub.is_empty() && !reason.contains(&sub) {
            if reason.is_empty() {
                reason = sub;
            } else {
                reason = format!("{}: {}", reason, sub);
            }
        }
        if reason.is_empty() {
            reason = rich_text(
                &ps["errorScreen"]["playerInterstitialRenderer"]["content"]
                    ["interstitialViewModel"]["title"],
            );
        }
        reason = reason
            .replace(" This helps protect our community. Learn more", "")
            .trim()
            .to_string();
        let lower = reason.to_lowercase();
        if lower.contains("not a bot") {
            return Err(PlayerError::new(
                ErrKind::Bot,
                "YouTube sedang bot-check koneksi ini. Tunggu 15-30 menit, \
                 jangan tekan download berulang, lalu coba sekali lagi."
                    .into(),
            ));
        }
        if lower.contains("try again later") {
            return Err(PlayerError::new(
                ErrKind::RateLimit,
                "YouTube membatasi request dari koneksi ini. Tunggu sampai 1 jam, \
                 jangan tekan berulang."
                    .into(),
            ));
        }
        if status == "LIVE_STREAM_OFFLINE" {
            return Err(PlayerError::other(
                "Live belum mulai atau sudah selesai dan belum jadi VOD.".into(),
            ));
        }
        if lower.contains("confirm your age") || lower.contains("age-restricted") {
            return Err(PlayerError::other(
                "Video dibatasi umur dan butuh login akun dewasa. Tanpa login tidak bisa diunduh."
                    .into(),
            ));
        }
        if lower.contains("private") {
            return Err(PlayerError::other(
                "Video private, tidak bisa diunduh.".into(),
            ));
        }
        if lower.contains("member") {
            return Err(PlayerError::other(
                "Video khusus member channel, tidak bisa diunduh tanpa login member.".into(),
            ));
        }
        if lower.contains("available in your country") {
            return Err(PlayerError::other(
                "Video tidak tersedia di negara ini.".into(),
            ));
        }
        if reason.is_empty() {
            return Err(PlayerError::other(format!(
                "YouTube menolak video ini (status {})",
                status
            )));
        }
        return Err(PlayerError::other(reason));
    }

    let details = &root["videoDetails"];
    if let Some(id) = details["videoId"].as_str() {
        if id != video_id {
            return Err(PlayerError::other(
                "Respons YouTube tidak cocok dengan video yang diminta (IP mungkin diblokir sementara)."
                    .into(),
            ));
        }
    }
    if details["isLive"].as_bool().unwrap_or(false) {
        return Err(PlayerError::other(
            "Ini live stream yang sedang berjalan. Tunggu selesai jadi VOD dulu baru bisa diunduh."
                .into(),
        ));
    }
    let duration_seconds = value_to_string(&details["lengthSeconds"]);
    let duration_sec: u64 = duration_seconds.parse().unwrap_or(0);
    let formats = parse_formats(root, duration_sec);
    if !formats.iter().any(|f| f.usable()) {
        return Err(PlayerError::other(
            "YouTube tidak memberi URL stream yang bisa diunduh untuk video ini (terkunci/SABR)."
                .into(),
        ));
    }
    let thumbnail = details["thumbnail"]["thumbnails"]
        .as_array()
        .and_then(|a| a.last())
        .and_then(|t| t["url"].as_str())
        .unwrap_or("")
        .to_string();
    Ok(PlayerData {
        title: details["title"].as_str().unwrap_or("video").to_string(),
        author: details["author"].as_str().unwrap_or("").to_string(),
        duration_seconds,
        views: value_to_string(&details["viewCount"]),
        thumbnail,
        description: details["shortDescription"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(500)
            .collect(),
        formats,
        client_index,
    })
}

async fn player_for_client(
    http: &reqwest::Client,
    client_index: usize,
    video_id: &str,
) -> Result<PlayerData, PlayerError> {
    let cfg = &CLIENTS[client_index];
    let mut visitor = get_visitor(http, false).await;
    let mut bot_retried = false;
    let mut net_retried = false;
    loop {
        match player_once(http, cfg, video_id, visitor.as_deref()).await {
            Ok(root) => match parse_player(&root, client_index, video_id) {
                Ok(p) => return Ok(p),
                Err(e) if e.kind == ErrKind::Bot && !bot_retried => {
                    bot_retried = true;
                    let cached = lock(visitor_cache()).clone();
                    if cached.is_some() && cached != visitor {
                        visitor = cached;
                    } else {
                        visitor = get_visitor(http, true).await;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            },
            Err(e) if e.kind == ErrKind::Retryable && !net_retried => {
                net_retried = true;
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

// ------------------------------------------------------------
// Cache player (info -> download tidak request dua kali)
// ------------------------------------------------------------
fn player_cache() -> &'static Mutex<HashMap<String, (Instant, PlayerData)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, PlayerData)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}
fn get_cached_player(video_id: &str) -> Option<PlayerData> {
    let cache = lock(player_cache());
    if let Some((at, p)) = cache.get(video_id) {
        if at.elapsed() < Duration::from_secs(300) {
            return Some(p.clone());
        }
    }
    None
}
fn store_cached_player(video_id: &str, p: &PlayerData) {
    lock(player_cache()).insert(video_id.to_string(), (Instant::now(), p.clone()));
}
fn drop_cached_player(video_id: &str) {
    lock(player_cache()).remove(video_id);
}

fn pick_error(errors: &[String]) -> String {
    for key in [
        "dibatasi umur",
        "private",
        "member",
        "negara ini",
        "made for kids",
        "live stream",
        "Live belum",
    ] {
        for e in errors {
            if e.contains(key) {
                return match e.splitn(2, ": ").nth(1) {
                    Some(rest) => rest.to_string(),
                    None => e.clone(),
                };
            }
        }
    }
    if errors.is_empty() {
        "Semua jalur YouTube gagal.".to_string()
    } else {
        format!("Semua jalur YouTube gagal. {}", errors.join(" | "))
    }
}

async fn resolve_first(http: &reqwest::Client, video_id: &str) -> Result<PlayerData, String> {
    if let Some(p) = get_cached_player(video_id) {
        return Ok(p);
    }
    let mut errors: Vec<String> = Vec::new();
    for idx in 0..CLIENTS.len() {
        match player_for_client(http, idx, video_id).await {
            Ok(p) => {
                store_cached_player(video_id, &p);
                return Ok(p);
            }
            Err(e) if e.kind == ErrKind::Bot || e.kind == ErrKind::RateLimit => {
                return Err(e.msg);
            }
            Err(e) => errors.push(format!("{}: {}", CLIENTS[idx].name, e.msg)),
        }
    }
    Err(pick_error(&errors))
}

// ------------------------------------------------------------
// Pilih format
// ------------------------------------------------------------
fn is_descriptive(f: &Format) -> bool {
    if let Some(x) = &f.xtags {
        if x.contains("acont=descriptive") {
            return true;
        }
    }
    if let Some(d) = &f.audio_display {
        if d.to_lowercase().contains("descriptive") {
            return true;
        }
    }
    false
}
fn is_original(f: &Format) -> bool {
    if let Some(x) = &f.xtags {
        if x.contains("acont=original") {
            return true;
        }
    }
    if let Some(d) = &f.audio_display {
        if d.to_lowercase().contains("original") {
            return true;
        }
    }
    false
}

fn best_audio(formats: &[Format]) -> Option<Format> {
    let mut cands: Vec<&Format> = formats.iter().filter(|f| f.is_aac_audio()).collect();
    if cands.is_empty() {
        return None;
    }
    let filtered: Vec<&Format> = cands
        .iter()
        .copied()
        .filter(|f| !f.is_drc && !f.is_vb)
        .collect();
    if !filtered.is_empty() {
        cands = filtered;
    }
    let filtered: Vec<&Format> = cands
        .iter()
        .copied()
        .filter(|f| !is_descriptive(f))
        .collect();
    if !filtered.is_empty() {
        cands = filtered;
    }
    let filtered: Vec<&Format> = cands
        .iter()
        .copied()
        .filter(|f| !f.audio_auto_dubbed)
        .collect();
    if !filtered.is_empty() {
        cands = filtered;
    }
    cands
        .into_iter()
        .max_by_key(|f| (is_original(f) as u8, f.audio_default as u8, f.bitrate))
        .cloned()
}

fn choose_video(formats: &[Format], quality: &str) -> Option<Format> {
    let cands: Vec<&Format> = formats
        .iter()
        .filter(|f| f.is_avc1_video() && f.height.is_some())
        .collect();
    if cands.is_empty() {
        return None;
    }
    if quality == "highest" {
        return cands
            .into_iter()
            .max_by_key(|f| (f.height.unwrap_or(0), f.fps.unwrap_or(0), f.bitrate))
            .cloned();
    }
    if quality == "lowest" {
        return cands
            .into_iter()
            .min_by_key(|f| (f.height.unwrap_or(0), f.bitrate))
            .cloned();
    }
    let target: u64 = quality.parse().unwrap_or(720);
    let mut heights: Vec<u64> = cands.iter().filter_map(|f| f.height).collect();
    heights.sort_unstable();
    heights.dedup();
    let chosen_h = heights
        .iter()
        .copied()
        .filter(|h| *h <= target)
        .max()
        .or_else(|| heights.iter().copied().min())
        .unwrap_or(target);
    let mut pool: Vec<&Format> = cands
        .into_iter()
        .filter(|f| f.height == Some(chosen_h))
        .collect();
    if target <= 720 {
        // HP lama lebih enak 720p30 daripada 720p60
        let p30: Vec<&Format> = pool
            .iter()
            .copied()
            .filter(|f| f.fps.unwrap_or(30) <= 30)
            .collect();
        if !p30.is_empty() {
            pool = p30;
        }
        pool.into_iter().max_by_key(|f| f.bitrate).cloned()
    } else {
        pool.into_iter()
            .max_by_key(|f| (f.fps.unwrap_or(0), f.bitrate))
            .cloned()
    }
}

enum Plan {
    Adaptive { video: Format, audio: Format },
    Muxed { format: Format },
    Audio { format: Format },
}

fn make_plan(player: &PlayerData, quality: &str, audio_only: bool) -> Result<Plan, String> {
    if audio_only || quality == "audio" {
        return best_audio(&player.formats)
            .map(|format| Plan::Audio { format })
            .ok_or_else(|| "NOFORMAT: Audio AAC tidak ditemukan untuk video ini.".to_string());
    }
    let video = choose_video(&player.formats, quality);
    let audio = best_audio(&player.formats);
    if let (Some(video), Some(audio)) = (video, audio) {
        return Ok(Plan::Adaptive { video, audio });
    }
    if let Some(format) = player
        .formats
        .iter()
        .filter(|f| f.is_muxed_mp4())
        .max_by_key(|f| (f.height.unwrap_or(0), f.bitrate))
        .cloned()
    {
        return Ok(Plan::Muxed { format });
    }
    Err("NOFORMAT: Format H.264 + AAC tidak ditemukan untuk video ini.".to_string())
}

// ------------------------------------------------------------
// Download per potongan Range
// ------------------------------------------------------------
async fn download_url(
    http: &reqwest::Client,
    url: &str,
    ua: &str,
    dest: &Path,
    expected: Option<u64>,
) -> Result<u64, String> {
    let mut file = std::fs::File::create(dest)
        .map_err(|e| format!("Tidak bisa membuat file sementara: {}", e))?;
    let total = expected.unwrap_or(0);
    if total == 0 {
        let mut resp = http
            .get(url)
            .header(reqwest::header::USER_AGENT, ua)
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .map_err(|e| format!("Download gagal: {}", e))?;
        if resp.status().as_u16() == 403 {
            return Err("HTTP403: stream ditolak YouTube".into());
        }
        if !resp.status().is_success() {
            return Err(format!("Download gagal (HTTP {})", resp.status().as_u16()));
        }
        let mut written: u64 = 0;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("Download terputus: {}", e))?
        {
            file.write_all(&chunk)
                .map_err(|e| format!("Gagal menulis file: {}", e))?;
            written += chunk.len() as u64;
        }
        file.flush().ok();
        return Ok(written);
    }

    const CHUNK: u64 = 8 * 1024 * 1024;
    let mut offset: u64 = 0;
    while offset < total {
        let end = std::cmp::min(offset + CHUNK, total) - 1;
        let chunk_len = end - offset + 1;
        let mut done = false;
        let mut last_err = String::new();
        for attempt in 0..3u64 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(attempt)).await;
            }
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| format!("Gagal menulis file: {}", e))?;
            file.set_len(offset)
                .map_err(|e| format!("Gagal menulis file: {}", e))?;
            let resp = http
                .get(url)
                .header(reqwest::header::USER_AGENT, ua)
                .header(reqwest::header::ACCEPT_ENCODING, "identity")
                .header(
                    reqwest::header::RANGE,
                    format!("bytes={}-{}", offset, end),
                )
                .timeout(Duration::from_secs(180))
                .send()
                .await;
            let mut resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    last_err = format!("Download gagal: {}", e);
                    continue;
                }
            };
            let code = resp.status().as_u16();
            if code == 403 {
                return Err("HTTP403: stream ditolak YouTube".into());
            }
            if code == 429 || code >= 500 {
                last_err = format!("Download gagal (HTTP {})", code);
                continue;
            }
            if !(code == 206 || (code == 200 && offset == 0)) {
                return Err(format!("Download gagal (HTTP {})", code));
            }
            let mut written: u64 = 0;
            let mut stream_err: Option<String> = None;
            loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        if written >= chunk_len {
                            break;
                        }
                        let take = std::cmp::min(
                            chunk.len() as u64,
                            chunk_len - written,
                        ) as usize;
                        if let Err(e) = file.write_all(&chunk[..take]) {
                            stream_err = Some(format!("Gagal menulis file: {}", e));
                            break;
                        }
                        written += take as u64;
                        if written >= chunk_len {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        stream_err = Some(format!("Download terputus: {}", e));
                        break;
                    }
                }
            }
            if written == chunk_len {
                done = true;
                break;
            }
            last_err = stream_err.unwrap_or_else(|| {
                format!(
                    "Download tidak lengkap ({}/{} byte), koneksi mungkin putus",
                    written, chunk_len
                )
            });
        }
        if !done {
            return Err(last_err);
        }
        offset += chunk_len;
    }
    file.flush().ok();
    let size = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    if size != total {
        return Err(format!(
            "Ukuran file tidak cocok ({}/{} byte)",
            size, total
        ));
    }
    Ok(total)
}

// ------------------------------------------------------------
// MP4 muxer (progresif + fragmented -> progresif)
// ------------------------------------------------------------
#[derive(Clone)]
struct Sample {
    offset: u64,
    size: u32,
    duration: u32,
    cto: i32,
    sync: bool,
}

struct Track {
    id: u32,
    handler: [u8; 4],
    timescale: u32,
    language: [u8; 2],
    width: u32,
    height: u32,
    stsd: Vec<u8>,
    elst: Option<Vec<u8>>,
    movie_timescale: u32,
    trex: (u32, u32, u32),
    samples: Vec<Sample>,
    duration: u64,
    chunks: Vec<(usize, usize, f64)>,
    chunk_offsets: Vec<u64>,
}

fn rd_u32(b: &[u8], o: usize) -> Result<u32, String> {
    b.get(o..o + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| "MP4 rusak (data terpotong)".to_string())
}
fn rd_u64(b: &[u8], o: usize) -> Result<u64, String> {
    b.get(o..o + 8)
        .map(|s| u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
        .ok_or_else(|| "MP4 rusak (data terpotong)".to_string())
}
fn rd_i32(b: &[u8], o: usize) -> Result<i32, String> {
    Ok(rd_u32(b, o)? as i32)
}

fn list_boxes(
    b: &[u8],
    start: usize,
    end: usize,
) -> Result<Vec<([u8; 4], usize, usize, usize)>, String> {
    let mut out = Vec::new();
    let mut o = start;
    while o + 8 <= end {
        let size32 = rd_u32(b, o)?;
        let mut typ = [0u8; 4];
        typ.copy_from_slice(&b[o + 4..o + 8]);
        let (size, hdr) = if size32 == 1 {
            (rd_u64(b, o + 8)? as usize, 16usize)
        } else if size32 == 0 {
            (end - o, 8usize)
        } else {
            (size32 as usize, 8usize)
        };
        if size < hdr || o + size > end {
            return Err("MP4 rusak (ukuran box tidak valid)".into());
        }
        out.push((typ, o, size, hdr));
        o += size;
    }
    Ok(out)
}

fn find_box(
    b: &[u8],
    start: usize,
    end: usize,
    typ: &[u8; 4],
) -> Result<Option<(usize, usize, usize)>, String> {
    for (t, o, s, h) in list_boxes(b, start, end)? {
        if &t == typ {
            return Ok(Some((o, s, h)));
        }
    }
    Ok(None)
}

fn need(
    v: Option<(usize, usize, usize)>,
    what: &str,
) -> Result<(usize, usize, usize), String> {
    v.ok_or_else(|| format!("MP4 tidak lengkap (box {} tidak ada)", what))
}

fn parse_track(moov: &[u8]) -> Result<Track, String> {
    let (mo, ms, mh) = need(find_box(moov, 0, moov.len(), b"moov")?, "moov")?;
    let (o, _s, h) = need(find_box(moov, mo + mh, mo + ms, b"mvhd")?, "mvhd")?;
    let movie_timescale = if moov[o + h] == 1 {
        rd_u32(moov, o + h + 20)?
    } else {
        rd_u32(moov, o + h + 12)?
    };
    let (to, ts, th) = need(find_box(moov, mo + mh, mo + ms, b"trak")?, "trak")?;

    let mut track_id: u32 = 1;
    let mut width: u32 = 0;
    let mut height: u32 = 0;
    if let Some((o, s, h)) = find_box(moov, to + th, to + ts, b"tkhd")? {
        track_id = if moov[o + h] == 1 {
            rd_u32(moov, o + h + 20)?
        } else {
            rd_u32(moov, o + h + 12)?
        };
        if s >= 8 {
            width = rd_u32(moov, o + s - 8)?;
            height = rd_u32(moov, o + s - 4)?;
        }
    }

    let mut elst: Option<Vec<u8>> = None;
    if let Some((o, s, h)) = find_box(moov, to + th, to + ts, b"edts")? {
        if let Some((eo, es, _eh)) = find_box(moov, o + h, o + s, b"elst")? {
            elst = Some(moov[eo..eo + es].to_vec());
        }
    }

    let (mo2, ms2, mh2) = need(find_box(moov, to + th, to + ts, b"mdia")?, "mdia")?;
    let (o, s, h) = need(find_box(moov, mo2 + mh2, mo2 + ms2, b"mdhd")?, "mdhd")?;
    if s < h + 24 || (moov[o + h] == 1 && s < h + 34) {
        return Err("MP4 rusak (mdhd terpotong)".into());
    }
    let (timescale, language) = if moov[o + h] == 1 {
        (
            rd_u32(moov, o + h + 20)?,
            [moov[o + h + 32], moov[o + h + 33]],
        )
    } else {
        (
            rd_u32(moov, o + h + 12)?,
            [moov[o + h + 20], moov[o + h + 21]],
        )
    };
    if timescale == 0 {
        return Err("MP4 rusak (timescale 0)".into());
    }
    let (o, s, h) = need(find_box(moov, mo2 + mh2, mo2 + ms2, b"hdlr")?, "hdlr")?;
    if s < h + 12 {
        return Err("MP4 rusak (hdlr terpotong)".into());
    }
    let mut handler = [0u8; 4];
    handler.copy_from_slice(&moov[o + h + 8..o + h + 12]);

    let (io, isz, ih) = need(find_box(moov, mo2 + mh2, mo2 + ms2, b"minf")?, "minf")?;
    let (so, ss, sh) = need(find_box(moov, io + ih, io + isz, b"stbl")?, "stbl")?;
    let (o, s, _h) = need(find_box(moov, so + sh, so + ss, b"stsd")?, "stsd")?;
    let stsd = moov[o..o + s].to_vec();

    // Sampel progresif (kalau ada)
    let mut samples: Vec<Sample> = Vec::new();
    let mut sizes: Vec<u32> = Vec::new();
    if let Some((o, _s, h)) = find_box(moov, so + sh, so + ss, b"stsz")? {
        let uniform = rd_u32(moov, o + h + 4)?;
        let count = rd_u32(moov, o + h + 8)? as usize;
        if count > 2_000_000 {
            return Err("MP4 rusak (sampel terlalu banyak)".into());
        }
        if uniform != 0 {
            sizes = vec![uniform; count];
        } else {
            for i in 0..count {
                sizes.push(rd_u32(moov, o + h + 12 + 4 * i)?);
            }
        }
    }
    if !sizes.is_empty() {
        let mut durations: Vec<u32> = Vec::new();
        if let Some((o, _s, h)) = find_box(moov, so + sh, so + ss, b"stts")? {
            let cnt = rd_u32(moov, o + h + 4)? as usize;
            for i in 0..cnt {
                let c = rd_u32(moov, o + h + 8 + 8 * i)? as usize;
                let d = rd_u32(moov, o + h + 12 + 8 * i)?;
                for _ in 0..c {
                    if durations.len() >= sizes.len() {
                        break;
                    }
                    durations.push(d);
                }
            }
        }
        let mut ctos = vec![0i32; sizes.len()];
        if let Some((o, _s, h)) = find_box(moov, so + sh, so + ss, b"ctts")? {
            let ver = moov[o + h];
            let cnt = rd_u32(moov, o + h + 4)? as usize;
            let mut idx = 0usize;
            for i in 0..cnt {
                let c = rd_u32(moov, o + h + 8 + 8 * i)? as usize;
                let v = if ver == 1 {
                    rd_i32(moov, o + h + 12 + 8 * i)?
                } else {
                    rd_u32(moov, o + h + 12 + 8 * i)? as i32
                };
                for _ in 0..c {
                    if idx < ctos.len() {
                        ctos[idx] = v;
                    }
                    idx += 1;
                }
            }
        }
        let mut sync_flags = vec![true; sizes.len()];
        if let Some((o, _s, h)) = find_box(moov, so + sh, so + ss, b"stss")? {
            for f in sync_flags.iter_mut() {
                *f = false;
            }
            let cnt = rd_u32(moov, o + h + 4)? as usize;
            for i in 0..cnt {
                let n = rd_u32(moov, o + h + 8 + 4 * i)? as usize;
                if n >= 1 && n <= sync_flags.len() {
                    sync_flags[n - 1] = true;
                }
            }
        }
        let (o, _s, h) = need(find_box(moov, so + sh, so + ss, b"stsc")?, "stsc")?;
        let cnt = rd_u32(moov, o + h + 4)? as usize;
        let mut sc: Vec<(u32, u32)> = Vec::new();
        for i in 0..cnt {
            sc.push((
                rd_u32(moov, o + h + 8 + 12 * i)?,
                rd_u32(moov, o + h + 12 + 12 * i)?,
            ));
        }
        let mut offsets: Vec<u64> = Vec::new();
        if let Some((o, _s, h)) = find_box(moov, so + sh, so + ss, b"co64")? {
            let cnt = rd_u32(moov, o + h + 4)? as usize;
            for i in 0..cnt {
                offsets.push(rd_u64(moov, o + h + 8 + 8 * i)?);
            }
        } else if let Some((o, _s, h)) = find_box(moov, so + sh, so + ss, b"stco")? {
            let cnt = rd_u32(moov, o + h + 4)? as usize;
            for i in 0..cnt {
                offsets.push(rd_u32(moov, o + h + 8 + 4 * i)? as u64);
            }
        }
        let mut idx = 0usize;
        for (ci, base) in offsets.iter().enumerate() {
            let chunk_no = (ci + 1) as u32;
            let mut spc = 0u32;
            for (first, per) in &sc {
                if *first <= chunk_no {
                    spc = *per;
                }
            }
            let mut pos = *base;
            for _ in 0..spc {
                if idx >= sizes.len() {
                    break;
                }
                samples.push(Sample {
                    offset: pos,
                    size: sizes[idx],
                    duration: durations.get(idx).copied().unwrap_or(0),
                    cto: ctos[idx],
                    sync: sync_flags[idx],
                });
                pos += sizes[idx] as u64;
                idx += 1;
            }
        }
    }

    // Default fragment (trex)
    let mut trex = (0u32, 0u32, 0u32);
    if let Some((o, s, h)) = find_box(moov, mo + mh, mo + ms, b"mvex")? {
        for (t, oo, _ss, hh) in list_boxes(moov, o + h, o + s)? {
            if &t == b"trex" {
                let tid = rd_u32(moov, oo + hh + 4)?;
                if tid == track_id || trex == (0, 0, 0) {
                    trex = (
                        rd_u32(moov, oo + hh + 12)?,
                        rd_u32(moov, oo + hh + 16)?,
                        rd_u32(moov, oo + hh + 20)?,
                    );
                }
            }
        }
    }

    Ok(Track {
        id: track_id,
        handler,
        timescale,
        language,
        width,
        height,
        stsd,
        elst,
        movie_timescale,
        trex,
        samples,
        duration: 0,
        chunks: Vec::new(),
        chunk_offsets: Vec::new(),
    })
}

fn parse_moof(
    data: &[u8],
    moof_file_offset: u64,
    track: &mut Track,
    prev_end: &mut u64,
) -> Result<(), String> {
    let hdr = if rd_u32(data, 0)? == 1 { 16 } else { 8 };
    for (t, traf_o, traf_s, traf_h) in list_boxes(data, hdr, data.len())? {
        if &t != b"traf" {
            continue;
        }
        let (o, s, h) = need(
            find_box(data, traf_o + traf_h, traf_o + traf_s, b"tfhd")?,
            "tfhd",
        )?;
        if s < h + 8 {
            return Err("MP4 rusak (tfhd terpotong)".into());
        }
        let flags = ((data[o + h + 1] as u32) << 16)
            | ((data[o + h + 2] as u32) << 8)
            | (data[o + h + 3] as u32);
        let mut p = o + h + 4;
        let tid = rd_u32(data, p)?;
        p += 4;
        if tid != track.id {
            continue;
        }
        let (mut def_dur, mut def_size, mut def_flags) = track.trex;
        let mut base_offset: Option<u64> = None;
        if flags & 0x000001 != 0 {
            base_offset = Some(rd_u64(data, p)?);
            p += 8;
        }
        if flags & 0x000002 != 0 {
            p += 4;
        }
        if flags & 0x000008 != 0 {
            def_dur = rd_u32(data, p)?;
            p += 4;
        }
        if flags & 0x000010 != 0 {
            def_size = rd_u32(data, p)?;
            p += 4;
        }
        if flags & 0x000020 != 0 {
            def_flags = rd_u32(data, p)?;
            p += 4;
        }
        let base = match base_offset {
            Some(v) => v,
            None => {
                if flags & 0x020000 != 0 {
                    moof_file_offset
                } else {
                    *prev_end
                }
            }
        };
        let mut cursor = base;
        for (t2, trun_o, trun_s, trun_h) in
            list_boxes(data, traf_o + traf_h, traf_o + traf_s)?
        {
            if &t2 != b"trun" {
                continue;
            }
            if trun_s < trun_h + 8 {
                return Err("MP4 rusak (trun terpotong)".into());
            }
            let ver = data[trun_o + trun_h];
            let tflags = ((data[trun_o + trun_h + 1] as u32) << 16)
                | ((data[trun_o + trun_h + 2] as u32) << 8)
                | (data[trun_o + trun_h + 3] as u32);
            let mut p = trun_o + trun_h + 4;
            let count = rd_u32(data, p)? as usize;
            p += 4;
            if count > 2_000_000 {
                return Err("MP4 rusak (sampel terlalu banyak)".into());
            }
            let mut data_offset: Option<i32> = None;
            let mut first_flags: Option<u32> = None;
            if tflags & 0x000001 != 0 {
                data_offset = Some(rd_i32(data, p)?);
                p += 4;
            }
            if tflags & 0x000004 != 0 {
                first_flags = Some(rd_u32(data, p)?);
                p += 4;
            }
            if let Some(d) = data_offset {
                cursor = (base as i64 + d as i64) as u64;
            }
            for i in 0..count {
                let mut dur = def_dur;
                let mut size = def_size;
                let mut sflags = def_flags;
                let mut cto = 0i32;
                if tflags & 0x000100 != 0 {
                    dur = rd_u32(data, p)?;
                    p += 4;
                }
                if tflags & 0x000200 != 0 {
                    size = rd_u32(data, p)?;
                    p += 4;
                }
                if tflags & 0x000400 != 0 {
                    sflags = rd_u32(data, p)?;
                    p += 4;
                }
                if tflags & 0x000800 != 0 {
                    cto = if ver == 1 {
                        rd_i32(data, p)?
                    } else {
                        rd_u32(data, p)? as i32
                    };
                    p += 4;
                }
                if i == 0 {
                    if let Some(ff) = first_flags {
                        sflags = ff;
                    }
                }
                if size == 0 {
                    return Err("MP4 rusak (ukuran sampel 0)".into());
                }
                track.samples.push(Sample {
                    offset: cursor,
                    size,
                    duration: dur,
                    cto,
                    sync: sflags & 0x00010000 == 0,
                });
                cursor += size as u64;
            }
            *prev_end = cursor;
        }
    }
    Ok(())
}

fn load_track(path: &Path) -> Result<Track, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("Tidak bisa membuka file sementara: {}", e))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("Tidak bisa membaca file sementara: {}", e))?
        .len();
    // Cari moov, catat posisi moof sekalian
    let mut moov_data: Option<Vec<u8>> = None;
    let mut moofs: Vec<(u64, u64)> = Vec::new();
    let mut pos: u64 = 0;
    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("Gagal membaca MP4: {}", e))?;
        let to_read = std::cmp::min(16u64, file_len - pos) as usize;
        let mut hdr = [0u8; 16];
        file.read_exact(&mut hdr[..to_read])
            .map_err(|e| format!("Gagal membaca MP4: {}", e))?;
        let size32 = rd_u32(&hdr, 0)?;
        let mut typ = [0u8; 4];
        typ.copy_from_slice(&hdr[4..8]);
        let (box_size, _hdr_len) = if size32 == 1 {
            if to_read < 16 {
                return Err("MP4 rusak (header terpotong)".into());
            }
            (rd_u64(&hdr, 8)?, 16u64)
        } else if size32 == 0 {
            (file_len - pos, 8u64)
        } else {
            (size32 as u64, 8u64)
        };
        if box_size < 8 || pos + box_size > file_len {
            return Err("MP4 rusak (ukuran box tidak valid)".into());
        }
        if &typ == b"moov" {
            if box_size > 64 * 1024 * 1024 {
                return Err("MP4 rusak (moov terlalu besar)".into());
            }
            let mut buf = vec![0u8; box_size as usize];
            file.seek(SeekFrom::Start(pos))
                .map_err(|e| format!("Gagal membaca MP4: {}", e))?;
            file.read_exact(&mut buf)
                .map_err(|e| format!("Gagal membaca MP4: {}", e))?;
            moov_data = Some(buf);
        } else if &typ == b"moof" {
            moofs.push((pos, box_size));
        }
        pos += box_size;
    }
    let moov = moov_data.ok_or_else(|| "MP4 tidak lengkap (moov tidak ada)".to_string())?;
    let mut track = parse_track(&moov)?;
    if track.samples.is_empty() {
        let mut prev_end: u64 = 0;
        for (off, size) in moofs {
            if size > 128 * 1024 * 1024 {
                return Err("MP4 rusak (moof terlalu besar)".into());
            }
            let mut buf = vec![0u8; size as usize];
            file.seek(SeekFrom::Start(off))
                .map_err(|e| format!("Gagal membaca MP4: {}", e))?;
            file.read_exact(&mut buf)
                .map_err(|e| format!("Gagal membaca MP4: {}", e))?;
            parse_moof(&buf, off, &mut track, &mut prev_end)?;
        }
    }
    if track.samples.is_empty() {
        return Err("MP4 tidak berisi sampel media".into());
    }
    if track.samples.len() > 2_000_000 {
        return Err("MP4 rusak (sampel terlalu banyak)".into());
    }
    for s in &track.samples {
        if s.offset + s.size as u64 > file_len {
            return Err("MP4 rusak (sampel di luar file)".into());
        }
    }
    track.duration = track.samples.iter().map(|s| s.duration as u64).sum();
    Ok(track)
}

fn bx(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(payload);
    out
}
fn full_bx(typ: &[u8; 4], ver: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + payload.len());
    p.push(ver);
    p.push(((flags >> 16) & 0xff) as u8);
    p.push(((flags >> 8) & 0xff) as u8);
    p.push((flags & 0xff) as u8);
    p.extend_from_slice(payload);
    bx(typ, &p)
}
fn rle<T: Copy + PartialEq>(vals: &[T]) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for v in vals {
        if let Some(last) = out.last_mut() {
            if last.1 == *v {
                last.0 += 1;
                continue;
            }
        }
        out.push((1, *v));
    }
    out
}

fn scale_elst(raw: &[u8], src_ts: u32) -> Vec<u8> {
    if src_ts == 1000 || src_ts == 0 {
        return raw.to_vec();
    }
    let parsed = (|| -> Result<Vec<u8>, String> {
        if raw.len() < 16 {
            return Err("elst rusak".into());
        }
        let size32 = rd_u32(raw, 0)?;
        let hdr = if size32 == 1 { 16 } else { 8 };
        let ver = raw[hdr];
        let count = rd_u32(raw, hdr + 4)? as usize;
        let mut p = hdr + 8;
        let mut entries: Vec<u8> = Vec::new();
        for _ in 0..count {
            if ver == 1 {
                let seg = rd_u64(raw, p)?;
                let media = rd_u64(raw, p + 8)?;
                let rate = raw
                    .get(p + 16..p + 20)
                    .ok_or_else(|| "elst rusak".to_string())?;
                p += 20;
                let seg = ((seg as u128 * 1000) / src_ts as u128) as u64;
                entries.extend_from_slice(&seg.to_be_bytes());
                entries.extend_from_slice(&media.to_be_bytes());
                entries.extend_from_slice(rate);
            } else {
                let seg = rd_u32(raw, p)?;
                let media = rd_u32(raw, p + 4)?;
                let rate = raw
                    .get(p + 8..p + 12)
                    .ok_or_else(|| "elst rusak".to_string())?;
                p += 12;
                let seg = ((seg as u64 * 1000) / src_ts as u64) as u32;
                entries.extend_from_slice(&seg.to_be_bytes());
                entries.extend_from_slice(&media.to_be_bytes());
                entries.extend_from_slice(rate);
            }
        }
        let mut payload = Vec::new();
        payload.extend_from_slice(&(count as u32).to_be_bytes());
        payload.extend_from_slice(&entries);
        Ok(full_bx(b"elst", ver, 0, &payload))
    })();
    parsed.unwrap_or_else(|_| raw.to_vec())
}

fn make_chunks(track: &Track) -> Vec<(usize, usize, f64)> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut dur: u64 = 0;
    let mut size: u64 = 0;
    let mut start_time: u64 = 0;
    let mut t: u64 = 0;
    for (i, s) in track.samples.iter().enumerate() {
        if i > start && (dur >= track.timescale as u64 || size >= 1024 * 1024) {
            chunks.push((start, i, start_time as f64 / track.timescale as f64));
            start = i;
            dur = 0;
            size = 0;
            start_time = t;
        }
        dur += s.duration as u64;
        size += s.size as u64;
        t += s.duration as u64;
    }
    chunks.push((
        start,
        track.samples.len(),
        start_time as f64 / track.timescale as f64,
    ));
    chunks
}

fn trak_box(track: &Track, track_id: u32) -> Vec<u8> {
    let dur_movie = ((track.duration as u128 * 1000) / track.timescale as u128) as u64;
    let dur_movie = std::cmp::min(dur_movie, u32::MAX as u64) as u32;
    let mut tkhd_p: Vec<u8> = Vec::new();
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    tkhd_p.extend_from_slice(&track_id.to_be_bytes());
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    tkhd_p.extend_from_slice(&dur_movie.to_be_bytes());
    tkhd_p.extend_from_slice(&[0u8; 8]);
    let volume: i16 = if &track.handler == b"soun" { 0x0100 } else { 0 };
    tkhd_p.extend_from_slice(&0i16.to_be_bytes());
    tkhd_p.extend_from_slice(&0i16.to_be_bytes());
    tkhd_p.extend_from_slice(&volume.to_be_bytes());
    tkhd_p.extend_from_slice(&0i16.to_be_bytes());
    for v in [
        0x00010000u32, 0, 0, 0, 0x00010000, 0, 0, 0, 0x40000000,
    ] {
        tkhd_p.extend_from_slice(&v.to_be_bytes());
    }
    tkhd_p.extend_from_slice(&track.width.to_be_bytes());
    tkhd_p.extend_from_slice(&track.height.to_be_bytes());
    let tkhd = full_bx(b"tkhd", 0, 7, &tkhd_p);

    let mut edts: Vec<u8> = Vec::new();
    if let Some(raw) = &track.elst {
        edts = bx(b"edts", &scale_elst(raw, track.movie_timescale));
    }

    let mut mdhd_p: Vec<u8> = Vec::new();
    mdhd_p.extend_from_slice(&0u32.to_be_bytes());
    mdhd_p.extend_from_slice(&0u32.to_be_bytes());
    mdhd_p.extend_from_slice(&track.timescale.to_be_bytes());
    let mdur = std::cmp::min(track.duration, u32::MAX as u64) as u32;
    mdhd_p.extend_from_slice(&mdur.to_be_bytes());
    let lang = if track.language == [0, 0] {
        [0x55u8, 0xc4u8]
    } else {
        track.language
    };
    mdhd_p.extend_from_slice(&lang);
    mdhd_p.extend_from_slice(&[0u8; 2]);
    let mdhd = full_bx(b"mdhd", 0, 0, &mdhd_p);

    let name: &[u8] = if &track.handler == b"vide" {
        b"VideoHandler\0"
    } else {
        b"SoundHandler\0"
    };
    let mut hdlr_p: Vec<u8> = Vec::new();
    hdlr_p.extend_from_slice(&0u32.to_be_bytes());
    hdlr_p.extend_from_slice(&track.handler);
    hdlr_p.extend_from_slice(&[0u8; 12]);
    hdlr_p.extend_from_slice(name);
    let hdlr = full_bx(b"hdlr", 0, 0, &hdlr_p);

    let media_header = if &track.handler == b"vide" {
        full_bx(b"vmhd", 0, 1, &[0u8; 8])
    } else {
        full_bx(b"smhd", 0, 0, &[0u8; 4])
    };
    let mut dref_p: Vec<u8> = Vec::new();
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&full_bx(b"url ", 0, 1, &[]));
    let dinf = bx(b"dinf", &full_bx(b"dref", 0, 0, &dref_p));

    let mut stbl_p: Vec<u8> = Vec::new();
    stbl_p.extend_from_slice(&track.stsd);

    let durations: Vec<u32> = track.samples.iter().map(|s| s.duration).collect();
    let stts_entries = rle(&durations);
    let mut p: Vec<u8> = Vec::new();
    p.extend_from_slice(&(stts_entries.len() as u32).to_be_bytes());
    for (c, d) in &stts_entries {
        p.extend_from_slice(&c.to_be_bytes());
        p.extend_from_slice(&d.to_be_bytes());
    }
    stbl_p.extend_from_slice(&full_bx(b"stts", 0, 0, &p));

    if track.samples.iter().any(|s| s.cto != 0) {
        let ver = if track.samples.iter().any(|s| s.cto < 0) {
            1
        } else {
            0
        };
        let ctos: Vec<i32> = track.samples.iter().map(|s| s.cto).collect();
        let entries = rle(&ctos);
        let mut p: Vec<u8> = Vec::new();
        p.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (c, v) in &entries {
            p.extend_from_slice(&c.to_be_bytes());
            p.extend_from_slice(&v.to_be_bytes());
        }
        stbl_p.extend_from_slice(&full_bx(b"ctts", ver, 0, &p));
    }

    let sync: Vec<u32> = track
        .samples
        .iter()
        .enumerate()
        .filter(|(_, s)| s.sync)
        .map(|(i, _)| (i + 1) as u32)
        .collect();
    if !sync.is_empty() && sync.len() < track.samples.len() {
        let mut p: Vec<u8> = Vec::new();
        p.extend_from_slice(&(sync.len() as u32).to_be_bytes());
        for n in &sync {
            p.extend_from_slice(&n.to_be_bytes());
        }
        stbl_p.extend_from_slice(&full_bx(b"stss", 0, 0, &p));
    }

    let mut sc: Vec<(u32, u32, u32)> = Vec::new();
    let mut prev: Option<u32> = None;
    for (ci, (a, b, _)) in track.chunks.iter().enumerate() {
        let cnt = (b - a) as u32;
        if prev != Some(cnt) {
            sc.push(((ci + 1) as u32, cnt, 1));
            prev = Some(cnt);
        }
    }
    let mut p: Vec<u8> = Vec::new();
    p.extend_from_slice(&(sc.len() as u32).to_be_bytes());
    for (a, b, c) in &sc {
        p.extend_from_slice(&a.to_be_bytes());
        p.extend_from_slice(&b.to_be_bytes());
        p.extend_from_slice(&c.to_be_bytes());
    }
    stbl_p.extend_from_slice(&full_bx(b"stsc", 0, 0, &p));

    let mut p: Vec<u8> = Vec::new();
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&(track.samples.len() as u32).to_be_bytes());
    for s in &track.samples {
        p.extend_from_slice(&s.size.to_be_bytes());
    }
    stbl_p.extend_from_slice(&full_bx(b"stsz", 0, 0, &p));

    let mut p: Vec<u8> = Vec::new();
    p.extend_from_slice(&(track.chunk_offsets.len() as u32).to_be_bytes());
    for off in &track.chunk_offsets {
        p.extend_from_slice(&off.to_be_bytes());
    }
    stbl_p.extend_from_slice(&full_bx(b"co64", 0, 0, &p));

    let stbl = bx(b"stbl", &stbl_p);
    let mut minf_p: Vec<u8> = Vec::new();
    minf_p.extend_from_slice(&media_header);
    minf_p.extend_from_slice(&dinf);
    minf_p.extend_from_slice(&stbl);
    let minf = bx(b"minf", &minf_p);

    let mut mdia_p: Vec<u8> = Vec::new();
    mdia_p.extend_from_slice(&mdhd);
    mdia_p.extend_from_slice(&hdlr);
    mdia_p.extend_from_slice(&minf);
    let mdia = bx(b"mdia", &mdia_p);

    let mut trak_p: Vec<u8> = Vec::new();
    trak_p.extend_from_slice(&tkhd);
    trak_p.extend_from_slice(&edts);
    trak_p.extend_from_slice(&mdia);
    bx(b"trak", &trak_p)
}

fn mux_mp4(inputs: &[PathBuf], output: &Path) -> Result<(), String> {
    let mut tracks: Vec<Track> = Vec::new();
    for input in inputs {
        tracks.push(load_track(input)?);
    }
    if tracks.len() == 2 {
        if &tracks[0].handler != b"vide" || &tracks[1].handler != b"soun" {
            return Err("Format stream tidak sesuai (bukan video+audio)".into());
        }
    }
    let mut global: Vec<(f64, usize, usize)> = Vec::new();
    for (ti, track) in tracks.iter_mut().enumerate() {
        track.chunks = make_chunks(track);
        track.chunk_offsets = vec![0; track.chunks.len()];
        for (ci, (_, _, start_sec)) in track.chunks.iter().enumerate() {
            global.push((*start_sec, ti, ci));
        }
    }
    global.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.1.cmp(&b.1))
    });

    let audio_only = tracks.len() == 1 && &tracks[0].handler == b"soun";
    let ftyp = if audio_only {
        let mut p: Vec<u8> = Vec::new();
        p.extend_from_slice(b"M4A ");
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(b"M4A mp42isom");
        bx(b"ftyp", &p)
    } else {
        let mut p: Vec<u8> = Vec::new();
        p.extend_from_slice(b"isom");
        p.extend_from_slice(&512u32.to_be_bytes());
        p.extend_from_slice(b"isomiso2avc1mp41");
        bx(b"ftyp", &p)
    };
    let total: u64 = tracks
        .iter()
        .flat_map(|t| t.samples.iter())
        .map(|s| s.size as u64)
        .sum();
    let mdat_hdr: u64 = if total + 8 <= u32::MAX as u64 { 8 } else { 16 };
    let mut pos: u64 = ftyp.len() as u64 + mdat_hdr;
    for (_, ti, ci) in &global {
        let track = &mut tracks[*ti];
        let (a, b, _) = track.chunks[*ci];
        track.chunk_offsets[*ci] = pos;
        pos += track.samples[a..b]
            .iter()
            .map(|s| s.size as u64)
            .sum::<u64>();
    }

    let max_dur_ms = tracks
        .iter()
        .map(|t| ((t.duration as u128 * 1000) / t.timescale as u128) as u64)
        .max()
        .unwrap_or(0);
    let mut mvhd_p: Vec<u8> = Vec::new();
    mvhd_p.extend_from_slice(&0u32.to_be_bytes());
    mvhd_p.extend_from_slice(&0u32.to_be_bytes());
    mvhd_p.extend_from_slice(&1000u32.to_be_bytes());
    mvhd_p.extend_from_slice(&(std::cmp::min(max_dur_ms, u32::MAX as u64) as u32).to_be_bytes());
    mvhd_p.extend_from_slice(&0x00010000u32.to_be_bytes());
    mvhd_p.extend_from_slice(&0x0100i16.to_be_bytes());
    mvhd_p.extend_from_slice(&[0u8; 2]);
    mvhd_p.extend_from_slice(&[0u8; 8]);
    for v in [
        0x00010000u32, 0, 0, 0, 0x00010000, 0, 0, 0, 0x40000000,
    ] {
        mvhd_p.extend_from_slice(&v.to_be_bytes());
    }
    mvhd_p.extend_from_slice(&[0u8; 24]);
    mvhd_p.extend_from_slice(&((tracks.len() + 1) as u32).to_be_bytes());
    let mvhd = full_bx(b"mvhd", 0, 0, &mvhd_p);

    let mut moov_p: Vec<u8> = Vec::new();
    moov_p.extend_from_slice(&mvhd);
    for (i, track) in tracks.iter().enumerate() {
        moov_p.extend_from_slice(&trak_box(track, (i + 1) as u32));
    }
    let moov = bx(b"moov", &moov_p);

    let mut sources: Vec<std::fs::File> = Vec::new();
    for input in inputs {
        sources.push(
            std::fs::File::open(input)
                .map_err(|e| format!("Tidak bisa membuka file sementara: {}", e))?,
        );
    }
    let mut out = std::fs::File::create(output)
        .map_err(|e| format!("Tidak bisa membuat file hasil: {}", e))?;
    out.write_all(&ftyp)
        .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
    if mdat_hdr == 8 {
        out.write_all(&((total + 8) as u32).to_be_bytes())
            .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
        out.write_all(b"mdat")
            .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
    } else {
        out.write_all(&1u32.to_be_bytes())
            .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
        out.write_all(b"mdat")
            .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
        out.write_all(&(total + 16).to_be_bytes())
            .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
    }
    let mut buf = vec![0u8; 262144];
    for (_, ti, ci) in &global {
        let track = &tracks[*ti];
        let (a, b, _) = track.chunks[*ci];
        for sample in &track.samples[a..b] {
            sources[*ti]
                .seek(SeekFrom::Start(sample.offset))
                .map_err(|e| format!("Gagal membaca file sementara: {}", e))?;
            let mut remaining = sample.size as u64;
            while remaining > 0 {
                let take = std::cmp::min(remaining, buf.len() as u64) as usize;
                sources[*ti]
                    .read_exact(&mut buf[..take])
                    .map_err(|e| format!("Gagal membaca file sementara: {}", e))?;
                out.write_all(&buf[..take])
                    .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
                remaining -= take as u64;
            }
        }
    }
    out.write_all(&moov)
        .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
    out.flush()
        .map_err(|e| format!("Gagal menulis file hasil: {}", e))?;
    let _ = out.sync_all();
    Ok(())
}

// ------------------------------------------------------------
// Info + download
// ------------------------------------------------------------
async fn fetch_info(url: String) -> Result<String, String> {
    if url.trim().is_empty() {
        return Err("Link kosong".into());
    }
    let video_id = extract_video_id(&url)
        .ok_or_else(|| "Link YouTube tidak dikenali. Tempel link video yang benar.".to_string())?;
    let http = http_client()?;
    let player = resolve_first(&http, &video_id).await?;
    let mut formats: Vec<FormatInfo> = player
        .formats
        .iter()
        .filter(|f| f.usable())
        .map(|f| {
            let label = if f.is_aac_audio() {
                format!("Audio {}kbps", f.bitrate / 1000)
            } else if let Some(l) = &f.quality_label {
                l.clone()
            } else if let Some(h) = f.height {
                format!("{}p", h)
            } else {
                "video".to_string()
            };
            FormatInfo {
                itag: f.itag,
                label,
                height: f.height,
                fps: f.fps,
                has_audio: f.muxed || f.is_aac_audio(),
                has_video: f.muxed || f.is_avc1_video(),
                bitrate: f.bitrate,
                audio_bitrate: if f.is_aac_audio() {
                    Some(f.bitrate)
                } else {
                    None
                },
                content_length: f.content_length.map(|n| n.to_string()),
            }
        })
        .collect();
    formats.sort_by_key(|f| std::cmp::Reverse((f.height.unwrap_or(0), f.bitrate)));
    let result = InfoResult {
        ok: true,
        error: String::new(),
        title: player.title.clone(),
        author: player.author.clone(),
        duration_seconds: player.duration_seconds.clone(),
        views: player.views.clone(),
        thumbnail: player.thumbnail.clone(),
        video_id,
        description: player.description.clone(),
        formats,
    };
    serde_json::to_string(&result).map_err(|e| e.to_string())
}

fn unique_path(out_dir: &Path, title: &str, ext: &str) -> PathBuf {
    let safe = sanitize(title);
    let mut path = out_dir.join(format!("{}.{}", safe, ext));
    let mut n = 1;
    while path.exists() {
        path = out_dir.join(format!("{} ({}).{}", safe, n, ext));
        n += 1;
    }
    path
}

fn cleanup(paths: &[PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

async fn attempt_download(
    http: &reqwest::Client,
    player: &PlayerData,
    video_id: &str,
    quality: &str,
    audio_only: bool,
    out_dir: &Path,
    final_path: &Path,
) -> Result<(), String> {
    let plan = make_plan(player, quality, audio_only)?;
    let ua = CLIENTS[player.client_index].ua;
    let tag = format!("{}_{}", video_id, &make_cpn()[..6]);
    match plan {
        Plan::Audio { format } => {
            let tmp = out_dir.join(format!(".aetheryt_{}_a.part", tag));
            let muxed = out_dir.join(format!(".aetheryt_{}_mux.part", tag));
            let result: Result<(), String> = async {
                download_url(http, &format.url, ua, &tmp, format.content_length).await?;
                match mux_mp4(&[tmp.clone()], &muxed) {
                    Ok(()) => {
                        std::fs::rename(&muxed, final_path)
                            .map_err(|e| format!("Gagal menyimpan file hasil: {}", e))?;
                    }
                    Err(_) => {
                        // Mux gagal: simpan apa adanya, masih mungkin bisa diputar
                        std::fs::rename(&tmp, final_path)
                            .map_err(|e| format!("Gagal menyimpan file hasil: {}", e))?;
                    }
                }
                Ok(())
            }
            .await;
            cleanup(&[tmp, muxed]);
            result
        }
        Plan::Muxed { format } => {
            let tmp = out_dir.join(format!(".aetheryt_{}_v.part", tag));
            let result: Result<(), String> = async {
                download_url(http, &format.url, ua, &tmp, format.content_length).await?;
                std::fs::rename(&tmp, final_path)
                    .map_err(|e| format!("Gagal menyimpan file hasil: {}", e))?;
                Ok(())
            }
            .await;
            cleanup(&[tmp]);
            result
        }
        Plan::Adaptive { video, audio } => {
            let tmp_v = out_dir.join(format!(".aetheryt_{}_v.part", tag));
            let tmp_a = out_dir.join(format!(".aetheryt_{}_a.part", tag));
            let muxed = out_dir.join(format!(".aetheryt_{}_mux.part", tag));
            let result: Result<(), String> = async {
                download_url(http, &video.url, ua, &tmp_v, video.content_length).await?;
                download_url(http, &audio.url, ua, &tmp_a, audio.content_length).await?;
                mux_mp4(&[tmp_v.clone(), tmp_a.clone()], &muxed)
                    .map_err(|e| format!("Gagal menggabungkan video dan audio: {}", e))?;
                std::fs::rename(&muxed, final_path)
                    .map_err(|e| format!("Gagal menyimpan file hasil: {}", e))?;
                Ok(())
            }
            .await;
            cleanup(&[tmp_v, tmp_a, muxed]);
            result
        }
    }
}

fn recent_downloads() -> &'static Mutex<HashMap<String, (Instant, String, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, String, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn do_download(
    url: String,
    out_dir: String,
    quality: String,
    audio_only: bool,
) -> Result<DownloadResult, String> {
    if url.trim().is_empty() {
        return Err("Link kosong".into());
    }
    let video_id = extract_video_id(&url)
        .ok_or_else(|| "Link YouTube tidak dikenali. Tempel link video yang benar.".to_string())?;
    let quality = quality.trim().to_lowercase();
    let audio_only = audio_only || quality == "audio";
    let ext = if audio_only { "m4a" } else { "mp4" };

    // Antrian duplikat (link sama ditekan berkali-kali) tidak
    // mengunduh ulang dan tidak memancing bot-check.
    let recent_key = format!("{}|{}|{}|{}", video_id, quality, audio_only, out_dir);
    {
        let cache = lock(recent_downloads());
        if let Some((at, path, title)) = cache.get(&recent_key) {
            if at.elapsed() < Duration::from_secs(600) && Path::new(path).exists() {
                return Ok(DownloadResult {
                    ok: true,
                    error: String::new(),
                    path: path.clone(),
                    title: title.clone(),
                });
            }
        }
    }

    let out_path = Path::new(&out_dir);
    std::fs::create_dir_all(out_path)
        .map_err(|e| format!("Folder tujuan tidak bisa dibuat ({}): {}", out_dir, e))?;
    let test = out_path.join(".aetheryt_test");
    std::fs::write(&test, b"ok")
        .map_err(|e| format!("Folder tujuan tidak bisa ditulis ({}): {}", out_dir, e))?;
    let _ = std::fs::remove_file(&test);

    let http = http_client()?;
    let mut skip_client: Option<usize> = None;
    let mut errors: Vec<String> = Vec::new();

    // Coba dulu player dari cache (hasil fetch info barusan)
    if let Some(player) = get_cached_player(&video_id) {
        let final_path = unique_path(out_path, &player.title, ext);
        match attempt_download(
            &http,
            &player,
            &video_id,
            &quality,
            audio_only,
            out_path,
            &final_path,
        )
        .await
        {
            Ok(()) => {
                let path_s = final_path.to_string_lossy().to_string();
                lock(recent_downloads()).insert(
                    recent_key,
                    (Instant::now(), path_s.clone(), player.title.clone()),
                );
                return Ok(DownloadResult {
                    ok: true,
                    error: String::new(),
                    path: path_s,
                    title: player.title.clone(),
                });
            }
            Err(e) if e.starts_with("HTTP403") || e.starts_with("NOFORMAT") => {
                skip_client = Some(player.client_index);
                drop_cached_player(&video_id);
                errors.push(format!("{}: {}", CLIENTS[player.client_index].name, e));
            }
            Err(e) => return Err(e),
        }
    }

    for idx in 0..CLIENTS.len() {
        if skip_client == Some(idx) {
            continue;
        }
        let player = match player_for_client(&http, idx, &video_id).await {
            Ok(p) => p,
            Err(e) if e.kind == ErrKind::Bot || e.kind == ErrKind::RateLimit => {
                return Err(e.msg);
            }
            Err(e) => {
                errors.push(format!("{}: {}", CLIENTS[idx].name, e.msg));
                continue;
            }
        };
        store_cached_player(&video_id, &player);
        let final_path = unique_path(out_path, &player.title, ext);
        match attempt_download(
            &http,
            &player,
            &video_id,
            &quality,
            audio_only,
            out_path,
            &final_path,
        )
        .await
        {
            Ok(()) => {
                let path_s = final_path.to_string_lossy().to_string();
                lock(recent_downloads()).insert(
                    recent_key,
                    (Instant::now(), path_s.clone(), player.title.clone()),
                );
                return Ok(DownloadResult {
                    ok: true,
                    error: String::new(),
                    path: path_s,
                    title: player.title.clone(),
                });
            }
            Err(e) if e.starts_with("HTTP403") || e.starts_with("NOFORMAT") => {
                drop_cached_player(&video_id);
                errors.push(format!("{}: {}", CLIENTS[idx].name, e));
                continue;
            }
            Err(e) => return Err(e),
        }
    }

    let joined = errors.join(" | ");
    if joined.contains("HTTP403") {
        return Err(
            "YouTube menolak stream (HTTP 403). Tunggu sebentar lalu coba sekali lagi, \
             jangan tekan download berulang."
                .into(),
        );
    }
    Err(pick_error(&errors))
}

// ------------------------------------------------------------
// JNI
// ------------------------------------------------------------
#[no_mangle]
pub extern "system" fn Java_com_aether_ytdownloader_RustBridge_getVideoInfo(
    mut env: JNIEnv,
    _this: JObject,
    url: JString,
) -> jstring {
    let url = jstr(&mut env, &url);
    let out = match run_async(fetch_info(url)) {
        Ok(Ok(json)) => json,
        Ok(Err(e)) => err_info(e),
        Err(e) => err_info(e),
    };
    to_jstring(&mut env, out)
}

#[no_mangle]
pub extern "system" fn Java_com_aether_ytdownloader_RustBridge_download(
    mut env: JNIEnv,
    _this: JObject,
    url: JString,
    out_dir: JString,
    quality: JString,
    audio_only: jboolean,
) -> jstring {
    let (url, out_dir, quality) = (
        jstr(&mut env, &url),
        jstr(&mut env, &out_dir),
        jstr(&mut env, &quality),
    );
    let out = match run_async(do_download(url, out_dir, quality, audio_only != 0)) {
        Ok(Ok(r)) => serde_json::to_string(&r).unwrap_or_else(|e| err_download(e.to_string())),
        Ok(Err(e)) => err_download(e),
        Err(e) => err_download(e),
    };
    to_jstring(&mut env, out)
}

#[no_mangle]
pub extern "system" fn Java_com_aether_ytdownloader_RustBridge_version(
    mut env: JNIEnv,
    _this: JObject,
) -> jstring {
    to_jstring(
        &mut env,
        "AetherYT Rust Core 1.0.4 (InnerTube VISIONOS + IOS_PRODUCER)".to_string(),
    )
}
