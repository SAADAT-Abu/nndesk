/**
 * @file crates/media/src/capture/mac_sck_display.m
 * @brief macOS CoreGraphics multi-display physical/logical geometry enumeration, high refresh frame interval computation and the global privacy exclusion registry.
 *
 * @author kongweiguang
 */

#import "mac_sck_bridge_common.h"

#include <math.h>
#include <stdatomic.h>
#include <string.h>

static _Atomic uint64_t g_nndesk_filter_epoch_counter = 1;
static NSLock *g_nndesk_registry_lock = nil;
static NSHashTable<id<NNDeskSckFilterTarget>> *g_nndesk_active_capturers = nil;
static NSArray<NSNumber *> *g_nndesk_global_excluded_windows = nil;
static uint64_t g_nndesk_global_active_epoch = 0;

/// Initializes the global weak reference table of active capturers and the global privacy excluded
/// window lock.
static void nndesk_ensure_global_registry(void) {
  static dispatch_once_t onceToken;
  dispatch_once(&onceToken, ^{
    g_nndesk_registry_lock = [[NSLock alloc] init];
    g_nndesk_active_capturers = [NSHashTable weakObjectsHashTable];
    g_nndesk_global_excluded_windows = @[];
  });
}

/// Aligns the physical pixel width and height to the logical point orientation, fixing panel width
/// and height not being swapped on 90/270 degree rotated screens.
static void nndesk_align_pixel_dimensions(uint32_t logical_w,
                                          uint32_t logical_h,
                                          uint32_t *pixel_w,
                                          uint32_t *pixel_h) {
  if (!pixel_w || !pixel_h || logical_w == 0 || logical_h == 0 || *pixel_w == 0 || *pixel_h == 0) {
    return;
  }
  if (logical_w != logical_h && *pixel_w != *pixel_h &&
      ((logical_h > logical_w) != ((*pixel_h) > (*pixel_w)))) {
    uint32_t tmp = *pixel_w;
    *pixel_w = *pixel_h;
    *pixel_h = tmp;
  }
}

/// Queries the current physical pixel width and height (aligned to positive even numbers), logical
/// rect and physical refresh rate of the given `CGDirectDisplayID`.
void nndesk_query_display_metrics(CGDirectDisplayID display_id,
                                  CGRect *out_bounds,
                                  uint32_t *out_pixel_w,
                                  uint32_t *out_pixel_h,
                                  uint16_t *out_hz) {
  CGRect bounds = CGDisplayBounds(display_id);
  uint32_t logicalW = (uint32_t)MAX(1.0, llround(bounds.size.width));
  uint32_t logicalH = (uint32_t)MAX(1.0, llround(bounds.size.height));
  uint32_t pixelW = 0;
  uint32_t pixelH = 0;
  uint16_t hz = 60;
  CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display_id);
  if (mode) {
    pixelW = (uint32_t)CGDisplayModeGetPixelWidth(mode);
    pixelH = (uint32_t)CGDisplayModeGetPixelHeight(mode);
    double refresh = CGDisplayModeGetRefreshRate(mode);
    if (refresh > 1.0) {
      hz = (uint16_t)llround(refresh);
    }
    CFRelease(mode);
  } else {
    pixelW = (uint32_t)CGDisplayPixelsWide(display_id);
    pixelH = (uint32_t)CGDisplayPixelsHigh(display_id);
  }
  if (pixelW == 0 || pixelH == 0) {
    pixelW = logicalW;
    pixelH = logicalH;
  }
  nndesk_align_pixel_dimensions(logicalW, logicalH, &pixelW, &pixelH);
  if (out_bounds) *out_bounds = bounds;
  if (out_pixel_w) *out_pixel_w = (pixelW & ~1u) > 0 ? (pixelW & ~1u) : 2;
  if (out_pixel_h) *out_pixel_h = (pixelH & ~1u) > 0 ? (pixelH & ~1u) : 2;
  if (out_hz) *out_hz = hz;
}

/// Computes `minimumFrameInterval` from the target frame rate and physical refresh rate (setting
/// `kCMTimeZero` when `displayHz/2 < fps < displayHz` to avoid halving).
CMTime nndesk_compute_min_frame_interval(int32_t target_fps, uint16_t display_hz) {
  int32_t fps = target_fps > 0 ? target_fps : 60;
  if (display_hz > 0 && fps > ((int32_t)display_hz / 2) && fps < (int32_t)display_hz) {
    return kCMTimeZero;
  }
  return CMTimeMake(9, fps * 10);
}

