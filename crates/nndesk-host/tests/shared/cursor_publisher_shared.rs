//! 桌面与无头共用的真实单工作者 FIFO 契约。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};
use std::time::Duration;

use nndesk_application::{ControlMessage, CursorCaptureMode};
use nndesk_media::CursorMailbox;
use tokio_util::sync::CancellationToken;

use super::shared_contract::host_cursor::{CursorPublisher, CursorTransport};
use super::shared_contract::{attach, observation, registry, wire};

#[tokio::test]
async fn single_publisher_worker_preserves_presentation_then_state_fifo() {
    let registry = registry("DXGI", true);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let transport_recorded = Arc::clone(&recorded);
    let transport: CursorTransport = Arc::new(move |message| {
        let recorded = Arc::clone(&transport_recorded);
        Box::pin(async move {
            recorded.lock().unwrap().push(message);
            true
        })
    });
    let cancel = CancellationToken::new();
    let (publisher, task) = CursorPublisher::spawn(transport, 8, cancel.clone());
    registry.attach_publisher(publisher);
    let mailbox = Arc::new(CursorMailbox::new());
    let (generation, _) = attach(&registry, 1, &mailbox, CursorCaptureMode::Separate);
    mailbox.publish(observation(45, true, CursorCaptureMode::Separate));
    let _ = wire(&registry, 1, generation, 1, 1);
    tokio::time::timeout(Duration::from_secs(1), async {
        while recorded.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("serialized cursor delivery");
    let messages = recorded.lock().unwrap().clone();
    assert!(matches!(
        messages[0],
        ControlMessage::CursorPresentationChanged(_)
    ));
    assert!(matches!(messages[1], ControlMessage::CursorState(_)));
    cancel.cancel();
    task.await.unwrap();
}
