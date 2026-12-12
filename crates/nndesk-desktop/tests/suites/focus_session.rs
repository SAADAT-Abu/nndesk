//! @author kongweiguang

/// 不触碰用户桌面即可验证最小化与正常态的调用次序。
#[test]
fn restore_precedes_activation_only_for_minimized_sessions() {
    for iconic in [true, false] {
        let calls = std::cell::RefCell::new(Vec::new());
        super::focus_in_order(
            iconic,
            || calls.borrow_mut().push("restore"),
            || calls.borrow_mut().push("activate"),
        );
        let expected = if iconic {
            vec!["restore", "activate"]
        } else {
            vec!["activate"]
        };
        assert_eq!(calls.into_inner(), expected);
    }
}
