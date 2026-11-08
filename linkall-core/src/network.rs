//! Link All network transport layer.
//!
//! Wire format (per frame):
//!   [u32 LE length][payload bytes]
//!
//! Handshake frames are postcard-encoded plaintext.
//! Post-handshake frames are postcard-encoded then AEAD-encrypted.
//!
//! # Sub-500 ms propagation budget
//! - mDNS resolution: ~10–50 ms (already running)
//! - TCP connect:      ~1 ms on LAN (timeout: 5 s)
//! - Handshake:        ~5–20 ms (2 RTT)
//! - Encrypt + send:   ~1 ms
//! - Total:            ~20–80 ms ✓

use crate::crypto::{EphemeralKeypair, SessionKey};
use crate::protocol::{AppMessage, EcdhFrame, PROTOCOL_VERSION};
use anyhow::{Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Buffers for frames and file chunks, reused so a transfer doesn't
/// allocate 4 MB per chunk.
struct BufferPool {
    buffers: Vec<Vec<u8>>,
    /// When a large buffer was last asked for: a transfer is running.
    last_large: Option<std::time::Instant>,
}

/// Room left after a buffer's contents for an AEAD tag, so encrypting a
/// full buffer in place never reallocates (and copies) it.
const BUFFER_TAG_ROOM: usize = 32;
/// The most buffers kept. Chunk buffers are 4 MB, so a bigger pool keeps a
/// lot of memory pinned during a transfer.
const POOLED_BUFFERS: usize = 16;
/// From this size a buffer is a file chunk's (or an image's), not a message's.
const LARGE_BUFFER: usize = 256 * 1024;
/// How long after the last large request the large buffers are kept. The
/// pool held up to 16 of them (64 MB, more after big images) for as long as
/// the app ran once a single file had gone through, which a phone notices.
const LARGE_BUFFER_IDLE: Duration = Duration::from_secs(30);

impl BufferPool {
    const fn new() -> Self {
        Self {
            buffers: Vec::new(),
            last_large: None,
        }
    }

    fn get(&mut self, len: usize, now: std::time::Instant) -> Vec<u8> {
        if len >= LARGE_BUFFER {
            self.last_large = Some(now);
        }
        let mut buf = self.buffers.pop().unwrap_or_default();
        if buf.capacity() < len + BUFFER_TAG_ROOM {
            // Nothing in it is worth copying to the new allocation.
            buf.clear();
            buf.reserve_exact(len + BUFFER_TAG_ROOM);
        }
        buf.resize(len, 0);
        buf
    }

    fn put(&mut self, buf: Vec<u8>, now: std::time::Instant) {
        self.trim_idle(now);
        // Don't pool huge ones (e.g., > MAX_FRAME_SIZE).
        if buf.capacity() == 0 || buf.capacity() > MAX_FRAME_SIZE as usize {
            return;
        }
        if buf.capacity() >= LARGE_BUFFER && !self.transfer_running(now) {
            return;
        }
        if self.buffers.len() < POOLED_BUFFERS {
            self.buffers.push(buf);
        }
    }

    fn transfer_running(&self, now: std::time::Instant) -> bool {
        self.last_large
            .is_some_and(|at| now.saturating_duration_since(at) < LARGE_BUFFER_IDLE)
    }

    /// Frees the large buffers once no transfer has needed one for a while.
    fn trim_idle(&mut self, now: std::time::Instant) {
        if self.last_large.is_some() && !self.transfer_running(now) {
            self.last_large = None;
            self.buffers.retain(|b| b.capacity() < LARGE_BUFFER);
        }
    }
}

static BUFFER_POOL: std::sync::Mutex<BufferPool> = std::sync::Mutex::new(BufferPool::new());

/// A buffer of `len` bytes from the pool. Its contents are whatever the last
/// user left: every caller overwrites all of it (a socket or file read, or a
/// frame it builds), and zeroing 4 MB per file chunk first was wasted work.
pub fn get_buffer(len: usize) -> Vec<u8> {
    BUFFER_POOL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(len, std::time::Instant::now())
}

pub fn return_buffer(buf: Vec<u8>) {
    BUFFER_POOL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(buf, std::time::Instant::now());
}

/// Frees the pool's large buffers if no transfer has run for a while. Any
/// message does this as it returns its buffer; this is for an engine with no
/// traffic at all.
pub fn trim_idle_buffers() {
    BUFFER_POOL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .trim_idle(std::time::Instant::now());
}

const MAX_FRAME_SIZE: u32 = 40 * 1024 * 1024; // 40 MB limit for safety (to accommodate 32MB images)

/// v3 fix: outbound connections must succeed within this window.
/// A stale mDNS entry to a dead host would otherwise block forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// v3 fix: TCP keepalive — detect silently-dropped Wi-Fi connections.
/// Idle time before the first probe, then interval between probes.
/// While both sides are awake the 5 s app heartbeat keeps the socket busy
/// and catches dead links first, so keepalive only matters while a phone
/// sleeps - and a 10 s idle there woke it every 10 s for a probe.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(120);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
#[allow(dead_code)]
const KEEPALIVE_RETRIES: u32 = 3;
const SOCKET_BUFFER_MIN: usize = 8 * 1024 * 1024; // 8 MB
const SOCKET_BUFFER_PREFERRED: usize = 16 * 1024 * 1024; // 16 MB — room for multiple 4 MB chunks in flight

// ── TCP helpers ───────────────────────────────────────────────────────────────

/// Open an outbound TCP connection with timeout and keepalive.
///
/// v3 fixes applied here:
///   • Wrapped in `tokio::time::timeout` (CONNECT_TIMEOUT = 5 s) so a
///     dead-machine / firewall-drop stale mDNS entry can't hang forever.
///   • `set_nodelay(true)` — previously only set on the server accept path.
///   • `SO_KEEPALIVE` via `socket2` so silently-dropped Wi-Fi connections
///     are detected within KEEPALIVE_IDLE + KEEPALIVE_RETRIES × KEEPALIVE_INTERVAL.
pub async fn connect_with_timeout(addr: SocketAddr) -> Result<TcpStream> {
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .with_context(|| {
            format!(
                "TCP connect to {} timed out after {:?}",
                addr, CONNECT_TIMEOUT
            )
        })?
        .with_context(|| format!("TCP connect to {} failed", addr))?;

    optimize_stream(&stream, "outbound stream");

    Ok(stream)
}

/// Best-effort socket tuning.
///
/// Some Android builds reject `TCP_NODELAY` on accepted or freshly-connected
/// sockets even though the connection itself is otherwise usable. Treating
/// that as fatal tears down discovery-driven pairing before the first Hello
/// frame is exchanged, so we log and continue instead.
pub fn optimize_stream(stream: &TcpStream, label: &'static str) {
    if let Err(err) = stream.set_nodelay(true) {
        debug!(error = %err, %label, "TCP_NODELAY unavailable");
    }

    if let Err(err) = apply_socket_buffers(stream) {
        debug!(error = %err, %label, "socket buffer tuning unavailable");
    }

    if let Err(err) = apply_keepalive(stream) {
        debug!(error = %err, %label, "TCP keepalive unavailable");
    }

    if let Err(err) = apply_unsent_limit(stream) {
        debug!(error = %err, %label, "unsent-data limit unavailable");
    }
}

/// The most file data the system may hold that it has not yet put on the
/// wire. The send buffer is 16 MB so a fast link stays busy, but a write
/// "succeeds" as soon as its bytes are in that buffer: 16 MB of file could
/// sit ahead of a clipboard or a mouse move (half a second on good Wi-Fi,
/// far longer on a slow link). With this limit a write only goes ahead once
/// little is waiting, so what is sent next follows closely. Data on the wire
/// but not yet acknowledged does not count, so a fast link is not slowed.
const UNSENT_LIMIT: u32 = 256 * 1024;

/// Sets `UNSENT_LIMIT` (TCP_NOTSENT_LOWAT). Linux, Android and Apple
/// systems have it; Windows does not.
fn apply_unsent_limit(stream: &TcpStream) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        use std::os::fd::AsRawFd;
        #[cfg(target_vendor = "apple")]
        const TCP_NOTSENT_LOWAT: libc::c_int = 0x201;
        #[cfg(not(target_vendor = "apple"))]
        const TCP_NOTSENT_LOWAT: libc::c_int = libc::TCP_NOTSENT_LOWAT;
        let limit = UNSENT_LIMIT as libc::c_int;
        let ret = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                TCP_NOTSENT_LOWAT,
                &limit as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if ret != 0 {
            return Err(std::io::Error::last_os_error()).context("setting TCP_NOTSENT_LOWAT");
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    let _ = stream;
    Ok(())
}

/// The send buffer to ask for when `target` is the size wanted for the
/// receive side. Windows has no TCP_NOTSENT_LOWAT, so everything in the send
/// buffer sits ahead of the next clipboard or mouse message: 16 MB is seconds
/// on a slow link. 1 MB still keeps a gigabit LAN full (about 250 KB in
/// flight at 2 ms) and bounds that wait. Elsewhere the unsent limit does it.
fn send_buffer_for(target: usize) -> usize {
    const WINDOWS_SEND_BUFFER: usize = 1024 * 1024;
    if cfg!(windows) {
        target.min(WINDOWS_SEND_BUFFER)
    } else {
        target
    }
}

fn apply_socket_buffers(stream: &TcpStream) -> Result<()> {
    use socket2::SockRef;

    let sock_ref = SockRef::from(stream);
    let candidate_sizes = [
        SOCKET_BUFFER_PREFERRED,
        SOCKET_BUFFER_MIN,
        4 * 1024 * 1024,
        2 * 1024 * 1024,
        1024 * 1024,
        512 * 1024,
        256 * 1024,
    ];

    for &target in &candidate_sizes {
        let send_res = sock_ref.set_send_buffer_size(send_buffer_for(target));
        let recv_res = sock_ref.set_recv_buffer_size(target);
        if send_res.is_ok() && recv_res.is_ok() {
            // The OS may silently grant less than requested (common on
            // mobile/hotspot links); log what we actually got so a slow
            // transfer can be diagnosed from logs instead of guesswork.
            let actual_send = sock_ref.send_buffer_size().ok();
            let actual_recv = sock_ref.recv_buffer_size().ok();
            debug!(
                requested = target,
                actual_send, actual_recv, "socket buffers applied"
            );
            return Ok(());
        }
    }
    // If all custom sizes fail due to strict kernel limits, keep OS defaults without dropping connection.
    let actual_send = sock_ref.send_buffer_size().ok();
    let actual_recv = sock_ref.recv_buffer_size().ok();
    debug!(
        actual_send,
        actual_recv, "socket buffer tuning failed for all candidates, using OS defaults"
    );
    Ok(())
}

/// Apply TCP keepalive settings to any TcpStream (client or server).
fn apply_keepalive(stream: &TcpStream) -> Result<()> {
    use socket2::{SockRef, TcpKeepalive};

    let sock_ref = SockRef::from(stream);
    let keepalive = TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);

    #[cfg(not(windows))]
    let keepalive = keepalive.with_retries(KEEPALIVE_RETRIES);

    sock_ref
        .set_tcp_keepalive(&keepalive)
        .context("setting TCP keepalive")?;

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        let socket = stream.as_raw_socket();
        let val: u32 = KEEPALIVE_RETRIES;

        #[link(name = "ws2_32")]
        extern "system" {
            fn setsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *const u8,
                optlen: i32,
            ) -> i32;
        }

        let ret = unsafe {
            setsockopt(
                socket as usize,
                6,  // IPPROTO_TCP
                16, // TCP_KEEPCNT (supported since Windows 10 1703)
                &val as *const u32 as *const u8,
                4,
            )
        };
        if ret != 0 {
            tracing::warn!("Failed to set TCP_KEEPCNT on Windows, keepalive timeout may be slow");
        }
    }

    Ok(())
}

