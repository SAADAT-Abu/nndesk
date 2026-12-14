/**
 * @file crates/media/src/capture/mac_sck_bridge_common.h
 * @brief macOS ScreenCaptureKit 桥接内部共享结构体、CoreGraphics 显示器度量与全局防窥排除注册表声明。
 *
 * @author kongweiguang
 */

#ifndef NNDESK_MAC_SCK_BRIDGE_COMMON_H
#define NNDESK_MAC_SCK_BRIDGE_COMMON_H

#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

#include <stdbool.h>
#include <stdint.h>

#define NNDESK_MAX_DISPLAYS 32
#define NNDESK_DISPLAY_NAME_CAP 128
#define NNDESK_WAKE_RETRY_MAX 3

typedef struct NNDeskMacDisplayInfo {
  uint32_t cg_display_id;
  /// `CGDisplayVendorNumber`，供采集层按驱动厂商号精确识别 NNDesk 自有虚拟屏。
  uint32_t vendor_id;
  uint32_t pixel_width;
  uint32_t pixel_height;
  int32_t logical_x;
  int32_t logical_y;
  uint32_t logical_width;
  uint32_t logical_height;
  uint16_t refresh_hz;
  uint16_t scale_percent;
  uint8_t is_primary;
  uint8_t is_virtual;
  char name[NNDESK_DISPLAY_NAME_CAP];
} NNDeskMacDisplayInfo;

typedef struct NNDeskSckFrameResult {
  void *pixel_buffer;
  uint32_t width;
  uint32_t height;
  uint32_t source_width;
  uint32_t source_height;
  uint32_t pixel_format;
  uint16_t display_hz;
  uint8_t cursor_visible;
  uint8_t reserved;
  int32_t cursor_x;
  int32_t cursor_y;
  uint64_t capture_timestamp_us;
  uint64_t filter_epoch;
} NNDeskSckFrameResult;

@protocol NNDeskSckFilterTarget <NSObject>
- (uint64_t)applyExcludedWindowNumbers:(NSArray<NSNumber *> *)windowNumbers;
@end

/// 查询指定显示器的逻辑点边界、对齐偶数物理像素分辨率与物理刷新率。
void nndesk_query_display_metrics(CGDirectDisplayID display_id,
                                  CGRect *out_bounds,
                                  uint32_t *out_pixel_w,
                                  uint32_t *out_pixel_h,
                                  uint16_t *out_hz);

/// 计算 `SCStreamConfiguration.minimumFrameInterval`（高刷分数区间返回 `kCMTimeZero`）。
CMTime nndesk_compute_min_frame_interval(int32_t target_fps, uint16_t display_hz);

/// 同步拉取 `SCShareableContent` 快照并输出错误码（`-3801` 对应 TCC 屏幕录制权限拒绝）。
SCShareableContent *nndesk_copy_shareable_content(NSInteger *out_err) API_AVAILABLE(macos(12.3));

/// 构造排除指定 `CGWindowID` 列表的 `SCContentFilter` 并输出命中窗口数。
SCContentFilter *nndesk_build_content_filter_excluding(SCDisplay *display,
                                                       SCShareableContent *content,
                                                       NSArray<NSNumber *> *win_nums,
                                                       NSUInteger *matched_out)
    API_AVAILABLE(macos(12.3));

/// 采样当前全局光标相对目标显示器的物理像素坐标与可见性并写入 `out_result`。
void nndesk_fill_frame_cursor_metrics(CGDirectDisplayID display_id,
                                      NNDeskSckFrameResult *out_result);

/// 将新建采集器注册到全局弱引用表并返回当前全局排除窗口列表与代数。
NSArray<NSNumber *> *nndesk_register_capturer_and_copy_excluded(id<NNDeskSckFilterTarget> capturer,
                                                                uint64_t *out_epoch);

/// 单调递增分配下一个防窥窗口过滤器生效代数 `filter_epoch`（永不为 `0`）。
uint64_t nndesk_next_filter_epoch(void);

/// 读取当前全局最新生效的防窥排除窗口代数。
uint64_t nndesk_global_active_filter_epoch(void);

#endif
