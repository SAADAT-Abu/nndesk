//! MttVDD 模板保留 XML 补丁、路径安全校验、原子写入与安装空闲初始化外部回归测试。
//!
//! 全部使用临时目录执行，严禁触碰真实 `C:\VirtualDisplayDriver` 或系统 `Root\MttVDD`。
//!
//! @author kongweiguang

use std::{error::Error, fs};

use nndesk_infrastructure::{
    DisplayAdapterInfo, DriverHealthProbeInputs, MttVddPnpState, OnlineIddInterfaces,
    VirtualDisplayDriverHealth, classify_mtt_devnode_status, evaluate_virtual_display_capability,
    initialize_mtt_vdd_settings_idle, is_mtt_pnp_elevation_code, is_mtt_vdd_adapter_device_id,
    parse_mtt_vdd_settings_count, patch_mtt_vdd_settings_xml, patch_mtt_vdd_settings_xml_with_mode,
    read_mtt_vdd_settings_xml, render_mtt_vdd_settings_xml, should_disable_idle_mtt_for_setup,
    summarize_driver_health, write_mtt_vdd_settings_xml,
};

type TestResult = Result<(), Box<dyn Error>>;

const RICH_TEMPLATE: &str = "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
<!-- top comment <count>9</count> -->\r\n\
<vdd_settings>\r\n\
  <monitors>\r\n\
    <!-- preserve count comment -->\r\n\
    <count> 1 </count>\r\n\
  </monitors>\r\n\
  <gpu>\r\n\
    <friendlyname>NVIDIA &amp; GeForce</friendlyname>\r\n\
    <luid>00000000:000089d7</luid>\r\n\
  </gpu>\r\n\
  <resolutions>\r\n\
    <resolution>\r\n\
      <width>3440</width>\r\n\
      <height>1440</height>\r\n\
      <refresh_rate>144</refresh_rate>\r\n\
    </resolution>\r\n\
    <resolution>\r\n\
      <width>1920</width>\r\n\
      <height>1080</height>\r\n\
      <refresh_rate>60</refresh_rate>\r\n\
    </resolution>\r\n\
  </resolutions>\r\n\
  <options>\r\n\
    <CustomEdid>true</CustomEdid>\r\n\
    <HardwareCursor>false</HardwareCursor>\r\n\
  </options>\r\n\
</vdd_settings>\r\n";

/// 模板已有 1920x1080@60 但不在首位：补丁必须只改 count、保留全部注释/GPU/EDID/自定义项，
/// 并把默认分辨率移到首位且不产生重复条目。
#[test]
fn xml_patch_preserves_template_and_puts_default_resolution_first() -> TestResult {
    let patched = patch_mtt_vdd_settings_xml(RICH_TEMPLATE, 2)?;
    assert_eq!(parse_mtt_vdd_settings_count(&patched)?, 2);
    assert!(patched.starts_with('\u{feff}'), "UTF-8 BOM 必须保留");
    assert!(patched.contains("<!-- top comment <count>9</count> -->"));
    assert!(patched.contains("<!-- preserve count comment -->"));
    assert!(patched.contains("<count> 2 </count>"));
    assert!(patched.contains("<friendlyname>NVIDIA &amp; GeForce</friendlyname>"));
    assert!(patched.contains("<luid>00000000:000089d7</luid>"));
    assert!(patched.contains("<CustomEdid>true</CustomEdid>"));
    assert!(patched.contains("<HardwareCursor>false</HardwareCursor>"));
    assert!(patched.contains("<width>3440</width>"));
    let first_res = patched.find("<resolution>").expect("resolution block");
    let first_part = &patched[first_res..];
    let first_res_end = first_part.find("</resolution>").expect("first end");
    let first_block = &first_part[..first_res_end];
    assert!(
        first_block.contains("<width>1920</width>")
            && first_block.contains("<height>1080</height>")
            && first_block.contains("<refresh_rate>60</refresh_rate>"),
        "首位分辨率应为 1920x1080@60：{first_block}"
    );
    assert_eq!(patched.matches("<width>1920</width>").count(), 1);
    assert_eq!(
        patched,
        patch_mtt_vdd_settings_xml(&patched, 2)?,
        "重复补丁必须幂等"
    );
    assert_eq!(parse_mtt_vdd_settings_count(RICH_TEMPLATE)?, 1);
    assert!(RICH_TEMPLATE.contains("<count> 1 </count>"));
    Ok(())
}

