// macOS 两阶段零泄密防窥保护幕（`CGShieldingWindowLevel`）、`SetsCursorInBackground` 隐藏物理光标、
// `⌃⌥P` 本地紧急退出与 `CGSetDisplayTransferByTable` 全黑 Gamma LUT 真熄屏（1s 压制定时器）桥接实现。
//
// 核心防黑屏自锁顺序：
// 1. `nndesk_mac_privacy_prepare_hidden` 在 AppKit 主线程创建 `alphaValue = 0.0` 全透明屏蔽窗并返回 `CGWindowID` 数组；
// 2. 组合根将 `CGWindowID` 同步给 `ScreenCapturer::set_excluded_windows` 并确认新一代过滤器 `filter_epoch` 生效；
// 3. `nndesk_mac_privacy_reveal` 将窗口置为 `alphaValue = 1.0`、隐藏本地光标并按需开启全黑 Gamma LUT。
//
// @author kongweiguang

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <dlfcn.h>
#include <stdbool.h>
#include <stdint.h>
#include <unistd.h>

typedef void (*NNDeskMacEmergencyHotkeyFn)(void);
typedef void (*NNDeskMacLayoutChangedFn)(const uint32_t *window_ids, size_t count);
typedef int32_t (*CGSDefaultConnectionFn)(void);
typedef int32_t (*CGSSetConnectionPropertyFn)(int32_t, int32_t, CFStringRef, CFTypeRef);

static NSMutableArray<NSWindow *> *g_privacy_windows = nil;
static id g_screen_observer = nil;
static dispatch_source_t g_gamma_timer = nil;
static CFMachPortRef g_key_tap = NULL;
static CFRunLoopSourceRef g_key_tap_source = NULL;
static bool g_pointer_hidden = false;
static bool g_gamma_dark = false;
static bool g_eaten_p = false;
static bool g_show_notice = true;
static uint32_t g_our_virtual_vendor = 0x4E4E;
static NNDeskMacEmergencyHotkeyFn g_on_hotkey_cb = NULL;
static NNDeskMacLayoutChangedFn g_on_layout_cb = NULL;
static NSImage *g_artwork_image = nil;
static NSImage *g_brand_image = nil;

static const uint32_t kPlaceholderVendor = 0x756E6B6E;
static const uint32_t kPlaceholderModel = 0x76697274;
static const int64_t kVK_ANSI_P = 0x23;

// 在 AppKit 主线程同步执行闭包；若当前无 GUI 主循环且非主线程则返回 false。
static bool run_on_appkit_main_sync(void (^block)(void)) {
    if ([NSThread isMainThread]) {
        block();
        return true;
    }
    if (NSApp == nil) {
        return false;
    }
    dispatch_sync(dispatch_get_main_queue(), block);
    return true;
}

// 探测当前进程是否具备可用的 AppKit 主线程/NSApp 环境。
bool nndesk_mac_privacy_is_supported(void) {
    @autoreleasepool {
        return NSApp != nil || [NSThread isMainThread];
    }
}

// 注册物理紧急退出热键回调与显示器插拔透明窗口重建回调。
void nndesk_mac_privacy_set_callbacks(
    NNDeskMacEmergencyHotkeyFn on_hotkey,
    NNDeskMacLayoutChangedFn on_layout
) {
    g_on_hotkey_cb = on_hotkey;
    g_on_layout_cb = on_layout;
}

// 动态开启后台进程连接级光标显隐权限（`SetsCursorInBackground`）。
static bool enable_background_cursor_control(void) {
    static bool s_checked = false;
    static bool s_ok = false;
    if (s_checked) {
        return s_ok;
    }
    s_checked = true;
    void *conn_sym = dlsym(RTLD_DEFAULT, "_CGSDefaultConnection");
    void *set_sym = dlsym(RTLD_DEFAULT, "CGSSetConnectionProperty");
    if (!conn_sym || !set_sym) {
        return false;
    }
    int32_t cid = ((CGSDefaultConnectionFn)conn_sym)();
    int32_t rc = ((CGSSetConnectionPropertyFn)set_sym)(
        cid, cid, CFSTR("SetsCursorInBackground"), kCFBooleanTrue
    );
    s_ok = (rc == 0);
    return s_ok;
}

