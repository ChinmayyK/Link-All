//! Inbound file-transfer messages: announce, accept, chunks and acks,
//! completion, cancel, pause, and resume.

use super::*;

/// Decompress an lz4 chunk (4-byte LE size prefix + block). The prefix is
/// peer-controlled, so cap it before allocating.
fn decompress_chunk(payload: &[u8]) -> Result<Vec<u8>, String> {
    let max = crate::file_transfer::FILE_CHUNK_SIZE + 1024;
    let prefix: [u8; 4] = payload
        .get(..4)
        .and_then(|p| p.try_into().ok())
        .ok_or("chunk too short")?;
    let size = u32::from_le_bytes(prefix) as usize;
    if size > max {
        return Err(format!("declared chunk size {size} exceeds limit"));
    }
    let mut out = crate::network::get_buffer(size);
    match lz4_flex::block::decompress_into(&payload[4..], &mut out) {
        Ok(written) if written == size => Ok(out),
        Ok(written) => Err(format!("chunk unpacked to {written} bytes, not {size}")),
        Err(e) => Err(e.to_string()),
    }
}

/// A trusted peer announced a file: register it, then resume, accept, or
/// ask the user.
async fn announced(
    shared: &EngineShared,
    outbox_tx: &mpsc::Sender<AppMessage>,
    peer_id: Uuid,
    peer_name: &str,
    meta: crate::protocol::FileTransferMetadata,
) {
    let transfer_id = meta.transfer_id;
    let file_name = meta.file_name.clone();
    let file_bytes = meta.size_bytes;
    let mime_type = meta.mime_type.clone();
    let folder = crate::engine::folder_ops::incoming_folder(&meta);

    // Register inbound transfer.
    let reg_result = shared
        .file_transfers
        .lock()
        .await
        .register_inbound(meta, peer_id, peer_name.to_string())
        .map(|t| t.dest_path.is_some());
    // Already accepted once: this is the sender resuming
    // after a reconnect, so continue without asking again.
    let resuming = matches!(reg_result, Ok(true));
    if let Err(e) = reg_result {
        tracing::warn!(error = %e, "rejected file transfer announce");
        let _ = outbox_tx
            .send(AppMessage::FileTransferCancel {
                transfer_id,
                reason: e.to_string(),
            })
            .await;
        return;
    }

    // Check auto-accept policy: trusted/paired devices auto-accept without requiring manual approval.
    let is_trusted = shared
        .peer_manager
        .get(peer_id)
        .map(|p| p.trusted)
        .unwrap_or(false);
    let settings = shared.settings.lock().unwrap().clone();
    let mut auto_accept = (is_trusted && settings.auto_accept_file_transfers)
        && (settings.auto_accept_max_bytes == 0 || file_bytes <= settings.auto_accept_max_bytes);

    // One answer covers a whole folder: once any file of it is
    // accepted the rest are too, and once declined the rest are
    // declined without asking again.
    if let Some((batch_id, folder_name, total)) = &folder {
        let decision = {
            let mut folders = shared.folders.lock().unwrap();
            let decision = folders.decision(batch_id);
            if decision != Some(false) {
                folders.track(
                    transfer_id,
                    batch_id,
                    folder_name,
                    *total,
                    peer_id,
                    peer_name,
                    false,
                );
            }
            decision
        };
        match decision {
            Some(false) if !resuming => {
                shared
                    .file_transfers
                    .lock()
                    .await
                    .reject_inbound(&transfer_id);
                let _ = outbox_tx
                    .send(AppMessage::FileTransferAccept {
                        transfer_id,
                        accepted: false,
                        resume_from_chunk: 0,
                        reject_reason: Some("folder declined".into()),
                    })
                    .await;
                return;
            }
            Some(true) => auto_accept = true,
            _ => {}
        }
    }

    if resuming {
        let _ = shared
            .file_transfers
            .lock()
            .await
            .queue_inbound(&transfer_id);
        let bg_shared = shared.clone();
        tokio::spawn(async move {
            pump_transfer_queue(&bg_shared).await;
        });
    } else if auto_accept {
        let _ = shared
            .file_transfers
            .lock()
            .await
            .queue_inbound(&transfer_id);

        // Trigger the queue manager
        let bg_shared = shared.clone();
        tokio::spawn(async move {
            pump_transfer_queue(&bg_shared).await;
        });

        // Record in feed.
        shared.activity.lock().await.record_file_transfer_started(
            peer_id,
            peer_name.to_string(),
            file_name.clone(),
            file_bytes,
            hex::encode(transfer_id),
            false,
        );
    } else {
        // Prompt the user via event.
        let _ = shared
            .event_tx
            .send(EngineEvent::FileTransferIncoming {
                transfer_id,
                from_device: peer_id,
                from_name: peer_name.to_string(),
                file_name,
                file_bytes,
                mime_type,
            })
            .await;
    }
}

