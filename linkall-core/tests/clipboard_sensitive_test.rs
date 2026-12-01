//! What the store listing promises: a copied one-time code or card number
//! stays on the device it was copied on. Ordinary text still syncs.

mod common;

use common::{connect, start_pair};
use linkall_core::engine::EngineEvent;
use linkall_core::protocol::ClipboardContent;
use std::time::Duration;
use tempfile::TempDir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codes_and_card_numbers_do_not_leave_the_device() {
    let tmp = TempDir::new().unwrap();
    // B does not filter what it receives, so only A's own check can keep a
    // code on A. (A copy that crossed the network and was dropped on arrival
    // is not "staying on the device".)
    std::fs::write(
        tmp.path().join("settings1.json"),
        r#"{"block_sensitive_text": false}"#,
    )
    .unwrap();
    let (a, mut b) = start_pair(&tmp, true, true).await;
    connect(&a, &b).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    while b.events.try_recv().is_ok() {}

    let copies = [
        "482917",
        "Your verification code is 482917",
        "4111 1111 1111 1111",
        "meet at the north entrance",
    ];
    for text in copies {
        a.engine
            .push_clipboard(ClipboardContent::Text(text.into()))
            .await;
    }

    // Collect what B receives until things go quiet.
    let mut received = Vec::new();
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(2), b.events.recv()).await
    {
        if let EngineEvent::ClipboardReceived { content, .. } = event {
            if let ClipboardContent::Text(t) = &*content {
                received.push(t.clone());
            }
        }
    }

    assert_eq!(received, vec!["meet at the north entrance".to_string()]);
}
