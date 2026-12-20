//! 虚拟显示器端口跨平台首选驱动状态回归测试。
//!
//! @author kongweiguang

use std::sync::{Arc, Mutex};

use nndesk_infrastructure::{
    DisplayAdapterInfo, InfraError, MacVirtualDisplayBackend, SystemVirtualDisplayPort,
    VirtualDisplayDriverBackend, VirtualDisplayHandle, VirtualDisplaySpec,
};

struct ExactPreferenceBackend {
    preferred: Mutex<Option<String>>,
}

impl ExactPreferenceBackend {
    /// 构造保留原始字面值的后端，用于验证包装时端口与后端共同完成归一化。
    fn with_preferred(preferred: Option<&str>) -> Self {
        Self {
            preferred: Mutex::new(preferred.map(str::to_owned)),
        }
    }
}

impl VirtualDisplayDriverBackend for ExactPreferenceBackend {
    /// 测试后端不枚举真实设备。
    fn enumerate_adapters(&self) -> Result<Vec<DisplayAdapterInfo>, InfraError> {
        Ok(Vec::new())
    }

    /// 测试后端禁止创建设备，避免回归测试产生系统副作用。
    fn create_virtual_display(
        &self,
        _spec: VirtualDisplaySpec,
    ) -> Result<VirtualDisplayHandle, InfraError> {
        Err(InfraError::Unsupported {
            feature: "exact_preference_backend",
            reason: "测试后端不创建设备".to_owned(),
        })
    }

    /// 测试后端没有需要释放的真实设备句柄。
    fn destroy_virtual_display(&self, _handle: &VirtualDisplayHandle) -> Result<(), InfraError> {
        Ok(())
    }

    /// 按传入字面值保存首选，故意不替被测端口执行归一化。
    fn set_preferred_driver(&self, preferred: Option<String>) {
        *self.preferred.lock().expect("preference lock") = preferred;
    }

    /// 读取后端原始首选，用于与端口读数直接比较。
    fn preferred_driver(&self) -> Option<String> {
        self.preferred.lock().expect("preference lock").clone()
    }
}

/// 验证没有原生首选存储的后端也不会丢失配置，且端口克隆和自动选择归一化语义保持一致。
///
/// 直接注入 macOS 后端可让该回归在所有 CI 平台复现同一 trait 默认方法路径，而不触发真实显示设备操作。
#[test]
fn preferred_driver_survives_backend_without_native_preference_storage() {
    let port = SystemVirtualDisplayPort::with_backend(Arc::new(MacVirtualDisplayBackend::new()));

    port.set_preferred_driver(Some("  parsec-vdd  ".to_owned()));
    assert_eq!(port.preferred_driver().as_deref(), Some("parsec-vdd"));
    assert_eq!(
        port.clone().preferred_driver().as_deref(),
        Some("parsec-vdd"),
        "克隆端口必须共享同一份首选状态"
    );

    for automatic in [
        None,
        Some(String::new()),
        Some("   ".to_owned()),
        Some("auto".to_owned()),
        Some(" AUTO ".to_owned()),
    ] {
        port.set_preferred_driver(automatic);
        assert_eq!(port.preferred_driver(), None);
    }

    port.set_preferred_driver(Some("mtt_vdd".to_owned()));
    assert_eq!(port.preferred_driver().as_deref(), Some("mtt_vdd"));
    port.set_preferred_driver(None);
    assert_eq!(port.preferred_driver(), None);
}

/// 验证默认端口的初始值、精确归一化序列，以及克隆双向共享同一份状态。
#[test]
fn preferred_driver_new_normalizes_and_shares_with_clones() {
    let port = SystemVirtualDisplayPort::new();
    assert_eq!(port.preferred_driver(), None);

    port.set_preferred_driver(Some("  mtt_vdd  ".to_owned()));
    assert_eq!(port.preferred_driver().as_deref(), Some("mtt_vdd"));
    let clone = port.clone();
    assert_eq!(clone.preferred_driver().as_deref(), Some("mtt_vdd"));

    port.set_preferred_driver(Some("AUTO".to_owned()));
    assert_eq!(port.preferred_driver(), None);
    assert_eq!(clone.preferred_driver(), None);
    port.set_preferred_driver(Some(String::new()));
    assert_eq!(clone.preferred_driver(), None);
    port.set_preferred_driver(None);
    assert_eq!(clone.preferred_driver(), None);

    clone.set_preferred_driver(Some("  mtt_vdd  ".to_owned()));
    assert_eq!(port.preferred_driver().as_deref(), Some("mtt_vdd"));
    port.set_preferred_driver(None);
    assert_eq!(clone.preferred_driver(), None);
}

/// 验证包装已有首选的后端时，端口和后端都读到同一个归一化值，后续清除也保持一致。
#[test]
fn with_backend_normalizes_preexisting_preference_on_both_sides() {
    let backend = Arc::new(ExactPreferenceBackend::with_preferred(Some("  mtt_vdd  ")));
    let port = SystemVirtualDisplayPort::with_backend(backend.clone());

    assert_eq!(port.preferred_driver().as_deref(), Some("mtt_vdd"));
    assert_eq!(
        backend.preferred_driver().as_deref(),
        Some("mtt_vdd"),
        "包装时必须同步归一化后端已有状态"
    );

    port.set_preferred_driver(Some("AUTO".to_owned()));
    assert_eq!(port.preferred_driver(), None);
    assert_eq!(backend.preferred_driver(), None);

    let automatic_backend = Arc::new(ExactPreferenceBackend::with_preferred(Some(" AUTO ")));
    let automatic_port = SystemVirtualDisplayPort::with_backend(automatic_backend.clone());
    assert_eq!(automatic_port.preferred_driver(), None);
    assert_eq!(automatic_backend.preferred_driver(), None);
}