/// 模板缺少默认分辨率或完全缺少 `<resolutions>` 时补丁自动补入，不破坏已配置的高刷与注释。
#[test]
fn xml_patch_inserts_default_resolution_when_missing() -> TestResult {
    let without_default = "<vdd_settings>\n  <!-- keep -->\n  <monitors><count>1</count></monitors>\n  <resolutions>\n    <resolution>\n      <width>2560</width>\n      <height>1440</height>\n      <refresh_rate>120</refresh_rate>\n    </resolution>\n  </resolutions>\n</vdd_settings>";
    let patched = patch_mtt_vdd_settings_xml(without_default, 3)?;
    assert_eq!(parse_mtt_vdd_settings_count(&patched)?, 3);
    assert!(patched.contains("  <!-- keep -->"));
    assert!(patched.contains("<width>2560</width>"));
    let first = &patched[patched.find("<resolution>").unwrap()..];
    assert!(first.starts_with("<resolution>\n      <width>1920</width>"));

    let minimal = "<vdd_settings><monitors><count>1</count></monitors></vdd_settings>";
    let patched = patch_mtt_vdd_settings_xml(minimal, 1)?;
    assert!(patched.contains("<resolutions>"));
    assert!(patched.contains("<width>1920</width>"));
    assert_eq!(parse_mtt_vdd_settings_count(&patched)?, 1);
    Ok(())
}

/// 畸形 XML、缺失/重复/非数值 count、超限文件与符号链接/目录联接一律拒绝且不覆盖原文件。
#[test]
fn xml_validation_rejects_malformed_duplicate_oversize_and_reparse() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("vdd_settings.xml");

    for body in [
        "<vdd_settings><monitors><count>1</count></monitors>",
        "<monitors><count>1</count></monitors>",
        "<vdd_settings><monitors></monitors></vdd_settings>",
        "<vdd_settings><monitors><count>1</count><count>2</count></monitors></vdd_settings>",
        "<vdd_settings><monitors><count>1</count></monitors></vdd_settings><vdd_settings/>",
        "<vdd_settings><monitors><count>abc</count></monitors></vdd_settings>",
        "<vdd_settings><monitors><count>1</count></monitors><monitors><count>2</count></monitors></vdd_settings>",
        "<vdd_settings><monitors><count>1</count></monitors><monitors></monitors></vdd_settings>",
        "<vdd_settings><monitors><count>1</count></monitors><resolutions/><resolutions/></vdd_settings>",
        "<vdd_settings><monitors><count>-1</count></monitors></vdd_settings>",
        "<vdd_settings><monitors><count>256</count></monitors></vdd_settings>",
    ] {
        assert!(
            patch_mtt_vdd_settings_xml(body, 1).is_err(),
            "畸形配置必须拒绝：{body}"
        );
    }

    let invalid_xml =
        "<vdd_settings><monitors><count>1</count><count>2</count></monitors></vdd_settings>";
    fs::write(&path, invalid_xml)?;
    assert!(write_mtt_vdd_settings_xml(&path, 1, None, None).is_err());
    assert_eq!(
        fs::read_to_string(&path)?,
        invalid_xml,
        "失败不得破坏原文件"
    );

    let oversize = format!(
        "<vdd_settings><monitors><count>1</count></monitors><!-- {} --></vdd_settings>",
        "x".repeat(1024 * 1024)
    );
    fs::write(&path, &oversize)?;
    assert!(read_mtt_vdd_settings_xml(&path).is_err());
    assert!(write_mtt_vdd_settings_xml(&path, 1, None, None).is_err());
    assert_eq!(fs::read_to_string(&path)?, oversize);

    #[cfg(windows)]
    {
        let target_dir = tempfile::tempdir()?;
        let target_xml = target_dir.path().join("vdd_settings.xml");
        fs::write(&target_xml, RICH_TEMPLATE)?;
        let junction = dir.path().join("junction");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                target_dir.path().to_str().unwrap(),
            ])
            .status()?;
        if status.success() {
            let linked = junction.join("vdd_settings.xml");
            assert!(read_mtt_vdd_settings_xml(&linked).is_err());
            assert!(write_mtt_vdd_settings_xml(&linked, 2, None, None).is_err());
            assert_eq!(fs::read_to_string(&target_xml)?, RICH_TEMPLATE);
            let _ = fs::remove_dir(&junction);
        }
    }
    Ok(())
}

