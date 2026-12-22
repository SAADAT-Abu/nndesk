//! 控制中心「画质」分页（默认页）：码率策略分段胶囊 + 内联 `1~500 Mbps` 自定义滑块、
//! 目标帧率、色彩采样与编码器、10-bit HDR、硬件编解码加速与加密中转链路策略。
//!
//! @author kongweiguang

use gpui_kit::{
    AnyElement, Context, FontWeight, SharedString, component::slider::Slider, div, prelude::*, px,
};
use nndesk_domain::{ChromaSubsampling, ColorDepth, VideoCodecKind};

#[path = "quality_model.rs"]
mod model;
pub use model::{
    BitrateChoice, SOFTWARE_CODEC_LIMIT_NOTE, guard_software_codec_profile_change,
    resolve_bitrate_slider_event, resolve_chroma_hdr_transition,
};

use crate::{
    session::{
        RemoteSessionView,
        capabilities::BannerTone,
        control_center_kit::{
            AppleSwitchRowSpec, apple_group_card, apple_section_header, apple_segment_item,
            apple_segmented_trough, apple_switch_row,
        },
    },
    theme::ThemeTokens,
};

/// 渲染控制中心「画质」分页：Apple HIG 分组卡片布局，零手抖级联菜单。
pub(crate) fn render_quality_tab(
    view: &RemoteSessionView,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    let profile = &view.snapshot.profile;
    let choice = view.bitrate_choice;
    let is_custom = view.custom_bitrate_enabled || matches!(choice, BitrateChoice::Custom(_));
    let live_kbps = if view.snapshot.telemetry.bitrate_kbps > 0 {
        view.snapshot.telemetry.bitrate_kbps
    } else {
        profile.max_bitrate_kbps
    };
    let bitrate_summary = match choice {
        BitrateChoice::Auto => format!(
            "Auto · {:.1} Mbps",
            f64::from(live_kbps.max(1_000)) / 1_000.0
        ),
        BitrateChoice::Preset(kbps) => format!("{} Mbps", kbps / 1_000),
        BitrateChoice::Custom(_) => format!("{} Mbps", view.custom_bitrate_preview_mbps),
    };

    let bitrate_trough = apple_segmented_trough(theme)
        .child(bitrate_pill(
            "cc-q-br-auto",
            "Auto",
            BitrateChoice::Auto,
            choice == BitrateChoice::Auto && !view.custom_bitrate_enabled,
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "cc-q-br-smooth",
            "Smooth",
            BitrateChoice::Preset(BitrateChoice::HD_KBPS),
            choice == BitrateChoice::Preset(BitrateChoice::HD_KBPS),
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "cc-q-br-balanced",
            "Balanced",
            BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
            choice == BitrateChoice::Preset(BitrateChoice::ULTRA_HD_KBPS),
            theme,
            cx,
        ))
        .child(bitrate_pill(
            "cc-q-br-high",
            "High bitrate",
            BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
            choice == BitrateChoice::Preset(BitrateChoice::ORIGINAL_KBPS),
            theme,
            cx,
        ))
        .child(apple_segment_item(
            "cc-q-br-custom",
            "Custom",
            is_custom,
            false,
            theme,
            cx.listener(|view, _, window, cx| {
                if !view.custom_bitrate_enabled {
                    view.toggle_custom_bitrate_mode(true, Some(window), cx);
                }
            }),
        ));

    let bitrate_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            "Bitrate policy",
            Some(SharedString::from(bitrate_summary)),
        ))
        .child(bitrate_trough)
        .when(is_custom, |card| {
            let preview_mbps = view.custom_bitrate_preview_mbps;
            card.child(
                div()
                    .flex_shrink_0()
                    .pt(px(4.0))
                    .px(px(2.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.muted)
                                    .child("Target bitrate cap"),
                            )
                            .child(
                                div()
                                    .font_family(ThemeTokens::mono_font_family())
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.accent)
                                    .child(format!("{preview_mbps} Mbps")),
                            ),
                    )
                    .child(Slider::new(&view.custom_bitrate_slider))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .font_family(ThemeTokens::mono_font_family())
                            .text_size(px(10.0))
                            .text_color(theme.subtle)
                            .child("1 Mbps")
                            .child("Drag to preview · release to apply")
                            .child("500 Mbps"),
                    ),
            )
        });

    let fps_card = apple_group_card(theme)
        .child(apple_section_header(
            theme,
            "Target frame rate",
            Some(SharedString::from(format!("{} fps", profile.target_fps))),
        ))
        .child(
            apple_segmented_trough(theme)
                .child(fps_pill(
                    "cc-q-fps-30",
                    "30",
                    30,
                    profile.target_fps,
                    theme,
                    cx,
                ))
                .child(fps_pill(
                    "cc-q-fps-60",
                    "60",
                    60,
                    profile.target_fps,
                    theme,
                    cx,
                ))
                .child(fps_pill(
                    "cc-q-fps-90",
                    "90",
                    90,
                    profile.target_fps,
                    theme,
                    cx,
                ))
                .child(fps_pill(
                    "cc-q-fps-144",
                    "144",
                    144,
                    profile.target_fps,
                    theme,
                    cx,
                )),
        );

    let control_ack = view.control_ack_snapshot();
    let hw_enabled = control_ack.hardware_codec_enabled;
    let hw_pending = control_ack.pending_hardware_codec.is_some();
    let eff_chroma = if hw_enabled {
        profile.chroma
    } else {
        ChromaSubsampling::Yuv420
    };
    let eff_codec = if hw_enabled {
        profile.preferred_codec
    } else {
        VideoCodecKind::H264
    };
    let eff_hdr = hw_enabled && profile.color_depth == ColorDepth::Bit10;

    let color_codec_card = apple_group_card(theme)
        .child(apple_section_header(theme, "Color & encoding", None))
        .child(
            apple_segmented_trough(theme)
                .child(apple_segment_item(
                    "cc-q-chroma-420",
                    "Standard 4:2:0",
                    eff_chroma == ChromaSubsampling::Yuv420,
                    false,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        let (next, note) = resolve_chroma_hdr_transition(
                            &view.snapshot.profile,
                            Some(ChromaSubsampling::Yuv420),
                            None,
                            true,
                        );
                        view.apply_profile_with_note(next, note, cx);
                    }),
                ))
                .child(apple_segment_item(
                    "cc-q-chroma-444",
                    "Sharp 4:4:4",
                    eff_chroma == ChromaSubsampling::Yuv444,
                    !hw_enabled,
                    theme,
                    cx.listener(|view, _, _, cx| {
                        if let Some(reason) = guard_software_codec_profile_change(
                            view.control_ack_snapshot().hardware_codec_enabled,
                            None,
                            Some(ChromaSubsampling::Yuv444),
                            None,
                        ) {
                            view.show_banner_with_tone(BannerTone::Info, reason, cx);
                            return;
                        }
                        let (next, note) = resolve_chroma_hdr_transition(
                            &view.snapshot.profile,
                            Some(ChromaSubsampling::Yuv444),
                            None,
                            true,
                        );
                        view.apply_profile_with_note(next, note, cx);
                    }),
                )),
        )
        .child(
            apple_segmented_trough(theme)
                .child(codec_pill(
                    "cc-q-codec-hevc",
                    "HEVC",
                    VideoCodecKind::Hevc,
                    eff_codec,
                    !hw_enabled,
                    theme,
                    cx,
                ))
                .child(codec_pill(
                    "cc-q-codec-h264",
                    "H.264",
                    VideoCodecKind::H264,
                    eff_codec,
                    false,
                    theme,
                    cx,
                )),
        )
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-q-hdr10",
                label: SharedString::from("10-bit HDR"),
                subtitle: (!hw_enabled)
                    .then(|| SharedString::from("Hardware encoding acceleration must be enabled")),
                checked: eff_hdr,
                disabled: !hw_enabled,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                if let Some(reason) = guard_software_codec_profile_change(
                    view.control_ack_snapshot().hardware_codec_enabled,
                    None,
                    None,
                    Some(*checked),
                ) {
                    view.show_banner_with_tone(BannerTone::Info, reason, cx);
                    return;
                }
                let (next, note) = resolve_chroma_hdr_transition(
                    &view.snapshot.profile,
                    None,
                    Some(*checked),
                    true,
                );
                view.apply_profile_with_note(next, note, cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(BannerTone::Info, SOFTWARE_CODEC_LIMIT_NOTE, cx);
            }))),
        ))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-q-hwcodec",
                label: SharedString::from("Hardware encoding acceleration"),
                subtitle: Some(SharedString::from(if hw_pending {
                    "Waiting for the host to confirm the codec switch…"
                } else {
                    "Improves smoothness at high resolutions and refresh rates"
                })),
                checked: hw_enabled,
                disabled: hw_pending,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_hardware_codec(*checked, cx);
            }),
            Some(Box::new(cx.listener(|view, _, _, cx| {
                view.show_banner_with_tone(
                    BannerTone::Info,
                    "Waiting for the host to confirm the hardware encoding switch…",
                    cx,
                );
            }))),
        ));

    let relay_card = apple_group_card(theme)
        .child(apple_section_header(theme, "Link policy", None))
        .child(apple_switch_row(
            AppleSwitchRowSpec {
                id: "cc-q-force-relay",
                label: SharedString::from("Prefer encrypted relay"),
                subtitle: Some(SharedString::from(
                    "Switches to the encrypted relay when the direct connection has loss or jitter; applies to this session only",
                )),
                checked: view.force_relay_enabled,
                disabled: false,
                disabled_badge: None,
            },
            theme,
            cx.listener(|view, checked: &bool, _, cx| {
                view.toggle_force_relay(*checked, cx);
            }),
            None,
        ));

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(bitrate_card)
        .child(fps_card)
        .child(color_codec_card)
        .child(relay_card)
        .into_any_element()
}

