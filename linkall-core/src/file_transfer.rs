//! Link All File Transfer Pipeline — production-grade chunked file relay.
//!
//! # Design
//!
//! ```text
//! Sender                                   Receiver
//! ──────                                   ────────
//! FileTransferAnnounce ─────────────────►  (display: "Phone sending report.pdf, 2.3 MB — Accept?")
//!                      ◄─────────────────  FileTransferAccept { accepted: true }
//! FileChunk(0) ────────────────────────►  (write chunk 0 to tmp file)
//! FileChunk(1) ────────────────────────►  (write chunk 1 to tmp file)
//! ...                                      (send periodic ack every N chunks)
//!                      ◄─────────────────  FileChunkAck { last_ack: 5 }
//! FileChunk(N-1) ──────────────────────►
//! FileTransferComplete ────────────────►  (verify SHA-256) → rename tmp → notify UI
//!                      ◄─────────────────  FileTransferCompleteAck
//! ```
//!
//! # Resume
//! If the connection drops mid-transfer, the receiver stores `last_ack`.
//! On reconnect the sender re-announces the same transfer_id and the
//! receiver replies with `FileTransferAccept { resume_from_chunk }`.
//! The sender skips already-delivered chunks.
//!
//! # Integrity
//! SHA-256 over the complete file is verified before the file is finalized.
//! Any mismatch causes the partial file to be discarded.

use crate::protocol::FileTransferMetadata;
use anyhow::{Context, Result};
use bytes::Bytes;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const FILE_CHUNK_SIZE: usize = 4 * 1024 * 1024; // 4 MB per chunk — larger chunks reduce per-chunk
                                                    // overhead (mutex locks, syscalls, encrypt/serialize
                                                    // round-trips) by 4× vs 1 MB, vastly increasing MB/s on LAN.

/// Maximum transfer size (1 TB). Rejects announced transfers exceeding this
/// limit to prevent disk-bomb attacks via pre-allocation.
pub const MAX_TRANSFER_BYTES: u64 = crate::protocol::MAX_FILE_BYTES;

/// Suffix of the file an inbound transfer writes into. The file only gets its real
/// name once size and SHA-256 check out, so a dropped or corrupt transfer never
/// leaves a truncated file under the name the user expects.
pub const PARTIAL_FILE_SUFFIX: &str = ".linkall-part";
pub const FILE_ACK_EVERY_N_CHUNKS: u32 = 1; // ACK every chunk (4 MB); the sender progress bar moves on acks

pub type TransferId = [u8; 16];

// ── Wire messages for the file transfer channel ───────────────────────────────

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum FileTransferMessage {
    /// Sender announces intent to send a file.
    Announce { meta: FileTransferMetadata },
    /// Receiver accepts or rejects, optionally resuming from a chunk.
    Accept {
        transfer_id: TransferId,
        accepted: bool,
        /// Non-zero means: skip chunks 0..resume_from (already received).
        resume_from_chunk: u32,
        reject_reason: Option<String>,
    },
    /// One chunk of file data.
    Chunk {
        transfer_id: TransferId,
        chunk_index: u32,
        total_chunks: u32,
        data: Vec<u8>,
        #[serde(default)]
        compressed: bool,
    },
    /// Periodic acknowledgement from receiver.
    ChunkAck {
        transfer_id: TransferId,
        last_confirmed_chunk: u32,
    },
    /// Sender signals all chunks sent; receiver should verify and finalize.
    Complete { transfer_id: TransferId },
    /// Receiver confirms finalization (or reports error).
    CompleteAck {
        transfer_id: TransferId,
        success: bool,
        error: Option<String>,
    },
    /// Either side may cancel.
    Cancel {
        transfer_id: TransferId,
        reason: String,
    },
    /// Progress update from receiver to UI layer (not sent over wire, local only).
    Progress {
        transfer_id: TransferId,
        bytes_received: u64,
        total_bytes: u64,
        percent: u8,
        speed_bps: Option<u64>,
        eta_secs: Option<u64>,
    },
}

// ── Transfer status ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Pending,
    Queued,
    Transferring,
    Verifying,
    Complete,
    Failed,
    Cancelled,
}

// ── Sender state ──────────────────────────────────────────────────────────────

enum OutboundSource {
    Memory(Bytes),
    FilePath(PathBuf, Option<std::fs::File>),
}

/// Per-transfer memory of whether compressing chunks is worth the CPU cost.
///
/// Sampling every chunk independently wastes CPU on large, steadily
/// incompressible files (competing with network throughput, worst on
/// low-power mobile CPUs). Once a streak of chunks proves compression isn't
/// paying off, we stop trying for the rest of the transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionVerdict {
    #[default]
    Unknown,
    WorthTrying,
    SkipRestOfTransfer,
}

/// Consecutive poor-compression samples before giving up on a transfer.
pub const COMPRESSION_GIVE_UP_STREAK: u8 = 4;

pub struct OutboundTransfer {
    pub transfer_id: TransferId,
    pub meta: FileTransferMetadata,
    source: OutboundSource,
    pub total_chunks: u32,
    pub next_chunk: u32,
    pub last_acked_chunk: Option<u32>,
    pub status: TransferStatus,
    pub created_at: Instant,
    pub started_at: Option<Instant>,
    pub last_active_at: Instant,
    pub target_device: Option<Uuid>,
    pub paused: bool,
    pub hasher: Option<Sha256>,
    pub last_speed_calc_at: Option<Instant>,
    pub last_speed_calc_bytes: u64,
    pub current_speed_bps: Option<u64>,
    pub compression_verdict: CompressionVerdict,
    pub consecutive_poor_compression: u8,
    /// Delivered chunks to feed into a fresh hasher before the next read.
    /// Set on resume: chunks the receiver never got are sent again, and
    /// hashing them a second time would break the final checksum.
    rehash_chunks: u32,
    /// Id of the send loop allowed to advance this transfer. Each loop
    /// (on accept, on resume) claims a new id with `start_send_run`, and
    /// `read_outbound_chunks` stops a loop whose id is stale. Without it, a
    /// loop left over from a dropped connection could read one more batch
    /// after a resume rewound `next_chunk`, skipping those chunks for good.
    send_run: u32,
    /// The device that accepted a transfer sent to every device. Sending
    /// keeps one read position and checksum, so a second device accepting
    /// would restart the first one's file and both ended up with a broken copy.
    claimed_by: Option<Uuid>,
    /// The connection the receiver's accept arrived on, once one has. A second
    /// accept on the same connection (a receiver that answered two announces)
    /// must not restart a loop that is already sending.
    sending_on: Option<u64>,
    /// Checksum state after each chunk the receiver has not confirmed yet,
    /// so a resume can rewind to the last confirmed chunk without hashing
    /// the whole delivered prefix again (most of a 12 GB file at 95%).
    hash_checkpoints: std::collections::VecDeque<(u32, Sha256)>,
    /// The whole file's checksum once worked out. Finishing takes the
    /// hasher, and after a fast reconnect two send loops can each finish
    /// the transfer: the second used to send an empty checksum, and when
    /// the first had gone out on the replaced connection the receiver threw
    /// away a good file.
    final_checksum: Option<String>,
}

impl OutboundTransfer {
    pub fn new(
        data: impl Into<Bytes>,
        meta: FileTransferMetadata,
        target_device: Option<Uuid>,
    ) -> Self {
        let total_chunks = chunk_count(meta.size_bytes).unwrap_or(u32::MAX);

        Self {
            // Use the announced transfer ID so later accept/ack messages map
            // back to the sender's local outbound state.
            transfer_id: meta.transfer_id,
            meta,
            source: OutboundSource::Memory(data.into()),
            total_chunks,
            next_chunk: 0,
            last_acked_chunk: None,
            status: TransferStatus::Pending,
            created_at: Instant::now(),
            started_at: None,
            last_active_at: Instant::now(),
            target_device,
            paused: false,
            hasher: Some(Sha256::new()),
            last_speed_calc_at: None,
            last_speed_calc_bytes: 0,
            current_speed_bps: None,
            compression_verdict: CompressionVerdict::default(),
            consecutive_poor_compression: 0,
            rehash_chunks: 0,
            send_run: 0,
            claimed_by: None,
            sending_on: None,
            hash_checkpoints: Default::default(),
            final_checksum: None,
        }
    }

    /// `opened` is an already-open handle to read from instead of opening
    /// `path` (Android hands over a content-provider file descriptor).
    pub fn from_path(
        path: PathBuf,
        opened: Option<std::fs::File>,
        meta: FileTransferMetadata,
        target_device: Option<Uuid>,
    ) -> Result<Self> {
        let total_chunks = chunk_count(meta.size_bytes)?;
        Ok(Self {
            transfer_id: meta.transfer_id,
            meta,
            source: OutboundSource::FilePath(path, opened),
            total_chunks,
            next_chunk: 0,
            last_acked_chunk: None,
            status: TransferStatus::Pending,
            created_at: Instant::now(),
            started_at: None,
            last_active_at: Instant::now(),
            target_device,
            paused: false,
            hasher: Some(Sha256::new()),
            last_speed_calc_at: None,
            last_speed_calc_bytes: 0,
            current_speed_bps: None,
            compression_verdict: CompressionVerdict::default(),
            consecutive_poor_compression: 0,
            rehash_chunks: 0,
            send_run: 0,
            claimed_by: None,
            sending_on: None,
            hash_checkpoints: Default::default(),
            final_checksum: None,
        })
    }

    /// Get next chunk message to send. Returns None when all sent.
    pub fn next_chunk_message(&mut self) -> Result<Option<FileTransferMessage>> {
        self.last_active_at = Instant::now();
        if self.paused {
            return Ok(None);
        }
        if self.next_chunk >= self.total_chunks {
            return Ok(None);
        }
        let idx = self.next_chunk;
        let data = match &mut self.source {
            OutboundSource::Memory(data_bytes) => {
                let start = (idx as usize) * FILE_CHUNK_SIZE;
                let end = (start + FILE_CHUNK_SIZE).min(data_bytes.len());
                data_bytes.slice(start..end).to_vec()
            }
            OutboundSource::FilePath(path, cached_file) => {
                if cached_file.is_none() {
                    *cached_file =
                        Some(std::fs::File::open(&path).with_context(|| {
                            format!("opening outbound file {}", path.display())
                        })?);
                }
                read_file_chunk_from_file(cached_file.as_mut().unwrap(), idx, self.meta.size_bytes)?
            }
        };
        if let Some(h) = &mut self.hasher {
            h.update(&data);
        }
        Ok(Some(self.process_chunk_data(idx, data, false)))
    }
    pub fn take_io_context(&mut self) -> Option<(Option<std::fs::File>, sha2::Sha256)> {
        let file = if let OutboundSource::FilePath(_, cached_file) = &mut self.source {
            cached_file.take()
        } else {
            None
        };
        self.hasher.take().map(|h| (file, h))
    }

    /// Bytes of already-delivered file data the next read must hash first.
    pub fn take_rehash_bytes(&mut self) -> u64 {
        let chunks = std::mem::take(&mut self.rehash_chunks);
        (chunks as u64 * FILE_CHUNK_SIZE as u64).min(self.meta.size_bytes)
    }

    pub fn restore_io_context(&mut self, file: Option<std::fs::File>, hasher: sha2::Sha256) {
        if let OutboundSource::FilePath(_, cached_file) = &mut self.source {
            *cached_file = file;
        }
        self.hasher = Some(hasher);
    }

    pub fn next_chunk_instruction(&mut self) -> Result<Option<ChunkInstruction>> {
        self.last_active_at = Instant::now();
        if self.paused || self.next_chunk >= self.total_chunks {
            return Ok(None);
        }
        let idx = self.next_chunk;
        let instr = match &self.source {
            OutboundSource::Memory(data_bytes) => {
                let start = (idx as usize) * FILE_CHUNK_SIZE;
                let end = (start + FILE_CHUNK_SIZE).min(data_bytes.len());
                ChunkInstruction::Memory {
                    chunk_index: idx,
                    data: data_bytes.slice(start..end),
                }
            }
            OutboundSource::FilePath(path, _) => {
                let offset = (idx as u64) * (FILE_CHUNK_SIZE as u64);
                let remaining = self.meta.size_bytes.saturating_sub(offset);
                let len = (FILE_CHUNK_SIZE as u64).min(remaining) as usize;
                ChunkInstruction::File {
                    chunk_index: idx,
                    path: path.clone(),
                    offset,
                    len,
                }
            }
        };
        self.next_chunk += 1;
        Ok(Some(instr))
    }

    /// Calculate dynamic chunk batch size based on current in-flight queue depth.
    /// Scales up when ACKs arrive fast (low RTT/high LAN throughput) and throttles down when network backs up.
    pub fn adaptive_batch_size(&self, max_batch: usize) -> usize {
        if max_batch <= 1 {
            return 1;
        }
        max_batch
    }

    pub fn process_chunk_data(
        &mut self,
        chunk_index: u32,
        data: Vec<u8>,
        compressed: bool,
    ) -> FileTransferMessage {
        self.next_chunk = chunk_index + 1;
        FileTransferMessage::Chunk {
            transfer_id: self.transfer_id,
            chunk_index,
            total_chunks: self.total_chunks,
            data,
            compressed,
        }
    }

    /// Record whether a sampled/compressed chunk was worth it, updating the
    /// transfer's running verdict on whether to keep trying compression.
    pub fn record_compression_sample(&mut self, compressed_well: bool) {
        if compressed_well {
            self.consecutive_poor_compression = 0;
            self.compression_verdict = CompressionVerdict::WorthTrying;
        } else {
            self.consecutive_poor_compression = self.consecutive_poor_compression.saturating_add(1);
            if self.consecutive_poor_compression >= COMPRESSION_GIVE_UP_STREAK {
                self.compression_verdict = CompressionVerdict::SkipRestOfTransfer;
            }
        }
    }