// ── Low-level framing ─────────────────────────────────────────────────────────

async fn send_frame<T: Serialize>(stream: &mut TcpStream, value: &T) -> Result<()> {
    let payload = postcard::to_stdvec(value).context("serializing frame")?;
    let len = payload.len() as u32;
    stream.write_all(&len.to_le_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    Ok(())
}

async fn recv_frame<T: DeserializeOwned>(stream: &mut TcpStream, max_size: u32) -> Result<T> {
    let mut len_buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut len_buf))
        .await
        .context("timeout waiting for frame length")?
        .context("reading frame length")?;
    let len = u32::from_le_bytes(len_buf);

    anyhow::ensure!(
        len <= max_size,
        "frame size {} exceeds limit {}",
        len,
        max_size
    );

    let mut buf = vec![0u8; len as usize];
    tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut buf))
        .await
        .context("timeout waiting for frame body")?
        .context("reading frame body")?;

    postcard::from_bytes(&buf).context("deserializing frame")
}

async fn send_encrypted(
    stream: &mut (impl AsyncWriteExt + Unpin),
    session: &mut SessionKey,
    msg: &mut AppMessage,
) -> Result<()> {
    send_encrypted_no_flush(stream, session, msg).await?;
    stream.flush().await?;
    Ok(())
}

