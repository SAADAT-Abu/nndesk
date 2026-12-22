// macOS `CGVirtualDisplay` 动态反射 HiDPI 虚拟显示器 Objective-C 桥接层。
//
// 设计说明：
// - 全程使用 `NSClassFromString` + `instancesRespondToSelector:` 动态反射调用 CoreGraphics 虚拟屏接口，
//   在缺失私有类或方法签名变更的系统版本上如实返回不支持/NULL，绝不引发 Objective-C 消息异常或伪造成功态；
// - HiDPI 模式下按 220 PPI 声明面板物理尺寸，并将 `settings.modes` 锁定为单逻辑点模式（`hiDPI = 1`），
//   支持 144Hz -> 120Hz -> 60Hz 刷新率平滑回退；无真实物理屏在线时自动提升至 `(0, 0)` 主屏。
//
// @author kongweiguang

#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <stdbool.h>
#include <stdint.h>

@interface NNDeskCGVirtualDisplayDescriptorProto : NSObject
@property(copy) NSString *name;
@property unsigned int maxPixelsWide;
@property unsigned int maxPixelsHigh;
@property CGSize sizeInMillimeters;
@property unsigned int serialNum;
@property unsigned int productID;
@property unsigned int vendorID;
@property CGPoint redPrimary;
@property CGPoint greenPrimary;
@property CGPoint bluePrimary;
@property CGPoint whitePoint;
- (void)setDispatchQueue:(dispatch_queue_t)queue;
@end

@interface NNDeskCGVirtualDisplayModeProto : NSObject
- (instancetype)initWithWidth:(unsigned int)width
                       height:(unsigned int)height
                  refreshRate:(double)refreshRate;
@end

@interface NNDeskCGVirtualDisplaySettingsProto : NSObject
@property(copy) NSArray *modes;
@property unsigned int hiDPI;
@end

@interface NNDeskCGVirtualDisplayProto : NSObject
@property(readonly) CGDirectDisplayID displayID;
- (instancetype)initWithDescriptor:(id)descriptor;
- (BOOL)applySettings:(id)settings;
@end

static const uint32_t kMacPlaceholderVendor = 0x756E6B6E; // 'unkn'
static const uint32_t kMacPlaceholderModel = 0x76697274;  // 'virt'

// 探测当前 macOS 运行时是否完整支持 `CGVirtualDisplay` 及其全部必需实例选择器。
// 可选色域属性（`redPrimary`/`greenPrimary`/`bluePrimary`/`whitePoint`）不在硬门槛内，而在调用处单独门控。
bool nndesk_mac_vd_is_supported(void) {
    @autoreleasepool {
        Class descCls = NSClassFromString(@"CGVirtualDisplayDescriptor");
        Class modeCls = NSClassFromString(@"CGVirtualDisplayMode");
        Class setCls = NSClassFromString(@"CGVirtualDisplaySettings");
        Class dispCls = NSClassFromString(@"CGVirtualDisplay");
        if (!descCls || !modeCls || !setCls || !dispCls) {
            return false;
        }
        return [descCls instancesRespondToSelector:@selector(setName:)] &&
               [descCls instancesRespondToSelector:@selector(setMaxPixelsWide:)] &&
               [descCls instancesRespondToSelector:@selector(setMaxPixelsHigh:)] &&
               [descCls instancesRespondToSelector:@selector(setSizeInMillimeters:)] &&
               [descCls instancesRespondToSelector:@selector(setDispatchQueue:)] &&
               [descCls instancesRespondToSelector:@selector(setVendorID:)] &&
               [descCls instancesRespondToSelector:@selector(setProductID:)] &&
               [descCls instancesRespondToSelector:@selector(setSerialNum:)] &&
               [modeCls instancesRespondToSelector:@selector(initWithWidth:height:refreshRate:)] &&
               [setCls instancesRespondToSelector:@selector(setModes:)] &&
               [setCls instancesRespondToSelector:@selector(setHiDPI:)] &&
               [dispCls instancesRespondToSelector:@selector(initWithDescriptor:)] &&
               [dispCls instancesRespondToSelector:@selector(applySettings:)] &&
               [dispCls instancesRespondToSelector:@selector(displayID)];
    }
}

