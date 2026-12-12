//! @author kongweiguang

use super::*;

/// 穷举每个可能的截断点，确保补发事件仍带标识且最后释放 Ctrl。
#[test]
fn partial_zoom_never_omits_control_up() {
    let key = WindowsWindowFitBackend::make_key_input;
    let batch = [
        key(VK_CONTROL, false),
        key(VK_OEM_PLUS, false),
        key(VK_OEM_PLUS, true),
        key(VK_CONTROL, true),
    ];
    for prefix in 0..=4 {
        let mut releases = Vec::new();
        let result = dispatch_zoom(&batch, |events| {
            for event in events {
                let keyboard = unsafe { event.Anonymous.ki };
                assert_eq!(keyboard.dwExtraInfo, 0x4E4E_4453);
                if events.len() == 1 {
                    assert_eq!(keyboard.dwFlags, KEYEVENTF_KEYUP);
                    releases.push(keyboard.wVk);
                }
            }
            if events.len() == 4 { prefix } else { 1 }
        });
        assert_eq!(result.is_ok(), prefix == 4);
        match prefix {
            1 | 3 => assert_eq!(releases, [VK_CONTROL]),
            2 => assert_eq!(releases, [VK_OEM_PLUS, VK_CONTROL]),
            _ => assert!(releases.is_empty()),
        }
    }
}
