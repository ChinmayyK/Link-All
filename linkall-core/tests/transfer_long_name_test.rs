//! A file with a name no file system accepts still arrives, under a shorter name.

mod common;

use common::{connect, start_pair};
use linkall_core::engine::EngineEvent;
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_with_a_very_long_name_arrives_whole() {
    let tmp = TempDir::new().unwrap();
    let (a, mut b) = start_pair(&tmp, true, true).await;
    connect(&a, &b).await;

    let name = format!("{}.txt", "long-name-".repeat(40));
    assert!(name.len() > 300);
    let data = b"the contents".to_vec();
    a.engine
        .send_file(data.clone(), name, "text/plain".into(), Some(b.id))
        .await
        .unwrap();

    let dest = timeout(Duration::from_secs(20), async {
        loop {
            match b.events.recv().await.expect("events") {
                EngineEvent::FileTransferComplete { dest_path, .. } => return dest_path,
                EngineEvent::FileTransferFailed { reason, .. } => panic!("failed: {reason}"),
                _ => {}
            }
        }
    })
    .await
    .expect("the file arrives");

    assert_eq!(std::fs::read(&dest).unwrap(), data);
    let saved = std::path::Path::new(&dest)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert!(
        saved.len() <= 255 && saved.ends_with(".txt"),
        "saved as {saved}"
    );
}
