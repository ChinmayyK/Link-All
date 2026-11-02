//! A live peer session: registration, the reader/writer loop, and
//! dispatch of every inbound AppMessage.

use super::*;

// Inbound message handlers, one module per area. `dispatch_inbound` routes
// each message to its area; the match there is exhaustive, so a new
// AppMessage variant fails to compile until it is routed somewhere.
mod clipboard;
mod device;
mod link;
mod pairing;
mod remote;
mod scratchpad;
mod speed_test;
mod transfers;

/// Work handed from the reader to the session's disk writer, so decrypting
/// the next chunk never waits on a file write.
pub(super) enum DiskTaskMsg {
    Chunk {
        transfer_id: [u8; 16],
        chunk_index: u32,
        offset: u64,
        padding: usize,
        data: Vec<u8>,
    },
    Complete {
        transfer_id: [u8; 16],
        sha256_checksum: String,
    },
}

/// What an inbound message handler can see of its session.
pub(super) struct InboundCtx {
    pub(super) shared: EngineShared,
    pub(super) peer_id: Uuid,
    pub(super) peer_name: String,
    /// The peer's identity key fingerprint, as proven in this handshake.
    pub(super) peer_fingerprint: [u8; 32],
    /// Queue for replies to this peer (the session writer drains it).
    pub(super) outbox_tx: mpsc::Sender<AppMessage>,
    pub(super) session_pin: Option<String>,
    pub(super) ping_sent_at: Arc<std::sync::Mutex<Option<Instant>>>,
    pub(super) peer_sleeping: Arc<std::sync::atomic::AtomicBool>,
    pub(super) disk_tx: mpsc::Sender<DiskTaskMsg>,
    pub(super) endpoint: SocketAddr,
    /// This connection's id in the peer manager.
    pub(super) session_id: u64,
    last_seen: Arc<std::sync::atomic::AtomicU64>,
}

impl InboundCtx {
    /// Whether the key pinned for this peer is the one this session proved.
    /// Pairing trusts the pinned key by device id, so a session must not
    /// raise or complete pairing for a key it doesn't hold.
    pub(super) async fn pinned_key_is_ours(&self) -> bool {
        self.shared
            .trust
            .lock()
            .await
            .get(self.peer_id)
            .is_some_and(|r| r.key_fingerprint == self.peer_fingerprint)
    }