static bool is_placeholder_display(CGDirectDisplayID did) {
    return CGDisplayVendorNumber(did) == kMacPlaceholderVendor &&
           CGDisplayModelNumber(did) == kMacPlaceholderModel;
}

// 统计本机真实在线物理显示器数量（剔除 macOS 无头占位屏与 NNDesk 创建的虚拟屏）。
uint32_t nndesk_mac_real_physical_display_count(uint32_t our_vendor_id) {
    uint32_t count = 0;
    if (CGGetActiveDisplayList(0, NULL, &count) != kCGErrorSuccess || count == 0) {
        return 0;
    }
    CGDirectDisplayID ids[32];
    uint32_t cap = count > 32 ? 32 : count;
    if (CGGetActiveDisplayList(cap, ids, &cap) != kCGErrorSuccess) {
        return 0;
    }
    uint32_t real_count = 0;
    for (uint32_t i = 0; i < cap; i++) {
        if (!is_placeholder_display(ids[i]) && CGDisplayVendorNumber(ids[i]) != our_vendor_id) {
            real_count++;
        }
    }
    return real_count;
}

static bool wait_display_online_and_promote_if_headless(
    CGDirectDisplayID target_id,
    uint32_t logical_w,
    bool make_primary_if_headless,
    uint32_t our_vendor_id
) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:3.0];
    bool online = false;
    while ([deadline timeIntervalSinceNow] > 0) {
        CGDirectDisplayID ids[32];
        uint32_t n = 0;
        if (CGGetActiveDisplayList(32, ids, &n) == kCGErrorSuccess) {
            for (uint32_t i = 0; i < n; i++) {
                if (ids[i] == target_id) {
                    online = true;
                    break;
                }
            }
        }
        if (online) {
            break;
        }
        [NSThread sleepForTimeInterval:0.04];
    }
    if (!online) {
        return false;
    }

    if (make_primary_if_headless && CGDisplayIsMain(target_id) == 0 &&
        nndesk_mac_real_physical_display_count(our_vendor_id) == 0) {
        CGDisplayConfigRef cfg = NULL;
        if (CGBeginDisplayConfiguration(&cfg) == kCGErrorSuccess && cfg != NULL) {
            CGConfigureDisplayOrigin(cfg, target_id, 0, 0);
            CGDirectDisplayID ids[32];
            uint32_t n = 0;
            if (CGGetActiveDisplayList(32, ids, &n) == kCGErrorSuccess) {
                for (uint32_t i = 0; i < n; i++) {
                    if (ids[i] != target_id) {
                        CGConfigureDisplayOrigin(cfg, ids[i], (int32_t)logical_w, 0);
                    }
                }
            }
            CGCompleteDisplayConfiguration(cfg, kCGConfigureForSession);
        }
    }
    return true;
}