/// 渲染码率策略预设分段项；不提前乐观覆写 `custom_bitrate_enabled`，仅在桥接提交成功后更新状态。
fn bitrate_pill(
    id: &'static str,
    label: &'static str,
    choice: BitrateChoice,
    selected: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    apple_segment_item(
        id,
        label,
        selected,
        false,
        theme,
        cx.listener(move |view, _, _, cx| {
            let _ = view.select_bitrate_choice(choice, cx);
        }),
    )
}

/// 渲染目标帧率分段胶囊按钮。
fn fps_pill(
    id: &'static str,
    label: &'static str,
    fps: u16,
    current_fps: u16,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    apple_segment_item(
        id,
        label,
        current_fps == fps,
        false,
        theme,
        cx.listener(move |view, _, _, cx| {
            let mut next = view.snapshot.profile.clone();
            next.target_fps = fps;
            view.apply_profile_with_note(
                next,
                format!("Target frame rate switched to {fps} fps"),
                cx,
            );
        }),
    )
}

/// 渲染视频编码器分段胶囊按钮；切回 H.264 时同步关闭锐利 4:4:4 与 10-bit HDR 并提示。
fn codec_pill(
    id: &'static str,
    label: &'static str,
    codec: VideoCodecKind,
    current: VideoCodecKind,
    disabled: bool,
    theme: ThemeTokens,
    cx: &mut Context<RemoteSessionView>,
) -> AnyElement {
    apple_segment_item(
        id,
        label,
        current == codec,
        disabled,
        theme,
        cx.listener(move |view, _, _, cx| {
            if let Some(reason) = guard_software_codec_profile_change(
                view.control_ack_snapshot().hardware_codec_enabled,
                Some(codec),
                None,
                None,
            ) {
                view.show_banner_with_tone(BannerTone::Info, reason, cx);
                return;
            }
            let mut next = view.snapshot.profile.clone();
            next.preferred_codec = codec;
            let mut note = "Encoder hot switch applied";
            if codec == VideoCodecKind::H264 {
                let downgraded = next.chroma == ChromaSubsampling::Yuv444
                    || next.color_depth == ColorDepth::Bit10;
                next.chroma = ChromaSubsampling::Yuv420;
                next.color_depth = ColorDepth::Bit8;
                if downgraded {
                    note = "Switched to H.264; Sharp 4:4:4 and 10-bit HDR were turned off automatically";
                }
            }
            view.apply_profile_with_note(next, note, cx);
        }),
    )
}
