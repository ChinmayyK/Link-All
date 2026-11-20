//! A device that connected but is not paired learns nothing about a file.

mod common;

use common::{connect, start_pair};
use linkall_core::engine::EngineEvent;
use std::time::Duration;
use tempfile::TempDir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpaired_device_is_not_told_about_a_file() {
    let tmp = TempDir::new().unwrap();
    // B trusts A, but A does not trust B: from A's side B is not paired.
    let (a, mut b) = start_pair(&tmp, false, true).await;
    connect(&a, &b).await;

    let src = tmp.path().join("secret-plans.txt");
    std::fs::write(&src, b"hello").unwrap();
    let sent = a
        .engine
        .send_file_path(
            src,
            "secret-plans.txt".into(),
            "text/plain".into(),
            None,
            None,
            false,
            1,
        )
        .await;
    assert!(sent.is_err(), "no paired device to send to");

    // Nothing about the file reaches B.
    let quiet = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(EngineEvent::FileTransferIncoming { .. }) = b.events.recv().await {
                return;
            }
        }
    })
    .await;
    assert!(quiet.is_err(), "B was told about the file");
}
