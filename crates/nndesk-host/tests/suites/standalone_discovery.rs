//! @author kongweiguang

use super::*;

/// 重连授权只向后代传播，祖先、同级和另一应用不应进入窗口目录。
#[test]
fn reconnect_tree_excludes_ancestors_and_siblings() {
    let edges = [
        (1, None),
        (2, Some(1)),
        (3, Some(2)),
        (4, Some(1)),
        (5, None),
    ];
    assert_eq!(
        selected_descendants(&HashSet::from([2]), &edges),
        HashSet::from([2, 3])
    );
    assert!(selected_descendants(&HashSet::new(), &edges).is_empty());
}