/// Synchronously fetches the latest `SCShareableContent`, also passing back the error code (`-3801`
/// means the TCC screen recording permission was denied).
SCShareableContent *nndesk_copy_shareable_content(NSInteger *out_err) API_AVAILABLE(macos(12.3)) {
  __block SCShareableContent *captured = nil;
  __block NSInteger errCode = 0;
  dispatch_semaphore_t sem = dispatch_semaphore_create(0);
  [SCShareableContent
      getShareableContentExcludingDesktopWindows:NO
                             onScreenWindowsOnly:YES
                               completionHandler:^(SCShareableContent *content, NSError *error) {
                                 if (error) {
                                   errCode = error.code;
                                 } else {
                                   captured = content;
                                 }
                                 dispatch_semaphore_signal(sem);
                               }];
  long waited =
      dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC)));
  if (out_err) {
    *out_err = (waited != 0) ? -3 : errCode;
  }
  return captured;
}

/// Builds an `SCContentFilter` excluding the given set of `CGWindowID`s and counts the windows hit.
SCContentFilter *nndesk_build_content_filter_excluding(SCDisplay *display,
                                                       SCShareableContent *content,
                                                       NSArray<NSNumber *> *win_nums,
                                                       NSUInteger *matched_out)
    API_AVAILABLE(macos(12.3)) {
  if (win_nums.count == 0 || !content) {
    if (matched_out) *matched_out = 0;
    return [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
  }
  NSSet<NSNumber *> *targetSet = [NSSet setWithArray:win_nums];
  NSMutableArray<SCWindow *> *matched = [NSMutableArray arrayWithCapacity:win_nums.count];
  for (SCWindow *win in content.windows) {
    if ([targetSet containsObject:@(win.windowID)]) {
      [matched addObject:win];
    }
  }
  if (matched_out) *matched_out = matched.count;
  return [[SCContentFilter alloc] initWithDisplay:display excludingWindows:matched];
}

/// Samples the current global cursor's physical pixel coordinates and visibility relative to the
/// target display and writes them into `out_result`.
void nndesk_fill_frame_cursor_metrics(CGDirectDisplayID display_id,
                                      NNDeskSckFrameResult *out_result) {
  if (!out_result) return;
  CGRect bounds = CGRectZero;
  uint32_t srcW = 0, srcH = 0;
  uint16_t hz = 60;
  nndesk_query_display_metrics(display_id, &bounds, &srcW, &srcH, &hz);
  out_result->source_width = srcW;
  out_result->source_height = srcH;
  out_result->display_hz = hz;
  out_result->cursor_visible = 0;

  CGEventRef ev = CGEventCreate(NULL);
  if (ev) {
    CGPoint loc = CGEventGetLocation(ev);
    CFRelease(ev);
    double sx = bounds.size.width > 0.0 ? ((double)srcW / bounds.size.width) : 1.0;
    double sy = bounds.size.height > 0.0 ? ((double)srcH / bounds.size.height) : 1.0;
    out_result->cursor_x = (int32_t)llround((loc.x - bounds.origin.x) * sx);
    out_result->cursor_y = (int32_t)llround((loc.y - bounds.origin.y) * sy);
    BOOL inside = loc.x >= bounds.origin.x && loc.y >= bounds.origin.y &&
                  loc.x < bounds.origin.x + bounds.size.width &&
                  loc.y < bounds.origin.y + bounds.size.height;
    out_result->cursor_visible = (CGCursorIsVisible() && inside) ? 1 : 0;
  }
}

/// Registers a newly created capturer and returns a copy of the current global excluded windows and
/// generation, so new streams and auto recovered streams inherit the privacy filter automatically.
NSArray<NSNumber *> *nndesk_register_capturer_and_copy_excluded(id<NNDeskSckFilterTarget> capturer,
                                                                uint64_t *out_epoch) {
  nndesk_ensure_global_registry();
  [g_nndesk_registry_lock lock];
  if (capturer) {
    [g_nndesk_active_capturers addObject:capturer];
  }
  NSArray<NSNumber *> *copied = [g_nndesk_global_excluded_windows copy] ?: @[];
  if (out_epoch) {
    *out_epoch = g_nndesk_global_active_epoch;
  }
  [g_nndesk_registry_lock unlock];
  return copied;
}

/// Atomically allocates a monotonically increasing non-zero filter effective generation.
uint64_t nndesk_next_filter_epoch(void) {
  uint64_t next =
      atomic_fetch_add_explicit(&g_nndesk_filter_epoch_counter, 1, memory_order_relaxed);
  return next == 0 ? 1 : next;
}

/// Returns the globally latest effective privacy exclusion window generation.
uint64_t nndesk_global_active_filter_epoch(void) {
  nndesk_ensure_global_registry();
  [g_nndesk_registry_lock lock];
  uint64_t ep = g_nndesk_global_active_epoch;
  [g_nndesk_registry_lock unlock];
  return ep;
}

/// Detects whether the current macOS version supports ScreenCaptureKit (macOS 12.3+).
bool nndesk_sck_is_available(void) {
  if (@available(macOS 12.3, *)) return true;
  return false;
}

/// Enumerates the physical resolution, logical origin, refresh rate and scale percentage of every
/// active display on this host.
uint32_t nndesk_sck_enumerate_displays(NNDeskMacDisplayInfo *out_displays, uint32_t max_count) {
  if (!out_displays || max_count == 0) return 0;
  uint32_t result_count = 0;
  @autoreleasepool {
    CGDirectDisplayID ids[NNDESK_MAX_DISPLAYS];
    uint32_t count = 0;
    uint32_t limit = max_count < NNDESK_MAX_DISPLAYS ? max_count : NNDESK_MAX_DISPLAYS;
    if (CGGetActiveDisplayList(limit, ids, &count) == kCGErrorSuccess) {
      for (uint32_t i = 0; i < count; i++) {
        CGDirectDisplayID did = ids[i];
        NNDeskMacDisplayInfo *info = &out_displays[i];
        memset(info, 0, sizeof(*info));
        CGRect bounds = CGRectZero;
        nndesk_query_display_metrics(did, &bounds, &info->pixel_width, &info->pixel_height,
                                     &info->refresh_hz);
        info->cg_display_id = did;
        // The vendor ID is the only reliable identity source for virtual displays: guessing by
        // enumeration index or "external means virtual" is not allowed.
        info->vendor_id = CGDisplayVendorNumber(did);
        info->logical_x = (int32_t)llround(bounds.origin.x);
        info->logical_y = (int32_t)llround(bounds.origin.y);
        info->logical_width = (uint32_t)MAX(1.0, llround(bounds.size.width));
        info->logical_height = (uint32_t)MAX(1.0, llround(bounds.size.height));
        info->is_primary = CGDisplayIsMain(did) ? 1 : 0;
        double scale = (double)info->pixel_width * 100.0 / (double)MAX(info->logical_width, 1u);
        info->scale_percent = (uint16_t)MAX(100.0, llround(scale));
        NSString *label = CGDisplayIsBuiltin(did)
                              ? @"Built-in Display"
                              : [NSString stringWithFormat:@"External Display %u", i + 1];
        const char *utf8 = label.UTF8String;
        if (utf8) strncpy(info->name, utf8, NNDESK_DISPLAY_NAME_CAP - 1);
      }
      result_count = count;
    }
  }
  return result_count;
}

/// Globally sets the `CGWindowID` list that every active and new ScreenCaptureKit capture stream
/// must exclude, returning the monotonic confirmed `filter_epoch`.
uint64_t nndesk_sck_set_global_excluded_windows(const uint32_t *window_ids, uint32_t count) {
  if (@available(macOS 12.3, *)) {
    @autoreleasepool {
      nndesk_ensure_global_registry();
      NSMutableArray<NSNumber *> *nums = [NSMutableArray arrayWithCapacity:count];
      if (window_ids) {
        for (uint32_t i = 0; i < count; i++) [nums addObject:@(window_ids[i])];
      }
      [g_nndesk_registry_lock lock];
      g_nndesk_global_excluded_windows = [nums copy];
      NSArray<id<NNDeskSckFilterTarget>> *live = g_nndesk_active_capturers.allObjects;
      [g_nndesk_registry_lock unlock];

      uint64_t epoch = nndesk_next_filter_epoch();
      for (id<NNDeskSckFilterTarget> cap in live) {
        uint64_t applied = [cap applyExcludedWindowNumbers:nums];
        if (applied == 0) return 0;
        epoch = applied;
      }
      [g_nndesk_registry_lock lock];
      g_nndesk_global_active_epoch = epoch;
      [g_nndesk_registry_lock unlock];
      return epoch;
    }
  }
  return 0;
}
