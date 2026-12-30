// ============================================================
// AetherYT - Rust Core v1.0.1 (fix force close)
// Perbaikan dari v1.0.0:
// 1. TLS pakai rustls, BUKAN OpenSSL (lihat Cargo.toml)
// 2. Semua panic ditangkap catch_unwind + thread terpisah,
//    diubah jadi pesan error JSON, tidak lagi abort/force close
// 3. Stack thread 8MB (thread Android stack-nya kecil)
// 4. Tidak ada unwrap/expect yang bisa meledak di jalur JNI
// ============================================================
use jni::objects::{JObject, JString};
use jni::sys::{jboolean, jstring};
use jni::JNIEnv;
use rusty_ytdl::{Video, VideoOptions, VideoQuality, VideoSearchOptions};
use serde::Serialize;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tokio::runtime::Runtime;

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

/// Jalankan future di thread khusus ber-stack besar.
/// Panic di dalam thread tidak menyeberang ke JVM, jadi aplikasi
/// tidak force close, errornya dikembalikan sebagai String.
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

#[derive(Serialize)]
struct FormatInfo {
    itag: u64, label: String, height: Option<u64>, fps: Option<u64>,
    has_audio: bool, has_video: bool, bitrate: u64,
    audio_bitrate: Option<u64>, content_length: Option<String>,
}
#[derive(Serialize)]
struct InfoResult {
    ok: bool, error: String, title: String, author: String,
    duration_seconds: String, views: String, thumbnail: String,
    video_id: String, description: String, formats: Vec<FormatInfo>,
}
#[derive(Serialize)]
struct DownloadResult { ok: bool, error: String, path: String, title: String }

fn err_info(e: String) -> String {
    serde_json::to_string(&InfoResult{
        ok:false, error:e, title:String::new(), author:String::new(),
        duration_seconds:String::new(), views:String::new(), thumbnail:String::new(),
        video_id:String::new(), description:String::new(), formats:vec![]})
        .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"serialize error\"}".into())
}
fn err_download(e: String) -> String {
    serde_json::to_string(&DownloadResult{ok:false,error:e,path:String::new(),title:String::new()})
        .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"serialize error\"}".into())
}
fn sanitize(name: &str) -> String {
    let s: String = name.chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) || (c as u32) < 32 { '_' } else { c })
        .collect();
    let s: String = s.trim().chars().take(90).collect();
    let s = s.trim().trim_matches('.').to_string();
    if s.is_empty() { "video".to_string() } else { s }
}
fn jstr(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s).map(|v| v.into()).unwrap_or_default()
}
fn to_jstring(env: &mut JNIEnv, s: String) -> jstring {
    env.new_string(s).map(|v| v.into_raw()).unwrap_or(std::ptr::null_mut())
}

async fn fetch_info(url: String) -> Result<String, String> {
    if url.trim().is_empty() { return Err("Link kosong".into()); }
    let video = Video::new(url.trim()).map_err(|e| e.to_string())?;
    let info = video.get_info().await.map_err(|e| e.to_string())?;
    let d = &info.video_details;
    let thumbnail = d.thumbnails.last().map(|t| t.url.clone()).unwrap_or_default();
    let mut formats: Vec<FormatInfo> = info.formats.iter().map(|f| FormatInfo{
        itag: f.itag,
        label: f.quality_label.clone()
            .unwrap_or_else(|| if f.has_video { "video".into() } else { "audio".into() }),
        height: f.height, fps: f.fps, has_audio: f.has_audio, has_video: f.has_video,
        bitrate: f.bitrate, audio_bitrate: f.audio_bitrate,
        content_length: f.content_length.clone(),
    }).collect();
    formats.sort_by_key(|f| std::cmp::Reverse(f.height.unwrap_or(0)));
    let result = InfoResult{ ok:true, error:String::new(), title:d.title.clone(),
        author:d.owner_channel_name.clone(), duration_seconds:d.length_seconds.clone(),
        views:d.view_count.clone(), thumbnail, video_id:d.video_id.clone(),
        description:d.description.chars().take(500).collect(), formats };
    serde_json::to_string(&result).map_err(|e| e.to_string())
}