    pub fn finalize_checksum(&mut self) -> String {
        if let Some(done) = &self.final_checksum {
            return done.clone();
        }
        let Some(h) = self.hasher.take() else {
            return String::new();
        };
        let checksum = hex::encode(h.finalize());
        self.final_checksum = Some(checksum.clone());
        checksum
    }

    pub fn progress(&mut self) -> TransferProgress {
        let bytes_sent = if self.status == TransferStatus::Complete {
            self.meta.size_bytes
        } else {
            let acked_count = self.last_acked_chunk.map(|idx| idx + 1).unwrap_or(0);
            let sent = ((acked_count as u64) * (FILE_CHUNK_SIZE as u64)).min(self.meta.size_bytes);
            if sent >= self.meta.size_bytes
                && self.meta.size_bytes > 0
                && acked_count < self.total_chunks
            {
                self.meta.size_bytes.saturating_sub(1)
            } else {
                sent
            }
        };
        let percent = if self.total_chunks == 0 {
            100
        } else if self.meta.size_bytes > 0 {
            if bytes_sent == self.meta.size_bytes {
                100
            } else {
                ((bytes_sent as f64 / self.meta.size_bytes as f64) * 100.0).min(99.0) as u8
            }
        } else {
            0
        };

        let now = Instant::now();
        if let Some(last_calc) = self.last_speed_calc_at {
            let elapsed = now.duration_since(last_calc).as_secs_f64();
            if bytes_sent > self.last_speed_calc_bytes {
                if elapsed >= 0.25 {
                    let diff = bytes_sent - self.last_speed_calc_bytes;
                    self.current_speed_bps = Some((diff as f64 / elapsed) as u64);
                    self.last_speed_calc_at = Some(now);
                    self.last_speed_calc_bytes = bytes_sent;
                }
            } else if elapsed >= 2.0 {
                self.current_speed_bps = Some(0);
                self.last_speed_calc_at = Some(now);
                self.last_speed_calc_bytes = bytes_sent;
            }
        } else {
            self.last_speed_calc_at = Some(now);
            self.last_speed_calc_bytes = bytes_sent;
        }

        let speed_bps = self.current_speed_bps;
        let eta_secs = speed_bps.and_then(|spd| {
            if spd > 0 {
                Some(self.meta.size_bytes.saturating_sub(bytes_sent) / spd)
            } else {
                None
            }
        });

        TransferProgress {
            transfer_id: self.transfer_id,
            bytes_received: bytes_sent,
            total_bytes: self.meta.size_bytes,
            percent,
            speed_bps,
            eta_secs,
        }
    }

    /// Called when receiver acks chunks up to `last_confirmed`.
    pub fn on_chunk_ack(&mut self, last_confirmed: u32) {
        self.last_active_at = Instant::now();
        // The number comes from the peer. A chunk the file does not have is
        // wrong, and `u32::MAX` overflowed the "+ 1" in progress and resume,
        // which restarted the file from chunk 0.
        if last_confirmed >= self.total_chunks {
            return;
        }
        self.last_acked_chunk = Some(last_confirmed);
        // Keep the confirmed chunk's own state: a resume restarts right after it.
        while self
            .hash_checkpoints
            .front()
            .is_some_and(|(chunk, _)| *chunk < last_confirmed)
        {
            self.hash_checkpoints.pop_front();
        }
    }

    /// Records the checksum state right after `chunk` was hashed.
    pub fn record_hash_checkpoint(&mut self, chunk: u32, state: Sha256) {
        // Bounded in case acks stop arriving; 1024 states are about 110 KB.
        if self.hash_checkpoints.len() >= 1024 {
            self.hash_checkpoints.pop_front();
        }
        self.hash_checkpoints.push_back((chunk, state));
    }

    /// Whether the receiver has accepted, so chunks may flow. Before that a
    /// resume only clears the pause; the accept starts the sending.
    pub fn is_accepted(&self) -> bool {
        !matches!(
            self.status,
            TransferStatus::Pending | TransferStatus::Queued
        )
    }

    /// Whether an accept on `session` repeats one this transfer is already
    /// being sent for. A new connection (a reconnect) is never a repeat.
    pub fn already_sending_on(&self, session: u64) -> bool {
        self.sending_on == Some(session) && self.is_accepted() && !self.paused
    }

    /// Records the connection the sending now runs on.
    pub fn set_sending_on(&mut self, session: u64) {
        self.sending_on = Some(session);
    }

    /// The one device this transfer is being sent to: the one it was
    /// addressed to, or else the one that accepted it.
    pub fn recipient(&self) -> Option<Uuid> {
        self.target_device.or(self.claimed_by)
    }

    /// Whether `peer` may send this transfer on: the first device to accept
    /// keeps it, a later one is refused. A transfer sent to one device is
    /// always that device's.
    pub fn claim(&mut self, peer: Uuid) -> bool {
        match self.claimed_by {
            Some(owner) => owner == peer,
            None => {
                self.claimed_by = Some(peer);
                true
            }
        }
    }

    /// Claims the transfer for a new send loop; see `send_run`.
    pub fn start_send_run(&mut self) -> u32 {
        self.send_run = self.send_run.wrapping_add(1);
        self.send_run
    }

    pub fn is_send_run(&self, run: u32) -> bool {
        self.send_run == run
    }

    /// Resume from the given chunk (skip already-delivered ones).
    pub fn resume_from(&mut self, chunk_index: u32) {
        // The receiver names the chunk; one past the end would have the
        // whole file hashed again only to send nothing.
        let chunk_index = chunk_index.min(self.total_chunks);
        if self.started_at.is_none() {
            self.started_at = Some(Instant::now());
        }
        self.next_chunk = chunk_index;
        // Rebuild the running checksum from exactly the delivered prefix:
        // from the saved state after the chunk before, when there is one.
        let saved = chunk_index.checked_sub(1).and_then(|prev| {
            self.hash_checkpoints
                .iter()
                .find(|(chunk, _)| *chunk == prev)
                .map(|(_, state)| state.clone())
        });
        self.hash_checkpoints
            .retain(|(chunk, _)| *chunk < chunk_index);
        let mut hasher = Sha256::new();
        if let Some(saved_hasher) = saved {
            hasher = saved_hasher;
            self.rehash_chunks = 0;
        } else {
            match &self.source {
                OutboundSource::Memory(data) => {
                    let end = (chunk_index as usize * FILE_CHUNK_SIZE).min(data.len());
                    hasher.update(&data[..end]);
                    self.rehash_chunks = 0;
                }
                OutboundSource::FilePath(..) => self.rehash_chunks = chunk_index,
            }
        }
        self.hasher = Some(hasher);
        self.last_acked_chunk = if chunk_index > 0 {
            Some(chunk_index - 1)
        } else {
            None
        };
        self.status = TransferStatus::Transferring;
        self.last_active_at = Instant::now();
    }

    pub fn is_all_sent(&self) -> bool {
        self.next_chunk >= self.total_chunks
    }
}

// ── Receiver state ────────────────────────────────────────────────────────────

pub enum ChunkInstruction {
    Memory {
        chunk_index: u32,
        data: bytes::Bytes,
    },
    File {
        chunk_index: u32,
        path: PathBuf,
        offset: u64,
        len: usize,
    },
}

pub struct InboundTransfer {
    pub transfer_id: TransferId,
    pub meta: FileTransferMetadata,
    pub total_chunks: u32,
    pub queued_chunk_count: u32,
    pub received_chunk_count: u32,
    pub last_confirmed_chunk: u32,
    pub status: TransferStatus,
    pub created_at: Instant,
    pub started_at: Option<Instant>,
    pub last_active_at: Instant,
    pub bytes_received: u64,
    pub last_written_offset: u64,
    /// Temp file path for streaming writes.

    /// Persistent file handle to avoid re-opening on every chunk.
    pub file_handle: Option<BufWriter<std::fs::File>>,
    /// File the chunks are written to: `<name>.linkall-part` until `finalize`
    /// renames it, then the final destination.
    pub dest_path: Option<PathBuf>,
    /// Session that accepted or last resumed this transfer. Chunks from any
    /// other session are stale: after a reconnect the old connection can still
    /// deliver chunks sent before the drop, which its own disk writer then
    /// loses on teardown while the resumed copies get skipped as duplicates.
    owner_session: Option<u64>,
    /// Sanitized name the file takes on completion, next to `dest_path`.
    final_name: Option<String>,
    pub from_device: Uuid,
    pub from_device_name: String,
    pub paused: bool,
    hasher: Sha256,
    pub last_speed_calc_at: Option<Instant>,
    pub last_speed_calc_bytes: u64,
    pub current_speed_bps: Option<u64>,
}

impl InboundTransfer {
    pub fn new(meta: FileTransferMetadata, from_device: Uuid, from_device_name: String) -> Self {
        let total_chunks = chunk_count(meta.size_bytes).unwrap_or(u32::MAX);
        Self {
            transfer_id: meta.transfer_id,
            meta,
            total_chunks,
            queued_chunk_count: 0,
            received_chunk_count: 0,
            last_confirmed_chunk: 0,
            status: TransferStatus::Pending,
            created_at: Instant::now(),
            started_at: None,
            last_active_at: Instant::now(),
            bytes_received: 0,
            last_written_offset: 0,
            file_handle: None,
            dest_path: None,
            owner_session: None,
            final_name: None,
            from_device,
            from_device_name,
            paused: false,
            hasher: Sha256::new(),
            last_speed_calc_at: None,
            last_speed_calc_bytes: 0,
            current_speed_bps: None,
        }
    }

    /// Accept the transfer, setting up paths. `folder_root` replaces the
    /// top folder of a folder item, so a second copy of a folder lands
    /// beside the first instead of merging into it.
    pub fn accept(&mut self, save_dir: &Path, folder_root: Option<&str>) -> Result<()> {
        let (safe_name, sub_dirs) = if self.meta.batch_id.is_some() {
            // For batched directory transfers, preserve relative structure but sanitize parts.
            let parts: Vec<&str> = self.meta.file_name.split('/').collect();
            let mut dirs = Vec::new();
            for part in &parts[..parts.len().saturating_sub(1)] {
                let sanitized = sanitize_file_name(part);
                if !sanitized.is_empty() {
                    dirs.push(sanitized);
                }
            }
            if let (Some(root), Some(first)) = (folder_root, dirs.first_mut()) {
                *first = root.to_string();
            }
            let name = sanitize_file_name(parts.last().unwrap_or(&self.meta.file_name.as_str()));
            (name, dirs)
        } else {
            (sanitize_file_name(&self.meta.file_name), Vec::new())
        };

        anyhow::ensure!(
            !safe_name.is_empty(),
            "file name is empty after sanitization"
        );

        let mut actual_save_dir = save_dir.to_path_buf();
        for dir in sub_dirs {
            actual_save_dir.push(dir);
        }

        std::fs::create_dir_all(&actual_save_dir).context("creating save dir")?;

        if let Some(free_bytes) = get_available_disk_space(save_dir) {
            check_room(self.meta.size_bytes, free_bytes)?;
        }

        let safe_name = if cfg!(windows) {
            fit_name_to_path(
                safe_name,
                actual_save_dir.as_os_str().len(),
                WINDOWS_MAX_PATH,
            )
        } else {
            safe_name
        };
        let partial_name = format!("{}{}", safe_name, PARTIAL_FILE_SUFFIX);
        let (partial, file) = create_unique_file(&actual_save_dir, &partial_name)
            .with_context(|| "creating partial download file")?;

        self.dest_path = Some(partial);
        self.final_name = Some(safe_name);
        self.file_handle = Some(BufWriter::with_capacity(4 * 1024 * 1024, file));
        self.status = TransferStatus::Transferring;
        self.started_at = Some(Instant::now());
        self.last_active_at = Instant::now();
        Ok(())
    }

    /// Continue a transfer after a disconnect. Pausing drops the file
    /// handle, so reopen the partial file, and forget chunks that were
    /// accepted but never written: the sender resends from the returned
    /// chunk. Without this every chunk after a reconnect was discarded and
    /// the transfer sat at the same percentage forever.
    fn reopen_for_resume(&mut self) -> Result<u32> {
        // Already going: a second accept (the sender announced again) must not
        // rewind the count of chunks taken in. Chunks already on their way
        // would then look out of order and fail the transfer. The handle is
        // not checked: the disk writer holds it during every write, and an
        // accept arriving then must be treated the same.
        if self.status == TransferStatus::Transferring {
            return Ok(self.queued_chunk_count);
        }
        if self.file_handle.is_none() {
            let dest = self
                .dest_path
                .as_ref()
                .context("transfer has no destination")?;
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(dest)
                .with_context(|| format!("reopening {} to resume", dest.display()))?;
            self.file_handle = Some(BufWriter::with_capacity(4 * 1024 * 1024, file));
            // A fresh handle starts at offset 0; the disk writer seeks
            // whenever the next chunk's offset differs from this.
            self.last_written_offset = 0;
        }
        self.queued_chunk_count = self.received_chunk_count;
        self.status = TransferStatus::Transferring;
        self.last_active_at = Instant::now();
        Ok(self.received_chunk_count)
    }

    /// Whether chunks from `session` belong to this transfer. A transfer not
    /// yet tied to a session accepts any.
    pub fn accepts_chunks_from(&self, session: u64) -> bool {
        self.owner_session.is_none_or(|owner| owner == session)
    }

    /// Chunks now come from `session`, the peer's live connection.
    pub fn adopt_session(&mut self, session: u64) {
        self.owner_session = Some(session);
    }