static uint32_t apply_zero_gamma_on_real_displays(void) {
    const CGGammaValue zero[2] = {0.0f, 0.0f};
    CGDirectDisplayID ids[32];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(32, ids, &count) != kCGErrorSuccess) {
        return 0;
    }
    uint32_t applied = 0;
    for (uint32_t i = 0; i < count; i++) {
        uint32_t vendor = CGDisplayVendorNumber(ids[i]);
        uint32_t model = CGDisplayModelNumber(ids[i]);
        if (vendor == g_our_virtual_vendor ||
            (vendor == kPlaceholderVendor && model == kPlaceholderModel)) {
            continue;
        }
        if (CGSetDisplayTransferByTable(ids[i], 2, zero, zero, zero) == kCGErrorSuccess) {
            applied++;
        }
    }
    return applied;
}

static void stop_gamma_timer_and_restore_colorsync(void) {
    if (g_gamma_timer) {
        dispatch_source_cancel(g_gamma_timer);
        g_gamma_timer = nil;
    }
    if (g_gamma_dark) {
        CGDisplayRestoreColorSyncSettings();
        g_gamma_dark = false;
    }
}

// 供看门狗与冷启动在任意线程无锁幂等恢复系统鼠标光标与物理屏 ColorSync Gamma LUT。
void nndesk_mac_restore_gamma_and_cursor(void) {
    CGDisplayRestoreColorSyncSettings();
    CGDisplayShowCursor(CGMainDisplayID());
}

static NSColor *srgb_color(CGFloat r, CGFloat g, CGFloat b) {
    return [NSColor colorWithSRGBRed:r / 255.0 green:g / 255.0 blue:b / 255.0 alpha:1.0];
}

static NSFont *curtain_font(CGFloat size, NSFontWeight weight) {
    NSFont *font = [NSFont fontWithName:@"PingFang SC" size:size];
    if (!font) {
        font = [NSFont systemFontOfSize:size weight:weight];
    }
    return font;
}

static NSDictionary *text_attributes(NSFont *font, NSColor *color, CGFloat kern) {
    NSMutableParagraphStyle *style = [[NSMutableParagraphStyle alloc] init];
    style.alignment = NSTextAlignmentCenter;
    return @{
        NSFontAttributeName: font,
        NSForegroundColorAttributeName: color,
        NSParagraphStyleAttributeName: style,
        NSKernAttributeName: @(kern),
    };
}

static NSSize measure_text(NSString *text, NSDictionary *attrs) {
    return [text sizeWithAttributes:attrs];
}

static void draw_centered_text(NSString *text, NSRect rect, NSDictionary *attrs) {
    NSSize size = measure_text(text, attrs);
    CGFloat x = rect.origin.x + (rect.size.width - size.width) * 0.5;
    CGFloat y = rect.origin.y + (rect.size.height - size.height) * 0.5;
    [text drawInRect:NSMakeRect(x, y, size.width, size.height) withAttributes:attrs];
}

static void draw_rounded_rect(NSRect rect, CGFloat radius, NSColor *fill, NSColor *border, CGFloat border_width) {
    NSBezierPath *path = [NSBezierPath bezierPathWithRoundedRect:rect xRadius:radius yRadius:radius];
    [fill setFill];
    [path fill];
    if (border) {
        [border setStroke];
        [path setLineWidth:border_width];
        [path stroke];
    }
}

@interface NNDeskPrivacyCurtainView : NSView
@end

@implementation NNDeskPrivacyCurtainView

- (BOOL)isFlipped {
    return YES;
}

- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    NSRect bounds = self.bounds;
    [[NSColor blackColor] setFill];
    NSRectFill(bounds);
    if (!g_show_notice) {
        return;
    }
    if (g_artwork_image && g_artwork_image.size.width > 0 && g_artwork_image.size.height > 0) {
        NSSize src = g_artwork_image.size;
        CGFloat dst_aspect = bounds.size.width / MAX(bounds.size.height, 1.0);
        CGFloat src_aspect = src.width / src.height;
        NSRect from;
        if (src_aspect > dst_aspect) {
            CGFloat crop_w = src.height * dst_aspect;
            from = NSMakeRect((src.width - crop_w) * 0.5, 0, crop_w, src.height);
        } else {
            CGFloat crop_h = src.width / dst_aspect;
            from = NSMakeRect(0, (src.height - crop_h) * 0.5, src.width, crop_h);
        }
        [g_artwork_image drawInRect:bounds
                           fromRect:from
                          operation:NSCompositingOperationCopy
                           fraction:1.0
                    respectFlipped:YES
                             hints:nil];
    } else {
        [srgb_color(6, 13, 27) setFill];
        NSRectFill(bounds);
    }

    CGFloat w = bounds.size.width;
    CGFloat h = bounds.size.height;
    BOOL stacked = (w < h) || (w < 680.0);
    NSFont *brand_font = curtain_font(14.0, NSFontWeightSemibold);
    NSFont *title_font = curtain_font(30.0, NSFontWeightSemibold);
    NSFont *subtitle_font = curtain_font(15.0, NSFontWeightRegular);
    NSFont *hint_font = curtain_font(13.0, NSFontWeightRegular);
    NSFont *keycap_font = curtain_font(12.5, NSFontWeightSemibold);
    NSDictionary *brand_attrs = text_attributes(brand_font, srgb_color(157, 184, 223), 0.0);
    NSDictionary *title_attrs = text_attributes(title_font, srgb_color(241, 246, 255), 0.0);
    NSDictionary *subtitle_attrs = text_attributes(subtitle_font, srgb_color(180, 197, 220), 0.0);
    NSDictionary *hint_attrs = text_attributes(hint_font, srgb_color(159, 182, 212), 0.0);
    NSDictionary *keycap_attrs = text_attributes(keycap_font, srgb_color(230, 240, 255), 0.0);
    NSDictionary *plus_attrs = text_attributes(hint_font, srgb_color(126, 151, 184), 0.0);
    NSDictionary *action_attrs = text_attributes(hint_font, srgb_color(214, 228, 247), 0.0);

    NSString *prefix = @"本机按";
    NSString *action = @"紧急退出隐私防窥";
    NSString *ctrl_text = @"⌃ Control";
    NSString *alt_text = @"⌥ Option";
    NSString *p_text = @"P";
    CGFloat keycap_h = 26.0;
    CGFloat keycap_ctrl_w = measure_text(ctrl_text, keycap_attrs).width + 16.0;
    CGFloat keycap_alt_w = measure_text(alt_text, keycap_attrs).width + 16.0;
    CGFloat keycap_p_w = measure_text(p_text, keycap_attrs).width + 16.0;
    CGFloat prefix_w = measure_text(prefix, hint_attrs).width;
    CGFloat action_w = measure_text(action, action_attrs).width;
    CGFloat plus_w = measure_text(@"+", plus_attrs).width;
    CGFloat key_row_w = prefix_w + 8.0 + keycap_ctrl_w + 5.0 + plus_w + 5.0 +
                        keycap_alt_w + 5.0 + plus_w + 5.0 + keycap_p_w;
    CGFloat hint_h = stacked ? 78.0 : 46.0;
    CGFloat row_w = stacked ? MAX(key_row_w, action_w) : (key_row_w + 10.0 + action_w);
    CGFloat hint_w = MIN(row_w + 32.0, MAX(w - 24.0, 160.0));

    CGFloat medallion = 84.0;
    CGFloat total_h = medallion + 10.0 + 20.0 + 14.0 + 40.0 + 6.0 + 22.0 + 24.0 + hint_h;
    CGFloat top = MAX((h - total_h) * 0.5, 0.0);
    CGFloat y = top;

    NSRect medallion_rect = NSMakeRect((w - medallion) * 0.5, y, medallion, medallion);
    draw_rounded_rect(medallion_rect, medallion * 0.5, srgb_color(12, 26, 46), srgb_color(47, 91, 146), 1.5);
    NSRect icon_rect = NSInsetRect(medallion_rect, 11.0, 11.0);
    if (g_brand_image && g_brand_image.size.width > 0) {
        [g_brand_image drawInRect:icon_rect
                         fromRect:NSZeroRect
                        operation:NSCompositingOperationSourceOver
                         fraction:1.0
                  respectFlipped:YES
                           hints:nil];
    } else {
        draw_centered_text(@"N", icon_rect, text_attributes(curtain_font(30.0, NSFontWeightSemibold), srgb_color(157, 200, 255), 0.0));
    }
    y += medallion + 10.0;

    draw_centered_text(@"nnDesk", NSMakeRect(0, y, w, 20.0), brand_attrs);
    y += 20.0 + 14.0;
    draw_centered_text(@"隐私防窥模式已开启", NSMakeRect(0, y, w, 40.0), title_attrs);
    y += 40.0 + 6.0;
    draw_centered_text(@"此屏幕正在受到远程安全保护", NSMakeRect(0, y, w, 22.0), subtitle_attrs);
    y += 22.0 + 24.0;

    NSRect hint_rect = NSMakeRect((w - hint_w) * 0.5, y, hint_w, hint_h);
    draw_rounded_rect(hint_rect, hint_h * 0.5, srgb_color(17, 32, 56), srgb_color(43, 70, 107), 1.0);
    CGFloat line_h = 26.0;
    CGFloat text_y;
    CGFloat key_y;
    if (stacked) {
        text_y = hint_rect.origin.y + 10.0;
        key_y = text_y;
    } else {
        text_y = hint_rect.origin.y + (hint_h - line_h) * 0.5;
        key_y = text_y;
    }
    CGFloat content_w = stacked ? key_row_w : row_w;
    CGFloat x = hint_rect.origin.x + MAX((hint_w - content_w) * 0.5, 0.0);
    draw_centered_text(prefix, NSMakeRect(x, text_y, prefix_w, line_h), hint_attrs);
    x += prefix_w + 8.0;
    NSRect ctrl_rect = NSMakeRect(x, key_y, keycap_ctrl_w, keycap_h);
    draw_rounded_rect(ctrl_rect, 6.0, srgb_color(26, 46, 76), srgb_color(61, 94, 140), 1.0);
    draw_centered_text(ctrl_text, ctrl_rect, keycap_attrs);
    x += keycap_ctrl_w + 5.0;
    draw_centered_text(@"+", NSMakeRect(x, text_y, plus_w, line_h), plus_attrs);
    x += plus_w + 5.0;
    NSRect alt_rect = NSMakeRect(x, key_y, keycap_alt_w, keycap_h);
    draw_rounded_rect(alt_rect, 6.0, srgb_color(26, 46, 76), srgb_color(61, 94, 140), 1.0);
    draw_centered_text(alt_text, alt_rect, keycap_attrs);
    x += keycap_alt_w + 5.0;
    draw_centered_text(@"+", NSMakeRect(x, text_y, plus_w, line_h), plus_attrs);
    x += plus_w + 5.0;
    NSRect p_rect = NSMakeRect(x, key_y, keycap_p_w, keycap_h);
    draw_rounded_rect(p_rect, 6.0, srgb_color(26, 46, 76), srgb_color(61, 94, 140), 1.0);
    draw_centered_text(p_text, p_rect, keycap_attrs);
    if (stacked) {
        CGFloat action_y = text_y + line_h + 6.0;
        draw_centered_text(action, NSMakeRect(hint_rect.origin.x, action_y, hint_w, line_h), action_attrs);
    } else {
        x += keycap_p_w + 10.0;
        draw_centered_text(action, NSMakeRect(x, text_y, action_w, line_h), action_attrs);
    }
}

