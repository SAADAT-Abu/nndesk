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
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <unistd.h>

typedef void (*NNDeskMacEmergencyHotkeyFn)(void);
typedef void (*NNDeskMacLayoutChangedFn)(const uint32_t *window_ids, size_t count);
typedef int32_t (*CGSDefaultConnectionFn)(void);
typedef int32_t (*CGSSetConnectionPropertyFn)(int32_t, int32_t, CFStringRef, CFTypeRef);

static NSMutableArray<NSWindow *> *g_privacy_windows = nil;
static NSMutableArray<NSWindow *> *g_retiring_windows = nil;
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

static NSColor *srgb_color_a(CGFloat r, CGFloat g, CGFloat b, CGFloat a) {
    return [NSColor colorWithSRGBRed:r / 255.0 green:g / 255.0 blue:b / 255.0 alpha:a];
}

static NSColor *srgb_color(CGFloat r, CGFloat g, CGFloat b) {
    return srgb_color_a(r, g, b, 1.0);
}

// 设计原因：中文环境系统字体自动选用 PingFang SC，同时严格遵守传入 NSFontWeight；
// 旧实现按名称创建字体会丢失 Semibold/Medium 字重，导致标题全部退化为常规体。
static NSFont *curtain_font(CGFloat size, NSFontWeight weight) {
    return [NSFont systemFontOfSize:size weight:weight];
}