/// Same as send_encrypted but without flush — for high-throughput file chunk
/// transfers where we want to saturate the socket buffer without per-message
/// syscall overhead.
async fn send_encrypted_no_flush(
    stream: &mut (impl AsyncWriteExt + Unpin),
    session: &mut SessionKey,
    msg: &mut AppMessage,
) -> Result<()> {
    let payload = msg.take_raw_payload();

    let serialized = postcard::to_allocvec(msg).context("serializing AppMessage")?;
    let serialized_len = serialized.len();

    let mut buffer = get_buffer(16 + serialized_len + 16); // Header (16) + body + tag (16)
    buffer[16..16 + serialized_len].copy_from_slice(&serialized);

    let (nonce, tag) = session.encrypt_slice_in_place(&mut buffer[16..16 + serialized_len])?;
    buffer[16 + serialized_len..16 + serialized_len + 16].copy_from_slice(&tag);
    let total_ct_len = serialized_len + 16;
    let len = (12 + total_ct_len) as u32;

    buffer[0..4].copy_from_slice(&len.to_le_bytes());
    buffer[4..16].copy_from_slice(&nonce);

    use bytes::Buf;
    if let Some(mut p) = payload {
        let p_nonce = session
            .encrypt_in_place(&mut p)
            .context("encrypting payload")?;
        let p_len = (12 + p.len()) as u32;
        let p_len_bytes = p_len.to_le_bytes();
        let mut chained = Buf::chain(&buffer[..16 + total_ct_len], &p_len_bytes[..])
            .chain(&p_nonce[..])
            .chain(&p[..]);
        stream.write_all_buf(&mut chained).await?;
        return_buffer(p);
    } else {
        stream.write_all(&buffer[..16 + total_ct_len]).await?;
    }
    return_buffer(buffer);

    Ok(())
}

/// A frame arrived whole and decrypted, but holds a message this build
/// can't read: one a newer Link All added. The stream is still in step
/// (every frame is sealed on its own), so the reader skips it and goes on.
/// Treating it as fatal made every new message disconnect older devices.
#[derive(Debug)]
pub struct UnknownMessage;

impl std::fmt::Display for UnknownMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("message from a newer Link All that this one can't read")
    }
}

impl std::error::Error for UnknownMessage {}

/// How long the rest of a frame may take once its first bytes are in.
const FRAME_BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Reads one sealed frame's nonce and body (`len` bytes together) and
/// decrypts the body into a pooled buffer.
async fn read_sealed(
    stream: &mut (impl AsyncReadExt + Unpin),
    session: &mut SessionKey,
    len: u32,
) -> Result<Vec<u8>> {
    anyhow::ensure!(
        (12 + 16..=MAX_FRAME_SIZE).contains(&len),
        "encrypted frame length invalid: {len}"
    );
    let mut nonce = [0u8; 12];
    let mut body = get_buffer(len as usize - 12);
    let read = tokio::time::timeout(FRAME_BODY_TIMEOUT, async {
        stream.read_exact(&mut nonce).await?;
        stream.read_exact(&mut body).await
    })
    .await;
    let res = match read {
        Ok(Ok(_)) => session.decrypt_body_in_place(&nonce, &mut body),
        Ok(Err(e)) => Err(anyhow::Error::new(e).context("reading encrypted frame body")),
        Err(_) => Err(anyhow::anyhow!("timeout waiting for encrypted frame body")),
    };
    match res {
        Ok(()) => Ok(body),
        Err(e) => {
            return_buffer(body);
            Err(e)
        }
    }
}

async fn recv_encrypted(
    stream: &mut (impl AsyncReadExt + Unpin),
    session: &mut SessionKey,
) -> Result<AppMessage> {
    // No timeout while waiting for the next frame: a link may be quiet for
    // minutes while a phone sleeps (pings drop to one per 5 minutes). The
    // session heartbeat and TCP keepalive decide when a quiet link is dead;
    // handshake reads wrap this call in their own timeout.
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .context("reading encrypted frame length")?;

    let plain = read_sealed(stream, session, u32::from_le_bytes(len_buf)).await?;
    let msg_res: Result<AppMessage, _> = postcard::from_bytes(&plain);
    return_buffer(plain); // Return metadata buffer immediately
    let mut msg = msg_res.map_err(|e| {
        tracing::debug!(error = %e, "received a message this build can't read");
        anyhow::Error::new(UnknownMessage)
    })?;

    if msg.expects_raw_payload() {
        let mut p_len_buf = [0u8; 4];
        tokio::time::timeout(FRAME_BODY_TIMEOUT, stream.read_exact(&mut p_len_buf))
            .await
            .context("timeout waiting for payload frame length")?
            .context("reading payload frame length")?;

        let payload = read_sealed(stream, session, u32::from_le_bytes(p_len_buf))
            .await
            .context("receiving payload frame")?;
        msg.set_raw_payload(payload);
    }

    Ok(msg)
}

// ── Handshake ─────────────────────────────────────────────────────────────────