// 动态反射创建并激活单模式锁定的 macOS 虚拟屏幕，返回持有引用的不透明对象指针。
void *nndesk_mac_vd_create(
    const char *utf8_name,
    uint32_t pixel_w,
    uint32_t pixel_h,
    bool hidpi,
    uint32_t requested_hz,
    uint32_t vendor_id,
    uint32_t serial_num,
    bool make_primary_if_headless,
    uint32_t *out_display_id,
    uint32_t *out_actual_hz
) {
    @autoreleasepool {
        if (!nndesk_mac_vd_is_supported() || pixel_w < 640 || pixel_h < 480 || !out_display_id) {
            return NULL;
        }
        Class descCls = NSClassFromString(@"CGVirtualDisplayDescriptor");
        Class modeCls = NSClassFromString(@"CGVirtualDisplayMode");
        Class setCls = NSClassFromString(@"CGVirtualDisplaySettings");
        Class dispCls = NSClassFromString(@"CGVirtualDisplay");

        static dispatch_queue_t s_vd_queue;
        static dispatch_once_t s_once;
        dispatch_once(&s_once, ^{
            s_vd_queue = dispatch_queue_create("com.kongweiguang.nndesk.vdisplay", DISPATCH_QUEUE_SERIAL);
        });

        NNDeskCGVirtualDisplayDescriptorProto *desc = [[descCls alloc] init];
        [desc setDispatchQueue:s_vd_queue];
        NSString *label = utf8_name ? [NSString stringWithUTF8String:utf8_name] : nil;
        desc.name = (label.length > 0) ? label : @"nnDesk Virtual Display";
        desc.maxPixelsWide = pixel_w;
        desc.maxPixelsHigh = pixel_h;
        double mm_per_px = 25.4 / (hidpi ? 220.0 : 110.0);
        desc.sizeInMillimeters = CGSizeMake((CGFloat)pixel_w * mm_per_px, (CGFloat)pixel_h * mm_per_px);
        desc.vendorID = vendor_id;
        desc.productID = 1;
        desc.serialNum = serial_num;
        // 色域原色属性属于私有 API 可选字段，逐项门控以防特定 macOS 版本缺属性触发 unrecognized selector。
        if ([desc respondsToSelector:@selector(setRedPrimary:)]) {
            desc.redPrimary = CGPointMake(0.64, 0.33);
        }
        if ([desc respondsToSelector:@selector(setGreenPrimary:)]) {
            desc.greenPrimary = CGPointMake(0.30, 0.60);
        }
        if ([desc respondsToSelector:@selector(setBluePrimary:)]) {
            desc.bluePrimary = CGPointMake(0.15, 0.06);
        }
        if ([desc respondsToSelector:@selector(setWhitePoint:)]) {
            desc.whitePoint = CGPointMake(0.3127, 0.3290);
        }

        NNDeskCGVirtualDisplayProto *display = [[dispCls alloc] initWithDescriptor:desc];
        if (!display || display.displayID == 0) {
            return NULL;
        }

        uint32_t logical_w = hidpi ? (pixel_w / 2) : pixel_w;
        uint32_t logical_h = hidpi ? (pixel_h / 2) : pixel_h;
        uint32_t rates[3] = {requested_hz, 120, 60};
        BOOL applied = NO;
        uint32_t chosen_hz = 60;

        for (int i = 0; i < 3 && !applied; i++) {
            uint32_t hz = rates[i];
            if (hz > requested_hz || hz == 0) {
                continue;
            }
            bool dup = false;
            for (int j = 0; j < i; j++) {
                if (rates[j] == hz) {
                    dup = true;
                    break;
                }
            }
            if (dup) {
                continue;
            }
            id modeObj = [[modeCls alloc] initWithWidth:logical_w height:logical_h refreshRate:(double)hz];
            if (!modeObj) {
                continue;
            }
            NNDeskCGVirtualDisplaySettingsProto *settings = [[setCls alloc] init];
            settings.modes = @[ modeObj ];
            settings.hiDPI = hidpi ? 1 : 0;
            applied = [display applySettings:settings];
            if (applied) {
                chosen_hz = hz;
            }
        }
        if (!applied) {
            return NULL;
        }

        CGDirectDisplayID did = display.displayID;
        if (!wait_display_online_and_promote_if_headless(did, logical_w, make_primary_if_headless, vendor_id)) {
            return NULL;
        }
        *out_display_id = (uint32_t)did;
        if (out_actual_hz) {
            *out_actual_hz = chosen_hz;
        }
        return (__bridge_retained void *)display;
    }
}

// 释放 `CGVirtualDisplay` 实例引用，使虚拟显示器立即从 WindowServer 卸载。
void nndesk_mac_vd_destroy(void *raw_handle) {
    if (!raw_handle) {
        return;
    }
    @autoreleasepool {
        id obj = (__bridge_transfer id)raw_handle;
        (void)obj;
    }
}