// 绘制品牌图标背后的柔和蓝色径向辉光：中心约 0.22 alpha，到半径处平滑归零，避免硬边圆形底托。
static void draw_radial_glow(NSRect rect, CGFloat r, CGFloat g, CGFloat b, CGFloat alpha) {
    if (rect.size.width <= 0.0 || rect.size.height <= 0.0 || alpha <= 0.0) {
        return;
    }
    CGContextRef ctx = [[NSGraphicsContext currentContext] CGContext];
    if (!ctx) {
        return;
    }
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (!space) {
        return;
    }
    CGFloat comps[8] = {
        r / 255.0, g / 255.0, b / 255.0, alpha,
        r / 255.0, g / 255.0, b / 255.0, 0.0
    };
    CGFloat locations[2] = {0.0, 1.0};
    CGGradientRef gradient = CGGradientCreateWithColorComponents(space, comps, locations, 2);
    if (gradient) {
        CGPoint center = CGPointMake(NSMidX(rect), NSMidY(rect));
        CGFloat radius = MIN(rect.size.width, rect.size.height) * 0.5;
        CGContextSaveGState(ctx);
        CGContextDrawRadialGradient(ctx, gradient, center, 0.0, center, radius, 0);
        CGContextRestoreGState(ctx);
        CGGradientRelease(gradient);
    }
    CGColorSpaceRelease(space);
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
    CGFloat avail_w = MAX(w - 32.0, 1.0);
    CGFloat avail_h = MAX(h - 32.0, 1.0);
    NSString *brand_text = @"nnDesk";
    NSString *title_text = @"隐私防窥模式已开启";
    NSString *subtitle_text = @"此屏幕正在受到远程安全保护";
    NSString *prefix_text = @"本机按";
    NSString *action_text = @"紧急退出隐私防窥";
    NSString *ctrl_text = @"⌃ Control";
    NSString *alt_text = @"⌥ Option";
    NSString *p_text = @"P";
    NSString *plus_text = @"+";
    NSColor *brand_color = srgb_color(157, 184, 223);
    NSColor *title_color = srgb_color(241, 246, 255);
    NSColor *subtitle_color = srgb_color(180, 197, 220);
    NSColor *hint_color = srgb_color(159, 182, 212);
    NSColor *keycap_color = srgb_color(230, 240, 255);
    NSColor *plus_color = srgb_color(126, 151, 184);
    NSColor *action_color = srgb_color(214, 228, 247);

    NSFont *brand_font = nil;
    NSFont *title_font = nil;
    NSFont *subtitle_font = nil;
    NSFont *hint_font = nil;
    NSFont *keycap_font = nil;
    NSDictionary *brand_attrs = nil;
    NSDictionary *title_attrs = nil;
    NSDictionary *subtitle_attrs = nil;
    NSDictionary *hint_attrs = nil;
    NSDictionary *keycap_attrs = nil;
    NSDictionary *plus_attrs = nil;
    NSDictionary *action_attrs = nil;
    NSSize brand_size = NSZeroSize;
    NSSize title_size = NSZeroSize;
    NSSize subtitle_size = NSZeroSize;
    NSSize prefix_size = NSZeroSize;
    NSSize ctrl_size = NSZeroSize;
    NSSize alt_size = NSZeroSize;
    NSSize p_size = NSZeroSize;
    NSSize plus_size = NSZeroSize;
    NSSize action_size = NSZeroSize;
    CGFloat glow = 0.0;
    CGFloat gap_glow_brand = 0.0;
    CGFloat gap_brand_title = 0.0;
    CGFloat gap_title_subtitle = 0.0;
    CGFloat gap_subtitle_hint = 0.0;
    CGFloat brand_h = 0.0;
    CGFloat title_h = 0.0;
    CGFloat subtitle_h = 0.0;
    CGFloat keycap_h = 0.0;
    CGFloat line_h = 0.0;
    CGFloat prefix_w = 0.0;
    CGFloat action_w = 0.0;
    CGFloat plus_w = 0.0;
    CGFloat ctrl_w = 0.0;
    CGFloat alt_w = 0.0;
    CGFloat p_w = 0.0;
    CGFloat key_row_w = 0.0;
    CGFloat hint_w = 0.0;
    CGFloat hint_h = 0.0;
    CGFloat content_w = 0.0;
    CGFloat total_h = 0.0;
    BOOL stacked = NO;

    // 迭代求解统一等比缩放系数：小屏/竖屏下字体、间距与玻璃外框一起收缩，
    // 保证实测内容宽高严格落在 (w-32)×(h-32) 可用区内，零横向/纵向溢出。
    CGFloat u = 1.0;
    for (int pass = 0; pass < 6; pass++) {
        brand_font = curtain_font(14.0 * u, NSFontWeightSemibold);
        title_font = curtain_font(30.0 * u, NSFontWeightSemibold);
        subtitle_font = curtain_font(15.0 * u, NSFontWeightRegular);
        hint_font = curtain_font(13.0 * u, NSFontWeightRegular);
        keycap_font = curtain_font(12.5 * u, NSFontWeightSemibold);
        brand_attrs = text_attributes(brand_font, brand_color, 0.0);
        title_attrs = text_attributes(title_font, title_color, 0.0);
        subtitle_attrs = text_attributes(subtitle_font, subtitle_color, 0.0);
        hint_attrs = text_attributes(hint_font, hint_color, 0.0);
        keycap_attrs = text_attributes(keycap_font, keycap_color, 0.0);
        plus_attrs = text_attributes(hint_font, plus_color, 0.0);
        action_attrs = text_attributes(hint_font, action_color, 0.0);

        brand_size = measure_text(brand_text, brand_attrs);
        title_size = measure_text(title_text, title_attrs);
        subtitle_size = measure_text(subtitle_text, subtitle_attrs);
        prefix_size = measure_text(prefix_text, hint_attrs);
        ctrl_size = measure_text(ctrl_text, keycap_attrs);
        alt_size = measure_text(alt_text, keycap_attrs);
        p_size = measure_text(p_text, keycap_attrs);
        plus_size = measure_text(plus_text, plus_attrs);
        action_size = measure_text(action_text, action_attrs);

        glow = 104.0 * u;
        gap_glow_brand = 10.0 * u;
        gap_brand_title = 14.0 * u;
        gap_title_subtitle = 6.0 * u;
        gap_subtitle_hint = 24.0 * u;
        brand_h = ceil(brand_size.height) + 4.0 * u + 2.0;
        title_h = ceil(title_size.height) + 4.0 * u + 2.0;
        subtitle_h = ceil(subtitle_size.height) + 4.0 * u + 2.0;
        keycap_h = MAX(26.0 * u,
                       ceil(MAX(ctrl_size.height, MAX(alt_size.height, p_size.height))) + 4.0 * u + 2.0);
        line_h = MAX(keycap_h,
                     ceil(MAX(prefix_size.height, MAX(action_size.height, plus_size.height))) + 4.0 * u + 2.0);
        prefix_w = ceil(prefix_size.width) + ceil(6.0 * u) + 2.0;
        action_w = ceil(action_size.width) + ceil(6.0 * u) + 2.0;
        plus_w = ceil(plus_size.width) + ceil(6.0 * u) + 2.0;
        ctrl_w = ceil(ctrl_size.width) + 2.0 * ceil(10.0 * u) + 2.0;
        alt_w = ceil(alt_size.width) + 2.0 * ceil(10.0 * u) + 2.0;
        p_w = ceil(p_size.width) + 2.0 * ceil(10.0 * u) + 2.0;
        key_row_w = prefix_w + 8.0 * u + ctrl_w + 5.0 * u + plus_w + 5.0 * u +
                    alt_w + 5.0 * u + plus_w + 5.0 * u + p_w;
        CGFloat single_inner_w = key_row_w + 10.0 * u + action_w;
        CGFloat single_hint_w = single_inner_w + 32.0 * u;
        stacked = (w < h) || (single_hint_w > avail_w);
        CGFloat inner_w = stacked ? MAX(key_row_w, action_w) : single_inner_w;
        hint_w = inner_w + 32.0 * u;
        hint_h = stacked ? (10.0 * u + line_h + 6.0 * u + line_h + 10.0 * u)
                         : MAX(46.0 * u, line_h + 16.0 * u);
        content_w = MAX(glow, MAX(hint_w, MAX(ceil(title_size.width) + 8.0 * u,
                    MAX(ceil(subtitle_size.width) + 8.0 * u, ceil(brand_size.width) + 8.0 * u))));
        total_h = glow + gap_glow_brand + brand_h + gap_brand_title + title_h +
                  gap_title_subtitle + subtitle_h + gap_subtitle_hint + hint_h;
        if (content_w <= avail_w && total_h <= avail_h) {
            break;
        }
        CGFloat ratio = MIN(avail_w / MAX(content_w, 1.0), avail_h / MAX(total_h, 1.0));
        u = MAX(0.05, u * ratio * 0.998);
    }

    CGFloat cx = NSMidX(bounds);
    CGFloat y = MAX((h - total_h) * 0.5, 0.0);
    NSRect glow_rect = NSMakeRect(cx - glow * 0.5, y, glow, glow);
    draw_radial_glow(glow_rect, 59.0, 130.0, 246.0, 0.22);
    CGFloat icon = 68.0 * u;
    NSRect icon_rect = NSMakeRect(cx - icon * 0.5, y + (glow - icon) * 0.5, icon, icon);
    if (g_brand_image && g_brand_image.size.width > 0) {
        [g_brand_image drawInRect:icon_rect
                         fromRect:NSZeroRect
                        operation:NSCompositingOperationSourceOver
                         fraction:1.0
                  respectFlipped:YES
                           hints:nil];
    } else {
        draw_centered_text(@"N", icon_rect,
            text_attributes(curtain_font(30.0 * u, NSFontWeightSemibold),
                            srgb_color(157, 200, 255), 0.0));
    }
    y += glow + gap_glow_brand;

    draw_centered_text(brand_text, NSMakeRect(0.0, y, w, brand_h), brand_attrs);
    y += brand_h + gap_brand_title;
    draw_centered_text(title_text, NSMakeRect(0.0, y, w, title_h), title_attrs);
    y += title_h + gap_title_subtitle;
    draw_centered_text(subtitle_text, NSMakeRect(0.0, y, w, subtitle_h), subtitle_attrs);
    y += subtitle_h + gap_subtitle_hint;

    NSRect hint_rect = NSMakeRect(cx - hint_w * 0.5, y, hint_w, hint_h);
    draw_rounded_rect(hint_rect, hint_h * 0.5,
                      srgb_color_a(12, 24, 46, 188.0 / 255.0),
                      srgb_color_a(96, 165, 250, 76.0 / 255.0),
                      MAX(1.0, u));

    CGFloat text_y = stacked ? (hint_rect.origin.y + 10.0 * u)
                            : (hint_rect.origin.y + (hint_h - line_h) * 0.5);
    CGFloat key_y = stacked ? text_y
                            : (hint_rect.origin.y + (hint_h - keycap_h) * 0.5);
    CGFloat row_content_w = stacked ? key_row_w : (key_row_w + 10.0 * u + action_w);
    CGFloat x = hint_rect.origin.x + MAX((hint_w - row_content_w) * 0.5, 0.0);

    draw_centered_text(prefix_text, NSMakeRect(x, text_y, prefix_w, line_h), hint_attrs);
    x += prefix_w + 8.0 * u;
    NSRect ctrl_rect = NSMakeRect(x, key_y, ctrl_w, keycap_h);
    draw_rounded_rect(ctrl_rect, 6.0 * u,
                      srgb_color_a(26, 48, 86, 210.0 / 255.0),
                      srgb_color_a(125, 190, 255, 105.0 / 255.0),
                      MAX(1.0, u));
    draw_centered_text(ctrl_text, ctrl_rect, keycap_attrs);
    x += ctrl_w + 5.0 * u;
    draw_centered_text(plus_text, NSMakeRect(x, text_y, plus_w, line_h), plus_attrs);
    x += plus_w + 5.0 * u;
    NSRect alt_rect = NSMakeRect(x, key_y, alt_w, keycap_h);
    draw_rounded_rect(alt_rect, 6.0 * u,
                      srgb_color_a(26, 48, 86, 210.0 / 255.0),
                      srgb_color_a(125, 190, 255, 105.0 / 255.0),
                      MAX(1.0, u));
    draw_centered_text(alt_text, alt_rect, keycap_attrs);
    x += alt_w + 5.0 * u;
    draw_centered_text(plus_text, NSMakeRect(x, text_y, plus_w, line_h), plus_attrs);
    x += plus_w + 5.0 * u;
    NSRect p_rect = NSMakeRect(x, key_y, p_w, keycap_h);
    draw_rounded_rect(p_rect, 6.0 * u,
                      srgb_color_a(26, 48, 86, 210.0 / 255.0),
                      srgb_color_a(125, 190, 255, 105.0 / 255.0),
                      MAX(1.0, u));
    draw_centered_text(p_text, p_rect, keycap_attrs);
    if (stacked) {
        CGFloat action_y = text_y + line_h + 6.0 * u;
        CGFloat action_x = hint_rect.origin.x + MAX((hint_w - action_w) * 0.5, 0.0);
        draw_centered_text(action_text, NSMakeRect(action_x, action_y, action_w, line_h), action_attrs);
    } else {
        x += p_w + 10.0 * u;
        draw_centered_text(action_text, NSMakeRect(x, text_y, action_w, line_h), action_attrs);
    }
}