/// 原子替换失败时原文件字节必须保持不变且不遗留半成品文件。
#[test]
fn xml_atomic_write_failure_preserves_original_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("vdd_settings.xml");
    let original = render_mtt_vdd_settings_xml(1, None, None);
    fs::write(&path, &original)?;

    #[cfg(windows)]
    {
        let mut perms = fs::metadata(&path)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms)?;
        let result = write_mtt_vdd_settings_xml(&path, 2, None, None);
        let mut restore = fs::metadata(&path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        restore.set_readonly(false);
        fs::set_permissions(&path, restore)?;
        assert!(result.is_err(), "只读目标文件上的替换必须显式失败");
    }
    assert_eq!(fs::read_to_string(&path)?, original);
    let leftovers: Vec<_> = fs::read_dir(dir.path())?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "不得遗留临时文件：{leftovers:?}");
    Ok(())
}

/// 写入既有模板时只补丁 count 保留 GPU/EDID/注释；文件不存在时按模板生成且默认分辨率在首位。
#[test]
fn xml_write_existing_preserves_and_generated_starts_with_default() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("vdd_settings.xml");
    write_mtt_vdd_settings_xml(&path, 1, None, Some((2560, 1440, 120)))?;
    let generated = fs::read_to_string(&path)?;
    assert_eq!(parse_mtt_vdd_settings_count(&generated)?, 1);
    assert!(generated.contains("<width>2560</width>"));
    let first_block = &generated[generated.find("<resolution>").unwrap()..];
    assert!(
        first_block.contains("<width>1920</width>")
            && first_block.contains("<height>1080</height>")
            && first_block.contains("<refresh_rate>60</refresh_rate>"),
        "托管配置生成后首位必须是 1920x1080@60"
    );

    fs::write(&path, RICH_TEMPLATE)?;
    write_mtt_vdd_settings_xml(&path, 2, None, Some((3840, 2160, 120)))?;
    let patched = fs::read_to_string(&path)?;
    assert_eq!(parse_mtt_vdd_settings_count(&patched)?, 2);
    assert!(patched.contains("<friendlyname>NVIDIA &amp; GeForce</friendlyname>"));
    assert!(patched.contains("<CustomEdid>true</CustomEdid>"));
    assert!(patched.contains("<!-- top comment <count>9</count> -->"));
    assert!(patched.contains("<width>3440</width>"));
    assert!(
        patched.contains("<width>3840</width>"),
        "既有模板应合并客户端请求的自定义分辨率"
    );
    Ok(())
}

/// 安装初始化保留随包模板注释与设置并写入 count=0；已有配置不被修复安装覆盖；无模板时生成 count=0。
#[test]
fn install_idle_settings_preserves_bundle_template_and_counts_zero() -> TestResult {
    let bundle = tempfile::tempdir()?;
    let config = tempfile::tempdir()?;
    let template = bundle.path().join("vdd_settings.xml");
    fs::write(&template, RICH_TEMPLATE)?;
    let target = config.path().join("vdd_settings.xml");

    initialize_mtt_vdd_settings_idle(&target, Some(&template), None)?;
    let installed = fs::read_to_string(&target)?;
    assert_eq!(parse_mtt_vdd_settings_count(&installed)?, 0);
    assert!(installed.contains("<count> 0 </count>"));
    assert!(installed.contains("<!-- top comment <count>9</count> -->"));
    assert!(installed.contains("<friendlyname>NVIDIA &amp; GeForce</friendlyname>"));
    assert!(installed.contains("<CustomEdid>true</CustomEdid>"));
    assert_eq!(
        fs::read_to_string(&template)?,
        RICH_TEMPLATE,
        "模板源不得修改"
    );

    let custom =
        "<vdd_settings><!-- keep custom --><monitors><count>3</count></monitors></vdd_settings>";
    fs::write(&target, custom)?;
    initialize_mtt_vdd_settings_idle(&target, Some(&template), None)?;
    assert_eq!(fs::read_to_string(&target)?, custom, "已有配置应完整保留");

    let generated_target = config.path().join("generated").join("vdd_settings.xml");
    initialize_mtt_vdd_settings_idle(&generated_target, None, None)?;
    let generated = fs::read_to_string(&generated_target)?;
    assert_eq!(parse_mtt_vdd_settings_count(&generated)?, 0);
    let first = &generated[generated.find("<resolution>").unwrap()..];
    assert!(first.contains("<width>1920</width>"));
    Ok(())
}