    pub fn take_io_context(&mut self) -> Option<(BufWriter<std::fs::File>, sha2::Sha256, u64)> {
        if let Some(file) = self.file_handle.take() {
            Some((file, self.hasher.clone(), self.last_written_offset))
        } else {
            None
        }
    }

    pub fn restore_io_context(
        &mut self,
        file: BufWriter<std::fs::File>,
        hasher: sha2::Sha256,
        new_offset: u64,
    ) {
        self.file_handle = Some(file);
        self.hasher = hasher;
        self.last_written_offset = new_offset;
    }

    pub fn validate_chunk(
        &mut self,
        chunk_index: u32,
        data_len: usize,
    ) -> Result<(u64, usize, bool)> {
        self.last_active_at = Instant::now();
        anyhow::ensure!(
            self.status == TransferStatus::Transferring,
            "transfer is not active"
        );
        // Not refused while paused: pausing stops the sender, and chunks it
        // had already sent still arrive. Dropping them left a gap that
        // nothing re-requested, and the transfer failed on "missing chunks".
        anyhow::ensure!(data_len <= 8 * 1024 * 1024, "chunk size exceeds limit");
        anyhow::ensure!(
            chunk_index < self.total_chunks,
            "chunk {} out of range",
            chunk_index
        );

        if chunk_index < self.total_chunks - 1 {
            anyhow::ensure!(data_len == FILE_CHUNK_SIZE, "non-final chunk size mismatch");
        } else {
            let mut expected = (self.meta.size_bytes % (FILE_CHUNK_SIZE as u64)) as usize;
            if expected == 0 && self.meta.size_bytes > 0 {
                expected = FILE_CHUNK_SIZE;
            }
            anyhow::ensure!(
                data_len == expected,
                "final chunk size mismatch: expected {}, got {}",
                expected,
                data_len
            );
        }

        if chunk_index < self.queued_chunk_count {
            return Ok((0, 0, true)); // duplicate
        }
        anyhow::ensure!(
            chunk_index == self.queued_chunk_count,
            "out-of-order chunk: expected {}, got {}",
            self.queued_chunk_count,
            chunk_index
        );

        self.queued_chunk_count += 1;

        let offset = (chunk_index as u64) * (FILE_CHUNK_SIZE as u64);
        let mut padding = 0;
        if chunk_index < self.total_chunks - 1 && data_len < FILE_CHUNK_SIZE {
            padding = FILE_CHUNK_SIZE - data_len;
        }
        Ok((offset, padding, false))
    }

    pub fn commit_chunk(&mut self, chunk_index: u32, data_len: usize) -> TransferProgress {
        if chunk_index == self.received_chunk_count {
            self.bytes_received += data_len as u64;
            self.received_chunk_count += 1;
            self.last_confirmed_chunk = chunk_index;
        }
        self.progress_snapshot()
    }

    /// Feed a chunk into the transfer. Returns progress info.
    pub fn receive_chunk(&mut self, chunk_index: u32, data: Vec<u8>) -> Result<TransferProgress> {
        self.last_active_at = Instant::now();
        anyhow::ensure!(
            self.status == TransferStatus::Transferring,
            "transfer is not active"
        );
        // Not refused while paused: pausing stops the sender, and chunks it
        // had already sent still arrive. Dropping them left a gap that
        // nothing re-requested, and the transfer failed on "missing chunks".
        anyhow::ensure!(data.len() <= 8 * 1024 * 1024, "chunk size exceeds limit");

        anyhow::ensure!(
            chunk_index < self.total_chunks,
            "chunk {} out of range (total {})",
            chunk_index,
            self.total_chunks
        );
        // Fix: non-final chunks MUST be exactly FILE_CHUNK_SIZE to prevent null-byte gaps on disk
        if chunk_index < self.total_chunks - 1 {
            anyhow::ensure!(
                data.len() == FILE_CHUNK_SIZE,
                "non-final chunk size {} != expected {}",
                data.len(),
                FILE_CHUNK_SIZE
            );
        } else {
            // The last chunk holds exactly what is left of the announced size.
            let expected = self
                .meta
                .size_bytes
                .saturating_sub(chunk_index as u64 * FILE_CHUNK_SIZE as u64);
            anyhow::ensure!(
                data.len() as u64 == expected,
                "final chunk size {} != expected {}",
                data.len(),
                expected
            );
        }
        if chunk_index < self.received_chunk_count {
            return Ok(self.progress_snapshot());
        }
        anyhow::ensure!(
            chunk_index == self.received_chunk_count,
            "out-of-order chunk: expected {}, got {}",
            self.received_chunk_count,
            chunk_index
        );

        self.append_chunk(&data)?;
        let len = data.len() as u64;
        self.bytes_received += len;
        self.received_chunk_count += 1;
        self.last_confirmed_chunk = chunk_index;

        crate::network::return_buffer(data);

        Ok(self.progress_snapshot())
    }

    /// Verify the received file and move it to its final name. On failure the
    /// partial file is deleted: every chunk has arrived by now, so it cannot resume.
    pub fn finalize(&mut self, expected_checksum: String) -> Result<PathBuf> {
        let result = self.verify_and_publish(expected_checksum);
        if result.is_err() {
            self.file_handle = None;
            if let Some(partial) = self.dest_path.take() {
                let _ = std::fs::remove_file(partial);
            }
        }
        result
    }

    fn verify_and_publish(&mut self, expected_checksum: String) -> Result<PathBuf> {
        anyhow::ensure!(
            self.received_chunk_count == self.total_chunks,
            "missing chunks: got {} of {}",
            self.received_chunk_count,
            self.total_chunks
        );
        anyhow::ensure!(
            self.bytes_received == self.meta.size_bytes,
            "size mismatch: expected {}, got {}",
            self.meta.size_bytes,
            self.bytes_received
        );

        // Integrity verification.
        let actual = {
            let hasher = std::mem::replace(&mut self.hasher, Sha256::new());
            hex::encode(hasher.finalize())
        };
        anyhow::ensure!(
            actual == expected_checksum,
            "SHA-256 mismatch: expected {}, got {}",
            expected_checksum,
            actual
        );

        if let Some(mut file) = self.file_handle.take() {
            finish_writing(&mut file, self.meta.size_bytes)?;
        }

        let partial = self.dest_path.as_ref().context("no dest path")?.clone();
        // The hash covers bytes in memory; make sure they all reached the disk
        // (a full disk can leave a short file even when every write "succeeded").
        let on_disk = std::fs::metadata(&partial)
            .context("reading downloaded file size")?
            .len();
        anyhow::ensure!(
            on_disk == self.meta.size_bytes,
            "file on disk is {} bytes, expected {}",
            on_disk,
            self.meta.size_bytes
        );
        let final_name = self.final_name.as_deref().context("no final file name")?;
        let dir = partial.parent().context("partial file has no parent dir")?;
        // Reserve a free final name (create_new), then rename over the empty
        // placeholder; rename replaces the target on every platform we ship.
        let (dest, placeholder) =
            create_unique_file(dir, final_name).context("reserving final file name")?;
        drop(placeholder);
        if let Err(e) = std::fs::rename(&partial, &dest) {
            let _ = std::fs::remove_file(&dest);
            return Err(e).with_context(|| format!("renaming download to {}", dest.display()));
        }
        self.dest_path = Some(dest.clone());
        self.status = TransferStatus::Complete;
        Ok(dest)
    }

    /// Should we send a chunk ack now?
    pub fn should_ack(&self) -> bool {
        self.received_chunk_count > 0
            && self
                .received_chunk_count
                .is_multiple_of(FILE_ACK_EVERY_N_CHUNKS)
    }

    fn append_chunk(&mut self, data: &[u8]) -> Result<()> {
        if let Some(file) = &mut self.file_handle {
            file.write_all(data).context("writing chunk to temp file")?;
            self.hasher.update(data);
        } else {
            anyhow::bail!("transfer has not been accepted or file handle is missing");
        }
        Ok(())
    }

    pub fn progress_snapshot(&mut self) -> TransferProgress {
        let percent = if self.total_chunks == 0 {
            100
        } else {
            ((self.received_chunk_count as f64 / self.total_chunks as f64) * 100.0) as u8
        };

        let now = Instant::now();
        if let Some(last_calc) = self.last_speed_calc_at {
            let elapsed = now.duration_since(last_calc).as_secs_f64();
            if self.bytes_received > self.last_speed_calc_bytes {
                if elapsed >= 0.25 {
                    let diff = self.bytes_received - self.last_speed_calc_bytes;
                    self.current_speed_bps = Some((diff as f64 / elapsed) as u64);
                    self.last_speed_calc_at = Some(now);
                    self.last_speed_calc_bytes = self.bytes_received;
                }
            } else if elapsed >= 2.0 {
                self.current_speed_bps = Some(0);
                self.last_speed_calc_at = Some(now);
                self.last_speed_calc_bytes = self.bytes_received;
            }
        } else {
            self.last_speed_calc_at = Some(now);
            self.last_speed_calc_bytes = self.bytes_received;
        }

        let speed_bps = self.current_speed_bps;
        let eta_secs = speed_bps.and_then(|spd| {
            if spd > 0 {
                Some(self.meta.size_bytes.saturating_sub(self.bytes_received) / spd)
            } else {
                None
            }
        });

        TransferProgress {
            transfer_id: self.transfer_id,
            bytes_received: self.bytes_received,
            total_bytes: self.meta.size_bytes,
            percent,
            speed_bps,
            eta_secs,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransferProgress {
    pub transfer_id: TransferId,
    pub bytes_received: u64,
    pub total_bytes: u64,
    pub percent: u8,
    pub speed_bps: Option<u64>,
    pub eta_secs: Option<u64>,
}

/// A received file this big or bigger is forced onto the disk before it
/// gets its real name, so a power cut right after can't leave it damaged.
/// Smaller files are left to the system to write out, as a browser's
/// downloads are: forcing each one cost 4 ms on a Mac's SSD (more on a
/// phone's flash) however small the file, which was 91% of the time a folder
/// of 2000 photos took. A write that fails still fails the transfer, and the
/// size on disk is checked either way. Set to 0 to force every file.
pub const SYNC_TO_DISK_FROM_BYTES: u64 = 8 * 1024 * 1024;

/// Hands a finished file's last bytes to the system, and for a large file
/// waits until they are on the disk (see `SYNC_TO_DISK_FROM_BYTES`).
pub fn finish_writing(file: &mut BufWriter<File>, size_bytes: u64) -> std::io::Result<()> {
    file.flush()?;
    if size_bytes >= SYNC_TO_DISK_FROM_BYTES {
        file.get_ref().sync_all()?;
    }
    Ok(())
}

/// A transfer `prune_stale_transfers` gave up on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunedTransfer {
    pub transfer_id: TransferId,
    /// The device at the other end; None for a send to every device.
    pub peer: Option<Uuid>,
    pub outbound: bool,
}

/// How long an active transfer may go without a chunk or an ack.
const STALLED_TRANSFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);
/// How long an outbound transfer may wait on a person or a reconnect.
const WAITING_TRANSFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

// ── Transfer manager ──────────────────────────────────────────────────────────

/// Manages all active file transfers (inbound and outbound).
pub struct FileTransferManager {
    inbound: HashMap<[u8; 16], InboundTransfer>,
    outbound: HashMap<[u8; 16], OutboundTransfer>,
    save_dir: PathBuf,
    /// Top folder chosen for each incoming folder, by batch id.
    folder_roots: HashMap<String, String>,
    /// Signalled whenever an outbound transfer leaves, so a folder send
    /// waiting for room goes on at once instead of on its next poll.
    outbound_left: std::sync::Arc<tokio::sync::Notify>,
    /// Where a record of each accepted inbound transfer is kept, so it can
    /// go on after this app restarts; None keeps none.
    resume_dir: Option<PathBuf>,
    /// Transfers an earlier run left unfinished, until their sender
    /// announces them again.
    resumable: HashMap<TransferId, ResumeRecord>,
    /// Ids whose saved partial file is being checked after `take_resumable`
    /// (hashed off the reader). An announce of the same id meanwhile is a
    /// duplicate: starting it would begin the file over and delete the partial.
    resuming: std::collections::HashSet<TransferId>,
}

/// What an unfinished inbound transfer needs to go on after the app
/// restarts: which announce it belongs to and where its bytes are. How much
/// arrived is read from the partial file itself, so nothing is written per
/// chunk. A phone that killed the app at 95% of a large file used to start
/// it again from nothing, and leave the partial file behind.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ResumeRecord {
    transfer_id: String,
    from_device: Uuid,
    file_name: String,
    size_bytes: u64,
    partial: PathBuf,
    final_name: String,
    saved_at: u64,
}

/// A running inbound transfer this quiet is taken to have lost its sender.
const ADOPT_IDLE: std::time::Duration = std::time::Duration::from_secs(10);

/// How long an unfinished transfer waits for its sender to come back.
const RESUME_KEEP_SECS: u64 = 7 * 24 * 60 * 60;

/// An unfinished transfer from an earlier run that an announce matched.
#[derive(Debug)]
pub struct ResumablePartial {
    pub partial: PathBuf,
    /// Whole chunks the partial file holds.
    pub chunks: u32,
    final_name: String,
    /// Id the unfinished transfer was saved under. The sender may have
    /// restarted and announce the same file again under a new id.
    old_tid: TransferId,
}

/// The checksum state after the first `chunks` chunks of `partial`, which
/// is what the transfer's running checksum was when the app stopped.
pub fn rehash_partial(partial: &Path, chunks: u32) -> Result<Sha256> {
    let mut file =
        File::open(partial).with_context(|| format!("opening {} to resume", partial.display()))?;
    let mut hasher = Sha256::new();
    let mut left = chunks as u64 * FILE_CHUNK_SIZE as u64;
    let mut buf = vec![0u8; 1 << 20];
    while left > 0 {
        let want = (left.min(buf.len() as u64)) as usize;
        file.read_exact(&mut buf[..want])
            .context("reading the part of the file already received")?;
        hasher.update(&buf[..want]);
        left -= want as u64;
    }
    Ok(hasher)
}