@end

static NSView *build_curtain_view(NSSize size, bool show_notice) {
    (void)show_notice;
    return [[NNDeskPrivacyCurtainView alloc] initWithFrame:NSMakeRect(0, 0, size.width, size.height)];
}

// 创建新一代覆盖所有屏幕的透明防窥窗（alpha=0.0，先排在旧幕布之上但不遮挡）。
static NSMutableArray<NSWindow *> *build_curtain_windows_for_screens(void) {
    NSMutableArray<NSWindow *> *fresh = [[NSMutableArray alloc] init];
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
        [fresh addObject:w];
    }
    return fresh;
}

// 提交换代事务：先校验新一代完整覆盖当前全部屏幕，再显影新一代并回收旧一代。
// 返回 0 表示成功；-4 表示新一代未覆盖全部屏幕，调用方必须回滚而不是撤防。
static int32_t commit_layout_on_main(void) {
    if (!g_retiring_windows || g_retiring_windows.count == 0) {
        return 0;
    }
    NSUInteger screen_count = [NSScreen screens].count;
    if (screen_count == 0 || g_privacy_windows.count < screen_count) {
        return -4;
    }
    for (NSWindow *w in g_privacy_windows) {
        w.alphaValue = 1.0;
    }
    for (NSWindow *w in g_retiring_windows) {
        [w orderOut:nil];
    }
    [g_retiring_windows removeAllObjects];
    g_retiring_windows = nil;
    return 0;
}