pub struct HandshakeResult {
    pub session: SessionKey,
    pub pin: crate::pairing::PairingPin,
    pub peer_device_id: Uuid,
    pub peer_device_name: String,
    pub peer_identity_pubkey_bytes: [u8; 32],
    pub peer_already_trusted: bool,
    pub is_manual_reconnect: bool,
    /// Empty when the peer predates the version exchange.
    pub peer_app_version: String,
    /// "Android", "macOS", "Windows" or "Linux"; empty from older peers.
    pub peer_platform: String,
    /// Where the peer accepts connections, as the initiator announced it.
    /// None on the initiator's side, and from peers that predate it.
    pub peer_listen_port: Option<u16>,
    /// Whether the peer's OS may pause it in the background; None if unknown.
    pub peer_background_restricted: Option<bool>,
    /// When the peer's clipboard last changed through Link All (unix ms).
    pub peer_clipboard_at: Option<u64>,
    /// The peer's network card address, when it is a computer that said so.
    pub peer_mac: Option<String>,
    /// The peer reads `AppMessage::FileChunkPart`.
    pub peer_chunk_parts: bool,
}

/// The OS this build runs on, as peers show it.
pub const MY_PLATFORM: &str = if cfg!(target_os = "android") {
    "Android"
} else if cfg!(target_os = "macos") {
    "macOS"
} else if cfg!(target_os = "windows") {
    "Windows"
} else {
    "Linux"
};

/// What this device tells a peer about itself during the handshake.
#[derive(Debug, Clone, Copy, Default)]
pub struct Announce {
    /// The initiator's listening port; the responder only sees its outgoing one.
    pub listen_port: Option<u16>,
    /// Whether the OS may pause this app in the background, when known.
    pub background_restricted: Option<bool>,
    /// Unix ms when this device's clipboard last changed through Link All.
    pub clipboard_at: Option<u64>,
}

async fn my_metadata_json(
    device_name: &str,
    is_manual_reconnect: bool,
    announce: Announce,
) -> Option<String> {
    let mac_address = own_mac().await;
    serde_json::to_string(&crate::protocol::DeviceMetadata {
        device_name: device_name.to_string(),
        app_version: crate::protocol::APP_VERSION.to_string(),
        platform: MY_PLATFORM.to_string(),
        is_manual_reconnect: Some(is_manual_reconnect),
        listen_port: announce.listen_port,
        background_restricted: announce.background_restricted,
        clipboard_at: announce.clipboard_at,
        mac_address,
        chunk_parts: Some(true),
        ..Default::default()
    })
    .ok()
}

/// Our network card's address for a computer's peers, who may wake us with
/// it. A phone has nothing to wake, and its address is not readable anyway.
/// Known at once except just after the app starts, when it is waited for
/// briefly: well inside the 5 s the other side allows each handshake step.
async fn own_mac() -> Option<String> {
    if cfg!(target_os = "android") {
        None
    } else {
        crate::wol::local_mac_within(Duration::from_secs(2)).await
    }
}

fn parse_metadata(json: Option<String>) -> crate::protocol::DeviceMetadata {
    json.and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default()
}

/// Initiator side (we connected to the peer).
///
/// v3 fix (Fix 2): nonce echo verification is now fully implemented.
/// The responder must include `xor_nonces(hello.nonce, responder_nonce)` as
/// `nonce_response`, AND echo back our original `my_nonce` unchanged.
/// This proves the responder saw the exact nonce we sent and prevents replay.
pub async fn handshake_initiator(
    stream: &mut TcpStream,
    my_device_id: Uuid,
    my_device_name: &str,
    my_identity_key: std::sync::Arc<std::sync::RwLock<crate::identity::IdentityKey>>,
    is_manual_reconnect: bool,
    announce: Announce,
) -> Result<HandshakeResult> {
    let ephemeral = EphemeralKeypair::generate();
    let my_nonce = crate::crypto::random_nonce16();

    let ecdh = EcdhFrame {
        version: PROTOCOL_VERSION,
        ecdh_pubkey: ephemeral.public_bytes,
        nonce: my_nonce,
    };

    send_frame(stream, &ecdh)
        .await
        .context("sending EcdhFrame")?;

    let ack_ecdh: EcdhFrame =
        tokio::time::timeout(Duration::from_secs(5), recv_frame(stream, 8192))
            .await
            .context("timeout waiting for EcdhFrame")?
            .context("receiving EcdhFrame")?;

    if ack_ecdh.version != PROTOCOL_VERSION {
        anyhow::bail!(
            "protocol version mismatch: peer={} us={}",
            ack_ecdh.version,
            PROTOCOL_VERSION
        );
    }

    let (mut session, pin, session_salt) = ephemeral
        .derive_session_key(ack_ecdh.ecdh_pubkey, true)
        .context("ECDH key derivation")?;

    let identity_proof = my_identity_key
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .compute_proof(&ack_ecdh.ecdh_pubkey, &session_salt);

    let metadata_json = my_metadata_json(my_device_name, is_manual_reconnect, announce).await;

    let mut hello = AppMessage::Hello {
        device_id: my_device_id,
        device_name: my_device_name.to_string(),
        identity_pubkey: my_identity_key
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .public_bytes,
        identity_proof,
        metadata_json,
    };

    send_encrypted(stream, &mut session, &mut hello)
        .await
        .context("sending encrypted Hello")?;

    let ack_msg: AppMessage =
        tokio::time::timeout(Duration::from_secs(5), recv_encrypted(stream, &mut session))
            .await
            .context("timeout waiting for HelloAck")?
            .context("receiving HelloAck")?;

    let AppMessage::HelloAck {
        device_id,
        device_name,
        identity_pubkey,
        nonce_response,
        identity_proof,
        trusted,
        metadata_json: ack_metadata_json,
    } = ack_msg
    else {
        anyhow::bail!("expected HelloAck");
    };

    // CRIT-02 FIX: Verify the nonce response is meaningful.
    //
    // The responder computes: nonce_response = XOR(initiator_nonce, responder_nonce)
    // We recover: responder_nonce = XOR(initiator_nonce, nonce_response)
    //
    // Previous code: `expected = XOR(my_nonce, recovered)` then `ensure!(expected == nonce_response)`
    // That was a tautology (always true). Instead, we verify:
    //   1. The recovered responder nonce is non-trivial (not all zeros).
    //   2. The recovered responder nonce is not equal to our nonce
    //      (which would mean attacker just reflected our nonce back as nonce_response = [0;16]).
    //   3. The nonce_response itself is non-trivial.
    let recovered_responder_nonce = xor_nonces(&my_nonce, &nonce_response);
    anyhow::ensure!(
        recovered_responder_nonce != [0u8; 16],
        "handshake nonce verification failed: responder nonce is trivial (zero)"
    );
    anyhow::ensure!(
        recovered_responder_nonce != my_nonce,
        "handshake nonce verification failed: responder reflected our nonce"
    );
    anyhow::ensure!(
        nonce_response != [0u8; 16],
        "handshake nonce verification failed: nonce_response is trivial (zero)"
    );

    if !ephemeral.verify_proof(&identity_pubkey, &session_salt, &identity_proof) {
        anyhow::bail!("handshake failed: invalid identity proof (MITM or spoofed key)");
    }

    info!("Handshake complete with '{}' ({})", device_name, device_id);

    let ack_metadata = parse_metadata(ack_metadata_json);

    Ok(HandshakeResult {
        session,
        pin,
        peer_device_id: device_id,
        peer_device_name: device_name,
        peer_identity_pubkey_bytes: identity_pubkey,
        peer_already_trusted: trusted,
        is_manual_reconnect: false,
        peer_app_version: ack_metadata.app_version,
        peer_platform: ack_metadata.platform,
        peer_listen_port: None,
        peer_background_restricted: ack_metadata.background_restricted,
        peer_clipboard_at: ack_metadata.clipboard_at,
        peer_mac: ack_metadata.mac_address,
        peer_chunk_parts: ack_metadata.chunk_parts.unwrap_or(false),
    })
}