/// 既有模板收到未包含的自定义模式时最小化插入到默认分辨率之后，保留注释/GPU/EDID 且幂等。
#[test]
fn xml_patch_merges_custom_requested_mode_into_existing_template() -> TestResult {
    let patched = patch_mtt_vdd_settings_xml_with_mode(RICH_TEMPLATE, 2, Some((1728, 1080, 120)))?;
    assert_eq!(parse_mtt_vdd_settings_count(&patched)?, 2);
    assert!(patched.contains("<!-- top comment <count>9</count> -->"));
    assert!(patched.contains("<!-- preserve count comment -->"));
    assert!(patched.contains("<friendlyname>NVIDIA &amp; GeForce</friendlyname>"));
    assert!(patched.contains("<CustomEdid>true</CustomEdid>"));
    let first = patched.find("<resolution>").expect("first resolution");
    let first_end = patched[first..].find("</resolution>").expect("first end") + first;
    let first_block = &patched[first..first_end];
    assert!(first_block.contains("<width>1920</width>"));
    let second = patched[first_end..]
        .find("<resolution>")
        .map(|idx| idx + first_end)
        .expect("second resolution");
    let second_end = patched[second..].find("</resolution>").expect("second end") + second;
    let second_block = &patched[second..second_end];
    assert!(second_block.contains("<width>1728</width>"));
    assert!(second_block.contains("<height>1080</height>"));
    assert!(second_block.contains("<refresh_rate>120</refresh_rate>"));
    assert!(patched.contains("<width>3440</width>"));
    assert_eq!(
        patched,
        patch_mtt_vdd_settings_xml_with_mode(&patched, 2, Some((1728, 1080, 120)))?,
        "自定义模式合并必须幂等"
    );
    assert_eq!(
        patched,
        patch_mtt_vdd_settings_xml_with_mode(&patched, 2, Some((1920, 1080, 60)))?,
        "请求默认模式不得产生重复条目"
    );
    Ok(())
}

/// devnode 真实状态分类与权威 Win32 提权错误码判定必须覆盖启动/问题/停用及非提权码。
#[test]
fn devnode_status_and_elevation_code_classification_are_strict() {
    assert_eq!(
        classify_mtt_devnode_status(0x0008, 0),
        MttVddPnpState::Enabled
    );
    assert_eq!(
        classify_mtt_devnode_status(0x0400, 22),
        MttVddPnpState::Disabled
    );
    assert_eq!(
        classify_mtt_devnode_status(0x0008 | 0x0400, 10),
        MttVddPnpState::Problem
    );
    assert_eq!(classify_mtt_devnode_status(0, 0), MttVddPnpState::Problem);
    for code in [5u32, 740, 1314] {
        assert!(is_mtt_pnp_elevation_code(code));
    }
    for code in [0u32, 2, 13, 87, 122] {
        assert!(!is_mtt_pnp_elevation_code(code));
    }
}

/// 已安装但被空闲停用的 Root\MttVDD（配置有效可写）必须被能力评估与健康报告视为 Ready/可用。
#[test]
fn disabled_root_mttvdd_with_valid_config_reports_ready_and_usable() {
    let interfaces = OnlineIddInterfaces {
        mtt_vdd_pnp_ready: true,
        ..Default::default()
    };
    assert!(interfaces.has_any_connectable());
    assert_eq!(
        interfaces.primary_driver_label(),
        Some("Virtual Display Driver (MttVDD)")
    );
    assert!(evaluate_virtual_display_capability(interfaces, &[], |_| {
        false
    }));
    let ready = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: interfaces,
        mtt_config_dir_writable: true,
        ..Default::default()
    });
    assert_eq!(
        ready.virtual_display,
        VirtualDisplayDriverHealth::Ready {
            driver_name: "Virtual Display Driver (MttVDD)".to_owned(),
        }
    );
    let restricted = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: interfaces,
        mtt_config_dir_writable: false,
        ..Default::default()
    });
    assert!(matches!(
        restricted.virtual_display,
        VirtualDisplayDriverHealth::PermissionRestricted { .. }
    ));
}