@end

static NSView *build_curtain_view(NSSize size, bool show_notice) {
    (void)show_notice;
    return [[NNDeskPrivacyCurtainView alloc] initWithFrame:NSMakeRect(0, 0, size.width, size.height)];
}

static void rebuild_transparent_windows_on_main(void) {
    if (!g_privacy_windows) {
        g_privacy_windows = [[NSMutableArray alloc] init];
    }
    for (NSWindow *old in g_privacy_windows) {
        [old orderOut:nil];
    }
    [g_privacy_windows removeAllObjects];

    NSInteger shield_level = (NSInteger)CGShieldingWindowLevel();
    for (NSScreen *screen in [NSScreen screens]) {
        NSWindow *w = [[NSWindow alloc] initWithContentRect:screen.frame
                                                  styleMask:NSWindowStyleMaskBorderless
                                                    backing:NSBackingStoreBuffered
                                                      defer:NO];
        [w setReleasedWhenClosed:NO];
        w.backgroundColor = [NSColor blackColor];
        w.opaque = YES;
        w.hasShadow = NO;
        w.ignoresMouseEvents = YES;
        w.level = shield_level;
        w.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                               NSWindowCollectionBehaviorFullScreenAuxiliary |
                               NSWindowCollectionBehaviorStationary |
                               NSWindowCollectionBehaviorIgnoresCycle;
        w.sharingType = NSWindowSharingNone;
        w.alphaValue = 0.0;
        w.contentView = build_curtain_view(screen.frame.size, g_show_notice);
        [w setFrame:screen.frame display:NO];
        [w orderFrontRegardless];
        [g_privacy_windows addObject:w];
    }
}

static void hide_all_on_main(void);

