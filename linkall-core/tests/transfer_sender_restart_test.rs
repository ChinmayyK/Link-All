//! A file being sent goes on after the sending app restarts and sends it again.

mod common;

use common::{connect, connected, eventually, start_node, trusts, twin_config};
use linkall_core::engine::EngineEvent;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use uuid::Uuid;

const CHUNK: u64 = 4 * 1024 * 1024;

/// Sends `src` to `to`, from its path or from an open handle: an Android
/// phone sends from a content-provider handle and has no path to reopen.
async fn send(
    engine: &linkall_core::engine::Engine,
    src: std::path::PathBuf,
    to: Uuid,
    from_handle: bool,
) {
    if from_handle {
        let file = std::fs::File::open(&src).unwrap();
        engine
            .send_open_file(
                file,
                "film.bin".into(),
                "application/octet-stream".into(),
                Some(to),
            )
            .await
            .unwrap();
    } else {
        engine
            .send_file_path(
                src,
                "film.bin".into(),
                "application/octet-stream".into(),
                Some(to),
                None,
                false,
                1,
            )
            .await
            .unwrap();
    }
}

/// The phone kills the app part-way through sending a large file. The user
/// sends it again: the computer keeps what it had and asks only for the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sent_file_continues_after_the_sender_restarts() {
    sender_restart(false).await;
}

/// The same, sending from an open file handle as the phone does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_sent_from_a_handle_continues_after_the_sender_restarts() {
    sender_restart(true).await;
}

async fn sender_restart(from_handle: bool) {
    let tmp = TempDir::new().unwrap();
    let (a_id, b_id) = (Uuid::new_v4(), Uuid::new_v4());
    trusts(&tmp, "a", b_id, "NodeB", "b");
    trusts(&tmp, "b", a_id, "NodeA", "a");
    let a = start_node(twin_config(&tmp, "a", a_id, "NodeA")).await;
    let mut b = start_node(twin_config(&tmp, "b", b_id, "NodeB")).await;
    connect(&a, &b).await;
    eventually("A sees B", async || connected(&a, b_id).await).await;

    let data: Vec<u8> = (0..40 * CHUNK as usize + 777)
        .map(|i| (i.wrapping_mul(31) % 251) as u8)
        .collect();
    let src = tmp.path().join("film.bin");
    std::fs::write(&src, &data).unwrap();
    send(&a.engine, src.clone(), b_id, from_handle).await;

    loop {
        let event = timeout(Duration::from_secs(20), b.events.recv())
            .await
            .expect("progress on B")
            .expect("B's events");
        match event {
            EngineEvent::FileTransferProgress { bytes_received, .. }
                if bytes_received >= 3 * CHUNK =>
            {
                break
            }
            EngineEvent::FileTransferComplete { .. } => {
                panic!("the file finished before the sender could be stopped")
            }
            _ => {}
        }
    }
    a.engine.shutdown();
    drop(a);
    tokio::time::sleep(Duration::from_millis(500)).await;

    // The sender is back and sends the same file again, under a new id.
    let a = start_node(twin_config(&tmp, "a", a_id, "NodeA")).await;
    connect(&a, &b).await;
    eventually("the restarted A sees B", async || connected(&a, b_id).await).await;
    send(&a.engine, src, b_id, from_handle).await;

    let mut least_seen = u64::MAX;
    let dest = loop {
        let event = timeout(Duration::from_secs(60), b.events.recv())
            .await
            .expect("the file finishes after the sender restarted")
            .expect("B's events");
        match event {
            EngineEvent::FileTransferProgress { bytes_received, .. } => {
                least_seen = least_seen.min(bytes_received);
            }
            EngineEvent::FileTransferComplete { dest_path, .. } => break dest_path,
            EngineEvent::FileTransferFailed { reason, .. } => panic!("failed: {reason}"),
            _ => {}
        }
    };

    assert!(
        least_seen >= 3 * CHUNK,
        "started again from {least_seen} bytes instead of continuing"
    );
    assert_eq!(dest.file_name().unwrap(), "film.bin");
    assert!(std::fs::read(&dest).unwrap() == data, "the file differs");
    let leftovers: Vec<_> = std::fs::read_dir(dest.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .filter(|n| n != "film.bin")
        .collect();
    assert!(leftovers.is_empty(), "left behind: {leftovers:?}");
}