/// 安装后仅当宿主机存在活跃物理/非 MttVDD 输出才应停用 Root\MttVDD，且适配器硬件 ID 必须严格匹配。
#[test]
fn install_disable_guard_and_strict_mtt_device_id() -> TestResult {
    let physical = DisplayAdapterInfo {
        device_name: r"\\.\DISPLAY1".to_owned(),
        device_string: "NVIDIA GeForce RTX 5080".to_owned(),
        device_id: r"PCI\VEN_10DE".to_owned(),
        active: true,
        primary: true,
        mirroring_driver: false,
        detected_virtual_driver: None,
    };
    let mtt = DisplayAdapterInfo {
        device_name: r"\\.\DISPLAY2".to_owned(),
        device_string: "Virtual Display Driver (MttVDD)".to_owned(),
        device_id: r"Root\MttVDD\0000".to_owned(),
        active: true,
        primary: false,
        mirroring_driver: false,
        detected_virtual_driver: Some(
            nndesk_infrastructure::VirtualDisplayDriverKind::IddSampleOrMttVdd,
        ),
    };
    let physical_inactive = DisplayAdapterInfo {
        active: false,
        primary: false,
        ..physical.clone()
    };
    let mut only_mtt = mtt.clone();
    only_mtt.active = true;
    assert!(should_disable_idle_mtt_for_setup(&[
        physical.clone(),
        mtt.clone()
    ]));
    assert!(!should_disable_idle_mtt_for_setup(&[only_mtt.clone()]));
    assert!(!should_disable_idle_mtt_for_setup(&[physical_inactive]));
    assert!(!should_disable_idle_mtt_for_setup(&[]));

    assert!(is_mtt_vdd_adapter_device_id(r"ROOT\MTTVDD\0000"));
    assert!(is_mtt_vdd_adapter_device_id(r"Root\MttVDD"));
    assert!(!is_mtt_vdd_adapter_device_id(r"Root\MttVDD2\0000"));
    assert!(!is_mtt_vdd_adapter_device_id(r"ROOT\PARSEC\0000"));
    Ok(())
}

/// 重复默认分辨率（非相邻）删除后必须保持原行边界，绝不能把 </resolution> 与 </resolutions> 粘到同一行。
#[test]
fn xml_patch_duplicate_default_removal_preserves_line_breaks() -> TestResult {
    let input = r#"<vdd_settings>
  <monitors>
    <count>1</count>
  </monitors>
  <resolutions>
    <resolution>
      <width>1920</width>
      <height>1080</height>
      <refresh_rate>60</refresh_rate>
    </resolution>
    <resolution>
      <width>2560</width>
      <height>1440</height>
      <refresh_rate>120</refresh_rate>
    </resolution>
    <resolution>
      <width>1920</width>
      <height>1080</height>
      <refresh_rate>60</refresh_rate>
    </resolution>
    <resolution>
      <width>3440</width>
      <height>1440</height>
      <refresh_rate>144</refresh_rate>
    </resolution>
  </resolutions>
</vdd_settings>
"#;
    let expected = r#"<vdd_settings>
  <monitors>
    <count>1</count>
  </monitors>
  <resolutions>
    <resolution>
      <width>1920</width>
      <height>1080</height>
      <refresh_rate>60</refresh_rate>
    </resolution>
    <resolution>
      <width>2560</width>
      <height>1440</height>
      <refresh_rate>120</refresh_rate>
    </resolution>
    <resolution>
      <width>3440</width>
      <height>1440</height>
      <refresh_rate>144</refresh_rate>
    </resolution>
  </resolutions>
</vdd_settings>
"#;
    let patched = patch_mtt_vdd_settings_xml(input, 1)?;
    assert_eq!(patched, expected);
    Ok(())
}

