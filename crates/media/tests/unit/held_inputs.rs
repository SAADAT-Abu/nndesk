//! @author kongweiguang

use super::*;

/// Simulates delivery and UIPI failures with doubles, verifying the retry batch still contains
/// ordinary keys and mouse releases.
#[test]
fn failed_edges_and_release_batch_remain_retryable() {
    let failed = || Err(AppError::Media("UIPI".into()));
    let mut keys = HashSet::new();
    let mut buttons = HashSet::new();
    let key = sc_key(30, false);
    let button = MouseButton::Left;
    assert!(commit(&mut keys, key, true, failed()).is_err());
    assert!(commit(&mut buttons, button, true, failed()).is_err());
    assert!(keys.is_empty() && buttons.is_empty());
    commit(&mut keys, key, true, Ok(())).unwrap();
    commit(&mut buttons, button, true, Ok(())).unwrap();
    assert!(commit(&mut keys, key, false, failed()).is_err());
    assert!(commit(&mut buttons, button, false, failed()).is_err());
    assert!(release(&mut keys, &mut buttons, |_| failed()).is_err());
    assert!(keys.contains(&key) && buttons.contains(&button));
    release(&mut keys, &mut buttons, |batch| {
        assert_eq!(batch.len(), ALL_MODIFIER_KEYS.len() + 2);
        Ok(())
    })
    .unwrap();
    assert!(keys.is_empty() && buttons.is_empty());
}