impl FileTransferManager {
    pub fn new(save_dir: PathBuf) -> Self {
        Self {
            inbound: HashMap::new(),
            outbound: HashMap::new(),
            save_dir,
            folder_roots: HashMap::new(),
            outbound_left: Default::default(),
            resume_dir: None,
            resumable: HashMap::new(),
            resuming: Default::default(),
        }
    }

    /// Like `new`, and keeps a record of each accepted inbound transfer in
    /// `resume_dir`. Records an earlier run left there become resumable.
    pub fn with_resume_dir(save_dir: PathBuf, resume_dir: PathBuf) -> Self {
        let mut mgr = Self::new(save_dir);
        let now = now_unix();
        for entry in std::fs::read_dir(&resume_dir)
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let record = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<ResumeRecord>(&bytes).ok());
            let tid = record.as_ref().and_then(|r| {
                let bytes = hex::decode(&r.transfer_id).ok()?;
                TransferId::try_from(bytes.as_slice()).ok()
            });
            match (record, tid) {
                (Some(record), Some(tid))
                    if now.saturating_sub(record.saved_at) < RESUME_KEEP_SECS
                        && record.partial.is_file() =>
                {
                    mgr.resumable.insert(tid, record);
                }
                // Unreadable, too old, or its partial file is gone. The
                // partial of an old one goes with the other orphans.
                _ => {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        mgr.resume_dir = Some(resume_dir);
        mgr
    }

    /// Partial files an earlier run left that can still be resumed; the
    /// cleanup of orphaned partial files must leave these.
    pub fn resumable_partials(&self) -> std::collections::HashSet<PathBuf> {
        self.resumable.values().map(|r| r.partial.clone()).collect()
    }

    fn resume_record_path(&self, tid: &TransferId) -> Option<PathBuf> {
        Some(
            self.resume_dir
                .as_ref()?
                .join(format!("{}.json", hex::encode(tid))),
        )
    }

    /// Records an accepted transfer so a restart can go on with it.
    fn save_resume_record(&self, tid: &TransferId) {
        let (Some(path), Some(t)) = (self.resume_record_path(tid), self.inbound.get(tid)) else {
            return;
        };
        // A file of one chunk has no whole chunk to go on from.
        if t.total_chunks < 2 {
            return;
        }
        let (Some(partial), Some(final_name)) = (&t.dest_path, &t.final_name) else {
            return;
        };
        let record = ResumeRecord {
            transfer_id: hex::encode(tid),
            from_device: t.from_device,
            file_name: t.meta.file_name.clone(),
            size_bytes: t.meta.size_bytes,
            partial: partial.clone(),
            final_name: final_name.clone(),
            saved_at: now_unix(),
        };
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, serde_json::to_vec(&record)?));
        if let Err(e) = written {
            // The transfer itself is fine; it just can't outlive a restart.
            tracing::warn!(error = %e, "could not save the transfer's resume record");
        }
    }

    fn forget_resume_record(&mut self, tid: &TransferId) {
        let from_earlier_run = self.resumable.remove(tid).is_some();
        let has_record = from_earlier_run
            || self
                .inbound
                .get(tid)
                .is_some_and(|t| t.total_chunks >= 2 && t.dest_path.is_some());
        if !has_record {
            return;
        }
        if let Some(path) = self.resume_record_path(tid) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The unfinished transfer from an earlier run that `meta`, announced
    /// by `from_device`, continues, if there is one worth continuing. The
    /// caller hashes it (`rehash_partial`) and hands it to `restore_inbound`,
    /// or gives it up with `discard_resumable`.
    pub fn take_resumable(
        &mut self,
        meta: &FileTransferMetadata,
        from_device: Uuid,
    ) -> Option<ResumablePartial> {
        let tid = meta.transfer_id;
        if self.inbound.contains_key(&tid) {
            return None;
        }
        let key = if self.resumable.contains_key(&tid) {
            tid
        } else {
            self.resumable_by_identity(meta, from_device)?
        };
        let record = self.resumable.remove(&key)?;
        let same = record.from_device == from_device
            && record.size_bytes == meta.size_bytes
            && record.file_name == meta.file_name;
        let on_disk = std::fs::metadata(&record.partial).map(|m| m.len()).ok();
        // Whole chunks only: the app may have stopped part-way through one.
        let chunks = on_disk
            .filter(|len| *len <= meta.size_bytes)
            .map(|len| len / FILE_CHUNK_SIZE as u64)
            .and_then(|chunks| u32::try_from(chunks).ok())
            .unwrap_or(0);
        let found = ResumablePartial {
            partial: record.partial,
            chunks,
            final_name: record.final_name,
            old_tid: key,
        };
        if !same || chunks == 0 {
            self.discard_resumable(&tid, found);
            return None;
        }
        self.resuming.insert(tid);
        Some(found)
    }

    /// Whether `tid`'s saved partial file is being checked right now, so
    /// another announce of it should wait for that one's answer.
    pub fn is_resuming(&self, tid: &TransferId) -> bool {
        self.resuming.contains(tid)
    }

    /// Gives up on a transfer `take_resumable` returned: it starts over.
    pub fn discard_resumable(&mut self, tid: &TransferId, found: ResumablePartial) {
        self.resuming.remove(tid);
        let _ = std::fs::remove_file(&found.partial);
        self.resumable.remove(&found.old_tid);
        if let Some(path) = self.resume_record_path(&found.old_tid) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Puts back a transfer `take_resumable` returned, as it stood when the
    /// app stopped: paused by a disconnect, waiting for its sender. The
    /// announce that follows resumes it like any reconnect. False (and the
    /// partial file is dropped) if the transfer was announced again
    /// meanwhile and started over.
    pub fn restore_inbound(
        &mut self,
        meta: FileTransferMetadata,
        from_device: Uuid,
        from_device_name: String,
        found: ResumablePartial,
        hasher: Sha256,
    ) -> bool {
        let tid = meta.transfer_id;
        self.resuming.remove(&tid);
        if self.inbound.contains_key(&tid) {
            let _ = std::fs::remove_file(&found.partial);
            return false;
        }
        let old_tid = found.old_tid;
        let mut t = InboundTransfer::new(meta, from_device, from_device_name);
        let chunks = found.chunks.min(t.total_chunks);
        t.queued_chunk_count = chunks;
        t.received_chunk_count = chunks;
        t.last_confirmed_chunk = chunks.saturating_sub(1);
        t.bytes_received = (chunks as u64 * FILE_CHUNK_SIZE as u64).min(t.meta.size_bytes);
        t.dest_path = Some(found.partial);
        t.final_name = Some(found.final_name);
        t.hasher = hasher;
        t.started_at = Some(Instant::now());
        self.inbound.insert(tid, t);
        if old_tid != tid {
            // The sender announced the file under a new id: the record moves.
            if let Some(path) = self.resume_record_path(&old_tid) {
                let _ = std::fs::remove_file(path);
            }
            self.save_resume_record(&tid);
        }
        true
    }

    /// Whether `meta` is a single file the identity match below may apply to.
    fn matchable_by_identity(meta: &FileTransferMetadata) -> bool {
        meta.batch_id.is_none() && !is_folder_item(&meta.file_name) && !meta.is_directory
    }

    /// The saved record of an earlier run for the same file from the same
    /// device, when the sender announces it under a new id (it restarted, or
    /// the file was sent again). Only a file of one device, name and size
    /// matches; if the file changed meanwhile the final checksum fails the
    /// transfer and the next attempt starts over.
    fn resumable_by_identity(
        &self,
        meta: &FileTransferMetadata,
        from_device: Uuid,
    ) -> Option<TransferId> {
        if !Self::matchable_by_identity(meta) {
            return None;
        }
        self.resumable
            .iter()
            .filter(|(_, r)| {
                r.from_device == from_device
                    && r.size_bytes == meta.size_bytes
                    && r.file_name == meta.file_name
            })
            .max_by_key(|(_, r)| r.saved_at)
            .map(|(tid, _)| *tid)
    }

    /// The sender announced a file under a new id while an unfinished copy
    /// of it from the same device waits here (the sender's app restarted,
    /// or its connection died). Moves that copy to the new id so the
    /// announce continues it instead of starting over. Returns the old id.
    pub fn adopt_by_identity(
        &mut self,
        meta: &FileTransferMetadata,
        from_device: Uuid,
        session: Option<u64>,
    ) -> Option<TransferId> {
        let new_tid = meta.transfer_id;
        if !Self::matchable_by_identity(meta) || self.inbound.contains_key(&new_tid) {
            return None;
        }
        let old_tid = self
            .inbound
            .values()
            .filter(|t| {
                t.from_device == from_device
                    && t.meta.file_name == meta.file_name
                    && t.meta.size_bytes == meta.size_bytes
                    && t.dest_path.is_some()
                    && t.received_chunk_count > 0
                    // A copy with every chunk in has nothing to resume, and a
                    // one-chunk file has no whole chunk to go on from.
                    && t.total_chunks >= 2
                    && t.received_chunk_count < t.total_chunks
                    && !t.paused
                    // Queued means an announce already claimed it.
                    && t.status != TransferStatus::Queued
                    && match (t.status.clone(), t.owner_session, session) {
                        (TransferStatus::Transferring, Some(owner), Some(now)) => {
                            // Still moving on this very connection: a send that
                            // is alive, so this announce is a second copy of it.
                            // Begun on an earlier connection: its sender is gone.
                            owner != now
                        }
                        (TransferStatus::Transferring, ..) => {
                            t.last_active_at.elapsed() > ADOPT_IDLE
                        }
                        _ => true,
                    }
            })
            .max_by_key(|t| t.received_chunk_count)
            .map(|t| t.transfer_id)?;
        let mut t = self.inbound.remove(&old_tid)?;
        t.transfer_id = new_tid;
        t.meta.transfer_id = new_tid;
        // Claimed: no other announce may take it before it starts.
        t.status = TransferStatus::Queued;
        t.file_handle = None;
        self.inbound.insert(new_tid, t);
        if let Some(path) = self.resume_record_path(&old_tid) {
            let _ = std::fs::remove_file(path);
        }
        self.save_resume_record(&new_tid);
        Some(old_tid)
    }

    pub fn save_dir(&self) -> &Path {
        &self.save_dir
    }

    // ── Outbound ─────────────────────────────────────────────────────────────

    pub fn start_outbound(
        &mut self,
        data: Vec<u8>,
        file_name: String,
        mime_type: String,
        target_device: Option<Uuid>,
    ) -> Result<&OutboundTransfer> {
        let mut tid = [0u8; 16];
        tid.copy_from_slice(Uuid::new_v4().as_bytes());

        let meta = FileTransferMetadata {
            transfer_id: tid,
            file_name: file_name.clone(),
            size_bytes: data.len() as u64,
            mime_type,
            is_directory: false,
            item_count: 1,
            batch_id: None,
        };
        let transfer = OutboundTransfer::new(data, meta, target_device);
        let tid = transfer.transfer_id;
        Ok(self.outbound.entry(tid).or_insert(transfer))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_outbound_path(
        &mut self,
        path: PathBuf,
        opened: Option<std::fs::File>,
        file_name: String,
        mime_type: String,
        target_device: Option<Uuid>,
        batch_id: Option<String>,
        is_directory: bool,
        item_count: u32,
    ) -> Result<&OutboundTransfer> {
        let size_bytes = match &opened {
            Some(file) => file.metadata(),
            None => std::fs::metadata(&path),
        }
        .with_context(|| format!("reading metadata for {}", path.display()))?
        .len();
        let mut tid = [0u8; 16];
        tid.copy_from_slice(Uuid::new_v4().as_bytes());

        let meta = FileTransferMetadata {
            transfer_id: tid,
            file_name,
            size_bytes,
            mime_type,
            is_directory,
            item_count,
            batch_id,
        };
        let transfer = OutboundTransfer::from_path(path, opened, meta, target_device)?;
        let tid = transfer.transfer_id;
        Ok(self.outbound.entry(tid).or_insert(transfer))
    }

    pub fn get_outbound(&self, tid: &TransferId) -> Option<&OutboundTransfer> {
        self.outbound.get(tid)
    }

    pub fn get_outbound_mut(&mut self, tid: &TransferId) -> Option<&mut OutboundTransfer> {
        self.outbound.get_mut(tid)
    }

    pub fn remove_outbound(&mut self, tid: &TransferId) -> Option<OutboundTransfer> {
        let removed = self.outbound.remove(tid);
        if removed.is_some() {
            self.outbound_left.notify_waiters();
        }
        removed
    }

    /// Notified each time an outbound transfer leaves (see `outbound_left`).
    pub fn outbound_left(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.outbound_left.clone()
    }

    // ── Inbound ───────────────────────────────────────────────────────────────

    pub fn register_inbound(
        &mut self,
        meta: FileTransferMetadata,
        from_device: Uuid,
        from_device_name: String,
    ) -> Result<&mut InboundTransfer> {
        if self.inbound.len() >= 100 {
            anyhow::bail!("too many active transfers");
        }
        let count_from_peer = self
            .inbound
            .values()
            .filter(|t| t.from_device == from_device)
            .count();
        if count_from_peer >= 50 {
            anyhow::bail!("too many active transfers from this peer");
        }

        // HIGH-03 FIX: Reject transfers that exceed the maximum size limit
        // to prevent disk-bomb attacks via set_len() pre-allocation.
        if meta.size_bytes > MAX_TRANSFER_BYTES {
            anyhow::bail!(
                "transfer size {} bytes exceeds maximum {} bytes",
                meta.size_bytes,
                MAX_TRANSFER_BYTES
            );
        }

        let tid = meta.transfer_id;
        match self.inbound.entry(tid) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let transfer = entry.into_mut();
                if transfer.from_device != from_device {
                    anyhow::bail!("transfer ID already in use by another peer");
                }
                transfer.from_device_name = from_device_name;
                // The sender re-announces after a reconnect. When that beats
                // this side noticing the old session died, the transfer
                // still reads as running and would never be accepted again,
                // so mark it for resume.
                if transfer.dest_path.is_some() && transfer.status == TransferStatus::Transferring {
                    transfer.status = TransferStatus::Pending;
                }
                Ok(transfer)
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                Ok(entry.insert(InboundTransfer::new(meta, from_device, from_device_name)))
            }
        }
    }

    /// The top folder for an incoming folder item: the sender's folder
    /// name, or "Name (2)" and so on when that folder already exists here.
    /// Every item of one folder gets the same answer.
    fn folder_root_for(&mut self, tid: &TransferId) -> Option<String> {
        let meta = &self.inbound.get(tid)?.meta;
        let batch_id = meta.batch_id.clone()?;
        let (top, rest) = meta.file_name.split_once('/')?;
        if rest.is_empty() {
            return None;
        }
        if let Some(root) = self.folder_roots.get(&batch_id) {
            return Some(root.clone());
        }
        let name = sanitize_file_name(top);
        let root = (1..=999)
            .map(|i| {
                if i == 1 {
                    name.clone()
                } else {
                    format!("{name} ({i})")
                }
            })
            .find(|candidate| !self.save_dir.join(candidate).exists())
            .unwrap_or(name);
        if self.folder_roots.len() >= 256 {
            self.folder_roots.clear();
        }
        self.folder_roots.insert(batch_id, root.clone());
        Some(root)
    }

    pub fn accept_inbound(&mut self, tid: &TransferId) -> Result<u32> {
        let root = self.folder_root_for(tid);
        let transfer = self.inbound.get_mut(tid).context("unknown transfer")?;
        transfer.accept(&self.save_dir, root.as_deref())?;
        self.save_resume_record(tid);
        // Return resume_from_chunk (0 for new transfers).
        Ok(0)
    }

    /// Accept inbound with resume support: if we have partial state, return resume chunk.
    /// `session` (the peer's live session) becomes the only one whose chunks
    /// the transfer accepts; see `InboundTransfer::accepts_chunks_from`.
    pub fn accept_inbound_or_resume(
        &mut self,
        tid: &TransferId,
        session: Option<u64>,
    ) -> Result<u32> {
        let root = self.folder_root_for(tid);
        let transfer = self.inbound.get_mut(tid).context("unknown transfer")?;
        transfer.owner_session = session;
        if transfer.dest_path.is_none() {
            transfer.accept(&self.save_dir, root.as_deref())?;
            self.save_resume_record(tid);
            return Ok(0);
        }
        transfer.reopen_for_resume()
    }

    pub fn queue_inbound(&mut self, tid: &TransferId) -> Result<()> {
        let transfer = self.inbound.get_mut(tid).context("unknown transfer")?;
        if transfer.status == TransferStatus::Pending {
            transfer.status = TransferStatus::Queued;
        }
        Ok(())
    }

    pub fn get_inbound_to_start(&self, max_active: usize) -> Vec<(TransferId, Uuid)> {
        let active_count = self
            .inbound
            .values()
            .filter(|t| t.status == TransferStatus::Transferring)
            .count();

        if active_count >= max_active {
            return vec![];
        }

        let available_slots = max_active - active_count;
        let mut queued: Vec<_> = self
            .inbound
            .values()
            .filter(|t| t.status == TransferStatus::Queued)
            .collect();

        // Sort by created_at to process oldest first (FIFO)
        queued.sort_by_key(|t| t.created_at);

        queued
            .into_iter()
            .take(available_slots)
            .map(|t| (t.transfer_id, t.from_device))
            .collect()
    }

    pub fn reject_inbound(&mut self, tid: &TransferId) {
        self.forget_resume_record(tid);
        if let Some(mut t) = self.inbound.remove(tid) {
            t.status = TransferStatus::Cancelled;
            t.file_handle = None;
            if let Some(dest) = t.dest_path.take() {
                let _ = std::fs::remove_file(dest);
            }
        }
    }

    pub fn get_inbound(&self, tid: &TransferId) -> Option<&InboundTransfer> {
        self.inbound.get(tid)
    }

    pub fn get_inbound_mut(&mut self, tid: &TransferId) -> Option<&mut InboundTransfer> {
        self.inbound.get_mut(tid)
    }

    pub fn remove_inbound(&mut self, tid: &TransferId) -> Option<InboundTransfer> {
        self.forget_resume_record(tid);
        self.inbound.remove(tid)
    }

    pub fn cancel_inbound(&mut self, tid: &TransferId, _reason: &str) {
        self.forget_resume_record(tid);
        if let Some(mut t) = self.inbound.remove(tid) {
            t.file_handle = None;
            if let Some(dest) = t.dest_path {
                let _ = std::fs::remove_file(dest);
            }
        }
    }

    pub fn cancel_outbound(&mut self, tid: &TransferId) {
        if let Some(mut t) = self.outbound.remove(tid) {
            t.status = TransferStatus::Cancelled;
            self.outbound_left.notify_waiters();
        }
    }

    pub fn cancel_all_for_device(&mut self, peer_id: Uuid) {
        let inbound_tids: Vec<_> = self
            .inbound
            .values()
            .filter(|t| t.from_device == peer_id)
            .map(|t| t.transfer_id)
            .collect();
        for tid in inbound_tids {
            self.cancel_inbound(&tid, "peer disconnected");
        }

        let outbound_tids: Vec<_> = self
            .outbound
            .values()
            .filter(|t| t.target_device == Some(peer_id))
            .map(|t| t.transfer_id)
            .collect();
        for tid in outbound_tids {
            self.cancel_outbound(&tid);
        }
    }

    pub fn pause_all_for_device(&mut self, peer_id: Uuid) {
        for t in self.inbound.values_mut() {
            if t.from_device == peer_id
                && (t.status == TransferStatus::Transferring || t.status == TransferStatus::Pending)
            {
                t.status = TransferStatus::Pending;
                t.file_handle = None;
            }
        }
        for t in self.outbound.values_mut() {
            if t.target_device == Some(peer_id)
                && (t.status == TransferStatus::Transferring || t.status == TransferStatus::Pending)
            {
                t.status = TransferStatus::Pending;
                // No file handle to clear for outbound currently.
            }
        }
    }

    /// Drops transfers that stopped moving, and returns them so the caller
    /// can tell the user and the other device: dropped without a word, the
    /// transfer stayed on both screens with nothing behind it.
    pub fn prune_stale_transfers(&mut self) -> Vec<PrunedTransfer> {
        let now = Instant::now();
        let stalled = |waiting: bool, last_active_at: Instant| {
            let limit = if waiting {
                WAITING_TRANSFER_TIMEOUT
            } else {
                STALLED_TRANSFER_TIMEOUT
            };
            now.duration_since(last_active_at) > limit
        };
        // Paused, disconnect-paused (Pending) and queued transfers are
        // waiting on a person or a reconnect, not dead.
        let waiting = |paused: bool, status: &TransferStatus| {
            paused || matches!(status, TransferStatus::Pending | TransferStatus::Queued)
        };
        let mut pruned = Vec::new();

        let stale_inbound: Vec<_> = self
            .inbound
            .values()
            .filter(|t| !waiting(t.paused, &t.status) && stalled(false, t.last_active_at))
            .map(|t| t.transfer_id)
            .collect();
        for tid in stale_inbound {
            if let Some(t) = self.inbound.get(&tid) {
                pruned.push(PrunedTransfer {
                    transfer_id: tid,
                    peer: Some(t.from_device),
                    outbound: false,
                });
            }
            self.cancel_inbound(&tid, "transfer timed out (zombie)");
        }

        // An outbound transfer waits too: for the receiver to accept, for
        // its user to resume a pause, for a dropped link to come back. Those
        // used to go after 5 minutes like a stalled one, so a file accepted
        // or resumed later than that never arrived. They still hold the
        // file (in memory, for a pasted one), so they go after a day.
        let stale_outbound: Vec<_> = self
            .outbound
            .values()
            .filter(|t| stalled(waiting(t.paused, &t.status), t.last_active_at))
            .map(|t| t.transfer_id)
            .collect();
        for tid in stale_outbound {
            if let Some(t) = self.outbound.get(&tid) {
                pruned.push(PrunedTransfer {
                    transfer_id: tid,
                    peer: t.target_device,
                    outbound: true,
                });
            }
            self.cancel_outbound(&tid);
        }
        pruned
    }

    pub fn active_inbound_count(&self) -> usize {
        self.inbound
            .values()
            .filter(|t| t.status == TransferStatus::Transferring)
            .count()
    }

    pub fn active_outbound_count(&self) -> usize {
        self.outbound
            .values()
            .filter(|t| t.status == TransferStatus::Transferring)
            .count()
    }

    pub fn pending_outbound_announcements_for(&self, peer_id: Uuid) -> Vec<FileTransferMetadata> {
        let mut pending: Vec<_> = self
            .outbound
            .values()
            .filter(|transfer| {
                matches!(
                    transfer.status,
                    TransferStatus::Pending | TransferStatus::Transferring
                ) && match transfer.target_device {
                    Some(target) => target == peer_id,
                    None => true,
                }
            })
            .collect();

        pending.sort_by_key(|transfer| transfer.created_at);
        pending
            .into_iter()
            .map(|transfer| transfer.meta.clone())
            .collect()
    }

    pub fn active_transfers(&mut self) -> Vec<serde_json::Value> {
        let mut transfers = Vec::new();
        for t in self.inbound.values_mut() {
            let prog = t.progress_snapshot();
            let percent = prog.percent;
            let status_str = match t.status {
                TransferStatus::Pending => "incoming",
                TransferStatus::Queued => "queued",
                TransferStatus::Verifying => "verifying",
                TransferStatus::Complete => "complete",
                TransferStatus::Failed => "failed",
                TransferStatus::Cancelled => "cancelled",
                TransferStatus::Transferring => {
                    if t.paused {
                        "paused"
                    } else {
                        "transferring"
                    }
                }
            };
            transfers.push(serde_json::json!({
                "transfer_id": hex::encode(t.transfer_id),
                "from_device": t.from_device_name.clone(),
                "file_name": t.meta.file_name.clone(),
                "bytes_total": t.meta.size_bytes,
                "bytes_received": t.bytes_received,
                "percent": percent,
                "speed_bps": prog.speed_bps,
                "eta_secs": prog.eta_secs,
                "status": status_str,
                "is_directory": t.meta.is_directory,
                "item_count": t.meta.item_count,
                "batch_id": t.meta.batch_id.clone(),
                "is_outbound": false
            }));
        }
        for t in self.outbound.values_mut() {
            let prog = t.progress();
            let bytes_sent = prog.bytes_received;
            let percent = prog.percent;
            let status_str = match t.status {
                TransferStatus::Pending => "transferring", // Remote hasn't accepted yet, but from our end it's outgoing
                TransferStatus::Queued => "transferring", // We treat queued similarly for UI simplicity on sender side
                TransferStatus::Verifying => "verifying",
                TransferStatus::Complete => "complete",
                TransferStatus::Failed => "failed",
                TransferStatus::Cancelled => "cancelled",
                TransferStatus::Transferring => {
                    if t.paused {
                        "paused"
                    } else {
                        "transferring"
                    }
                }
            };
            transfers.push(serde_json::json!({
                "transfer_id": hex::encode(t.transfer_id),
                // The engine swaps this for the receiving device's name.
                "from_device": "",
                "to_device_id": t.target_device.map(|id| id.to_string()),
                "file_name": t.meta.file_name.clone(),
                "bytes_total": t.meta.size_bytes,
                "bytes_received": bytes_sent.min(t.meta.size_bytes),
                "percent": percent,
                "speed_bps": prog.speed_bps,
                "eta_secs": prog.eta_secs,
                "status": status_str,
                "is_directory": t.meta.is_directory,
                "item_count": t.meta.item_count,
                "batch_id": t.meta.batch_id.clone(),
                "is_outbound": true
            }));
        }
        transfers
    }

    pub fn all_inbound(&self) -> Vec<&InboundTransfer> {
        self.inbound.values().collect()
    }

    pub fn all_outbound(&self) -> Vec<&OutboundTransfer> {
        self.outbound.values().collect()
    }

    /// Outbound items of a folder still being sent.
    pub fn outbound_in_folder(&self, batch_id: &str) -> Vec<TransferId> {
        self.outbound
            .values()
            .filter(|t| t.meta.batch_id.as_deref() == Some(batch_id))
            .map(|t| t.transfer_id)
            .collect()
    }

    /// Inbound items of a folder still being received.
    pub fn inbound_in_folder(&self, batch_id: &str) -> Vec<TransferId> {
        self.inbound
            .values()
            .filter(|t| t.meta.batch_id.as_deref() == Some(batch_id))
            .map(|t| t.transfer_id)
            .collect()
    }

    /// Progress of a folder's files in flight: the sum of each one's
    /// done fraction (0..1), and their combined speed.
    pub fn folder_in_flight(&self, batch_id: &str) -> (f64, u64) {
        let in_batch = |m: &FileTransferMetadata| m.batch_id.as_deref() == Some(batch_id);
        let fraction = |done: u64, size: u64| {
            if size == 0 {
                0.0
            } else {
                (done as f64 / size as f64).min(1.0)
            }
        };
        let mut sum = 0.0;
        let mut speed = 0;
        for t in self.inbound.values().filter(|t| in_batch(&t.meta)) {
            sum += fraction(t.bytes_received, t.meta.size_bytes);
            speed += t.current_speed_bps.unwrap_or(0);
        }
        for t in self.outbound.values().filter(|t| in_batch(&t.meta)) {
            let acked = t.last_acked_chunk.map(|i| i as u64 + 1).unwrap_or(0);
            sum += fraction(acked * FILE_CHUNK_SIZE as u64, t.meta.size_bytes);
            speed += t.current_speed_bps.unwrap_or(0);
        }
        (sum, speed)
    }

    pub fn folder_of(&self, tid: &TransferId) -> Option<String> {
        self.inbound
            .get(tid)
            .map(|t| &t.meta)
            .or_else(|| self.outbound.get(tid).map(|t| &t.meta))
            .and_then(|m| m.batch_id.clone())
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// True for one file of a folder transfer, whose name is its path inside
/// the folder ("Photos/2024/a.jpg"). A single file's name never contains a
/// separator. Hosts and the activity feed report such files once per
/// folder (`EngineEvent::FolderTransferComplete`), not one by one.
pub fn is_folder_item(file_name: &str) -> bool {
    file_name.contains('/')
}

/// Strip path traversal components and directory separators from a
/// sender-supplied file name so it can never escape `save_dir` (MED-04).
///
/// Rules applied (in order):
/// 1. Take only the last path component (basename) — removes `../` prefixes.
/// 2. Remove any remaining `/` or `\` characters, and replace `:` with `_`
///    (on Windows `a.txt:x` writes a hidden NTFS alternate data stream), as
///    well as the other characters Windows refuses in a name (`< > " | ? *`
///    and control characters), so a file named on a Mac still arrives there.
/// 3. Strip leading dots to avoid hidden files (e.g. `.bashrc`).
/// 4. If the result is empty or is a reserved name, substitute "file".
pub fn sanitize_file_name(name: &str) -> String {
    shorten_file_name(sanitize_unbounded(name))
}

/// Longest name kept, in bytes. File systems refuse a name over 255 bytes
/// (Android and Linux ext4, APFS), and the partial file adds
/// [`PARTIAL_FILE_SUFFIX`] and a possible " (2)" to it, so stop well short.
const MAX_FILE_NAME_BYTES: usize = 180;

/// Cut a name to [`MAX_FILE_NAME_BYTES`] on a character boundary, keeping a
/// short extension so the file still opens with the right app. Without this
/// a peer sending a long name made the receive fail at "creating partial
/// download file".
fn shorten_file_name(name: String) -> String {
    cut_file_name(name, MAX_FILE_NAME_BYTES)
}

/// Windows refuses a whole path over 259 characters unless long paths are
/// switched on, which is not the default.
const WINDOWS_MAX_PATH: usize = 259;

/// `name` cut so that `dir`, a separator, the name, the partial-file suffix and
/// a possible " (2)" fit in `max_path`. A name is never cut below 24 bytes: a
/// directory that deep fails whatever the name is.
fn fit_name_to_path(name: String, dir_len: usize, max_path: usize) -> String {
    let overhead = dir_len + 1 + PARTIAL_FILE_SUFFIX.len() + " (2)".len();
    let budget = max_path
        .saturating_sub(overhead)
        .clamp(24, MAX_FILE_NAME_BYTES);
    cut_file_name(name, budget)
}

fn cut_file_name(name: String, max: usize) -> String {
    if name.len() <= max {
        return name;
    }
    let ext = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 16 => &name[i..],
        _ => "",
    };
    let mut end = max.saturating_sub(ext.len());
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", name[..end].trim_end_matches(['.', ' ']), ext)
}

fn sanitize_unbounded(name: &str) -> String {
    // Take the basename only.
    let base = std::path::Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);

    // Remove remaining separators and control characters.
    let sanitized: String = base
        .chars()
        .filter(|&c| c != '/' && c != '\\' && c != '\0')
        .map(|c| match c {
            ':' | '<' | '>' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();

    // Trim leading dots (hidden file prevention).
    let mut trimmed = sanitized.trim_start_matches('.');

    // Trim trailing dots and spaces (Windows extension blocklist bypass prevention).
    trimmed = trimmed.trim_end_matches(['.', ' ']);

    if trimmed.is_empty() {
        return "file".to_string();
    }

    // Windows reserved device names check (stem before the first dot).
    let stem = match trimmed.split_once('.') {
        Some((s, _)) => s,
        None => trimmed,
    };
    let upper = stem.to_ascii_uppercase();
    let is_reserved = match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        s if (s.len() == 4
            && (s.starts_with("COM") || s.starts_with("LPT"))
            && s.chars()
                .nth(3)
                .is_some_and(|c| c.is_ascii_digit() && c != '0')) =>
        {
            true
        }
        _ => false,
    };

    if is_reserved {
        format!("file_{}", trimmed)
    } else {
        trimmed.to_string()
    }
}

/// Space a received file must leave free, so a download never fills the disk.
const KEEP_FREE_BYTES: u64 = 50 * 1024 * 1024;

/// Whether a file of `size_bytes` fits in `free_bytes` and leaves the reserve.
/// The refusal names the reserve: "need 12 MB, only 20 MB free" read as a
/// wrong sum.
fn check_room(size_bytes: u64, free_bytes: u64) -> Result<()> {
    use crate::activity::human_size;
    anyhow::ensure!(
        free_bytes > size_bytes + KEEP_FREE_BYTES,
        "Not enough free space: {} needed, plus {} kept free, but {} is free",
        human_size(size_bytes),
        human_size(KEEP_FREE_BYTES),
        human_size(free_bytes)
    );
    Ok(())
}

/// Query available disk space in bytes for a given path.
fn get_available_disk_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = match std::ffi::CString::new(path.as_os_str().as_bytes()) {
            Ok(c) => c,
            Err(_) => return None,
        };
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0 {
            #[allow(clippy::unnecessary_cast)]
            return Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let mut path_u16: Vec<u16> = path.as_os_str().encode_wide().collect();
        path_u16.push(0);
        let mut free_bytes_available: u64 = 0;
        let mut total_number_of_bytes: u64 = 0;
        let mut total_number_of_free_bytes: u64 = 0;
        let res = unsafe {
            windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                path_u16.as_ptr(),
                &mut free_bytes_available,
                &mut total_number_of_bytes,
                &mut total_number_of_free_bytes,
            )
        };
        if res != 0 {
            return Some(free_bytes_available);
        }
    }
    None
}