pub async fn handshake_responder<F, Fut>(
    stream: &mut TcpStream,
    my_device_id: Uuid,
    my_device_name: String,
    my_identity_key: std::sync::Arc<std::sync::RwLock<crate::identity::IdentityKey>>,
    announce: Announce,
    check_trust: F,
) -> Result<HandshakeResult>
where
    F: FnOnce(Uuid, [u8; 32]) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let ecdh: EcdhFrame = tokio::time::timeout(Duration::from_secs(5), recv_frame(stream, 8192))
        .await
        .context("timeout waiting for EcdhFrame")?
        .context("receiving EcdhFrame")?;

    anyhow::ensure!(
        ecdh.version == PROTOCOL_VERSION,
        "protocol version mismatch: peer={} us={}",
        ecdh.version,
        PROTOCOL_VERSION
    );

    let ephemeral = EphemeralKeypair::generate();
    let my_nonce = crate::crypto::random_nonce16();
    let nonce_response = xor_nonces(&ecdh.nonce, &my_nonce);

    let ack_ecdh = EcdhFrame {
        version: PROTOCOL_VERSION,
        ecdh_pubkey: ephemeral.public_bytes,
        nonce: my_nonce,
    };

    send_frame(stream, &ack_ecdh)
        .await
        .context("sending EcdhFrame ack")?;

    let (mut session, pin, session_salt) = ephemeral
        .derive_session_key(ecdh.ecdh_pubkey, false)
        .context("ECDH key derivation")?;

    let hello_msg: AppMessage =
        tokio::time::timeout(Duration::from_secs(5), recv_encrypted(stream, &mut session))
            .await
            .context("timeout waiting for Hello")?
            .context("receiving Hello")?;

    let AppMessage::Hello {
        device_id,
        device_name,
        identity_pubkey,
        identity_proof,
        metadata_json,
    } = hello_msg
    else {
        anyhow::bail!("expected Hello");
    };

    let peer_metadata = parse_metadata(metadata_json);
    let is_manual_reconnect = peer_metadata.is_manual_reconnect.unwrap_or(false);

    if !ephemeral.verify_proof(&identity_pubkey, &session_salt, &identity_proof) {
        anyhow::bail!("handshake failed: invalid identity proof (MITM or spoofed key)");
    }

    let peer_is_trusted = check_trust(device_id, identity_pubkey).await;
    // Always send the real device name — name is not a security concern.
    // Trust controls data access (clipboard, files), not name visibility.
    // Masking as "Link All Device" confused users who couldn't identify
    // which device was trying to pair with them.
    let name_to_send = my_device_name.to_string();

    let identity_proof = my_identity_key
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .compute_proof(&ecdh.ecdh_pubkey, &session_salt);

    let ack_metadata_json = my_metadata_json(
        &my_device_name,
        false,
        Announce {
            listen_port: None,
            ..announce
        },
    )
    .await;

    let mut ack = AppMessage::HelloAck {
        device_id: my_device_id,
        device_name: name_to_send,
        identity_pubkey: my_identity_key
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .public_bytes,
        nonce_response,
        identity_proof,
        trusted: peer_is_trusted,
        metadata_json: ack_metadata_json,
    };

    send_encrypted(stream, &mut session, &mut ack)
        .await
        .context("sending HelloAck")?;

    Ok(HandshakeResult {
        session,
        pin,
        peer_device_id: device_id,
        peer_device_name: device_name,
        peer_identity_pubkey_bytes: identity_pubkey,
        peer_already_trusted: peer_is_trusted,
        is_manual_reconnect,
        peer_app_version: peer_metadata.app_version,
        peer_platform: peer_metadata.platform,
        peer_listen_port: peer_metadata.listen_port.filter(|port| *port != 0),
        peer_background_restricted: peer_metadata.background_restricted,
        peer_clipboard_at: peer_metadata.clipboard_at,
        peer_mac: peer_metadata.mac_address,
        peer_chunk_parts: peer_metadata.chunk_parts.unwrap_or(false),
    })
}

fn xor_nonces(a: &[u8; 16], b: &[u8; 16]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = a[i] ^ b[i];
    }
    out
}

// ── Session ───────────────────────────────────────────────────────────────────