async fn do_download(url: String, out_dir: String, quality: String, audio_only: bool)
    -> Result<DownloadResult, String>
{
    if url.trim().is_empty() { return Err("Link kosong".into()); }
    let probe = Video::new(url.trim()).map_err(|e| e.to_string())?;
    let info = probe.get_info().await.map_err(|e| e.to_string())?;
    let title = info.video_details.title.clone();
    let safe = sanitize(&title);
    let ext = if audio_only || quality == "audio" { "m4a" } else { "mp4" };
    std::fs::create_dir_all(&out_dir)
        .map_err(|e| format!("Folder tujuan tidak bisa dibuat ({}): {}", out_dir, e))?;
    // Tes tulis dulu, supaya gagalnya jelas, bukan di tengah download
    let test = Path::new(&out_dir).join(".aetheryt_test");
    std::fs::write(&test, b"ok")
        .map_err(|e| format!("Folder tujuan tidak bisa ditulis ({}): {}", out_dir, e))?;
    let _ = std::fs::remove_file(&test);

    let mut path: PathBuf = Path::new(&out_dir).join(format!("{}.{}", safe, ext));
    let mut n = 1;
    while path.exists() {
        path = Path::new(&out_dir).join(format!("{} ({}).{}", safe, n, ext));
        n += 1;
    }
    let options = if audio_only || quality == "audio" {
        VideoOptions{ quality: VideoQuality::HighestAudio,
            filter: VideoSearchOptions::Audio, ..Default::default() }
    } else if quality == "lowest" {
        VideoOptions{ quality: VideoQuality::Lowest,
            filter: VideoSearchOptions::VideoAudio, ..Default::default() }
    } else if quality == "highest" {
        VideoOptions{ quality: VideoQuality::Highest,
            filter: VideoSearchOptions::VideoAudio, ..Default::default() }
    } else {
        let target: u64 = quality.parse().unwrap_or(720);
        VideoOptions{
            quality: VideoQuality::Custom(VideoSearchOptions::VideoAudio,
                std::sync::Arc::new(move |a, b| {
                    let score = |h: Option<u64>| -> i64 {
                        let h = h.unwrap_or(0) as i64;
                        let t = target as i64;
                        if h <= t { 10_000 - (t - h) } else { 0 }
                    };
                    score(a.height).cmp(&score(b.height))
                })),
            filter: VideoSearchOptions::VideoAudio, ..Default::default()
        }
    };
    let video = Video::new_with_options(url.trim(), options).map_err(|e| e.to_string())?;
    video.download(&path).await.map_err(|e| e.to_string())?;
    Ok(DownloadResult{ ok:true, error:String::new(),
        path:path.to_string_lossy().to_string(), title })
}

#[no_mangle]
pub extern "system" fn Java_com_aether_ytdownloader_RustBridge_getVideoInfo(
    mut env: JNIEnv, _this: JObject, url: JString) -> jstring {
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
    mut env: JNIEnv, _this: JObject, url: JString, out_dir: JString,
    quality: JString, audio_only: jboolean) -> jstring {
    let (url, out_dir, quality) =
        (jstr(&mut env,&url), jstr(&mut env,&out_dir), jstr(&mut env,&quality));
    let out = match run_async(do_download(url, out_dir, quality, audio_only != 0)) {
        Ok(Ok(r)) => serde_json::to_string(&r).unwrap_or_else(|e| err_download(e.to_string())),
        Ok(Err(e)) => err_download(e),
        Err(e) => err_download(e),
    };
    to_jstring(&mut env, out)
}

#[no_mangle]
pub extern "system" fn Java_com_aether_ytdownloader_RustBridge_version(
    mut env: JNIEnv, _this: JObject) -> jstring {
    to_jstring(&mut env, "AetherYT Rust Core 1.0.1 (rustls)".to_string())
}