// 回滚换代事务：保留旧一代幕布继续遮挡，移除未显影的新一代透明窗，绝无声撤防。
static void rollback_layout_on_main(void) {
    if (!g_retiring_windows || g_retiring_windows.count == 0) {
        return;
    }
    NSMutableArray<NSWindow *> *fresh = g_privacy_windows;
    g_privacy_windows = g_retiring_windows;
    g_retiring_windows = nil;
    for (NSWindow *w in fresh) {
        [w orderOut:nil];
    }
    for (NSWindow *w in g_privacy_windows) {
        w.alphaValue = 1.0;
    }
}

// 显示参数变化时换代重建：旧一代不透明幕布保持可见，先在其上方预备新一代透明窗；
// 上层对「旧+新」窗口 ID 并集完成采集排除后显影新一代并回收旧一代，彻底消除黑屏闪烁。
static void rebuild_transparent_windows_on_main(void) {
    if (g_retiring_windows && g_retiring_windows.count > 0) {
        int32_t committed = commit_layout_on_main();
        if (committed != 0) {
            rollback_layout_on_main();
        }
    }
    NSMutableArray<NSWindow *> *previous = g_privacy_windows;
    NSMutableArray<NSWindow *> *fresh = build_curtain_windows_for_screens();
    g_privacy_windows = fresh;
    if (previous.count > 0) {
        g_retiring_windows = previous;
    } else {
        g_retiring_windows = nil;
    }
}