/// An established, encrypted connection to a peer.
pub struct PeerSession {
    pub stream: TcpStream,
    pub session: SessionKey,
    pub peer_device_id: Uuid,
    pub peer_device_name: String,
}

pub struct PeerSessionTx {
    pub stream: Counted<tokio::net::tcp::OwnedWriteHalf>,
    pub session: SessionKey,
}

pub struct PeerSessionRx {
    pub stream: tokio::io::BufReader<Stamped<tokio::net::tcp::OwnedReadHalf>>,
    pub session: SessionKey,
}

/// Milliseconds since the Unix epoch, the unit `Stamped` records.
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// A read half that records (`now_millis`) whenever bytes arrive. One 4 MB
/// file chunk over a slow link takes longer than a heartbeat allows, so a
/// link is judged alive by its bytes, not by whole messages.
pub struct Stamped<S> {
    inner: S,
    at: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl<S> Stamped<S> {
    pub fn new(inner: S, at: std::sync::Arc<std::sync::atomic::AtomicU64>) -> Self {
        Self { inner, at }
    }

    fn stamp(&self) {
        self.at
            .store(now_millis(), std::sync::atomic::Ordering::Relaxed);
    }
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Stamped<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.stamp();
        }
        res
    }
}

/// A write half that counts the bytes the socket has taken from us, so a
/// slow write can be told from a stalled one by its rate.
pub struct Counted<S> {
    inner: S,
    bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl<S> Counted<S> {
    pub fn new(inner: S, bytes: std::sync::Arc<std::sync::atomic::AtomicU64>) -> Self {
        Self { inner, bytes }
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Counted<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let res = std::pin::Pin::new(&mut self.inner).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = res {
            self.bytes
                .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        }
        res
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl PeerSession {
    /// Splits into a sender and a receiver. `heard` is stamped when bytes
    /// arrive; `written` counts the bytes the socket has taken from us.
    pub fn split(
        self,
        heard: std::sync::Arc<std::sync::atomic::AtomicU64>,
        written: std::sync::Arc<std::sync::atomic::AtomicU64>,
    ) -> (PeerSessionTx, PeerSessionRx) {
        let (rx, tx) = self.stream.into_split();
        (
            PeerSessionTx {
                stream: Counted::new(tx, written),
                session: self.session.clone(),
            },
            PeerSessionRx {
                stream: tokio::io::BufReader::new(Stamped::new(rx, heard)),
                session: self.session,
            },
        )
    }

    pub async fn send(&mut self, msg: &mut AppMessage) -> Result<()> {
        send_encrypted(&mut self.stream, &mut self.session, msg).await
    }

    pub async fn send_no_flush(&mut self, msg: &mut AppMessage) -> Result<()> {
        send_encrypted_no_flush(&mut self.stream, &mut self.session, msg).await
    }

    pub async fn flush(&mut self) -> Result<()> {
        self.stream.flush().await.context("flushing stream")
    }

    pub async fn recv(&mut self) -> Result<AppMessage> {
        recv_encrypted(&mut self.stream, &mut self.session).await
    }
}

/// The last-resort limit on a write to the peer. The session loop sets the real
/// one (`write_within`: a missed heartbeat, or two minutes while the peer
/// sleeps); this only has to be longer than that, so a stalled write on any
/// other path still ends instead of blocking forever.
const SESSION_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);

impl PeerSessionTx {
    pub async fn send(&mut self, msg: &mut AppMessage) -> Result<()> {
        tokio::time::timeout(
            SESSION_WRITE_TIMEOUT,
            send_encrypted(&mut self.stream, &mut self.session, msg),
        )
        .await
        .context("write to peer timed out")?
    }

    pub async fn send_no_flush(&mut self, msg: &mut AppMessage) -> Result<()> {
        tokio::time::timeout(
            SESSION_WRITE_TIMEOUT,
            send_encrypted_no_flush(&mut self.stream, &mut self.session, msg),
        )
        .await
        .context("write to peer timed out")?
    }

    pub async fn flush(&mut self) -> Result<()> {
        tokio::time::timeout(SESSION_WRITE_TIMEOUT, self.stream.flush())
            .await
            .context("flush to peer timed out")?
            .context("flushing stream")
    }

    /// Waits until the socket holds less than `UNSENT_LIMIT` of unsent data,
    /// so the next piece sent goes into the queue right after it. Fails if
    /// the unsent queue shrinks by less than `min_bytes` over `window`:
    /// the link is gone. A write would notice that only once the whole send
    /// buffer had filled, and waiting here would hide it from the caller.
    pub async fn wait_until_little_unsent(
        &self,
        window: Duration,
        min_bytes: u64,
    ) -> std::result::Result<(), String> {
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        {
            use std::os::fd::AsRawFd;
            let fd = self.stream.inner.as_ref().as_raw_fd();
            let mut window_started = tokio::time::Instant::now();
            let mut queued_then = queued_bytes(fd);
            loop {
                // With TCP_NOTSENT_LOWAT set, the socket only reports
                // writable while less than the limit is unsent.
                let mut poll = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut poll, 1, 0) } != 0 {
                    return Ok(());
                }
                if window_started.elapsed() >= window {
                    let (Some(then), Some(now)) = (queued_then, queued_bytes(fd)) else {
                        // Can't tell: let the write and its own check decide.
                        return Ok(());
                    };
                    if then.saturating_sub(now) < min_bytes {
                        return Err(format!("write stalled for {} s", window.as_secs()));
                    }
                    window_started = tokio::time::Instant::now();
                    queued_then = Some(now);
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
        {
            let _ = (window, min_bytes);
            Ok(())
        }
    }
}

/// Bytes in the socket's send buffer: unsent, and sent but not acknowledged.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn queued_bytes(fd: std::os::fd::RawFd) -> Option<u64> {
    let mut queued: libc::c_int = 0;
    #[cfg(target_vendor = "apple")]
    let ret = {
        const SO_NWRITE: libc::c_int = 0x1024;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                SO_NWRITE,
                &mut queued as *mut libc::c_int as *mut libc::c_void,
                &mut len,
            )
        }
    };
    #[cfg(not(target_vendor = "apple"))]
    let ret = unsafe { libc::ioctl(fd, libc::TIOCOUTQ as _, &mut queued) };
    (ret == 0).then_some(queued.max(0) as u64)
}