    /// Any traffic proves the peer is alive; the heartbeat reads this.
    pub(super) fn touch_last_seen(&self) {
        self.last_seen.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// Ends an inbound transfer that can't go on: drops it and its partial
/// file, then tells the sender and the UI, or both wait forever.
pub(super) async fn fail_inbound_transfer(
    shared: &EngineShared,
    outbox_tx: &mpsc::Sender<AppMessage>,
    peer_id: Uuid,
    transfer_id: [u8; 16],
    reason: String,
) {
    shared
        .file_transfers
        .lock()
        .await
        .cancel_inbound(&transfer_id, &reason);
    let _ = outbox_tx
        .send(AppMessage::FileTransferCancel {
            transfer_id,
            reason: reason.clone(),
        })
        .await;
    let _ = outbox_tx
        .send(AppMessage::FileTransferCompleteAck {
            transfer_id,
            success: false,
            error: Some(reason.clone()),
        })
        .await;
    let _ = shared
        .event_tx
        .send(EngineEvent::FileTransferFailed {
            in_folder: false,
            transfer_id,
            from_device: peer_id,
            reason,
        })
        .await;
    pump_transfer_queue(shared).await;
}

/// Whether the session keeps reading after a message.
pub(super) enum Flow {
    Continue,
    Disconnect(String),
}

async fn dispatch_inbound(ctx: &InboundCtx, msg: AppMessage) -> Flow {
    use AppMessage as M;
    match msg {
        m @ (M::ClipboardPush { .. } | M::HistoryMetadata { .. } | M::ClipboardAck { .. }) => {
            clipboard::handle(ctx, m).await
        }
        m @ (M::FileTransferAnnounce { .. }
        | M::FileTransferAccept { .. }
        | M::FileChunk { .. }
        | M::FileChunkAck { .. }
        | M::FileTransferComplete { .. }
        | M::FileTransferCompleteAck { .. }
        | M::FileTransferCancel { .. }
        | M::FileTransferPause { .. }
        | M::FileTransferResume { .. }) => transfers::handle(ctx, m).await,
        m @ (M::SpeedTestRequest { .. }
        | M::SpeedTestResponse { .. }
        | M::SpeedTestData { .. }
        | M::SpeedTestStats { .. }
        | M::SpeedTestComplete { .. }) => speed_test::handle(ctx, m).await,
        m @ (M::DeviceSleepState { .. }
        | M::DeviceSyncState { .. }
        | M::KeyRotated { .. }
        | M::Ping { .. }
        | M::Pong { .. }
        | M::Bye
        | M::PermissionError { .. }) => link::handle(ctx, m).await,
        m @ (M::PairingRequest { .. } | M::PairingResponse { .. } | M::QrAuth { .. }) => {
            pairing::handle(ctx, m).await
        }
        m @ (M::CallStateUpdate { .. }
        | M::BatteryStatus { .. }
        | M::NetworkStatus { .. }
        | M::StorageStatus { .. }
        | M::CallAction { .. }
        | M::NotificationRelay { .. }) => device::handle(ctx, m).await,
        m @ (M::RemoteFilesQuery { .. }
        | M::RemoteFilesResponse { .. }
        | M::RemoteThumbnailRequest { .. }
        | M::RemoteThumbnailResponse { .. }
        | M::RemoteFilePullRequest { .. }
        | M::RemoteFileActionRequest { .. }
        | M::OpenUrlOnDevice { .. }
        | M::OpenUrlOnDeviceAck { .. }
        | M::RemoteControl { .. }
        | M::RemoteControlAck { .. }
        | M::FindDevice { .. }
        | M::FindDeviceAck { .. }
        | M::RemotePointerMove { .. }
        | M::RemotePointerButton { .. }
        | M::RemotePointerScroll { .. }
        | M::RemoteTypeText { .. }
        | M::RemoteKeyPress { .. }
        | M::EdgeEnter { .. }
        | M::EdgeReply { .. }
        | M::EdgeLeave { .. }
        | M::EdgeEnd
        | M::RemoteKeyEvent { .. }
        | M::DialNumber { .. }) => remote::handle(ctx, m).await,
        m @ M::ScratchpadNote { .. } => scratchpad::handle(ctx, m).await,
        M::CaptureRequest { mode } => remote::capture_request(ctx, mode).await,
        m @ (M::RemoteShortcut { .. } | M::RemoteModifier { .. }) => remote::handle(ctx, m).await,
        m @ (M::NowPlaying { .. } | M::MediaCommand { .. }) => remote::handle(ctx, m).await,
        // Handshake messages; once the session is up they carry nothing.
        M::Hello { .. } | M::HelloAck { .. } => Flow::Continue,
        // Put back together by the reader before dispatch (`ChunkAssembly`).
        M::FileChunkPart { .. } => Flow::Continue,
        // Sent only by older builds that had the camera stream.
        M::RetiredCameraStreamRequest { .. }
        | M::RetiredCameraStreamAccept { .. }
        | M::RetiredCameraStreamStop { .. }
        | M::RetiredCameraFrame { .. } => Flow::Continue,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn register_session(
    shared: EngineShared,
    stream: TcpStream,
    endpoint: SocketAddr,
    peer_id: Uuid,
    peer_name: String,
    peer_key: [u8; 32],
    session: crate::crypto::SessionKey,
    trusted: bool,
    peer_trusts_us: Option<bool>,
    session_pin: Option<String>,
    peer_clipboard_at: Option<u64>,
    is_outbound: bool,
) -> Result<()> {
    // File chunks get their own small queue: 2 × 4 MB waiting to be
    // encrypted, on top of the kernel socket buffer. That keeps a LAN link
    // busy, and the backpressure stops the reader from racing ahead of the
    // network. It is also what still goes out after a pause: with 8 queued
    // here and 8 more on the receiver's disk queue, a paused transfer kept
    // arriving for about 64 MB (seconds on Wi-Fi).
    let (outbox_tx, mut outbox_rx) = mpsc::channel::<AppMessage>(64);
    let (file_outbox_tx, mut file_outbox_rx) = mpsc::channel::<AppMessage>(2);
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<SessionShutdown>();
    // The caller has already recorded the peer, with the address to dial it
    // back on. `endpoint` is this connection's, which for an incoming one is
    // the peer's outgoing port.
    let (session_id, replaced, rejected_new) = shared.peer_manager.replace_live_session(
        shared.config.device_id,
        peer_id,
        is_outbound,
        endpoint,
        outbox_tx.clone(),
        file_outbox_tx.clone(),
        shutdown_tx,
    )?;

    if rejected_new {
        tracing::debug!(
            "Session with {} rejected by dedup (we already have the winning session)",
            peer_id
        );
        return Ok(());
    }

    // The PIN is derived per handshake, and a simultaneous dial runs two
    // handshakes with different PINs. Recording it only for the session
    // that won the tie-break keeps both devices showing the same code;
    // writing it before dedup let each side keep a different loser's PIN.
    if let Some(pin) = session_pin.clone() {
        let _ = shared
            .peer_manager
            .set_pairing_pin(peer_id, Some(pin.clone()));
        if let Some(they_trust_us) = peer_trusts_us {
            reconcile_one_sided_trust(&shared, peer_id, &peer_name, trusted, they_trust_us, pin);
        }
    }

    let was_connected = replaced.is_some();
    if let Some(replaced) = replaced {
        if let Some(old_shutdown) = replaced.shutdown_tx {
            let _ = old_shutdown.send(SessionShutdown {
                reason: format!("session migrated to {}", endpoint),
                send_bye: false,
                explicit_disconnect: false,
            });
        }
    }

    // A session swap (duplicate-dial tie-break, or a fresh stream replacing
    // a stale one) is invisible to the user: the peer never went offline.
    if !was_connected {
        let _ = shared.event_tx.try_send(EngineEvent::PeerConnected {
            device_id: peer_id,
            device_name: peer_name.clone(),
            addr: endpoint,
            trusted,
        });

        let feed = shared.activity.clone();
        let name = peer_name.clone();
        tokio::spawn(async move {
            feed.lock().await.record_peer_connected(peer_id, name);
        });
    }

    // The user asked to pair before this session existed (or on a session
    // that has since been replaced), or reconcile_one_sided_trust found the
    // peer no longer trusts us: deliver the request now.
    // The code is per session, so tell the UI the one this request carries:
    // if the request was sent before any session existed, the code it showed
    // was a placeholder.
    if let Some(peer) = shared
        .peer_manager
        .get(peer_id)
        .filter(|p| p.outgoing_pairing_waiting)
    {
        let _ = outbox_tx.try_send(pairing_request_message(&shared, peer_id));
        if let Some(pin) = peer.pairing_pin {
            let _ = shared
                .event_tx
                .try_send(EngineEvent::OutgoingPairingWaiting {
                    device_id: peer_id,
                    device_name: peer_name.clone(),
                    pin,
                });
        }
    }

    // A peer's "clipboard sharing off" notice only lives as long as the
    // session it arrived on: it isn't resent on its own, so a stale flag from
    // an old session would block broadcasts to it forever. Reset here; a
    // peer that has sharing off re-announces it right below.
    let _ = shared.peer_manager.set_remote_sync_enabled(peer_id, true);

    if trusted {
        super::scratchpad_ops::send_all_to(&shared, outbox_tx.clone());
        super::now_playing_ops::send_current_to(&shared, outbox_tx.clone());
    }

    // Push local battery and network status to the newly connected peer if trusted.
    if trusted {
        let outbox = outbox_tx.clone();
        let sh = shared.clone();
        tokio::spawn(async move {
            let sharing_on = sh
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sync_enabled;
            if !sharing_on {
                let _ = outbox
                    .send(AppMessage::DeviceSyncState { enabled: false })
                    .await;
            }
            let battery_val = *sh
                .device_status
                .local_battery
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((level, charging)) = battery_val {
                let _ = outbox
                    .send(AppMessage::BatteryStatus {
                        level,
                        charging,
                        origin_device: sh.config.device_id,
                        origin_device_name: sh.config.device_name.clone(),
                    })
                    .await;
            }
            let net_val = sh
                .device_status
                .local_network
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(net) = net_val {
                let _ = outbox
                    .send(AppMessage::NetworkStatus {
                        network_type: net,
                        origin_device: sh.config.device_id,
                        origin_device_name: sh.config.device_name.clone(),
                    })
                    .await;
            }
            let storage_val = *sh
                .device_status
                .local_storage
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((images, videos, apps, free, total)) = storage_val {
                let _ = outbox
                    .send(AppMessage::StorageStatus {
                        images_bytes: images,
                        videos_bytes: videos,
                        apps_bytes: apps,
                        free_bytes: free,
                        total_bytes: total,
                        origin_device: sh.config.device_id,
                        origin_device_name: sh.config.device_name.clone(),
                    })
                    .await;
            }
        });
    }

    // If this peer is reconnecting, re-announce any unfinished outbound
    // transfers so the receiver can respond with resume_from_chunk.
    {
        let pending_shared = shared.clone();
        let pending_outbox = outbox_tx.clone();
        tokio::spawn(async move {
            let pending = pending_shared
                .file_transfers
                .lock()
                .await
                .pending_outbound_announcements_for(peer_id);
            for meta in pending {
                if pending_outbox
                    .send(AppMessage::FileTransferAnnounce { meta })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    // The clipboard changed here while this peer was away: send it now,
    // unless the peer's own clipboard changed later. Both sides make the same
    // comparison, so only the newer clipboard travels.
    if let Some(latest) = clipboard_to_catch_up(&shared, peer_id, peer_clipboard_at) {
        let msg = AppMessage::ClipboardPush {
            seq: latest.seq,
            content: latest.content.clone(),
            origin_device: latest.origin_device,
            origin_device_name: latest.origin_device_name.clone(),
            relay_path: vec![shared.config.device_name.clone()],
        };
        let _ = outbox_tx.try_send(msg);
    }

    // MED-02: wrap the session task in a JoinHandle watcher so that panics
    // are logged rather than silently swallowed by the Tokio runtime.
    let panic_peer_name = peer_name.clone();
    let session_outbox_tx = outbox_tx.clone();
    let session_handle = tokio::spawn(async move {
        let last_seen =
            std::sync::Arc::new(std::sync::atomic::AtomicU64::new(network::now_millis()));
        let bytes_written = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (mut sess_tx, mut sess_rx) = PeerSession {
            stream,
            session,
            peer_device_id: peer_id,
            peer_device_name: peer_name.clone(),
        }
        .split(last_seen.clone(), bytes_written.clone());
        let mut heartbeat = tokio::time::interval(shared.config.heartbeat_interval);
        // After a suspend, the default Burst behaviour fires every missed
        // tick back to back - a pointless ping storm on wake.
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let ping_sent_at = std::sync::Arc::new(std::sync::Mutex::new(None::<std::time::Instant>));
        let peer_sleeping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let rx_last_seen = last_seen.clone();
        let rx_ping_sent_at = ping_sent_at.clone();
        let rx_peer_sleeping = peer_sleeping.clone();
        let rx_shared = shared.clone();
        let rx_peer_name = peer_name.clone();

        let rx_peer_id = peer_id;
        let rx_peer_fingerprint = crate::crypto::fingerprint_of(&peer_key);
        let rx_session_pin = session_pin.clone();

        // Two 4 MB chunks waiting for the disk keep writes overlapped with the
        // network; more only delays a pause (see file_outbox above).
        let (disk_tx, mut disk_rx) = tokio::sync::mpsc::channel::<DiskTaskMsg>(2);
        let mut last_disk_prog_emit: std::collections::HashMap<[u8; 16], std::time::Instant> =
            std::collections::HashMap::new();

        let dw_shared = shared.clone();
        let dw_event_tx = shared.event_tx.clone();
        let dw_outbox_tx = session_outbox_tx.clone();
        let dw_peer_id = peer_id;
        let dw_peer_name = peer_name.clone();
        let disk_writer_task = tokio::spawn(async move {
            while let Some(msg) = disk_rx.recv().await {
                match msg {
                    DiskTaskMsg::Chunk {
                        transfer_id,
                        chunk_index,
                        offset,
                        padding,
                        data,
                    } => {
                        let io_ctx = {
                            let mut mgr = dw_shared.file_transfers.lock().await;
                            if let Some(t) = mgr.get_inbound_mut(&transfer_id) {
                                t.take_io_context()
                            } else {
                                None
                            }
                        };

                        if let Some((mut file, mut hasher, last_offset)) = io_ctx {
                            let data_len = data.len();
                            let res = match tokio::task::spawn_blocking(move || {
                                use sha2::Digest;
                                use std::io::{Seek, SeekFrom, Write};

                                if last_offset != offset {
                                    if let Err(e) = file.seek(SeekFrom::Start(offset)) {
                                        return Err(anyhow::anyhow!("seek error: {}", e));
                                    }
                                }
                                if let Err(e) = file.write_all(&data) {
                                    return Err(anyhow::anyhow!("write error: {}", e));
                                }
                                hasher.update(&data);
                                if padding > 0 {
                                    hasher.update(vec![0u8; padding]);
                                }
                                let new_offset = offset + data.len() as u64;
                                // Back to the pool the socket reader draws from,
                                // or every chunk costs a fresh 4 MB allocation.
                                crate::network::return_buffer(data);
                                Ok::<_, anyhow::Error>((file, hasher, new_offset))
                            })
                            .await
                            {
                                Ok(res) => res,
                                Err(join_err) => {
                                    Err(anyhow::anyhow!("disk write task failed: {join_err}"))
                                }
                            };

                            match res {
                                Ok((file, hasher, new_offset)) => {
                                    let mut mgr = dw_shared.file_transfers.lock().await;
                                    if let Some(t) = mgr.get_inbound_mut(&transfer_id) {
                                        if t.status
                                            != crate::file_transfer::TransferStatus::Transferring
                                        {
                                            tracing::debug!(
                                                "discarding disk write for non-active transfer {:?} (status: {:?})",
                                                transfer_id,
                                                t.status
                                            );
                                            continue;
                                        }
                                        t.restore_io_context(file, hasher, new_offset);
                                        let prog = t.commit_chunk(chunk_index, data_len);
                                        let should_ack = t.should_ack();
                                        let file_name = t.meta.file_name.clone();
                                        drop(mgr);

                                        let now = std::time::Instant::now();
                                        let should_emit =
                                            match last_disk_prog_emit.get(&transfer_id) {
                                                None => true,
                                                Some(&last) => {
                                                    now.duration_since(last).as_millis() >= 100
                                                        || prog.percent == 100
                                                }
                                            };
                                        if should_emit {
                                            last_disk_prog_emit.insert(transfer_id, now);
                                            let _ = dw_event_tx.try_send(
                                                EngineEvent::FileTransferProgress {
                                                    transfer_id,
                                                    from_device: dw_peer_id,
                                                    file_name,
                                                    percent: prog.percent,
                                                    bytes_received: prog.bytes_received,
                                                    total_bytes: prog.total_bytes,
                                                    speed_bps: prog.speed_bps,
                                                    eta_secs: prog.eta_secs,
                                                    outbound: false,
                                                },
                                            );
                                        }

                                        if should_ack {
                                            let _ = dw_outbox_tx
                                                .send(AppMessage::FileChunkAck {
                                                    transfer_id,
                                                    last_confirmed_chunk: chunk_index,
                                                })
                                                .await;
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::error!("Disk I/O error: {}", e);
                                    fail_inbound_transfer(
                                        &dw_shared,
                                        &dw_outbox_tx,
                                        dw_peer_id,
                                        transfer_id,
                                        format!("disk i/o error: {e}"),
                                    )
                                    .await;
                                }
                            }
                        } else {
                            // The chunk was accepted but there is no open file
                            // to write it to. Dropping it left a gap, the sender
                            // went on to send the whole file, and it failed only
                            // at the end on "missing chunks".
                            tracing::error!(
                                "Missing io_ctx for chunk {} of transfer {:?}",
                                chunk_index,
                                transfer_id
                            );
                            fail_inbound_transfer(
                                &dw_shared,
                                &dw_outbox_tx,
                                dw_peer_id,
                                transfer_id,
                                "the file being received was no longer open".to_string(),
                            )
                            .await;
                        }
                    }
                    DiskTaskMsg::Complete {
                        transfer_id,
                        sha256_checksum,
                    } => {
                        let file_handle = {
                            let mut mgr = dw_shared.file_transfers.lock().await;
                            mgr.get_inbound_mut(&transfer_id).and_then(|t| {
                                let size = t.meta.size_bytes;
                                t.file_handle.take().map(|file| (file, size))
                            })
                        };

                        // A failed final flush (disk full) must fail the transfer,
                        // not rename a short file and ack success.
                        let mut flush_err: Option<String> = None;
                        if let Some((mut file, size)) = file_handle {
                            let res = tokio::task::spawn_blocking(move || {
                                crate::file_transfer::finish_writing(&mut file, size)
                            })
                            .await;
                            flush_err = match res {
                                Ok(Ok(())) => None,
                                Ok(Err(e)) => Some(format!("flushing file failed: {e}")),
                                Err(e) => Some(format!("flush task failed: {e}")),
                            };
                        }

                        let result = {
                            let mut mgr = dw_shared.file_transfers.lock().await;
                            if let Some(transfer) = mgr.get_inbound_mut(&transfer_id) {
                                let file_name = transfer.meta.file_name.clone();
                                let file_bytes = transfer.meta.size_bytes;
                                if let Some(e) = flush_err {
                                    Err((e, Some(file_name)))
                                } else {
                                    match transfer.finalize(sha256_checksum.clone()) {
                                        Ok(dest) => Ok((dest, file_name, file_bytes)),
                                        Err(e) => Err((e.to_string(), Some(file_name))),
                                    }
                                }
                            } else {
                                Err(("transfer not found".to_string(), None))
                            }
                        };
                        match result {
                            Ok((dest, file_name, file_bytes)) => {
                                dw_shared
                                    .file_transfers
                                    .lock()
                                    .await
                                    .remove_inbound(&transfer_id);
                                let hex_tid = hex::encode(transfer_id);
                                let dest_path_str = dest.to_string_lossy().to_string();
                                dw_shared
                                    .activity
                                    .lock()
                                    .await
                                    .record_file_transfer_complete(
                                        dw_peer_id,
                                        dw_peer_name.clone(),
                                        file_name.clone(),
                                        file_bytes,
                                        hex_tid,
                                        Some(dest_path_str),
                                    );
                                let _ = dw_outbox_tx
                                    .send(AppMessage::FileTransferCompleteAck {
                                        transfer_id,
                                        success: true,
                                        error: None,
                                    })
                                    .await;
                                let _ = dw_event_tx
                                    .send(EngineEvent::FileTransferComplete {
                                        transfer_id,
                                        from_device: dw_peer_id,
                                        from_name: dw_peer_name.clone(),
                                        file_name,
                                        dest_path: dest,
                                    })
                                    .await;
                            }
                            Err((e, failed_name)) => {
                                // Drop it and its partial file. Marking it failed
                                // and keeping it left it in the active list, and
                                // the desktop apps showed it in progress for good.
                                dw_shared
                                    .file_transfers
                                    .lock()
                                    .await
                                    .cancel_inbound(&transfer_id, &e);
                                let hex_tid = hex::encode(transfer_id);
                                dw_shared.activity.lock().await.record_file_transfer_failed(
                                    dw_peer_id,
                                    dw_peer_name.clone(),
                                    failed_name,
                                    hex_tid,
                                    e.clone(),
                                );
                                let _ = dw_outbox_tx
                                    .send(AppMessage::FileTransferCompleteAck {
                                        transfer_id,
                                        success: false,
                                        error: Some(e.clone()),
                                    })
                                    .await;
                                let _ = dw_event_tx
                                    .send(EngineEvent::FileTransferFailed {
                                        in_folder: false,
                                        transfer_id,
                                        from_device: dw_peer_id,
                                        reason: e,
                                    })
                                    .await;
                            }
                        }
                        pump_transfer_queue(&dw_shared).await;
                    }
                }
            }
        });

        let ctx = InboundCtx {
            shared: rx_shared,
            peer_id: rx_peer_id,
            peer_name: rx_peer_name,
            peer_fingerprint: rx_peer_fingerprint,
            outbox_tx: session_outbox_tx,
            endpoint,
            session_id,
            session_pin: rx_session_pin,
            ping_sent_at: rx_ping_sent_at,
            peer_sleeping: rx_peer_sleeping,
            disk_tx,
            last_seen: rx_last_seen,
        };
        let mut rx_task = tokio::spawn(async move {
            let mut assembly = ChunkAssembly::default();
            loop {
                let msg = match sess_rx.recv().await {
                    Ok(msg) => msg,
                    // One a newer Link All added: skip it, keep the link.
                    Err(err) if err.is::<network::UnknownMessage>() => continue,
                    Err(err) => break err.to_string(),
                };
                // A chunk that came in parts is handled once it is whole.
                let msg = match msg {
                    part @ AppMessage::FileChunkPart { .. } => match assembly.add(part) {
                        Some(chunk) => chunk,
                        None => continue,
                    },
                    other => other,
                };
                if let Flow::Disconnect(reason) = dispatch_inbound(&ctx, msg).await {
                    break reason;
                }
            }
        });

        let peer_takes_parts = shared
            .peer_manager
            .get(peer_id)
            .is_some_and(|p| p.chunk_parts);
        // What the peer said it runs, to keep back messages it can't read.
        let peer_app_version = shared.peer_manager.get(peer_id).and_then(|p| p.app_version);

        let mut last_tick_millis = crate::network::now_millis();
        // When this session last pinged. Kept apart from `ping_sent_at`,
        // which the Pong clears: reading that one made a sleeping link ping
        // on every 5 s tick, keeping the phone's radio awake all night.
        let mut last_ping_at: Option<std::time::Instant> = None;

        let disconnect_reason = loop {
            // Writes happen inside the select below; one that can't finish (a
            // link gone without a reset, the send buffer full) would stall the
            // whole loop, heartbeat checks included. So a write gets as long as
            // a missed heartbeat would, longer while the peer sleeps.
            let write_limit = if peer_sleeping.load(std::sync::atomic::Ordering::Relaxed) {
                std::time::Duration::from_secs(120)
            } else {
                shared.config.heartbeat_timeout
            };
            let now_millis = crate::network::now_millis();
            let last_seen_millis = last_seen.load(std::sync::atomic::Ordering::Relaxed);

            tokio::select! {
                biased;
                shutdown = &mut shutdown_rx => {
                    match shutdown {
                        Ok(cmd) => {
                            if cmd.explicit_disconnect {
                                let _ = write_within(write_limit, &bytes_written, sess_tx.send(&mut AppMessage::CallAction {
                                    action: "system:explicit_disconnect".to_string(),
                                    origin_device: shared.config.device_id,
                                })).await;
                            }
                            if cmd.send_bye {
                                let _ = write_within(write_limit, &bytes_written, sess_tx.send(&mut AppMessage::Bye)).await;
                            }
                            break cmd.reason;
                        }
                        Err(_) => {
                            break "session shutdown channel dropped".to_string();
                        }
                    }
                }
                _ = heartbeat.tick() => {
                    let tick_delta = now_millis.saturating_sub(last_tick_millis);
                    last_tick_millis = now_millis;

                    // If this tokio interval tick took significantly longer than expected (e.g. > 20s),
                    // the OS almost certainly suspended our CPU (Doze mode or sleep).
                    // We implicitly grant ourselves a fresh 15-second grace period.
                    if tick_delta > (shared.config.heartbeat_interval.as_millis() as u64) + 5000 {
                        shared.local_last_wake.store(now_millis, std::sync::atomic::Ordering::Relaxed);
                    }

                    // Either side being asleep relaxes the heartbeat: the
                    // sleeping side pings rarely, and the awake side was told
                    // (DeviceSleepState) to do the same, so neither may time
                    // the other out on silence. Dead links still surface as
                    // TCP errors via keepalive.
                    let is_sleeping = peer_sleeping.load(std::sync::atomic::Ordering::Relaxed)
                        || shared.local_sleeping.load(std::sync::atomic::Ordering::Relaxed);
                    let timeout = if is_sleeping {
                        // 24 hours timeout if peer is sleeping
                        24 * 60 * 60 * 1000
                    } else {
                        shared.config.heartbeat_timeout.as_millis() as u64
                    };

                    let time_since_seen = now_millis.saturating_sub(last_seen_millis);
                    let time_since_wake = now_millis.saturating_sub(shared.local_last_wake.load(std::sync::atomic::Ordering::Relaxed));

                    // Only timeout if we haven't seen a heartbeat in `timeout` ms AND
                    // we've been awake for at least `timeout` ms.
                    // This prevents us from disconnecting immediately when our own CPU wakes from deep sleep.
                    if time_since_seen > timeout && time_since_wake > timeout {
                        break format!("heartbeat timeout (sleeping: {is_sleeping}, time_since_seen: {time_since_seen}, time_since_wake: {time_since_wake})");
                    }

                    // A ping nobody answered means the link is gone, asleep
                    // or not: sleep only spares the peer from pinging often,
                    // it still answers. Without this a phone that left Wi-Fi
                    // with its screen off stayed "connected" for hours.
                    let reply_timeout = shared.config.heartbeat_timeout.as_millis() as u64;
                    let unanswered_ms = ping_sent_at
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .map(|sent| sent.elapsed().as_millis() as u64);
                    // Bytes still arriving mean the link is alive: the reply
                    // can sit behind a file chunk the peer is still sending.
                    if let Some(waited) = unanswered_ms {
                        if waited > reply_timeout
                            && time_since_seen > reply_timeout
                            && time_since_wake > reply_timeout
                        {
                            break format!("no reply to ping in {waited} ms (sleeping: {is_sleeping})");
                        }
                    }

                    let pruned = shared.file_transfers.lock().await.prune_stale_transfers();
                    report_pruned_transfers(&shared, pruned);

                    // Only send a ping if awake, OR if asleep and we haven't seen them for 5 minutes
                    // Asleep, a ping a minute: rare enough for the radio to
                    // idle, often enough that a dead link (an unanswered
                    // ping, above) shows up within about a minute.
                    let should_ping = !is_sleeping
                        || last_ping_at.is_none_or(|at| at.elapsed() >= SLEEP_PING_INTERVAL);

                    if should_ping {
                        let mut ping = probe::make_ping();
                        last_ping_at = Some(std::time::Instant::now());
                        *ping_sent_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
                        if let Err(err) = write_within(write_limit, &bytes_written, sess_tx.send(&mut ping)).await {
                            break format!("heartbeat send failed: {err}");
                        }
                    }
                }
                Some(mut msg) = outbox_rx.recv() => {
                    if !peer_can_read(peer_app_version.as_deref(), &msg) {
                        tracing::debug!(peer_id = %peer_id, "not sending a message this peer's version can't read");
                        continue;
                    }
                    if let Err(err) = write_within(write_limit, &bytes_written, sess_tx.send(&mut msg)).await {
                        break format!("send failed: {err}");
                    }
                    // Clipboard sent to a sleeping peer: ask for a reply too,
                    // so a dead link shows up now, not at the next rare ping.
                    let peer_asleep = peer_sleeping.load(std::sync::atomic::Ordering::Relaxed);
                    if peer_asleep && matches!(msg, AppMessage::ClipboardPush { .. }) {
                        let start_ping = {
                            let mut slot = ping_sent_at.lock().unwrap_or_else(|e| e.into_inner());
                            slot.is_none() && slot.replace(std::time::Instant::now()).is_none()
                        };
                        if start_ping {
                            let mut ping = probe::make_ping();
                            if let Err(err) = write_within(write_limit, &bytes_written, sess_tx.send(&mut ping)).await {
                                break format!("heartbeat send failed: {err}");
                            }
                        }
                    }
                }
                Some(msg) = file_outbox_rx.recv() => {
                    if let Err(err) = send_file_message(&mut sess_tx, &mut outbox_rx, msg, peer_takes_parts, peer_app_version.as_deref(), write_limit, &bytes_written).await {
                        break format!("send failed: {err}");
                    }
                    // Write a few queued chunks per flush, then go back to the
                    // select so pings, acks and clipboard never wait behind
                    // a long run of file data.
                    let mut batch_err = None;
                    for _ in 0..3 {
                        match file_outbox_rx.try_recv() {
                            Ok(next_msg) => {
                                if let Err(err) = send_file_message(&mut sess_tx, &mut outbox_rx, next_msg, peer_takes_parts, peer_app_version.as_deref(), write_limit, &bytes_written).await {
                                    batch_err = Some(err);
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if let Some(err) = batch_err {
                        break format!("send failed: {err}");
                    }
                    if let Err(err) = write_within(write_limit, &bytes_written, sess_tx.flush()).await {
                        break format!("flush failed: {err}");
                    }
                }
                rx_res = &mut rx_task => {
                    match rx_res {
                        Ok(reason) => break reason,
                        Err(_) => break "rx task panicked".to_string(),
                    }
                }
            }
        };

        rx_task.abort();
        disk_writer_task.abort();
        let reason = Some(disconnect_reason);
        match shared
            .peer_manager
            .mark_disconnected_if_current(peer_id, session_id, reason.clone())
        {
            Ok(Some(connected_at)) => {
                // A hand-off can't outlive its session, even if the peer is
                // back before the watch notices it was gone. Done before any
                // other await, so it can't end one a newer session started.
                super::edge_ops::end_with_peer(
                    &shared,
                    peer_id,
                    "The other computer disconnected.",
                )
                .await;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let duration = now.saturating_sub(connected_at);
                if duration < 15 {
                    let _ = shared.event_tx.send(EngineEvent::Warning(
                        format!("Device '{}' disconnected rapidly ({}s). If this is an Android device, please ensure 'Ignore Battery Optimizations' (Background Execution) is enabled in its settings.", peer_name, duration)
                    )).await;
                }

                tracing::warn!(
                    "peer disconnected: peer_id={}, reason={:?}",
                    peer_id,
                    reason
                );
                let _ = shared
                    .event_tx
                    .send(EngineEvent::PeerDisconnected {
                        device_id: peer_id,
                        device_name: Some(peer_name.clone()),
                        reason: reason.clone(),
                    })
                    .await;

                shared.dedup.lock().await.remove_peer(peer_id);
                // A call this peer was relaying ends with it: its "idle" can
                // no longer arrive.
                super::telemetry::clear_call_from(&shared, peer_id).await;
                // Clear any held keys, modifiers or buttons from remote control.
                let _ = tokio::task::spawn_blocking(crate::remote_input::release_all).await;

                {
                    // A reconnect can register a new session and resume the
                    // transfers in the awaits since mark_disconnected_if_current;
                    // pausing then would strand the resumed transfer. Checking
                    // under the transfers lock orders this against the resume,
                    // which takes the same lock.
                    let mut transfers = shared.file_transfers.lock().await;
                    if shared.peer_manager.sender(peer_id).is_none() {
                        transfers.pause_all_for_device(peer_id);
                    }
                }
                pump_transfer_queue(&shared).await;

                // Drain pending remote file waiters and notify oneshot receivers with error fast-path
                drain_remote_waiters(&shared, peer_id).await;

                // FIX: Phantom Pairing Prompts. The code shown in a prompt
                // belongs to this session, so the prompt closes with it; the
                // requester resends (with the new session's code) once it is
                // back. Our own outgoing request survives and is resent then.
                // Skipped if a new session already registered in the awaits
                // above: its code and any request it carried are current.
                if shared.peer_manager.sender(peer_id).is_none() {
                    let was_asked = shared
                        .peer_manager
                        .get(peer_id)
                        .is_some_and(|p| p.pairing_requested);
                    let _ = shared.peer_manager.set_pairing_requested(peer_id, false);
                    let _ = shared.peer_manager.set_pairing_pin(peer_id, None);
                    if was_asked {
                        notify_pairing_changed(&shared, peer_id).await;
                    }
                }

                // Record in activity feed.
                let feed = shared.activity.clone();
                let name = peer_name.clone();
                let disc_reason = reason.clone();
                tokio::spawn(async move {
                    feed.lock()
                        .await
                        .record_peer_disconnected(peer_id, name, disc_reason);
                });

                if shared
                    .peer_manager
                    .get(peer_id)
                    .map(|peer| peer.should_auto_reconnect())
                    .unwrap_or(false)
                {
                    // ── AirDrop-style immediate reconnect ────────────────────
                    // Instead of waiting for the 3s auto-reconnector tick,
                    // spawn an immediate reconnect attempt after a short
                    // anti-loop delay. This cuts reconnect latency from ~3s
                    // to ~500ms for trusted peers.
                    let shared_reconnect = shared.clone();
                    let peer_endpoints = shared
                        .peer_manager
                        .get(peer_id)
                        .map(|p| p.socket_addrs())
                        .unwrap_or_default();
                    let peer_discovery = shared
                        .peer_manager
                        .get(peer_id)
                        .map(|p| p.discovery)
                        .unwrap_or(DiscoverySource::Unknown);
                    if !peer_endpoints.is_empty() {
                        tokio::spawn(async move {
                            // Small delay to prevent 0-delay infinite loops
                            // if the remote immediately resets.
                            tokio::time::sleep(Duration::from_millis(500)).await;
                            // Only attempt if still disconnected (auto-reconnector
                            // may have already picked it up).
                            let still_offline = shared_reconnect
                                .peer_manager
                                .get(peer_id)
                                .map(|p| {
                                    p.status
                                        == crate::peer_manager::PeerConnectionState::Disconnected
                                        || p.status
                                            == crate::peer_manager::PeerConnectionState::Failed
                                })
                                .unwrap_or(false);
                            if still_offline {
                                tracing::debug!(
                                    peer_id = %peer_id,
                                    "immediate reconnect: attempting fast recovery"
                                );
                                let _ = connect_once(
                                    shared_reconnect,
                                    peer_endpoints,
                                    Some(peer_id),
                                    peer_discovery,
                                    false,
                                )
                                .await;
                            }
                        });
                    }
                }
            }
            Ok(None) => {
                drain_remote_waiters(&shared, peer_id).await;
            }
            Err(err) => {
                warn!(peer_id = %peer_id, error = %err, "failed to mark peer disconnected");
                drain_remote_waiters(&shared, peer_id).await;
            }
        }
    });

    // MED-02: observe the session task handle so panics surface as log errors
    // instead of being silently discarded by the Tokio runtime.
    tokio::spawn(async move {
        if let Err(panic) = session_handle.await {
            error!(
                peer_id = %peer_id,
                peer_name = %panic_peer_name,
                error = ?panic,
                "peer session task panicked — peer will appear disconnected"
            );
        }
    });

    Ok(())
}

/// Tells the user and the other device about transfers that were given up
/// on. Nothing here waits: this runs inside a session's heartbeat.
fn report_pruned_transfers(
    shared: &EngineShared,
    pruned: Vec<crate::file_transfer::PrunedTransfer>,
) {
    if pruned.is_empty() {
        return;
    }
    let reason = "Transfer timed out: nothing arrived for 5 minutes".to_string();
    let mut freed_inbound = false;
    for t in pruned {
        freed_inbound |= !t.outbound;
        if let Some(tx) = t.peer.and_then(|peer| shared.peer_manager.sender(peer)) {
            let _ = tx.try_send(AppMessage::FileTransferCancel {
                transfer_id: t.transfer_id,
                reason: reason.clone(),
            });
        }
        let _ = shared.event_tx.try_send(EngineEvent::FileTransferFailed {
            in_folder: false,
            transfer_id: t.transfer_id,
            from_device: t.peer.unwrap_or_default(),
            reason: reason.clone(),
        });
    }
    // A dropped inbound transfer leaves room for a queued one.
    if freed_inbound {
        let shared = shared.clone();
        tokio::spawn(async move { pump_transfer_queue(&shared).await });
    }
}

/// How long a clipboard stays worth sending to a device that missed it.
const CLIPBOARD_CATCH_UP_WINDOW_MS: u64 = 30 * 60 * 1000;

fn clipboard_to_catch_up(
    shared: &EngineShared,
    peer_id: Uuid,
    peer_clipboard_at: Option<u64>,
) -> Option<LatestClipboard> {
    let latest = shared
        .latest_clipboard
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()?;
    let fresh =
        LatestClipboard::now_ms().saturating_sub(latest.at_ms) < CLIPBOARD_CATCH_UP_WINDOW_MS;
    let missed = shared
        .clipboard_seen_by
        .get(&peer_id)
        .is_none_or(|seen| *seen < latest.at_ms);
    let newer_than_theirs = peer_clipboard_at.is_none_or(|theirs| theirs < latest.at_ms);
    let came_from_them = latest.origin_device == peer_id;
    let wants_it = shared
        .peer_manager
        .get(peer_id)
        .is_some_and(|peer| peer.is_sync_eligible() && peer.remote_sync_enabled);
    (fresh && missed && newer_than_theirs && !came_from_them && wants_it).then_some(latest)
}

/// How much of a file chunk goes out at a time to a peer that reads parts:
/// the longest a waiting message is held up by file data, in bytes.
const FILE_PART_SIZE: usize = 128 * 1024;

/// Writes one message from the file queue. A file chunk for a peer that
/// reads parts goes out in pieces of `FILE_PART_SIZE`, and whatever is
/// waiting in `outbox_rx` (clipboard, keyboard and mouse, acks) is sent
/// between them instead of after the whole chunk.
async fn send_file_message(
    sess_tx: &mut network::PeerSessionTx,
    outbox_rx: &mut mpsc::Receiver<AppMessage>,
    mut msg: AppMessage,
    peer_takes_parts: bool,
    peer_app_version: Option<&str>,
    write_limit: std::time::Duration,
    bytes_written: &std::sync::atomic::AtomicU64,
) -> Result<(), String> {
    let (transfer_id, chunk_index, total_chunks, compressed, data) = match msg {
        AppMessage::FileChunk {
            transfer_id,
            chunk_index,
            total_chunks,
            compressed,
            data,
        } if peer_takes_parts && data.len() > FILE_PART_SIZE => {
            (transfer_id, chunk_index, total_chunks, compressed, data)
        }
        _ => {
            return write_within(write_limit, bytes_written, sess_tx.send_no_flush(&mut msg)).await
        }
    };
    let parts = data.len().div_ceil(FILE_PART_SIZE);
    for (part, piece) in data.chunks(FILE_PART_SIZE).enumerate() {
        sess_tx
            .wait_until_little_unsent(
                write_limit,
                MIN_WRITE_BYTES_PER_SEC * write_limit.as_secs().max(1),
            )
            .await?;
        let mut buf = network::get_buffer(piece.len());
        buf.copy_from_slice(piece);
        let mut part_msg = AppMessage::FileChunkPart {
            transfer_id,
            chunk_index,
            total_chunks,
            compressed,
            part: part as u16,
            last: part + 1 == parts,
            data: buf,
        };
        write_within(
            write_limit,
            bytes_written,
            sess_tx.send_no_flush(&mut part_msg),
        )
        .await?;
        while let Ok(mut waiting) = outbox_rx.try_recv() {
            if peer_can_read(peer_app_version, &waiting) {
                write_within(write_limit, bytes_written, sess_tx.send(&mut waiting)).await?;
            }
        }
    }
    network::return_buffer(data);
    Ok(())
}

/// A file chunk arriving in parts (`AppMessage::FileChunkPart`), until its
/// last part makes it whole. One per session: the sender finishes a chunk's
/// parts before starting the next chunk.
#[derive(Default)]
struct ChunkAssembly {
    /// The chunk being put together: its transfer, its index, the part
    /// expected next, and the bytes so far.
    current: Option<([u8; 16], u32, u16, Vec<u8>)>,
}

impl ChunkAssembly {
    /// Takes one part. Returns the whole chunk, as the `FileChunk` it stands
    /// for, when `part` was its last. A part out of turn drops what was
    /// gathered: the transfer then sees the gap and fails cleanly.
    fn add(&mut self, part: AppMessage) -> Option<AppMessage> {
        let AppMessage::FileChunkPart {
            transfer_id,
            chunk_index,
            total_chunks,
            compressed,
            part,
            last,
            data,
        } = part
        else {
            return None;
        };
        let limit = crate::file_transfer::FILE_CHUNK_SIZE + 1024;
        let mut whole = match self.current.take() {
            Some((tid, index, expected, whole))
                if tid == transfer_id && index == chunk_index && expected == part =>
            {
                whole
            }
            stale => {
                if let Some((.., buf)) = stale {
                    network::return_buffer(buf);
                }
                if part != 0 {
                    tracing::warn!(chunk_index, part, "file chunk part out of turn; dropped");
                    network::return_buffer(data);
                    return None;
                }
                let mut buf = network::get_buffer(crate::file_transfer::FILE_CHUNK_SIZE);
                buf.clear();
                buf
            }
        };
        if whole.len() + data.len() > limit {
            tracing::warn!(chunk_index, "file chunk parts exceed a chunk; dropped");
            network::return_buffer(whole);
            network::return_buffer(data);
            return None;
        }
        whole.extend_from_slice(&data);
        network::return_buffer(data);
        if !last {
            self.current = Some((transfer_id, chunk_index, part.wrapping_add(1), whole));
            return None;
        }
        Some(AppMessage::FileChunk {
            transfer_id,
            chunk_index,
            total_chunks,
            data: whole,
            compressed,
        })
    }
}

#[cfg(test)]
mod chunk_part_tests {
    use super::*;
    use crate::crypto::EphemeralKeypair;
    use std::sync::atomic::AtomicU64;

    /// A sender and a receiver joined by a real socket, as a session's are.
    async fn linked() -> (network::PeerSessionTx, network::PeerSessionRx) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dialled = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        let (a, b) = (EphemeralKeypair::generate(), EphemeralKeypair::generate());
        let (a_key, _, _) = a.derive_session_key(b.public_bytes, true).unwrap();
        let (b_key, _, _) = b.derive_session_key(a.public_bytes, false).unwrap();
        let session = |stream, session| PeerSession {
            stream,
            session,
            peer_device_id: Uuid::nil(),
            peer_device_name: String::new(),
        };
        let (tx, _) = session(dialled, a_key).split(Default::default(), Default::default());
        let (_, rx) = session(accepted, b_key).split(Default::default(), Default::default());
        (tx, rx)
    }

    fn chunk(data: Vec<u8>) -> AppMessage {
        AppMessage::FileChunk {
            transfer_id: [7; 16],
            chunk_index: 3,
            total_chunks: 9,
            data,
            compressed: false,
        }
    }

    /// Sends one chunk, with a clipboard acknowledgement waiting, and
    /// returns what the receiver reads: the messages in order.
    async fn sent_as(parts: bool, data: Vec<u8>) -> Vec<AppMessage> {
        let (mut tx, mut rx) = linked().await;
        let (outbox_tx, mut outbox_rx) = mpsc::channel(8);
        outbox_tx.send(AppMessage::Bye).await.unwrap();
        let written = AtomicU64::new(0);
        send_file_message(
            &mut tx,
            &mut outbox_rx,
            chunk(data),
            parts,
            Some("2.1.0"),
            Duration::from_secs(5),
            &written,
        )
        .await
        .unwrap();
        tx.send(&mut AppMessage::EdgeEnd).await.unwrap();
        let mut got = Vec::new();
        loop {
            let msg = rx.recv().await.unwrap();
            let done = matches!(msg, AppMessage::EdgeEnd);
            got.push(msg);
            if done {
                return got;
            }
        }
    }

    fn payload() -> Vec<u8> {
        (0..3 * FILE_PART_SIZE + 99)
            .map(|i| (i % 251) as u8)
            .collect()
    }

    #[tokio::test]
    async fn a_peer_that_does_not_read_parts_gets_the_chunk_whole() {
        let got = sent_as(false, payload()).await;
        // The chunk, then the end marker; the waiting message was left alone.
        assert_eq!(got.len(), 2);
        assert!(matches!(&got[0], AppMessage::FileChunk { data, .. } if *data == payload()));
    }

    #[tokio::test]
    async fn a_chunk_in_parts_lets_a_waiting_message_through_and_arrives_whole() {
        let got = sent_as(true, payload()).await;
        // First part, the waiting message, three more parts, the end marker.
        assert_eq!(got.len(), 6);
        assert!(
            matches!(got[1], AppMessage::Bye),
            "the waiting message was not sent after the first part"
        );

        let mut assembly = ChunkAssembly::default();
        let mut whole = None;
        for msg in got {
            if matches!(msg, AppMessage::FileChunkPart { .. }) {
                assert!(whole.is_none(), "a part after the last one");
                whole = assembly.add(msg);
            }
        }
        let Some(AppMessage::FileChunk {
            transfer_id,
            chunk_index,
            total_chunks,
            data,
            compressed,
        }) = whole
        else {
            panic!("the parts did not make a chunk");
        };
        assert_eq!(
            (transfer_id, chunk_index, total_chunks, compressed),
            ([7; 16], 3, 9, false)
        );
        assert!(data == payload());
    }

    #[test]
    fn a_part_out_of_turn_is_dropped_and_the_next_chunk_still_assembles() {
        let part = |chunk_index, part, last, data: &[u8]| AppMessage::FileChunkPart {
            transfer_id: [1; 16],
            chunk_index,
            total_chunks: 4,
            compressed: false,
            part,
            last,
            data: data.to_vec(),
        };
        let mut assembly = ChunkAssembly::default();
        assert!(assembly.add(part(0, 0, false, b"ab")).is_none());
        // Part 1 is missing.
        assert!(assembly.add(part(0, 2, true, b"ef")).is_none());
        assert!(assembly.add(part(1, 0, false, b"gh")).is_none());
        let whole = assembly.add(part(1, 1, true, b"ij")).expect("chunk 1");
        assert!(
            matches!(whole, AppMessage::FileChunk { chunk_index: 1, data, .. } if data == b"ghij")
        );
    }
}

/// Whether a peer running `app_version` knows `msg`; see
/// `AppMessage::min_app_version`.
fn peer_can_read(app_version: Option<&str>, msg: &AppMessage) -> bool {
    msg.min_app_version()
        .is_none_or(|min| crate::device_choice::at_least(app_version, min))
}

#[cfg(test)]
mod peer_can_read_tests {
    use super::*;

    #[test]
    fn newer_messages_are_kept_from_older_peers() {
        let note = AppMessage::ScratchpadNote {
            id: Uuid::nil(),
            text: String::new(),
            pinned: false,
            updated_at_ms: 0,
            deleted: false,
        };
        for old in [None, Some(""), Some("2.0.2"), Some("1.3.4")] {
            assert!(!peer_can_read(old, &note), "{old:?}");
            assert!(!peer_can_read(old, &AppMessage::EdgeEnd), "{old:?}");
            // What every build knows still goes out.
            assert!(peer_can_read(old, &AppMessage::Bye), "{old:?}");
        }
        assert!(peer_can_read(Some("2.1.0"), &note));
        assert!(peer_can_read(Some("2.2.0"), &AppMessage::EdgeEnd));
    }
}

/// How often a session pings while either side is asleep.
const SLEEP_PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs a session write, failing it once it has waited `limit`.
/// The least a write must move to count as alive, per second of `limit`. A
/// peer that stopped reading still takes a byte now and then (TCP's
/// zero-window probes); that trickle must not keep a dead link open.
const MIN_WRITE_BYTES_PER_SEC: u64 = 4 * 1024;

/// Runs a write until it finishes, or fails it once the socket has taken
/// less than `MIN_WRITE_BYTES_PER_SEC` over the last `limit`. A 4 MB chunk
/// over a slow link takes longer than `limit` to go out while still moving,
/// which is not a stall. The window slides, checked each second, so a write
/// that stops moving fails about `limit` later however much it moved before.
async fn write_within<E: std::fmt::Display>(
    limit: std::time::Duration,
    written: &std::sync::atomic::AtomicU64,
    write: impl std::future::Future<Output = Result<(), E>>,
) -> Result<(), String> {
    const STEP: std::time::Duration = std::time::Duration::from_secs(1);
    let steps = limit.as_secs().max(1) as usize;
    let min_bytes = MIN_WRITE_BYTES_PER_SEC * steps as u64;
    // The byte count at each of the last `steps` checks, oldest first.
    let mut samples = std::collections::VecDeque::with_capacity(steps + 1);
    samples.push_back(written.load(std::sync::atomic::Ordering::Relaxed));
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + STEP, STEP);
    tokio::pin!(write);
    loop {
        tokio::select! {
            res = &mut write => return res.map_err(|e| e.to_string()),
            _ = tick.tick() => {
                samples.push_back(written.load(std::sync::atomic::Ordering::Relaxed));
                if samples.len() <= steps {
                    continue;
                }
                let oldest = samples.pop_front().unwrap_or_default();
                let newest = *samples.back().unwrap_or(&oldest);
                if newest.saturating_sub(oldest) < min_bytes {
                    return Err(format!("write stalled for {} s", limit.as_secs()));
                }
            }
        }
    }
}

#[cfg(test)]
mod write_within_tests {
    use super::write_within;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    /// Adds `step` bytes to `counter` every `every`, until `total` bytes, then
    /// finishes (`total` None: never finishes).
    async fn writer(
        counter: Arc<AtomicU64>,
        step: u64,
        every: Duration,
        total: Option<u64>,
    ) -> Result<(), String> {
        loop {
            tokio::time::sleep(every).await;
            let now = counter.fetch_add(step, Ordering::Relaxed) + step;
            if total.is_some_and(|t| now >= t) {
                return Ok(());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_trickle_of_probe_bytes_is_a_stall() {
        let counter = Arc::new(AtomicU64::new(0));
        let write = writer(counter.clone(), 1, Duration::from_secs(1), None);
        let res = write_within(Duration::from_secs(12), &counter, write).await;
        assert!(res.unwrap_err().contains("stalled"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_steady_write_longer_than_the_limit_finishes() {
        // 4 MB at 200 KB/s: 20 s, past a 12 s limit.
        let counter = Arc::new(AtomicU64::new(0));
        let write = writer(
            counter.clone(),
            20 * 1024,
            Duration::from_millis(100),
            Some(4 * 1024 * 1024),
        );
        write_within(Duration::from_secs(12), &counter, write)
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_takes_nothing_fails_after_the_limit() {
        let counter = Arc::new(AtomicU64::new(0));
        let started = tokio::time::Instant::now();
        let res = write_within(
            Duration::from_secs(12),
            &counter,
            std::future::pending::<Result<(), String>>(),
        )
        .await;
        assert!(res.is_err());
        assert_eq!(started.elapsed(), Duration::from_secs(12));
    }

    #[tokio::test(start_paused = true)]
    async fn a_write_that_stops_after_moving_fails_one_limit_later() {
        // 4 MB in the first 5 s, then nothing (the peer stopped reading).
        let counter = Arc::new(AtomicU64::new(0));
        let moving = writer(
            counter.clone(),
            80 * 1024,
            Duration::from_millis(100),
            Some(4 * 1024 * 1024),
        );
        let write = async {
            moving.await?;
            std::future::pending::<Result<(), String>>().await
        };
        let started = tokio::time::Instant::now();
        let res = write_within(Duration::from_secs(12), &counter, write).await;
        assert!(res.is_err());
        assert!(
            started.elapsed() <= Duration::from_secs(18),
            "noticed after {:?}",
            started.elapsed()
        );
    }
}
