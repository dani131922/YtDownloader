//! Aether VPN — core Rust.
//!
//! Alur paket:
//!   Aplikasi lain -> TUN fd (dari VpnService) -> [thread TUN]
//!     -> boringtun encapsulate (enkripsi WireGuard)
//!     -> socket UDP (sudah di-protect agar tidak loop)
//!     -> server WireGuard di negara tujuan
//!   dan sebaliknya untuk download.
//!
//! Thread timer memanggil update_timers() tiap 250ms untuk
//! handshake ulang + keepalive.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use jni::objects::{JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jint, jlongArray, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

static RUNNING: AtomicBool = AtomicBool::new(false);
static DOWNLOAD: AtomicU64 = AtomicU64::new(0);
static UPLOAD: AtomicU64 = AtomicU64::new(0);

fn decode_key(s: &str) -> Option<[u8; 32]> {
    let bytes = STANDARD.decode(s.trim()).ok()?;
    bytes.try_into().ok()
}

fn jstring(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s).map(|v| v.into()).unwrap_or_default()
}

/// Panggil VpnService.protect(fd) dari Rust.
fn protect(env: &mut JNIEnv, service: &JObject, fd: i32) -> bool {
    match env.call_method(service, "protect", "(I)Z", &[JValue::Int(fd)]) {
        Ok(v) => v.z().unwrap_or(false),
        Err(_) => false,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_adanis_aethervpn_NativeBridge_startTunnel(
    mut env: JNIEnv,
    _class: JClass,
    service: JObject,
    tun_fd: jint,
    endpoint: JString,
    private_key: JString,
    peer_public_key: JString,
    preshared_key: JString,
) -> jboolean {
    stop_internal();

    let endpoint = jstring(&mut env, &endpoint);
    let private_key = jstring(&mut env, &private_key);
    let peer_public_key = jstring(&mut env, &peer_public_key);
    let preshared_key = jstring(&mut env, &preshared_key);

    let (Some(priv_bytes), Some(peer_bytes)) =
        (decode_key(&private_key), decode_key(&peer_public_key))
    else {
        return JNI_FALSE;
    };
    let preshared = if preshared_key.trim().is_empty() {
        None
    } else {
        decode_key(&preshared_key)
    };

    // Resolve endpoint "host:port" SEBELUM tunnel naik
    let Ok(mut addrs) = endpoint.to_socket_addrs() else {
        return JNI_FALSE;
    };
    let Some(server_addr) = addrs.next() else {
        return JNI_FALSE;
    };

    // Socket UDP ke server
    let bind = if server_addr.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let Ok(udp) = UdpSocket::bind(bind) else {
        return JNI_FALSE;
    };
    // WAJIB: cegah socket ini ikut masuk tunnel (routing loop)
    if !protect(&mut env, &service, udp.as_raw_fd()) {
        return JNI_FALSE;
    }
    if udp.connect(server_addr).is_err() {
        return JNI_FALSE;
    }
    let _ = udp.set_read_timeout(Some(Duration::from_millis(500)));

    // Duplikat fd TUN agar kepemilikannya jelas di Rust
    let dup_fd = unsafe { libc::dup(tun_fd) };
    if dup_fd < 0 {
        return JNI_FALSE;
    }
    let mut tun_read = unsafe { std::fs::File::from_raw_fd(dup_fd) };
    let Ok(mut tun_write) = tun_read.try_clone() else {
        return JNI_FALSE;
    };

    let tunn = Arc::new(Mutex::new(Tunn::new(
        StaticSecret::from(priv_bytes),
        PublicKey::from(peer_bytes),
        preshared,
        Some(25), // persistent keepalive 25 detik
        1,        // index
        None,     // rate limiter default
    )));

    RUNNING.store(true, Ordering::SeqCst);
    DOWNLOAD.store(0, Ordering::SeqCst);
    UPLOAD.store(0, Ordering::SeqCst);

    // --- Thread 1: TUN -> enkripsi -> UDP (upload) ---
    {
        let tunn = Arc::clone(&tunn);
        let udp = match udp.try_clone() {
            Ok(u) => u,
            Err(_) => return JNI_FALSE,
        };
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65535];
            let mut out = vec![0u8; 65535 + 64];
            while RUNNING.load(Ordering::SeqCst) {
                let n = match tun_read.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(_) => {
                        if RUNNING.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        break;
                    }
                };
                let packet: Option<Vec<u8>> = {
                    let mut t = tunn.lock().unwrap();
                    match t.encapsulate(&buf[..n], &mut out) {
                        TunnResult::WriteToNetwork(p) => Some(p.to_vec()),
                        _ => None,
                    }
                };
                if let Some(p) = packet {
                    if udp.send(&p).is_ok() {
                        UPLOAD.fetch_add(n as u64, Ordering::Relaxed);
                    }
                }
            }
        });
    }

    // --- Thread 2: UDP -> dekripsi -> TUN (download) ---
    {
        let tunn = Arc::clone(&tunn);
        let udp = match udp.try_clone() {
            Ok(u) => u,
            Err(_) => return JNI_FALSE,
        };
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 65535];
            let mut out = vec![0u8; 65535 + 64];
            while RUNNING.load(Ordering::SeqCst) {
                let n = match udp.recv(&mut buf) {
                    Ok(n) => n,
                    Err(_) => continue, // timeout 500ms -> cek RUNNING lagi
                };
                // Satu datagram bisa menghasilkan beberapa paket
                // (mis. setelah handshake, paket antrian dikirim).
                let mut first = true;
                loop {
                    let (to_tunnel, to_network): (Option<Vec<u8>>, Option<Vec<u8>>) = {
                        let mut t = tunn.lock().unwrap();
                        let input: &[u8] = if first { &buf[..n] } else { &[] };
                        match t.decapsulate(Some(server_addr.ip()), input, &mut out) {
                            TunnResult::WriteToTunnelV4(p, _) => (Some(p.to_vec()), None),
                            TunnResult::WriteToTunnelV6(p, _) => (Some(p.to_vec()), None),
                            TunnResult::WriteToNetwork(p) => (None, Some(p.to_vec())),
                            _ => (None, None),
                        }
                    };
                    first = false;
                    if let Some(p) = to_tunnel {
                        DOWNLOAD.fetch_add(p.len() as u64, Ordering::Relaxed);
                        let _ = tun_write.write_all(&p);
                    }
                    if let Some(p) = to_network {
                        let _ = udp.send(&p);
                        continue; // mungkin masih ada paket antrian
                    }
                    break;
                }
            }
        });
    }

    // --- Thread 3: timer handshake / keepalive ---
    {
        let tunn = Arc::clone(&tunn);
        std::thread::spawn(move || {
            let mut out = vec![0u8; 2048];
            // Picu handshake pertama segera
            {
                let packet: Option<Vec<u8>> = {
                    let mut t = tunn.lock().unwrap();
                    match t.encapsulate(&[], &mut out) {
                        TunnResult::WriteToNetwork(p) => Some(p.to_vec()),
                        _ => None,
                    }
                };
                if let Some(p) = packet {
                    let _ = udp.send(&p);
                }
            }
            while RUNNING.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
                let packet: Option<Vec<u8>> = {
                    let mut t = tunn.lock().unwrap();
                    match t.update_timers(&mut out) {
                        TunnResult::WriteToNetwork(p) => Some(p.to_vec()),
                        _ => None,
                    }
                };
                if let Some(p) = packet {
                    let _ = udp.send(&p);
                }
            }
        });
    }

    JNI_TRUE
}