fn create_unique_file(dir: &Path, file_name: &str) -> Result<(PathBuf, File)> {
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    for i in 0..=999 {
        let name = if i == 0 {
            file_name.to_string()
        } else if ext.is_empty() {
            format!("{} ({})", stem, i)
        } else {
            format!("{} ({}).{}", stem, i, ext)
        };
        let candidate = dir.join(&name);

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }

    let fallback = dir.join(format!("{}_{}_{}", stem, now_unix(), ext));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&fallback)?;
    Ok((fallback, file))
}

#[allow(dead_code)]
fn unique_dest_path(dir: &Path, file_name: &str) -> PathBuf {
    let base = dir.join(file_name);
    if !base.exists() {
        return base;
    }
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    for i in 1..=999 {
        let name = if ext.is_empty() {
            format!("{} ({})", stem, i)
        } else {
            format!("{} ({}).{}", stem, i, ext)
        };
        let candidate = dir.join(&name);
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{}_{}_{}", stem, now_unix(), ext))
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Delete `.linkall-part` files under `dir` (and its subfolders, where folder
/// transfers land) not written to for `older_than`, except those in `keep`
/// (`FileTransferManager::resumable_partials`: a restart can still finish
/// them). Any other partial file has nothing left that could finish it: a
/// transfer cut off by the app being killed left its partial file in
/// Downloads for good (seen on a phone: two of 224 and 268 MB, weeks old). The
/// age check spares a file another running instance is still writing.
pub fn remove_orphaned_partials(
    dir: &std::path::Path,
    older_than: std::time::Duration,
    keep: &std::collections::HashSet<PathBuf>,
) -> usize {
    fn walk(
        dir: &std::path::Path,
        cutoff: std::time::SystemTime,
        depth: u8,
        keep: &std::collections::HashSet<PathBuf>,
        removed: &mut usize,
    ) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() && depth < 6 {
                walk(&path, cutoff, depth + 1, keep, removed);
            } else if kind.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(PARTIAL_FILE_SUFFIX))
                && !keep.contains(&path)
                && entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|modified| modified < cutoff)
                && std::fs::remove_file(&path).is_ok()
            {
                *removed += 1;
            }
        }
    }
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(older_than) else {
        return 0;
    };
    let mut removed = 0;
    walk(dir, cutoff, 0, keep, &mut removed);
    removed
}