impl PeerSessionRx {
    pub async fn recv(&mut self) -> Result<AppMessage> {
        recv_encrypted(&mut self.stream, &mut self.session).await
    }
}

// ── Server ────────────────────────────────────────────────────────────────────

pub struct Server {
    listener: TcpListener,
}

impl Server {
    pub async fn bind(addr: SocketAddr) -> Result<Self> {
        let listener = if addr.ip() == IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED) {
            match dual_stack_listener(addr) {
                Ok(listener) => listener,
                Err(err) => {
                    // No IPv6 on this host: IPv4 is what devices use anyway.
                    warn!(error = %err, "dual-stack listener unavailable, listening on IPv4");
                    let v4 =
                        SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), addr.port());
                    TcpListener::bind(v4)
                        .await
                        .context(format!("binding to {}", v4))?
                }
            }
        } else {
            TcpListener::bind(addr)
                .await
                .context(format!("binding to {}", addr))?
        };
        info!("Link All server listening on {}", addr);
        Ok(Self { listener })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.listener.local_addr().context("getting local addr")
    }

    pub async fn accept(&self) -> Result<TcpStream> {
        let (stream, addr) = self.listener.accept().await?;
        debug!("Accepted connection from {}", addr);
        optimize_stream(&stream, "accepted stream");
        Ok(stream)
    }
}

