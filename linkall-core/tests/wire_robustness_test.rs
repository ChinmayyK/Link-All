//! What a peer can put on the wire must never crash this side. These run in
//! every `cargo test` (the libFuzzer targets in `fuzz_sanity_test.rs` need
//! nightly): random and damaged bytes go to the message decoder and to the
//! session decryption, and nothing may panic or cost much time.

use linkall_core::crypto::EphemeralKeypair;
use linkall_core::protocol::{AppMessage, FileTransferMetadata};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// A small deterministic generator, so a failure reproduces.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

fn samples() -> Vec<AppMessage> {
    vec![
        AppMessage::Hello {
            device_id: Uuid::new_v4(),
            device_name: "Phone".into(),
            identity_pubkey: [1; 32],
            identity_proof: [2; 32],
            metadata_json: Some("{\"chunk_parts\":true}".into()),
        },
        AppMessage::FileTransferAnnounce {
            meta: FileTransferMetadata {
                transfer_id: [3; 16],
                file_name: "film.mkv".into(),
                size_bytes: 5_000_000_000,
                mime_type: "video/x-matroska".into(),
                is_directory: false,
                item_count: 1,
                batch_id: None,
            },
        },
        AppMessage::FileTransferAccept {
            transfer_id: [4; 16],
            accepted: true,
            resume_from_chunk: 7,
            reject_reason: None,
        },
        AppMessage::FileTransferComplete {
            transfer_id: [5; 16],
            sha256_checksum: "ab".repeat(32),
        },
        AppMessage::FileTransferCancel {
            transfer_id: [6; 16],
            reason: "no".into(),
        },
    ]
}

#[test]
fn random_bytes_never_crash_the_message_decoder() {
    let mut rng = Rng(1);
    let started = Instant::now();
    for _ in 0..60_000 {
        let len = rng.below(400);
        let mut bytes = rng.bytes(len);
        // The first byte picks the message kind; keep it in the real range
        // often enough that the fields behind it get exercised.
        if !bytes.is_empty() && rng.below(4) != 0 {
            bytes[0] = rng.below(80) as u8;
        }
        if let Ok(msg) = postcard::from_bytes::<AppMessage>(&bytes) {
            let _ = postcard::to_stdvec(&msg);
        }
    }
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "decoding garbage took {:?}",
        started.elapsed()
    );
}

#[test]
fn damaged_messages_never_crash_the_message_decoder() {
    let mut rng = Rng(2);
    for msg in samples() {
        let good = postcard::to_stdvec(&msg).unwrap();
        assert!(postcard::from_bytes::<AppMessage>(&good).is_ok());
        for _ in 0..20_000 {
            let mut bytes = good.clone();
            match rng.below(4) {
                0 => {
                    let at = rng.below(bytes.len());
                    bytes[at] ^= 1 << rng.below(8);
                }
                1 => bytes.truncate(rng.below(bytes.len() + 1)),
                2 => {
                    let extra = rng.below(64);
                    bytes.extend(rng.bytes(extra));
                }
                _ => {
                    // A length field claiming far more than is there.
                    let at = rng.below(bytes.len());
                    bytes[at] = 0xFF;
                }
            }
            if let Ok(decoded) = postcard::from_bytes::<AppMessage>(&bytes) {
                let _ = postcard::to_stdvec(&decoded);
            }
        }
    }
}

fn session_pair() -> (
    linkall_core::crypto::SessionKey,
    linkall_core::crypto::SessionKey,
) {
    let (a, b) = (EphemeralKeypair::generate(), EphemeralKeypair::generate());
    let (ka, _, _) = a.derive_session_key(b.public_bytes, true).unwrap();
    let (kb, _, _) = b.derive_session_key(a.public_bytes, false).unwrap();
    (ka, kb)
}

#[test]
fn random_and_damaged_frames_never_crash_decryption_or_desync_it() {
    let mut rng = Rng(3);
    let (mut sender, mut receiver) = session_pair();
    for round in 0..300u32 {
        // Garbage first: it must be refused and leave the session as it was.
        for _ in 0..30 {
            let len = rng.below(200);
            let junk = rng.bytes(len);
            assert!(receiver.decrypt(&junk).is_err());
        }
        let plain = format!("message {round}").into_bytes();
        let frame = sender.encrypt(&plain).unwrap();
        // A damaged copy of the real frame is refused too.
        let mut damaged = frame.clone();
        let at = rng.below(damaged.len());
        damaged[at] ^= 1 << rng.below(8);
        assert!(receiver.decrypt(&damaged).is_err());
        // Then the real one still goes through, so garbage cannot desync it.
        assert_eq!(receiver.decrypt(&frame).unwrap(), plain, "round {round}");
        // And the same frame again is a replay.
        assert!(receiver.decrypt(&frame).is_err());
    }
}
