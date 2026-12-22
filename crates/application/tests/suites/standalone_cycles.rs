//! @author kongweiguang

use super::{Launch, LaunchBook, LaunchPermit, Message, WindowSession, window};

/// Repeated cancellation and window removal on the same connection; rebuilding the whole session
/// must not be used to mask late launches, old slot reuse or sibling windows dropping.
#[test]
fn hundred_cancel_and_reattach_cycles_keep_sibling_bound() {
    let mut book = LaunchBook::default();
    let mut session = WindowSession::default();
    let mut sibling = window(1);
    sibling.app_id = "sibling".into();
    let target = window(2);
    session.reconcile([sibling.clone()]);
    let mut retired = Vec::new();

    for cycle in 0..100 {
        let request = cycle * 2 + 1;
        let permit = LaunchPermit::default();
        assert!(book.begin(request, "app", None, false, request));
        assert!(permit.cancel());
        assert!(matches!(
            book.cancel_unstarted(request),
            Some(Message::AppLaunchResult { request_id, status: Launch::Cancelled, .. })
                if request_id == request
        ));
        assert!(!permit.claim());
        assert!(
            book.poll("app", std::slice::from_ref(&target), request)
                .is_empty()
        );

        assert!(!book.begin(request + 1, "app", None, true, request + 1));
        let replies = book.poll("app", std::slice::from_ref(&target), request + 1);
        assert!(matches!(
            replies.as_slice(),
            [Message::AppLaunchResult { request_id, status: Launch::Attached, .. }]
                if *request_id == request + 1
        ));
        assert!(!book.has_waiters());
        session.attach(2);
        session.reconcile([sibling.clone(), target.clone()]);
        let descriptor = session.catalog().find(|item| item.window_id == 2).unwrap();
        let slot = descriptor.stream_slot.unwrap();
        let generation = descriptor.generation;
        assert!(session.bound(2, slot, generation).is_some());
        for &(old_slot, old_generation) in &retired {
            assert_ne!(old_slot, slot);
            assert!(session.bound(2, old_slot, old_generation).is_none());
        }
        retired.push((slot, generation));
        session.detach(2);
        session.reconcile([sibling.clone(), target.clone()]);
        assert!(session.bound(2, slot, generation).is_none());
        assert!(session.bound(1, 1, 1).is_some());
        assert_eq!(session.catalog().count(), 1);
    }
}