fn stop_internal() {
    RUNNING.store(false, Ordering::SeqCst);
    // Thread TUN berhenti saat fd ditutup dari Kotlin (tun.close()),
    // thread UDP & timer berhenti maks. 500ms / 250ms kemudian.
}

#[no_mangle]
pub extern "system" fn Java_com_adanis_aethervpn_NativeBridge_stopTunnel(
    _env: JNIEnv,
    _class: JClass,
) {
    stop_internal();
}

#[no_mangle]
pub extern "system" fn Java_com_adanis_aethervpn_NativeBridge_isRunning(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    if RUNNING.load(Ordering::SeqCst) { JNI_TRUE } else { JNI_FALSE }
}

#[no_mangle]
pub extern "system" fn Java_com_adanis_aethervpn_NativeBridge_getStats(
    env: JNIEnv,
    _class: JClass,
) -> jlongArray {
    let values = [
        DOWNLOAD.load(Ordering::Relaxed) as i64,
        UPLOAD.load(Ordering::Relaxed) as i64,
    ];
    match env.new_long_array(2) {
        Ok(arr) => {
            let _ = env.set_long_array_region(&arr, 0, &values);
            arr.into_raw()
        }
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_adanis_aethervpn_NativeBridge_pingMs(
    mut env: JNIEnv,
    _class: JClass,
    host: JString,
    port: jint,
) -> jint {
    let host = jstring(&mut env, &host);
    let target = format!("{}:{}", host, port);
    let Ok(mut addrs) = target.to_socket_addrs() else { return -1 };
    let Some(addr) = addrs.next() else { return -1 };
    let start = Instant::now();
    match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
        Ok(_) => start.elapsed().as_millis() as jint,
        Err(_) => -1,
    }
}