/// 首个非默认分辨率时连续两个默认重复项的删除范围必须相邻而不重叠，输出保持精确缩进与换行。
#[test]
fn xml_patch_removes_consecutive_duplicate_defaults_cleanly() -> TestResult {
    let input = r#"<vdd_settings>
  <monitors>
    <count>1</count>
  </monitors>
  <resolutions>
    <resolution>
      <width>2560</width>
      <height>1440</height>
      <refresh_rate>120</refresh_rate>
    </resolution>
    <resolution>
      <width>1920</width>
      <height>1080</height>
      <refresh_rate>60</refresh_rate>
    </resolution>
    <resolution>
      <width>1920</width>
      <height>1080</height>
      <refresh_rate>60</refresh_rate>
    </resolution>
    <resolution>
      <width>3440</width>
      <height>1440</height>
      <refresh_rate>144</refresh_rate>
    </resolution>
  </resolutions>
</vdd_settings>
"#;
    let expected = r#"<vdd_settings>
  <monitors>
    <count>1</count>
  </monitors>
  <resolutions>
    <resolution>
      <width>1920</width>
      <height>1080</height>
      <refresh_rate>60</refresh_rate>
    </resolution>
    <resolution>
      <width>2560</width>
      <height>1440</height>
      <refresh_rate>120</refresh_rate>
    </resolution>
    <resolution>
      <width>3440</width>
      <height>1440</height>
      <refresh_rate>144</refresh_rate>
    </resolution>
  </resolutions>
</vdd_settings>
"#;
    let patched = patch_mtt_vdd_settings_xml(input, 1)?;
    assert_eq!(patched, expected);
    Ok(())
}

/// 缺少 `<resolutions>` 时必须沿用模板既有子项缩进与 CRLF 换行，输出精确黄金格式。
#[test]
fn xml_patch_missing_resolutions_insertion_preserves_indent_and_newline() -> TestResult {
    let input = "<vdd_settings>\n    <monitors>\n        <count>1</count>\n    </monitors>\n</vdd_settings>\n"
        .replace('\n', "\r\n");
    let expected = r#"<vdd_settings>
    <monitors>
        <count>1</count>
    </monitors>
    <resolutions>
      <resolution>
        <width>1920</width>
        <height>1080</height>
        <refresh_rate>60</refresh_rate>
      </resolution>
    </resolutions>
</vdd_settings>
"#
    .replace('\n', "\r\n");
    let patched = patch_mtt_vdd_settings_xml(&input, 1)?;
    assert_eq!(patched, expected);
    Ok(())
}

/// 管道明确拒绝访问时，即使 PnP 状态报告已安装/停用就绪或 PnP 查询失败，也只能归类为权限受限，不得误报 Ready。
#[test]
fn xml_pipe_access_denied_remains_authoritative_over_pnp_ready() {
    let interfaces = OnlineIddInterfaces {
        mtt_vdd_pipe_online: true,
        mtt_vdd_pipe_access_denied: true,
        mtt_vdd_pnp_ready: true,
        ..Default::default()
    };
    assert!(!interfaces.has_any_connectable());
    assert_eq!(interfaces.primary_driver_label(), None);
    assert!(!evaluate_virtual_display_capability(
        interfaces,
        &[],
        |_| false
    ));
    let report = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: interfaces,
        mtt_config_dir_writable: true,
        ..Default::default()
    });
    assert!(matches!(
        report.virtual_display,
        VirtualDisplayDriverHealth::PermissionRestricted { .. }
    ));
    assert!(report.available_display_drivers.iter().any(|driver| {
        driver.id == "mtt_vdd"
            && !driver.ready
            && driver
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("denied access"))
    }));

    let query_failed = OnlineIddInterfaces {
        mtt_vdd_pnp_query_failed: true,
        ..Default::default()
    };
    assert!(!query_failed.has_any_connectable());
    let failed_report = summarize_driver_health(DriverHealthProbeInputs {
        online_interfaces: query_failed,
        mtt_config_dir_writable: true,
        ..Default::default()
    });
    assert!(matches!(
        failed_report.virtual_display,
        VirtualDisplayDriverHealth::PermissionRestricted { .. }
    ));
    assert!(
        failed_report
            .available_display_drivers
            .iter()
            .any(|driver| {
                driver.id == "mtt_vdd"
                    && !driver.ready
                    && driver
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.contains("state failed"))
            })
    );
}