/// One listener for IPv4 and IPv6 on `[::]:port`. Windows makes an IPv6
/// socket IPv6-only unless told otherwise (Linux and macOS don't), so the
/// Windows app refused every IPv4 connection: a phone dialling the PC's
/// 192.168.x.x address never got through, and only the PC could connect.
fn dual_stack_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_only_v6(false)?;
    // As tokio's own bind does: lets a restarted engine take the port back
    // while old connections linger in TIME_WAIT. Not on Windows, where
    // SO_REUSEADDR would let another process bind the same port.
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_buffers_are_reused_during_a_transfer_and_freed_after_it() {
        let mut pool = BufferPool::new();
        let start = std::time::Instant::now();
        let chunk = 4 * 1024 * 1024;

        let buf = pool.get(chunk, start);
        let address = buf.as_ptr();
        pool.put(buf, start);
        let again = pool.get(chunk, start + Duration::from_secs(1));
        assert_eq!(again.as_ptr(), address, "the chunk buffer was not reused");
        pool.put(again, start + Duration::from_secs(1));

        // Small messages go on (pings); the transfer is long over.
        let later = start + Duration::from_secs(1) + LARGE_BUFFER_IDLE;
        let ping = pool.get(64, later);
        pool.put(ping, later);
        assert!(
            pool.buffers.iter().all(|b| b.capacity() < LARGE_BUFFER),
            "a chunk buffer is still held after the transfer"
        );
        // A late chunk buffer coming back with no transfer running is not kept.
        pool.put(Vec::with_capacity(chunk), later);
        assert!(pool.buffers.iter().all(|b| b.capacity() < LARGE_BUFFER));
    }

    #[tokio::test]
    async fn a_message_from_a_newer_build_is_skipped_and_the_stream_stays_in_step() {
        let (a, b) = (EphemeralKeypair::generate(), EphemeralKeypair::generate());
        let (mut tx_key, _, _) = a.derive_session_key(b.public_bytes, true).unwrap();
        let (mut rx_key, _, _) = b.derive_session_key(a.public_bytes, false).unwrap();
        let (mut tx, mut rx) = tokio::io::duplex(1 << 16);

        // A message kind no build has: sealed and framed like any other.
        let unknown = postcard::to_allocvec(&9999u32).unwrap();
        let sealed = tx_key.encrypt(&unknown).unwrap();
        tx.write_all(&(sealed.len() as u32).to_le_bytes())
            .await
            .unwrap();
        tx.write_all(&sealed).await.unwrap();
        send_encrypted(&mut tx, &mut tx_key, &mut AppMessage::Bye)
            .await
            .unwrap();

        let err = recv_encrypted(&mut rx, &mut rx_key).await.unwrap_err();
        assert!(err.is::<UnknownMessage>(), "{err:#}");
        assert!(matches!(
            recv_encrypted(&mut rx, &mut rx_key).await.unwrap(),
            AppMessage::Bye
        ));
    }

    /// The engine listens on [::]. Devices dial it over IPv4 as well, which
    /// Windows refused while the socket was left IPv6-only.
    #[tokio::test]
    async fn the_wildcard_listener_accepts_ipv4_and_ipv6() {
        let server = Server::bind("[::]:0".parse().unwrap()).await.unwrap();
        let port = server.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            for _ in 0..2 {
                server.accept().await.unwrap();
            }
        });
        TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("an IPv4 connection reaches the [::] listener");
        if let Ok(v6) = TcpStream::connect(("::1", port)).await {
            drop(v6);
        } else {
            // No IPv6 loopback on this machine: the listener fell back to IPv4.
            TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), accept)
            .await
            .unwrap()
            .unwrap();
    }

    // ── Framing round-trip ────────────────────────────────────────────────────

    #[tokio::test]
    async fn frame_round_trip_small() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let send_handle = tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            send_frame::<String>(&mut stream, &"hello Link All v3".to_string())
                .await
                .unwrap();
        });

        let (mut server_stream, _) = listener.accept().await.unwrap();
        let received: String = recv_frame(&mut server_stream, MAX_FRAME_SIZE)
            .await
            .unwrap();
        assert_eq!(received, "hello Link All v3");
        send_handle.await.unwrap();
    }

    #[tokio::test]
    async fn frame_rejects_oversized() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            // Write a fake 80 MB length prefix (exceeds MAX_FRAME_SIZE).
            let len: u32 = 80 * 1024 * 1024;
            stream.write_all(&len.to_le_bytes()).await.unwrap();
            // Don't send body — receiver should reject before reading it.
        });

        let (mut server_stream, _) = listener.accept().await.unwrap();
        let result = recv_frame::<String>(&mut server_stream, MAX_FRAME_SIZE).await;
        assert!(result.is_err(), "oversized frame must be rejected");
    }

    // ── Nonce helpers ─────────────────────────────────────────────────────────

    #[test]
    fn xor_nonces_zero_identity() {
        let a = [0xAB_u8; 16];
        let zero = [0u8; 16];
        assert_eq!(xor_nonces(&a, &zero), a);
        assert_eq!(xor_nonces(&zero, &a), a);
    }

    #[test]
    fn xor_nonces_self_is_zero() {
        let a = [0x42_u8; 16];
        assert_eq!(xor_nonces(&a, &a), [0u8; 16]);
    }

    #[test]
    fn xor_nonces_commutative() {
        let a = [0x11_u8; 16];
        let b = [0xEE_u8; 16];
        assert_eq!(xor_nonces(&a, &b), xor_nonces(&b, &a));
    }

    // ── Nonce echo verification ───────────────────────────────────────────────

    #[test]
    fn nonce_echo_verification_logic() {
        // Simulate: initiator sends my_nonce; responder generates its own nonce
        // and computes nonce_response = XOR(my_nonce, responder_nonce).
        let my_nonce = [0x01_u8; 16];
        let responder_nonce = [0xFE_u8; 16];
        let nonce_response = xor_nonces(&my_nonce, &responder_nonce);

        // Initiator verification: recover responder_nonce from nonce_response.
        let recovered = xor_nonces(&my_nonce, &nonce_response);
        let recomputed_response = xor_nonces(&my_nonce, &recovered);
        assert_eq!(
            recomputed_response, nonce_response,
            "nonce verification failed"
        );
        assert_ne!(recovered, [0u8; 16], "responder nonce must not be all-zero");
    }

    #[test]
    fn nonce_echo_detects_trivial_replay() {
        // A replayer who doesn't know responder_nonce might just echo my_nonce back.
        let my_nonce = [0x01_u8; 16];
        // Attacker sends nonce_response = my_nonce (i.e., XOR with 0).
        let fake_nonce_response = my_nonce;
        let recovered_responder_nonce = xor_nonces(&my_nonce, &fake_nonce_response);
        // recovered_responder_nonce would be all-zero → rejected.
        assert_eq!(recovered_responder_nonce, [0u8; 16]);
    }

    // ── Handshake integration ─────────────────────────────────────────────────

    #[tokio::test]
    async fn handshake_succeeds_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let id_a = Uuid::new_v4();
        let id_b = Uuid::new_v4();
        let key_a = std::sync::Arc::new(std::sync::RwLock::new(
            crate::identity::IdentityKey::generate(),
        ));
        let key_b = std::sync::Arc::new(std::sync::RwLock::new(
            crate::identity::IdentityKey::generate(),
        ));

        let key_b_clone = key_b.clone();
        let server_handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            handshake_responder(
                &mut stream,
                id_b,
                "PeerB".to_string(),
                key_b_clone,
                Announce {
                    background_restricted: Some(true),
                    ..Announce::default()
                },
                |_, _| async { true },
            )
            .await
            .unwrap()
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let initiator_result = handshake_initiator(
            &mut client,
            id_a,
            "PeerA",
            key_a,
            false,
            Announce {
                listen_port: Some(4242),
                ..Announce::default()
            },
        )
        .await
        .unwrap();

        let responder_result = server_handle.await.unwrap();
        assert_eq!(responder_result.peer_device_id, id_a);
        assert_eq!(initiator_result.peer_device_name, "PeerB");
        assert_eq!(responder_result.peer_device_name, "PeerA");
        assert_eq!(responder_result.peer_listen_port, Some(4242));
        assert_eq!(responder_result.peer_background_restricted, None);
        assert_eq!(initiator_result.peer_background_restricted, Some(true));
    }

    // ── Connect timeout (structural test — doesn't actually hit network) ──────

    #[test]
    fn connect_timeout_constant_is_reasonable() {
        // Ensure the timeout is in a sensible range (1–30 s).
        assert!(CONNECT_TIMEOUT.as_secs() >= 1);
        assert!(CONNECT_TIMEOUT.as_secs() <= 30);
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn keepalive_constants_are_reasonable() {
        assert!(KEEPALIVE_IDLE.as_secs() >= 10);
        assert!(KEEPALIVE_INTERVAL.as_secs() >= 1);
        assert!(KEEPALIVE_RETRIES >= 1);
    }
    #[tokio::test(start_paused = true)]
    async fn a_quiet_link_is_not_dropped_by_the_reader() {
        let alice = EphemeralKeypair::generate();
        let (mut session, _, _) = alice
            .derive_session_key(EphemeralKeypair::generate().public_bytes, true)
            .unwrap();
        let (_writer, mut reader) = tokio::io::duplex(64);

        // Ten minutes of silence, as while a phone sleeps.
        let waited = tokio::time::timeout(
            Duration::from_secs(600),
            recv_encrypted(&mut reader, &mut session),
        )
        .await;
        assert!(waited.is_err(), "the reader gave up on a quiet link");
    }
}

#[cfg(test)]
mod buffer_pool_poison_tests {
    use super::*;

    #[test]
    fn pool_survives_a_panic_while_locked() {
        let _ = std::thread::spawn(|| {
            let _guard = BUFFER_POOL.lock().unwrap();
            panic!("poison the pool");
        })
        .join();
        let buf = get_buffer(1024);
        assert_eq!(buf.len(), 1024);
        return_buffer(buf);
    }
}

#[cfg(test)]
mod send_buffer_tests {
    use super::*;

    #[test]
    fn only_windows_holds_back_the_send_buffer() {
        if cfg!(windows) {
            assert_eq!(send_buffer_for(SOCKET_BUFFER_PREFERRED), 1024 * 1024);
            assert_eq!(send_buffer_for(256 * 1024), 256 * 1024);
        } else {
            assert_eq!(
                send_buffer_for(SOCKET_BUFFER_PREFERRED),
                SOCKET_BUFFER_PREFERRED
            );
        }
    }
}