// 提交换代窗口可见性（Rust 侧确认 SCK 排除并集同步成功后调用）。
int32_t nndesk_mac_privacy_commit_layout(void) {
    __block int32_t status = 0;
    if (!run_on_appkit_main_sync(^{
            status = commit_layout_on_main();
        })) {
        return -2;
    }
    return status;
}

// 回滚换代窗口：保留旧幕布，移除未显影新窗（Rust 侧过滤/遮挡失败时调用）。
void nndesk_mac_privacy_rollback_layout(void) {
    (void)run_on_appkit_main_sync(^{
        rollback_layout_on_main();
    });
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
                        NSUInteger total = g_privacy_windows.count +
                            (g_retiring_windows ? g_retiring_windows.count : 0);
                        if (!g_on_layout_cb) {
                            rollback_layout_on_main();
                            return;
                        }
                        if (total > 0) {
                            // 传入「新一代 + 待退役旧一代」并集窗口 ID，确保采集排除同步覆盖换代窗口。
                            NSMutableData *buf = [NSMutableData dataWithLength:total * sizeof(uint32_t)];
                            uint32_t *ids = (uint32_t *)buf.mutableBytes;
                            size_t n = 0;
                            for (NSWindow *w in g_privacy_windows) {
                                ids[n++] = (uint32_t)w.windowNumber;
                            }
                            for (NSWindow *w in g_retiring_windows) {
                                ids[n++] = (uint32_t)w.windowNumber;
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
    for (NSWindow *w in g_retiring_windows) {
        [w orderOut:nil];
    }
    [g_retiring_windows removeAllObjects];
    g_retiring_windows = nil;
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
        if (commit_layout_on_main() != 0) {
            status = -4;
            return;
        }
        if (g_privacy_windows.count < [NSScreen screens].count) {
            status = -4;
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

// 查询当前全黑 Gamma 是否真实在至少一块物理屏上生效（零真实显示器时不得伪报真熄屏）。
bool nndesk_mac_privacy_effective_gamma_dark(void) {
    return g_gamma_dark;
}

// 关闭 macOS 防窥保护幕并同步还原全黑 Gamma LUT 与系统光标，返回是否在 AppKit 主线程执行成功。
int32_t nndesk_mac_privacy_hide_checked(void) {
    if (!run_on_appkit_main_sync(^{
            hide_all_on_main();
        })) {
        nndesk_mac_restore_gamma_and_cursor();
        return -2;
    }
    return 0;
}

void nndesk_mac_privacy_hide(void) {
    (void)nndesk_mac_privacy_hide_checked();
}