static CGEventRef privacy_event_tap_cb(
    CGEventTapProxy proxy,
    CGEventType type,
    CGEventRef event,
    void *refcon
) {
    (void)proxy;
    (void)refcon;
    if (type == kCGEventTapDisabledByTimeout || type == kCGEventTapDisabledByUserInput) {
        if (g_key_tap) {
            CGEventTapEnable(g_key_tap, true);
        }
        return event;
    }
    if (CGEventGetIntegerValueField(event, kCGEventSourceUnixProcessID) == (int64_t)getpid() ||
        CGEventGetIntegerValueField(event, kCGEventSourceUserData) != 0) {
        return event;
    }
    if (CGEventGetIntegerValueField(event, kCGKeyboardEventKeycode) != kVK_ANSI_P) {
        return event;
    }
    if (type == kCGEventKeyUp && g_eaten_p) {
        g_eaten_p = false;
        return NULL;
    }
    CGEventFlags flags = CGEventGetFlags(event);
    bool ctrl = (flags & kCGEventFlagMaskControl) != 0;
    bool alt = (flags & kCGEventFlagMaskAlternate) != 0;
    bool cmd = (flags & kCGEventFlagMaskCommand) != 0;
    if (type == kCGEventKeyDown && ctrl && alt && !cmd) {
        if (!g_eaten_p && CGEventGetIntegerValueField(event, kCGKeyboardEventAutorepeat) == 0) {
            dispatch_async(dispatch_get_main_queue(), ^{
                hide_all_on_main();
                if (g_on_hotkey_cb) {
                    g_on_hotkey_cb();
                }
            });
        }
        g_eaten_p = true;
        return NULL;
    }
    return event;
}

static void install_hotkey_and_screen_observer_on_main(void) {
    if (!g_screen_observer) {
        g_screen_observer = [[NSNotificationCenter defaultCenter]
            addObserverForName:NSApplicationDidChangeScreenParametersNotification
                        object:nil
                         queue:[NSOperationQueue mainQueue]
                    usingBlock:^(NSNotification *note) {
                        (void)note;
                        if (g_privacy_windows.count == 0) {
                            return;
                        }
                        rebuild_transparent_windows_on_main();
                        if (g_gamma_dark) {
                            apply_zero_gamma_on_real_displays();
                        }
                        if (g_on_layout_cb && g_privacy_windows.count > 0) {
                            size_t n = g_privacy_windows.count > 32 ? 32 : g_privacy_windows.count;
                            NSMutableData *buf = [NSMutableData dataWithLength:n * sizeof(uint32_t)];
                            uint32_t *ids = (uint32_t *)buf.mutableBytes;
                            for (size_t i = 0; i < n; i++) {
                                ids[i] = (uint32_t)g_privacy_windows[i].windowNumber;
                            }
                            NNDeskMacLayoutChangedFn cb = g_on_layout_cb;
                            // 异步派发到交互优先级后台队列：避免阻塞 AppKit 主线程导致 SCShareableContent 与 reveal dispatch_sync 互锁。
                            dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0), ^{
                                cb((const uint32_t *)buf.bytes, n);
                            });
                        }
                    }];
    }
    if (!g_key_tap) {
        CGEventMask mask = ((CGEventMask)1 << kCGEventKeyDown) | ((CGEventMask)1 << kCGEventKeyUp);
        g_key_tap = CGEventTapCreate(
            kCGHIDEventTap, kCGHeadInsertEventTap, kCGEventTapOptionDefault, mask, privacy_event_tap_cb, NULL
        );
        if (g_key_tap) {
            g_key_tap_source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, g_key_tap, 0);
            if (g_key_tap_source) {
                CFRunLoopAddSource(CFRunLoopGetMain(), g_key_tap_source, kCFRunLoopCommonModes);
            }
            CGEventTapEnable(g_key_tap, true);
        }
    }
}

static void hide_all_on_main(void) {
    stop_gamma_timer_and_restore_colorsync();
    g_eaten_p = false;
    if (g_pointer_hidden) {
        CGDisplayShowCursor(CGMainDisplayID());
        g_pointer_hidden = false;
    }
    if (g_key_tap) {
        CGEventTapEnable(g_key_tap, false);
        CFMachPortInvalidate(g_key_tap);
        CFRelease(g_key_tap);
        g_key_tap = NULL;
    }
    if (g_key_tap_source) {
        CFRunLoopRemoveSource(CFRunLoopGetMain(), g_key_tap_source, kCFRunLoopCommonModes);
        CFRelease(g_key_tap_source);
        g_key_tap_source = NULL;
    }
    if (g_screen_observer) {
        [[NSNotificationCenter defaultCenter] removeObserver:g_screen_observer];
        g_screen_observer = nil;
    }
    for (NSWindow *w in g_privacy_windows) {
        [w orderOut:nil];
    }
    [g_privacy_windows removeAllObjects];
    g_artwork_image = nil;
    g_brand_image = nil;
}