pub(super) async fn handle(ctx: &InboundCtx, msg: AppMessage) -> Flow {
    let shared = &ctx.shared;
    let peer_id = ctx.peer_id;
    let peer_name = &ctx.peer_name;
    match msg {
        AppMessage::FileTransferAnnounce { meta } => {
            ctx.touch_last_seen();
            if !shared
                .peer_manager
                .get(peer_id)
                .map(|p| p.trusted)
                .unwrap_or(false)
            {
                let _ = ctx
                    .outbox_tx
                    .send(AppMessage::FileTransferCancel {
                        transfer_id: meta.transfer_id,
                        reason: "Device not trusted (Accept pairing request first)".to_string(),
                    })
                    .await;
                let _ = shared
                    .event_tx
                    .send(EngineEvent::Warning(format!(
                        "ignoring file transfer from untrusted peer {}",
                        peer_name
                    )))
                    .await;
                return Flow::Continue;
            }
            // This id's saved partial file is being checked for an earlier
            // announce of it (the sender re-announced after a reconnect): that
            // one answers, and starting this one would begin the file over.
            if shared
                .file_transfers
                .lock()
                .await
                .is_resuming(&meta.transfer_id)
            {
                return Flow::Continue;
            }
            // The same file announced again under a new id by a sender that
            // restarted: the copy waiting here goes on under the new id.
            {
                let session = shared.peer_manager.live_session_id(peer_id);
                let adopted = shared
                    .file_transfers
                    .lock()
                    .await
                    .adopt_by_identity(&meta, peer_id, session);
                if let Some(old) = adopted {
                    tracing::info!("continuing a file its sender announced again");
                    shared
                        .activity
                        .lock()
                        .await
                        .retarget_transfer(&hex::encode(old), &hex::encode(meta.transfer_id));
                }
            }
            // Unfinished from before this app restarted: work out where it
            // stood (hashing what arrived, off this reader) and resume it.
            let earlier = shared
                .file_transfers
                .lock()
                .await
                .take_resumable(&meta, peer_id);
            if let Some(found) = earlier {
                let shared = shared.clone();
                let outbox_tx = ctx.outbox_tx.clone();
                let peer_name = peer_name.clone();
                tokio::spawn(async move {
                    let (partial, chunks) = (found.partial.clone(), found.chunks);
                    let hashed = tokio::task::spawn_blocking(move || {
                        crate::file_transfer::rehash_partial(&partial, chunks)
                    })
                    .await;
                    {
                        let mut mgr = shared.file_transfers.lock().await;
                        match hashed {
                            Ok(Ok(hasher)) => {
                                tracing::info!(
                                    chunks,
                                    "resuming a transfer from before the restart"
                                );
                                mgr.restore_inbound(
                                    meta.clone(),
                                    peer_id,
                                    peer_name.clone(),
                                    found,
                                    hasher,
                                );
                            }
                            // Unreadable: start the file over.
                            _ => mgr.discard_resumable(&meta.transfer_id, found),
                        }
                    }
                    announced(&shared, &outbox_tx, peer_id, &peer_name, meta).await;
                });
                return Flow::Continue;
            }
            announced(shared, &ctx.outbox_tx, peer_id, peer_name, meta).await;
        }
        AppMessage::FileTransferAccept {
            transfer_id,
            accepted,
            resume_from_chunk,
            reject_reason,
        } => {
            ctx.touch_last_seen();
            // Only the device a transfer is going to may start or decline it;
            // anyone else accepting would have the file streamed to them.
            let addressed_here = shared
                .file_transfers
                .lock()
                .await
                .get_outbound(&transfer_id)
                .is_some_and(|t| t.target_device == Some(peer_id) || t.target_device.is_none());
            if !addressed_here {
                tracing::warn!(peer_id = %peer_id, "ignoring FileTransferAccept for a transfer not sent to this peer");
                return Flow::Continue;
            }
            if accepted {
                let claimed = shared
                    .file_transfers
                    .lock()
                    .await
                    .get_outbound_mut(&transfer_id)
                    .is_some_and(|t| t.claim(peer_id));
                if !claimed {
                    // Sent to every device, and another one has it.
                    let _ = ctx
                        .outbox_tx
                        .send(AppMessage::FileTransferCancel {
                            transfer_id,
                            reason: "This file is already being sent to another device".into(),
                        })
                        .await;
                    return Flow::Continue;
                }
            }
            if !accepted {
                let mut mgr = shared.file_transfers.lock().await;
                // Sent to every device: one device saying no ends only its own
                // offer. The others may still take the file.
                if mgr
                    .get_outbound(&transfer_id)
                    .is_some_and(|t| t.target_device.is_none())
                {
                    drop(mgr);
                    let _ = shared
                        .event_tx
                        .send(EngineEvent::FileTransferFailed {
                            in_folder: false,
                            transfer_id,
                            from_device: peer_id,
                            reason: reject_reason.unwrap_or_else(|| "rejected".into()),
                        })
                        .await;
                    return Flow::Continue;
                }
                // The receiver declined a folder: send none of the rest.
                if let Some(batch_id) = mgr.folder_of(&transfer_id) {
                    shared
                        .folders
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .stop_sending(&batch_id);
                }
                mgr.cancel_outbound(&transfer_id);
                drop(mgr);
                let _ = shared
                    .event_tx
                    .send(EngineEvent::FileTransferFailed {
                        in_folder: false,
                        transfer_id,
                        from_device: peer_id,
                        reason: reject_reason.unwrap_or_else(|| "rejected".into()),
                    })
                    .await;
            } else {
                let Some(bg_send_run) = ({
                    let mut mgr = shared.file_transfers.lock().await;
                    mgr.get_outbound_mut(&transfer_id).and_then(|transfer| {
                        // The same connection accepted this already and the
                        // sending is going. Starting again would reset its read
                        // position under the chunks in flight.
                        if transfer.already_sending_on(ctx.session_id) {
                            tracing::info!(
                                session = ctx.session_id,
                                "repeated accept ignored: already sending on this connection"
                            );
                            return None;
                        }
                        transfer.resume_from(resume_from_chunk);
                        transfer.set_sending_on(ctx.session_id);
                        Some(transfer.start_send_run())
                    })
                }) else {
                    return Flow::Continue;
                };
                tracing::info!(
                    resume_from_chunk,
                    send_run = bg_send_run,
                    session = ctx.session_id,
                    "transfer accepted: sending from that chunk"
                );
                let bg_outbox = shared
                    .peer_manager
                    .file_sender(peer_id)
                    .unwrap_or(ctx.outbox_tx.clone());
                crate::engine::file_ops::spawn_send_loop(
                    shared.clone(),
                    transfer_id,
                    peer_id,
                    bg_outbox,
                    bg_send_run,
                );
            }
        }
        AppMessage::FileChunk {
            transfer_id,
            chunk_index,
            total_chunks: _,
            data: payload,
            compressed,
        } => {
            ctx.touch_last_seen();
            if !shared
                .peer_manager
                .get(peer_id)
                .map(|p| p.trusted)
                .unwrap_or(false)
            {
                return Flow::Continue;
            }

            let data = if compressed {
                let unpacked = decompress_chunk(&payload);
                crate::network::return_buffer(payload);
                match unpacked {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::error!("Failed to decompress file chunk: {}", e);
                        fail_inbound_transfer(
                            shared,
                            &ctx.outbox_tx,
                            peer_id,
                            transfer_id,
                            "decompression failed".to_string(),
                        )
                        .await;
                        return Flow::Continue;
                    }
                }
            } else {
                payload
            };

            // Whether a chunk that fails validation breaks the transfer: only
            // when it is running and the chunk is its own. One for a transfer
            // that is gone, waiting to resume or another device's is dropped.
            let mut breaks_transfer = false;
            let validation = {
                let mut mgr = shared.file_transfers.lock().await;
                if let Some(transfer) = mgr.get_inbound_mut(&transfer_id) {
                    if transfer.from_device != peer_id {
                        Err(anyhow::anyhow!("peer mismatch"))
                    } else if !transfer.accepts_chunks_from(ctx.session_id)
                        && shared.peer_manager.live_session_id(peer_id) != Some(ctx.session_id)
                    {
                        // Sent on a connection that has since been replaced; the
                        // sender resends it on the new one.
                        tracing::debug!(
                            "dropping chunk {} of {:?} from a stale session",
                            chunk_index,
                            transfer_id
                        );
                        return Flow::Continue;
                    } else {
                        // The peer's live connection is the one sending. The
                        // transfer was tied to an earlier one that a reconnect
                        // replaced (two dials at start-up race, and the loser is
                        // dropped), so follow the live one. Dropping its chunks
                        // here lost 40 of them in a row after a restart, and the
                        // next one that got through was out of order.
                        transfer.adopt_session(ctx.session_id);
                        breaks_transfer =
                            transfer.status == crate::file_transfer::TransferStatus::Transferring;
                        transfer.validate_chunk(chunk_index, data.len())
                    }
                } else {
                    Err(anyhow::anyhow!("unknown transfer"))
                }
            };

            match validation {
                Ok((offset, padding, is_duplicate)) => {
                    if is_duplicate {
                        let mut mgr = shared.file_transfers.lock().await;
                        if let Some(t) = mgr.get_inbound_mut(&transfer_id) {
                            let prog = t.progress_snapshot();
                            let should_ack = t.should_ack();
                            let file_name = t.meta.file_name.clone();
                            let last_confirmed = t.last_confirmed_chunk;
                            drop(mgr);

                            let _ = shared.event_tx.try_send(EngineEvent::FileTransferProgress {
                                transfer_id,
                                from_device: peer_id,
                                file_name,
                                percent: prog.percent,
                                bytes_received: prog.bytes_received,
                                total_bytes: prog.total_bytes,
                                speed_bps: prog.speed_bps,
                                eta_secs: prog.eta_secs,
                                outbound: false,
                            });
                            if should_ack {
                                let _ = ctx
                                    .outbox_tx
                                    .send(AppMessage::FileChunkAck {
                                        transfer_id,
                                        last_confirmed_chunk: last_confirmed,
                                    })
                                    .await;
                            }
                        }
                    } else {
                        let _ = ctx
                            .disk_tx
                            .send(DiskTaskMsg::Chunk {
                                transfer_id,
                                chunk_index,
                                offset,
                                padding,
                                data,
                            })
                            .await;
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to validate chunk: {:?}", e);
                    // A gap or a wrong size can't be repaired: every later
                    // chunk is out of order too. Stop now instead of letting
                    // the sender send the whole file to fail at the end.
                    if breaks_transfer {
                        fail_inbound_transfer(
                            shared,
                            &ctx.outbox_tx,
                            peer_id,
                            transfer_id,
                            format!("a part of the file arrived wrong: {e}"),
                        )
                        .await;
                    }
                }
            };
        }
        AppMessage::FileChunkAck {
            transfer_id,
            last_confirmed_chunk,
        } => {
            ctx.touch_last_seen();
            if !shared
                .peer_manager
                .get(peer_id)
                .map(|p| p.trusted)
                .unwrap_or(false)
            {
                return Flow::Continue;
            }
            if let Some(transfer) = shared
                .file_transfers
                .lock()
                .await
                .get_outbound_mut(&transfer_id)
            {
                if transfer.target_device == Some(peer_id) || transfer.target_device.is_none() {
                    transfer.on_chunk_ack(last_confirmed_chunk);
                    let prog = transfer.progress();
                    let fname = transfer.meta.file_name.clone();
                    let _ = shared.event_tx.try_send(EngineEvent::FileTransferProgress {
                        transfer_id,
                        from_device: peer_id,
                        file_name: fname,
                        percent: prog.percent,
                        bytes_received: prog.bytes_received,
                        total_bytes: prog.total_bytes,
                        speed_bps: prog.speed_bps,
                        eta_secs: prog.eta_secs,
                        outbound: true,
                    });
                }
            }
        }
        AppMessage::FileTransferComplete {
            transfer_id,
            sha256_checksum,
        } => {
            ctx.touch_last_seen();
            if !shared
                .peer_manager
                .get(peer_id)
                .map(|p| p.trusted)
                .unwrap_or(false)
            {
                return Flow::Continue;
            }
            {
                let mgr = shared.file_transfers.lock().await;
                if let Some(transfer) = mgr.get_inbound(&transfer_id) {
                    if transfer.from_device != peer_id {
                        tracing::warn!(
                            "Ignoring FileTransferComplete from {} for transfer owned by {}",
                            peer_id,
                            transfer.from_device
                        );
                        return Flow::Continue;
                    }
                }
            }
            // Finalize: verify SHA-256 and write to disk.
            let _ = ctx
                .disk_tx
                .send(DiskTaskMsg::Complete {
                    transfer_id,
                    sha256_checksum,
                })
                .await;
        }
        AppMessage::FileTransferCompleteAck {
            transfer_id,
            success,
            error,
        } => {
            ctx.touch_last_seen();
            if !shared
                .peer_manager
                .get(peer_id)
                .map(|p| p.trusted)
                .unwrap_or(false)
            {
                return Flow::Continue;
            }

            let (file_name, peer_name, file_bytes) = {
                let mut mgr = shared.file_transfers.lock().await;
                if !mgr
                    .get_outbound(&transfer_id)
                    .is_some_and(|t| t.target_device == Some(peer_id) || t.target_device.is_none())
                {
                    return Flow::Continue;
                }
                let (fname, fbytes) = mgr
                    .get_outbound_mut(&transfer_id)
                    .map(|t| (t.meta.file_name.clone(), t.meta.size_bytes))
                    .unwrap_or_default();
                mgr.remove_outbound(&transfer_id);
                let pname = shared
                    .peer_manager
                    .get(peer_id)
                    .map(|p| p.friendly_name.clone())
                    .unwrap_or_default();
                (fname, pname, fbytes)
            };

            if success {
                let hex_tid = hex::encode(transfer_id);
                shared.activity.lock().await.record_file_transfer_complete(
                    peer_id,
                    peer_name.clone(),
                    file_name.clone(),
                    file_bytes,
                    hex_tid,
                    None,
                );

                let _ = shared
                    .event_tx
                    .send(EngineEvent::FileTransferComplete {
                        transfer_id,
                        from_device: peer_id,
                        from_name: peer_name,
                        file_name,
                        dest_path: std::path::PathBuf::new(),
                    })
                    .await;
            } else {
                let _ = shared
                    .event_tx
                    .send(EngineEvent::FileTransferFailed {
                        in_folder: false,
                        transfer_id,
                        from_device: peer_id,
                        reason: error.unwrap_or_else(|| "Unknown error".to_string()),
                    })
                    .await;
            }
        }
        AppMessage::FileTransferCancel {
            transfer_id,
            reason,
        } => {
            ctx.touch_last_seen();
            if !shared
                .peer_manager
                .get(peer_id)
                .map(|p| p.trusted)
                .unwrap_or(false)
            {
                return Flow::Continue;
            }
            {
                let mut mgr = shared.file_transfers.lock().await;
                if let Some(t) = mgr.get_inbound_mut(&transfer_id) {
                    if t.from_device == peer_id {
                        mgr.cancel_inbound(&transfer_id, &reason);
                    }
                }
                if let Some(t) = mgr.get_outbound_mut(&transfer_id) {
                    if t.target_device == Some(peer_id) || t.target_device.is_none() {
                        mgr.cancel_outbound(&transfer_id);
                    }
                }
            }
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
        AppMessage::FileTransferPause { transfer_id } => {
            ctx.touch_last_seen();
            if !shared
                .peer_manager
                .get(peer_id)
                .map(|p| p.trusted)
                .unwrap_or(false)
            {
                return Flow::Continue;
            }
            {
                let mut mgr = shared.file_transfers.lock().await;
                if let Some(t) = mgr.get_outbound_mut(&transfer_id) {
                    if t.target_device == Some(peer_id) || t.target_device.is_none() {
                        t.paused = true;
                    }
                } else if let Some(t) = mgr.get_inbound_mut(&transfer_id) {
                    if t.from_device == peer_id {
                        t.paused = true;
                    }
                }
            }
            let _ = shared
                .event_tx
                .send(EngineEvent::FileTransferPaused { transfer_id })
                .await;
        }
        AppMessage::FileTransferResume { transfer_id } => {
            ctx.touch_last_seen();
            let mut was_outbound = false;
            let mut bg_send_run = 0;
            {
                let mut mgr = shared.file_transfers.lock().await;
                if let Some(t) = mgr.get_outbound_mut(&transfer_id) {
                    if t.target_device == Some(peer_id) || t.target_device.is_none() {
                        t.paused = false;
                        // Same as a local resume: before the accept, the accept
                        // starts the sending; after it, restart after the last
                        // chunk the receiver confirmed.
                        if t.is_accepted() && t.recipient().is_none_or(|r| r == peer_id) {
                            let resume_chunk = t.last_acked_chunk.map(|c| c + 1).unwrap_or(0);
                            t.resume_from(resume_chunk);
                            was_outbound = true;
                            bg_send_run = t.start_send_run();
                        }
                    }
                } else if let Some(t) = mgr.get_inbound_mut(&transfer_id) {
                    if t.from_device == peer_id {
                        t.paused = false;
                    }
                }
            }
            let _ = shared
                .event_tx
                .send(EngineEvent::FileTransferResumed { transfer_id })
                .await;

            if was_outbound {
                // Resume the background chunk loop if we are the sender
                let bg_outbox = shared
                    .peer_manager
                    .file_sender(peer_id)
                    .unwrap_or(ctx.outbox_tx.clone());
                crate::engine::file_ops::spawn_send_loop(
                    shared.clone(),
                    transfer_id,
                    peer_id,
                    bg_outbox,
                    bg_send_run,
                );
            }
        }
        _ => unreachable!("dispatch_inbound routed a non-transfers message here"),
    }
    Flow::Continue
}

#[cfg(test)]
mod decompress_tests {
    use super::decompress_chunk;

    #[test]
    fn roundtrip_and_oversize_rejected() {
        let data = vec![7u8; 10_000];
        let packed = lz4_flex::compress_prepend_size(&data);
        assert_eq!(decompress_chunk(&packed).unwrap(), data);
        assert!(decompress_chunk(&[0xff, 0xff, 0xff, 0xff, 0]).is_err());
        assert!(decompress_chunk(&[1]).is_err());
    }
}
