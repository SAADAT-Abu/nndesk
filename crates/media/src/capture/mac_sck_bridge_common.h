/**
 * @file crates/media/src/capture/mac_sck_bridge_common.h
 * @brief Declarations of the macOS ScreenCaptureKit bridge's internal shared structs, CoreGraphics display metrics and the global privacy exclusion registry.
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
  /// `CGDisplayVendorNumber`, letting the capture layer recognize NNDesk's own virtual displays
  /// exactly by driver vendor ID.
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

/// Queries the given display's logical point bounds, even-aligned physical pixel resolution and
/// physical refresh rate.
void nndesk_query_display_metrics(CGDirectDisplayID display_id,
                                  CGRect *out_bounds,
                                  uint32_t *out_pixel_w,
                                  uint32_t *out_pixel_h,
                                  uint16_t *out_hz);

/// Computes `SCStreamConfiguration.minimumFrameInterval` (returning `kCMTimeZero` in the high
/// refresh fractional range).
CMTime nndesk_compute_min_frame_interval(int32_t target_fps, uint16_t display_hz);

/// Synchronously fetches an `SCShareableContent` snapshot and outputs the error code (`-3801` means
/// the TCC screen recording permission was denied).
SCShareableContent *nndesk_copy_shareable_content(NSInteger *out_err) API_AVAILABLE(macos(12.3));

/// Builds an `SCContentFilter` excluding the given `CGWindowID` list and outputs the number of
/// windows hit.
SCContentFilter *nndesk_build_content_filter_excluding(SCDisplay *display,
                                                       SCShareableContent *content,
                                                       NSArray<NSNumber *> *win_nums,
                                                       NSUInteger *matched_out)
    API_AVAILABLE(macos(12.3));

/// Samples the current global cursor's physical pixel coordinates and visibility relative to the
/// target display and writes them into `out_result`.
void nndesk_fill_frame_cursor_metrics(CGDirectDisplayID display_id,
                                      NNDeskSckFrameResult *out_result);

/// Registers a newly created capturer in the global weak reference table and returns the current
/// global excluded window list and generation.
NSArray<NSNumber *> *nndesk_register_capturer_and_copy_excluded(id<NNDeskSckFilterTarget> capturer,
                                                                uint64_t *out_epoch);

/// Allocates the next privacy window filter effective generation `filter_epoch` monotonically
/// (never `0`).
uint64_t nndesk_next_filter_epoch(void);

/// Reads the currently effective global privacy exclusion window generation.
uint64_t nndesk_global_active_filter_epoch(void);

#endif