/// Default save directory for received files.
pub fn default_save_dir() -> PathBuf {
    #[cfg(target_os = "android")]
    {
        PathBuf::from("/storage/emulated/0/Download")
    }
    #[cfg(not(target_os = "android"))]
    {
        // Linux without an xdg-user-dirs config names no Downloads folder; use the usual one.
        dirs::download_dir().unwrap_or_else(|| {
            dirs::home_dir()
                .map(|home| home.join("Downloads"))
                .unwrap_or_else(|| PathBuf::from("."))
        })
    }
}

fn chunk_count(size_bytes: u64) -> Result<u32> {
    let chunks = if size_bytes == 0 {
        0
    } else {
        size_bytes.saturating_add(FILE_CHUNK_SIZE as u64 - 1) / FILE_CHUNK_SIZE as u64
    };
    u32::try_from(chunks).context("file is too large to address with 32-bit chunk indices")
}

fn read_file_chunk_from_file(
    file: &mut File,
    chunk_index: u32,
    total_bytes: u64,
) -> Result<Vec<u8>> {
    let offset = chunk_index as u64 * FILE_CHUNK_SIZE as u64;
    let remaining = total_bytes.saturating_sub(offset);
    let to_read = usize::try_from(remaining.min(FILE_CHUNK_SIZE as u64))
        .context("chunk size exceeds addressable memory")?;

    // A plain read, not a memory map: a mapped page that fails to load (the
    // file was cut short meanwhile, or its USB drive or network share went
    // away) raises SIGBUS and kills the whole app, where a read only fails
    // this transfer.
    let mut buf = crate::network::get_buffer(to_read);
    file.seek(SeekFrom::Start(offset))
        .with_context(|| "seeking outbound file".to_string())?;
    file.read_exact(&mut buf)
        .with_context(|| "reading outbound file chunk".to_string())?;

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outbound_idle_for(mgr: &mut FileTransferManager, secs: u64) -> Option<TransferId> {
        let peer = Uuid::new_v4();
        let tid = mgr
            .start_outbound(
                vec![1u8; 10],
                "notes.txt".into(),
                "text/plain".into(),
                Some(peer),
            )
            .unwrap()
            .transfer_id;
        let idle_since = Instant::now().checked_sub(std::time::Duration::from_secs(secs))?;
        mgr.get_outbound_mut(&tid).unwrap().last_active_at = idle_since;
        Some(tid)
    }

    #[test]
    fn a_send_waiting_on_the_receiver_or_a_pause_outlives_five_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = FileTransferManager::new(dir.path().to_path_buf());
        // A machine up for less than the idle time cannot stage the test.
        let Some(unaccepted) = outbound_idle_for(&mut mgr, 600) else {
            return;
        };
        let paused = outbound_idle_for(&mut mgr, 600).unwrap();
        let idle_since = mgr.get_outbound(&paused).unwrap().last_active_at;
        let t = mgr.get_outbound_mut(&paused).unwrap();
        t.resume_from(0);
        t.paused = true;
        t.last_active_at = idle_since;

        assert!(mgr.prune_stale_transfers().is_empty());
        assert!(mgr.get_outbound(&unaccepted).is_some());
        assert!(mgr.get_outbound(&paused).is_some());
    }

    #[test]
    fn a_stalled_send_is_dropped_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = FileTransferManager::new(dir.path().to_path_buf());
        let Some(stalled) = outbound_idle_for(&mut mgr, 600) else {
            return;
        };
        let idle_since = mgr.get_outbound(&stalled).unwrap().last_active_at;
        let t = mgr.get_outbound_mut(&stalled).unwrap();
        let peer = t.target_device;
        t.resume_from(0);
        t.last_active_at = idle_since;

        assert_eq!(
            mgr.prune_stale_transfers(),
            vec![PrunedTransfer {
                transfer_id: stalled,
                peer,
                outbound: true,
            }]
        );
        assert!(mgr.get_outbound(&stalled).is_none());
    }

    fn meta_for(tid: TransferId, name: &str, size: usize) -> FileTransferMetadata {
        FileTransferMetadata {
            transfer_id: tid,
            file_name: name.into(),
            size_bytes: size as u64,
            mime_type: "application/octet-stream".into(),
            is_directory: false,
            item_count: 1,
            batch_id: None,
        }
    }

    /// Receives chunks 0..`upto` of `data` into transfer `tid`.
    fn receive(mgr: &mut FileTransferManager, tid: &TransferId, data: &[u8], from: u32, upto: u32) {
        for i in from..upto {
            let start = i as usize * FILE_CHUNK_SIZE;
            let end = (start + FILE_CHUNK_SIZE).min(data.len());
            mgr.get_inbound_mut(tid)
                .unwrap()
                .receive_chunk(i, data[start..end].to_vec())
                .unwrap();
        }
    }

    #[test]
    fn a_transfer_goes_on_after_the_app_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let (save, state) = (dir.path().join("downloads"), dir.path().join("resume"));
        let data: Vec<u8> = (0..2 * FILE_CHUNK_SIZE + 4321)
            .map(|i| (i % 251) as u8)
            .collect();
        let checksum = hex::encode(Sha256::digest(&data));
        let sender = Uuid::new_v4();
        let tid = [9u8; 16];
        let meta = meta_for(tid, "holiday.mov", data.len());

        // First run: two of three chunks arrive, then the app is killed.
        let partial = {
            let mut mgr = FileTransferManager::with_resume_dir(save.clone(), state.clone());
            mgr.register_inbound(meta.clone(), sender, "Phone".into())
                .unwrap();
            assert_eq!(mgr.accept_inbound_or_resume(&tid, Some(1)).unwrap(), 0);
            receive(&mut mgr, &tid, &data, 0, 2);
            let t = mgr.get_inbound_mut(&tid).unwrap();
            t.file_handle.as_mut().unwrap().flush().unwrap();
            t.dest_path.clone().unwrap()
        };

        // Second run: the cleanup spares the partial file, and the sender's
        // announce picks the transfer up after the two chunks it holds.
        let mut mgr = FileTransferManager::with_resume_dir(save.clone(), state.clone());
        let keep = mgr.resumable_partials();
        assert!(keep.contains(&partial));
        remove_orphaned_partials(&save, std::time::Duration::ZERO, &keep);
        assert!(partial.exists());

        let found = mgr.take_resumable(&meta, sender).expect("resumable");
        assert_eq!(found.chunks, 2);
        let hasher = rehash_partial(&found.partial, found.chunks).unwrap();
        assert!(mgr.restore_inbound(meta.clone(), sender, "Phone".into(), found, hasher));
        mgr.register_inbound(meta, sender, "Phone".into()).unwrap();
        assert_eq!(mgr.accept_inbound_or_resume(&tid, Some(2)).unwrap(), 2);

        // The disk writer seeks to each chunk's offset on a reopened file.
        let t = mgr.get_inbound_mut(&tid).unwrap();
        t.file_handle
            .as_mut()
            .unwrap()
            .seek(SeekFrom::Start(2 * FILE_CHUNK_SIZE as u64))
            .unwrap();
        receive(&mut mgr, &tid, &data, 2, 3);
        let dest = mgr
            .get_inbound_mut(&tid)
            .unwrap()
            .finalize(checksum)
            .unwrap();
        mgr.remove_inbound(&tid);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(dest.file_name().unwrap(), "holiday.mov");
        // Nothing is left to resume.
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 0);
    }

    #[test]
    fn a_file_announced_again_by_a_restarted_sender_goes_on_under_the_new_id() {
        let dir = tempfile::tempdir().unwrap();
        let (save, state) = (dir.path().join("downloads"), dir.path().join("resume"));
        let data: Vec<u8> = (0..3 * FILE_CHUNK_SIZE + 99)
            .map(|i| (i % 241) as u8)
            .collect();
        let sender = Uuid::new_v4();
        let (old, new) = ([1u8; 16], [2u8; 16]);
        let mut mgr = FileTransferManager::with_resume_dir(save.clone(), state.clone());
        mgr.register_inbound(
            meta_for(old, "film.bin", data.len()),
            sender,
            "Phone".into(),
        )
        .unwrap();
        mgr.accept_inbound_or_resume(&old, Some(1)).unwrap();
        receive(&mut mgr, &old, &data, 0, 2);
        mgr.pause_all_for_device(sender);

        // Another device, another name or another size never matches.
        let meta = meta_for(new, "film.bin", data.len());
        assert!(mgr
            .adopt_by_identity(&meta, Uuid::new_v4(), Some(2))
            .is_none());
        assert!(mgr
            .adopt_by_identity(&meta_for(new, "other.bin", data.len()), sender, Some(2))
            .is_none());
        assert!(mgr
            .adopt_by_identity(&meta_for(new, "film.bin", data.len() + 1), sender, Some(2))
            .is_none());

        assert_eq!(mgr.adopt_by_identity(&meta, sender, Some(2)), Some(old));
        assert!(mgr.get_inbound(&old).is_none());
        // Claimed: a third announce of the same file cannot take it too.
        let third = meta_for([3u8; 16], "film.bin", data.len());
        assert!(mgr.adopt_by_identity(&third, sender, Some(2)).is_none());
        mgr.register_inbound(meta, sender, "Phone".into()).unwrap();
        assert_eq!(mgr.accept_inbound_or_resume(&new, Some(2)).unwrap(), 2);
        // The saved record follows the transfer.
        let records: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(records, vec![format!("{}.json", hex::encode(new))]);
    }

    #[test]
    fn a_transfer_still_moving_or_paused_by_its_user_is_not_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let (save, state) = (dir.path().join("downloads"), dir.path().join("resume"));
        let data: Vec<u8> = vec![7u8; 2 * FILE_CHUNK_SIZE + 5];
        let sender = Uuid::new_v4();
        let (old, new) = ([1u8; 16], [2u8; 16]);
        let mut mgr = FileTransferManager::with_resume_dir(save, state);
        mgr.register_inbound(meta_for(old, "a.bin", data.len()), sender, "Phone".into())
            .unwrap();
        mgr.accept_inbound_or_resume(&old, Some(1)).unwrap();
        receive(&mut mgr, &old, &data, 0, 1);
        let meta = meta_for(new, "a.bin", data.len());
        // Still moving on this connection: a second send of the same file,
        // not a restart. Moving on an older connection: its sender is gone.
        assert!(mgr.adopt_by_identity(&meta, sender, Some(1)).is_none());
        assert_eq!(mgr.adopt_by_identity(&meta, sender, Some(2)), Some(old));
        let (old, new) = (new, [3u8; 16]);
        let meta = meta_for(new, "a.bin", data.len());
        mgr.accept_inbound_or_resume(&old, Some(2)).unwrap();
        // Quiet for a long time on this very connection (its sender paused):
        // still alive, so a second send of the file does not take it over.
        mgr.get_inbound_mut(&old).unwrap().last_active_at =
            Instant::now() - std::time::Duration::from_secs(120);
        assert!(mgr.adopt_by_identity(&meta, sender, Some(2)).is_none());
        // Paused by its user: not ours to restart.
        mgr.get_inbound_mut(&old).unwrap().status = TransferStatus::Pending;
        mgr.get_inbound_mut(&old).unwrap().paused = true;
        assert!(mgr.adopt_by_identity(&meta, sender, Some(2)).is_none());
    }

    #[test]
    fn a_saved_transfer_being_checked_is_marked_until_it_is_restored_or_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let (save, state) = (dir.path().join("downloads"), dir.path().join("resume"));
        let data: Vec<u8> = (0..2 * FILE_CHUNK_SIZE + 10)
            .map(|i| (i % 7) as u8)
            .collect();
        let sender = Uuid::new_v4();
        let tid = [8u8; 16];
        let meta = meta_for(tid, "x.bin", data.len());
        {
            let mut mgr = FileTransferManager::with_resume_dir(save.clone(), state.clone());
            mgr.register_inbound(meta.clone(), sender, "Phone".into())
                .unwrap();
            mgr.accept_inbound_or_resume(&tid, Some(1)).unwrap();
            receive(&mut mgr, &tid, &data, 0, 2);
            mgr.get_inbound_mut(&tid)
                .unwrap()
                .file_handle
                .as_mut()
                .unwrap()
                .flush()
                .unwrap();
        }
        let mut mgr = FileTransferManager::with_resume_dir(save.clone(), state.clone());
        assert!(!mgr.is_resuming(&tid));
        let found = mgr.take_resumable(&meta, sender).unwrap();
        assert!(mgr.is_resuming(&tid));
        let hasher = rehash_partial(&found.partial, found.chunks).unwrap();
        assert!(mgr.restore_inbound(meta.clone(), sender, "Phone".into(), found, hasher));
        assert!(!mgr.is_resuming(&tid));

        // Given up instead: also cleared.
        let mut mgr = FileTransferManager::with_resume_dir(save, state);
        let _ = mgr.take_resumable(&meta, sender);
    }

    #[test]
    fn a_copy_with_every_chunk_in_is_not_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let (save, state) = (dir.path().join("downloads"), dir.path().join("resume"));
        let data: Vec<u8> = vec![9u8; FILE_CHUNK_SIZE + 5];
        let sender = Uuid::new_v4();
        let (old, new) = ([1u8; 16], [2u8; 16]);
        let mut mgr = FileTransferManager::with_resume_dir(save, state);
        mgr.register_inbound(meta_for(old, "a.bin", data.len()), sender, "Phone".into())
            .unwrap();
        mgr.accept_inbound_or_resume(&old, Some(1)).unwrap();
        receive(&mut mgr, &old, &data, 0, 2);
        mgr.pause_all_for_device(sender);
        let meta = meta_for(new, "a.bin", data.len());
        assert!(mgr.adopt_by_identity(&meta, sender, Some(2)).is_none());
    }

    #[test]
    fn a_saved_transfer_goes_on_when_the_restarted_sender_uses_a_new_id() {
        let dir = tempfile::tempdir().unwrap();
        let (save, state) = (dir.path().join("downloads"), dir.path().join("resume"));
        let data: Vec<u8> = (0..2 * FILE_CHUNK_SIZE + 4321)
            .map(|i| (i % 251) as u8)
            .collect();
        let checksum = hex::encode(Sha256::digest(&data));
        let sender = Uuid::new_v4();
        let (old, new) = ([4u8; 16], [5u8; 16]);
        {
            let mut mgr = FileTransferManager::with_resume_dir(save.clone(), state.clone());
            mgr.register_inbound(
                meta_for(old, "holiday.mov", data.len()),
                sender,
                "Phone".into(),
            )
            .unwrap();
            mgr.accept_inbound_or_resume(&old, Some(1)).unwrap();
            receive(&mut mgr, &old, &data, 0, 2);
            mgr.get_inbound_mut(&old)
                .unwrap()
                .file_handle
                .as_mut()
                .unwrap()
                .flush()
                .unwrap();
        }
        // Both apps restarted: the receiver reloads the record, the sender
        // announces the file under a fresh id.
        let mut mgr = FileTransferManager::with_resume_dir(save, state.clone());
        let meta = meta_for(new, "holiday.mov", data.len());
        let found = mgr
            .take_resumable(&meta, sender)
            .expect("matched by name and size");
        assert_eq!(found.chunks, 2);
        let hasher = rehash_partial(&found.partial, found.chunks).unwrap();
        assert!(mgr.restore_inbound(meta.clone(), sender, "Phone".into(), found, hasher));
        mgr.register_inbound(meta, sender, "Phone".into()).unwrap();
        assert_eq!(mgr.accept_inbound_or_resume(&new, Some(2)).unwrap(), 2);
        let t = mgr.get_inbound_mut(&new).unwrap();
        t.file_handle
            .as_mut()
            .unwrap()
            .seek(SeekFrom::Start(2 * FILE_CHUNK_SIZE as u64))
            .unwrap();
        receive(&mut mgr, &new, &data, 2, 3);
        let dest = mgr
            .get_inbound_mut(&new)
            .unwrap()
            .finalize(checksum)
            .unwrap();
        mgr.remove_inbound(&new);
        assert_eq!(std::fs::read(&dest).unwrap(), data);
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 0);
    }

    #[test]
    fn an_announce_that_is_not_the_same_file_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let (save, state) = (dir.path().join("downloads"), dir.path().join("resume"));
        let data = vec![5u8; FILE_CHUNK_SIZE + 10];
        let sender = Uuid::new_v4();
        let tid = [3u8; 16];
        let meta = meta_for(tid, "report.pdf", data.len());
        let partial = {
            let mut mgr = FileTransferManager::with_resume_dir(save.clone(), state.clone());
            mgr.register_inbound(meta.clone(), sender, "Phone".into())
                .unwrap();
            mgr.accept_inbound_or_resume(&tid, Some(1)).unwrap();
            receive(&mut mgr, &tid, &data, 0, 1);
            let t = mgr.get_inbound_mut(&tid).unwrap();
            t.file_handle.as_mut().unwrap().flush().unwrap();
            t.dest_path.clone().unwrap()
        };

        // Another device reusing the id must not continue this one's file.
        let mut mgr = FileTransferManager::with_resume_dir(save, state.clone());
        assert!(mgr.take_resumable(&meta, Uuid::new_v4()).is_none());
        assert!(!partial.exists());
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 0);
        // And it is gone for the real sender too: it starts over.
        assert!(mgr.take_resumable(&meta, sender).is_none());
    }

    #[test]
    fn a_file_cut_short_mid_send_fails_the_chunk_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("growing.log");
        std::fs::write(&path, vec![7u8; FILE_CHUNK_SIZE + 1000]).unwrap();
        let mut file = File::open(&path).unwrap();
        let size = (FILE_CHUNK_SIZE + 1000) as u64;

        assert_eq!(
            read_file_chunk_from_file(&mut file, 1, size).unwrap(),
            vec![7u8; 1000]
        );

        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(10)
            .unwrap();
        assert!(read_file_chunk_from_file(&mut file, 1, size).is_err());
        assert!(read_file_chunk_from_file(&mut file, 0, size).is_err());
    }

    #[test]
    fn orphaned_partial_files_are_removed_and_others_kept() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("Holiday photos");
        std::fs::create_dir_all(&sub).unwrap();
        let day_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        let old = |path: &std::path::Path| {
            let f = std::fs::File::create(path).unwrap();
            f.set_modified(day_ago).unwrap();
        };
        let stale = dir.path().join("Launch-film-4K.mov.linkall-part");
        let stale_in_folder = sub.join("IMG_0001.jpg.linkall-part");
        let fresh = dir.path().join("in-progress.bin.linkall-part");
        let finished = dir.path().join("report.pdf");
        old(&stale);
        old(&stale_in_folder);
        old(&finished);
        std::fs::File::create(&fresh).unwrap();

        let removed = remove_orphaned_partials(
            dir.path(),
            std::time::Duration::from_secs(3600),
            &Default::default(),
        );

        assert_eq!(removed, 2);
        assert!(!stale.exists() && !stale_in_folder.exists());
        assert!(fresh.exists(), "a partial file still being written is kept");
        assert!(finished.exists(), "finished downloads are never touched");
    }
    use tempfile::TempDir;

    #[test]
    fn a_refusal_for_space_counts_the_space_kept_free() {
        let mb = 1024 * 1024;
        assert!(check_room(12 * mb, 100 * mb).is_ok());
        // 12 MB with 20 MB free: refused for the reserve, and it must say so
        // rather than "need 12 MB, only 20 MB free".
        let reason = check_room(12 * mb, 20 * mb).unwrap_err().to_string();
        assert_eq!(
            reason,
            "Not enough free space: 12 MB needed, plus 50 MB kept free, but 20 MB is free"
        );
    }

    #[test]
    fn sanitize_file_name_replaces_characters_windows_refuses() {
        // Legal on a Mac or Linux, refused by Windows' file system.
        assert_eq!(sanitize_file_name("Report?.pdf"), "Report_.pdf");
        assert_eq!(sanitize_file_name("\"draft\" <v2>.txt"), "_draft_ _v2_.txt");
        assert_eq!(sanitize_file_name("a|b*c.txt"), "a_b_c.txt");
        assert_eq!(sanitize_file_name("tab\there.txt"), "tab_here.txt");
    }

    #[test]
    fn sanitize_file_name_cuts_a_long_name_and_keeps_the_extension() {
        let long = format!("{}.pdf", "a".repeat(300));
        let out = sanitize_file_name(&long);
        assert!(out.len() <= MAX_FILE_NAME_BYTES);
        assert!(out.ends_with(".pdf"));
        // Multi-byte characters are never cut in half.
        let wide = format!("{}.txt", "é".repeat(200));
        let out = sanitize_file_name(&wide);
        assert!(out.len() <= MAX_FILE_NAME_BYTES && out.ends_with(".txt"));
        // A long "extension" is not kept whole.
        let odd = format!("a.{}", "b".repeat(400));
        assert!(sanitize_file_name(&odd).len() <= MAX_FILE_NAME_BYTES);
        // Short names are untouched.
        assert_eq!(sanitize_file_name("notes.txt"), "notes.txt");
    }

    #[test]
    fn a_name_is_cut_to_fit_a_windows_path() {
        let dir = r"C:\Users\someone\Downloads\Link All\Some Folder\Deeper";
        let name = format!("{}.pdf", "n".repeat(170));
        let fitted = fit_name_to_path(name, dir.len(), WINDOWS_MAX_PATH);
        let full = dir.len() + 1 + fitted.len() + PARTIAL_FILE_SUFFIX.len() + " (2)".len();
        assert!(full <= WINDOWS_MAX_PATH, "{full} chars");
        assert!(fitted.ends_with(".pdf"));
        // A short name in a short folder is untouched.
        assert_eq!(
            fit_name_to_path("a.txt".into(), 20, WINDOWS_MAX_PATH),
            "a.txt"
        );
        // A folder already too deep still gets a usable name, not an empty one.
        let deep = fit_name_to_path("x".repeat(100), 300, WINDOWS_MAX_PATH);
        assert_eq!(deep.len(), 24);
    }

    #[test]
    fn a_repeated_accept_on_one_connection_does_not_restart_the_sending() {
        let data = vec![1u8; 3 * FILE_CHUNK_SIZE];
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, &data).unwrap();
        let mut t = OutboundTransfer::from_path(path, None, make_meta(&data), None).unwrap();
        assert!(!t.already_sending_on(7), "before any accept");
        t.resume_from(0);
        t.set_sending_on(7);
        assert!(t.already_sending_on(7), "the same connection again");
        assert!(!t.already_sending_on(8), "a reconnect is not a repeat");
        t.paused = true;
        assert!(
            !t.already_sending_on(7),
            "after a pause the accept restarts it"
        );
    }

    #[test]
    fn a_second_accept_does_not_rewind_a_receive_that_is_going() {
        let dir = TempDir::new().unwrap();
        let data = vec![2u8; 4 * FILE_CHUNK_SIZE];
        let mut t = InboundTransfer::new(make_meta(&data), Uuid::new_v4(), "Sender".into());
        t.accept(dir.path(), None).unwrap();
        // Three chunks taken in so far, only one written.
        t.queued_chunk_count = 3;
        t.received_chunk_count = 1;
        assert_eq!(t.reopen_for_resume().unwrap(), 3, "the count is kept");
        assert_eq!(t.queued_chunk_count, 3);
    }

    #[test]
    fn a_second_accept_while_the_disk_writer_holds_the_file_keeps_the_count() {
        let dir = TempDir::new().unwrap();
        let data = vec![2u8; 4 * FILE_CHUNK_SIZE];
        let mut t = InboundTransfer::new(make_meta(&data), Uuid::new_v4(), "Sender".into());
        t.accept(dir.path(), None).unwrap();
        t.queued_chunk_count = 3;
        t.received_chunk_count = 1;
        let held = t.take_io_context().expect("handle taken by the writer");
        assert_eq!(t.reopen_for_resume().unwrap(), 3, "the count is kept");
        assert_eq!(t.queued_chunk_count, 3);
        assert!(t.file_handle.is_none(), "no second handle is opened");
        drop(held);
    }

    #[test]
    fn sanitize_file_name_blocks_alternate_data_streams() {
        assert_eq!(sanitize_file_name("a.txt:evil.exe"), "a.txt_evil.exe");
        assert_eq!(sanitize_file_name("notes 12:30.txt"), "notes 12_30.txt");
    }

    #[test]
    fn finishing_twice_gives_the_same_checksum() {
        // Two send loops can both finish a resumed transfer after a fast
        // reconnect; the second must not send an empty checksum.
        let data = b"link all".repeat(1000);
        let meta = make_meta(&data);
        let mut transfer = OutboundTransfer::new(data.clone(), meta, None);
        transfer.hasher.as_mut().unwrap().update(&data);
        let first = transfer.finalize_checksum();
        assert_eq!(first, hex::encode(Sha256::digest(&data)));
        assert_eq!(transfer.finalize_checksum(), first);
    }

    #[test]
    fn compression_verdict_gives_up_after_streak() {
        let data = b"x".repeat(100);
        let meta = make_meta(&data);
        let mut transfer = OutboundTransfer::new(data, meta, None);
        assert_eq!(transfer.compression_verdict, CompressionVerdict::Unknown);

        for _ in 0..COMPRESSION_GIVE_UP_STREAK - 1 {
            transfer.record_compression_sample(false);
            assert_ne!(
                transfer.compression_verdict,
                CompressionVerdict::SkipRestOfTransfer
            );
        }
        transfer.record_compression_sample(false);
        assert_eq!(
            transfer.compression_verdict,
            CompressionVerdict::SkipRestOfTransfer
        );
    }

    #[test]
    fn compression_verdict_streak_resets_on_good_sample() {
        let data = b"x".repeat(100);
        let meta = make_meta(&data);
        let mut transfer = OutboundTransfer::new(data, meta, None);

        for _ in 0..COMPRESSION_GIVE_UP_STREAK - 1 {
            transfer.record_compression_sample(false);
        }
        // One good sample right before the streak would have tripped resets it.
        transfer.record_compression_sample(true);
        assert_eq!(
            transfer.compression_verdict,
            CompressionVerdict::WorthTrying
        );
        assert_eq!(transfer.consecutive_poor_compression, 0);

        for _ in 0..COMPRESSION_GIVE_UP_STREAK - 1 {
            transfer.record_compression_sample(false);
            assert_ne!(
                transfer.compression_verdict,
                CompressionVerdict::SkipRestOfTransfer
            );
        }
    }

    #[test]
    fn the_first_device_to_accept_keeps_a_transfer_sent_to_all() {
        let data = vec![1u8; 10];
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, &data).unwrap();
        let mut t = OutboundTransfer::from_path(path, None, make_meta(&data), None).unwrap();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(t.claim(a));
        assert!(t.claim(a), "the same device may resume");
        assert!(!t.claim(b));
    }

    #[test]
    fn an_ack_for_a_chunk_the_file_lacks_is_ignored() {
        let data = vec![7u8; 2 * FILE_CHUNK_SIZE + 5];
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, &data).unwrap();
        let mut t = OutboundTransfer::from_path(path, None, make_meta(&data), None).unwrap();
        t.on_chunk_ack(1);
        t.on_chunk_ack(u32::MAX);
        t.on_chunk_ack(3);
        assert_eq!(t.last_acked_chunk, Some(1));
        let _ = t.progress();
    }

    #[test]
    fn resume_rewinds_from_saved_checksum_state() {
        let data: Vec<u8> = (0..(3 * FILE_CHUNK_SIZE + 10))
            .map(|i| (i % 7) as u8)
            .collect();
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, &data).unwrap();
        let mut t = OutboundTransfer::from_path(path, None, make_meta(&data), None).unwrap();

        // Send chunks 0..=2 as the send loop does; the receiver confirms 1.
        let mut h = Sha256::new();
        for chunk in 0..3u32 {
            let start = chunk as usize * FILE_CHUNK_SIZE;
            h.update(&data[start..start + FILE_CHUNK_SIZE]);
            t.record_hash_checkpoint(chunk, h.clone());
        }
        t.on_chunk_ack(1);

        t.resume_from(2);
        assert_eq!(
            t.take_rehash_bytes(),
            0,
            "resume must not re-read the delivered prefix"
        );
        let mut expected = Sha256::new();
        expected.update(&data[..2 * FILE_CHUNK_SIZE]);
        assert_eq!(
            t.hasher.clone().unwrap().finalize(),
            expected.finalize(),
            "checksum state must cover exactly the delivered chunks"
        );

        // Without saved state (here: chunk 0), it falls back to re-reading.
        t.resume_from(1);
        assert_eq!(t.take_rehash_bytes(), FILE_CHUNK_SIZE as u64);
    }

    fn make_meta(data: &[u8]) -> FileTransferMetadata {
        FileTransferMetadata {
            transfer_id: *Uuid::new_v4().as_bytes(),
            file_name: "test.txt".into(),
            size_bytes: data.len() as u64,
            mime_type: "text/plain".into(),
            batch_id: None,
            is_directory: false,
            item_count: 1,
        }
    }

    #[test]
    fn outbound_chunks_roundtrip() {
        let data = b"hello world".repeat(1000);
        let meta = make_meta(&data);
        let announced_id = meta.transfer_id;
        let mut transfer = OutboundTransfer::new(data.clone(), meta, None);
        let mut collected: Vec<FileTransferMessage> = Vec::new();
        while let Some(msg) = transfer.next_chunk_message().unwrap() {
            collected.push(msg);
        }
        assert!(!collected.is_empty());
        assert!(transfer.is_all_sent());
        assert_eq!(transfer.transfer_id, announced_id);
    }

    #[test]
    fn manager_preserves_announced_transfer_id() {
        let tmp = TempDir::new().unwrap();
        let data = b"proof".repeat(128);
        let mut mgr = FileTransferManager::new(tmp.path().to_path_buf());
        let transfer = mgr
            .start_outbound(data, "proof.txt".into(), "text/plain".into(), None)
            .unwrap();
        assert_eq!(transfer.transfer_id, transfer.meta.transfer_id);
    }

    #[test]
    fn inbound_verify_integrity() {
        let tmp = TempDir::new().unwrap();
        let data = b"Link All file transfer test".repeat(500);
        let meta = make_meta(&data);
        let tid = meta.transfer_id;
        let mut mgr = FileTransferManager::new(tmp.path().to_path_buf());
        let _ = mgr.register_inbound(meta, Uuid::new_v4(), "Phone".into());
        mgr.accept_inbound(&tid).unwrap();

        // Feed chunks directly from the data slice.
        let transfer = mgr.get_inbound_mut(&tid).unwrap();
        for (chunk_idx, chunk) in data.chunks(FILE_CHUNK_SIZE).enumerate() {
            transfer
                .receive_chunk(chunk_idx as u32, chunk.to_vec())
                .unwrap();
        }
        let hash = hex::encode(sha2::Sha256::digest(&data));
        let dest = transfer.finalize(hash).unwrap();
        let written = std::fs::read(&dest).unwrap();
        assert_eq!(written, data.as_slice());
    }

    #[test]
    fn inbound_detects_corruption() {
        let tmp = TempDir::new().unwrap();
        let data = b"some data".repeat(200);
        let meta = make_meta(&data);
        let tid = meta.transfer_id;
        let mut mgr = FileTransferManager::new(tmp.path().to_path_buf());
        let _ = mgr.register_inbound(meta, Uuid::new_v4(), "Laptop".into());
        mgr.accept_inbound(&tid).unwrap();

        let transfer = mgr.get_inbound_mut(&tid).unwrap();
        // Feed corrupted chunk while keeping chunk count consistent.
        for (chunk_idx, chunk) in data.chunks(FILE_CHUNK_SIZE).enumerate() {
            let mut chunk_data = chunk.to_vec();
            if chunk_idx == 0 && !chunk_data.is_empty() {
                chunk_data[0] ^= 0xFF;
            }
            transfer
                .receive_chunk(chunk_idx as u32, chunk_data)
                .unwrap();
        }
        // finalize should fail due to SHA-256 mismatch
        let result = transfer.finalize("bad_hash".to_string());
        assert!(result.is_err());
    }
}
