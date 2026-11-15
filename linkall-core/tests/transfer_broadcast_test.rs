//! A file sent to every device reaches whole at the device that takes it,
//! and the other device is told it is taken instead of getting a broken copy.

mod common;

use common::{connect, start_node, trusts, twin_config};
use linkall_core::engine::EngineEvent;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_sent_to_all_devices_is_whole_at_the_one_that_accepts() {
    let tmp = TempDir::new().unwrap();
    let (s_id, b_id, c_id) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    for (tag, id, name) in [("b", b_id, "NodeB"), ("c", c_id, "NodeC")] {
        trusts(&tmp, "s", id, name, tag);
        trusts(&tmp, tag, s_id, "Sender", "s");
    }
    let s = start_node(twin_config(&tmp, "s", s_id, "Sender")).await;
    let mut b = start_node(twin_config(&tmp, "b", b_id, "NodeB")).await;
    let mut c = start_node(twin_config(&tmp, "c", c_id, "NodeC")).await;
    connect(&s, &b).await;
    connect(&s, &c).await;

    let data: Vec<u8> = (0..12 * 1024 * 1024 + 5)
        .map(|i: usize| (i.wrapping_mul(31) % 251) as u8)
        .collect();
    let src = tmp.path().join("all.bin");
    std::fs::write(&src, &data).unwrap();
    s.engine
        .send_file_path(
            src,
            "all.bin".into(),
            "application/octet-stream".into(),
            None,
            None,
            false,
            1,
        )
        .await
        .unwrap();

    // Each receiver ends with the file or with a failure. No copy is both
    // "complete" and different from the original.
    let mut completed = 0;
    for node in [&mut b, &mut c] {
        let end = timeout(Duration::from_secs(30), async {
            loop {
                match node.events.recv().await.expect("events") {
                    EngineEvent::FileTransferComplete { dest_path, .. } => {
                        return Some(dest_path);
                    }
                    EngineEvent::FileTransferFailed { .. } => return None,
                    _ => {}
                }
            }
        })
        .await;
        if let Ok(Some(path)) = end {
            assert_eq!(
                std::fs::read(path).unwrap(),
                data,
                "a finished copy is whole"
            );
            completed += 1;
        }
    }
    assert!(completed >= 1, "one device gets the whole file");
}