// 第一阶段：创建 `alphaValue = 0.0` 的 `CGShieldingWindowLevel` 遮罩窗并写出 `CGWindowID` 列表。
int32_t nndesk_mac_privacy_prepare_hidden(
    bool show_notice,
    uint32_t our_virtual_vendor,
    const uint8_t *artwork_bytes,
    size_t artwork_len,
    const uint8_t *brand_bytes,
    size_t brand_len,
    uint32_t *out_window_ids,
    size_t max_window_ids,
    size_t *out_count
) {
    if (!out_window_ids || !out_count || max_window_ids == 0) {
        return -1;
    }
    __block size_t written = 0;
    bool ran = run_on_appkit_main_sync(^{
        g_show_notice = show_notice;
        g_our_virtual_vendor = our_virtual_vendor;
        if (show_notice && artwork_bytes && artwork_len > 0) {
            NSData *data = [NSData dataWithBytes:artwork_bytes length:artwork_len];
            g_artwork_image = [[NSImage alloc] initWithData:data];
        } else {
            g_artwork_image = nil;
        }
        if (show_notice && brand_bytes && brand_len > 0) {
            NSData *data = [NSData dataWithBytes:brand_bytes length:brand_len];
            g_brand_image = [[NSImage alloc] initWithData:data];
        } else {
            g_brand_image = nil;
        }
        if (g_privacy_windows.count == 0) {
            rebuild_transparent_windows_on_main();
        } else {
            for (NSWindow *w in g_privacy_windows) {
                w.contentView = build_curtain_view(w.frame.size, g_show_notice);
            }
        }
        install_hotkey_and_screen_observer_on_main();
        size_t n = g_privacy_windows.count;
        if (n > max_window_ids) {
            n = max_window_ids;
        }
        for (size_t i = 0; i < n; i++) {
            out_window_ids[i] = (uint32_t)g_privacy_windows[i].windowNumber;
        }
        written = n;
    });
    if (!ran) {
        return -2;
    }
    *out_count = written;
    return 0;
}

// 第二阶段：确认采集器已排除上述 `CGWindowID` 后，将遮罩窗显影为 `alpha = 1.0`、隐藏本地光标并按需开启全黑 Gamma LUT。
int32_t nndesk_mac_privacy_reveal(bool hide_cursor, bool enable_black_gamma) {
    __block int32_t status = 0;
    bool ran = run_on_appkit_main_sync(^{
        if (g_privacy_windows.count == 0) {
            status = -3;
            return;
        }
        for (NSWindow *w in g_privacy_windows) {
            w.alphaValue = 1.0;
        }
        if (hide_cursor && !g_pointer_hidden) {
            if (enable_background_cursor_control() &&
                CGDisplayHideCursor(CGMainDisplayID()) == kCGErrorSuccess) {
                g_pointer_hidden = true;
            }
        } else if (!hide_cursor && g_pointer_hidden) {
            CGDisplayShowCursor(CGMainDisplayID());
            g_pointer_hidden = false;
        }

        if (enable_black_gamma) {
            uint32_t darkened = apply_zero_gamma_on_real_displays();
            g_gamma_dark = (darkened > 0);
            if (!g_gamma_timer && g_gamma_dark) {
                g_gamma_timer = dispatch_source_create(
                    DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue()
                );
                dispatch_source_set_timer(
                    g_gamma_timer,
                    dispatch_time(DISPATCH_TIME_NOW, (int64_t)NSEC_PER_SEC),
                    NSEC_PER_SEC,
                    100 * NSEC_PER_MSEC
                );
                dispatch_source_set_event_handler(g_gamma_timer, ^{
                    if (g_gamma_dark) {
                        apply_zero_gamma_on_real_displays();
                    }
                });
                dispatch_resume(g_gamma_timer);
            }
        } else {
            stop_gamma_timer_and_restore_colorsync();
        }
    });
    return ran ? status : -2;
}

// 关闭 macOS 防窥保护幕并同步还原全黑 Gamma LUT 与系统光标。
void nndesk_mac_privacy_hide(void) {
    if (!run_on_appkit_main_sync(^{
            hide_all_on_main();
        })) {
        nndesk_mac_restore_gamma_and_cursor();
    }
}
