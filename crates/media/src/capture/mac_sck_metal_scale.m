/**
 * @file crates/media/src/capture/mac_sck_metal_scale.m
 * @brief macOS Metal two-plane area-average GPU zero-copy downscaler.
 *
 * Design and constraints:
 * - ScreenCaptureKit's built-in scaling uses a single bilinear filter pass, which blurs small code text and causes aliasing when
 *   downscaling a Retina HiDPI desktop to window resolution;
 * - this module maps the Y (`R8Unorm`) and UV (`RG8Unorm`) planes of full-size `420v`/`420f` `IOSurface`s
 *   zero-copy into Metal textures through `CVMetalTextureCache`, runs an `n x n` bilinear grid area average over each target
 *   texel's footprint in a Compute Shader (`n = clamp(ceil(ratio/2), 1, 4)`),
 *   writes into a reused `IOSurface`-backed `CVPixelBufferPool`, keeps the BT.709 color attachments intact through
 *   `CVBufferPropagateAttachments`,
 *   and feeds the VideoToolbox hardware encoder directly, with the CPU never touching pixels.
 *
 * @author kongweiguang
 */

#import <CoreFoundation/CoreFoundation.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

#include <stdint.h>

static NSString *const kNNDeskAreaDownsampleShaderSource =
    @"#include <metal_stdlib>\n"
     "using namespace metal;\n"
     "kernel void nndesk_area_downsample(\n"
     "    texture2d<float, access::sample> src [[texture(0)]],\n"
     "    texture2d<float, access::write> dst [[texture(1)]],\n"
     "    constant int &grid_taps [[buffer(0)]],\n"
     "    uint2 gid [[thread_position_in_grid]]) {\n"
     "  if (gid.x >= dst.get_width() || gid.y >= dst.get_height()) {\n"
     "    return;\n"
     "  }\n"
     "  constexpr sampler linear_clamp(coord::normalized, filter::linear, address::clamp_to_edge);\n"
     "  float2 inv_dst = 1.0f / float2(dst.get_width(), dst.get_height());\n"
     "  float2 origin = float2(gid) * inv_dst;\n"
     "  float step = 1.0f / float(grid_taps);\n"
     "  float4 acc = float4(0.0f);\n"
     "  for (int j = 0; j < grid_taps; ++j) {\n"
     "    for (int i = 0; i < grid_taps; ++i) {\n"
     "      float2 uv = origin + (float2(float(i), float(j)) + 0.5f) * step * inv_dst;\n"
     "      acc += src.sample(linear_clamp, uv);\n"
     "    }\n"
     "  }\n"
     "  dst.write(acc / float(grid_taps * grid_taps), gid);\n"
     "}\n";

@interface NNDeskMetalAreaDownscaler : NSObject
- (instancetype)init;
- (CVPixelBufferRef)createScaled420vFrom:(CVPixelBufferRef)srcBuffer
                                   width:(uint32_t)dstWidth
                                  height:(uint32_t)dstHeight
                                gridTaps:(int32_t)gridTaps;
@end

@implementation NNDeskMetalAreaDownscaler {
  NSLock *_lock;
  id<MTLDevice> _device;
  id<MTLCommandQueue> _commandQueue;
  id<MTLComputePipelineState> _pipeline;
  CVMetalTextureCacheRef _textureCache;
  CVPixelBufferPoolRef _pixelPool;
  uint32_t _poolWidth;
  uint32_t _poolHeight;
  OSType _poolFormat;
  uint32_t _flushTick;
}

/// Initializes the system default Metal device, command queue, area-average Compute Pipeline and
/// `CVMetalTextureCache`.
- (instancetype)init {
  self = [super init];
  if (!self) {
    return nil;
  }
  _lock = [[NSLock alloc] init];
  _device = MTLCreateSystemDefaultDevice();
  if (!_device) {
    return nil;
  }
  _commandQueue = [_device newCommandQueue];
  if (!_commandQueue) {
    return nil;
  }

  NSError *compileError = nil;
  id<MTLLibrary> library = [_device newLibraryWithSource:kNNDeskAreaDownsampleShaderSource
                                                 options:nil
                                                   error:&compileError];
  if (!library || compileError) {
    return nil;
  }
  id<MTLFunction> kernelFn = [library newFunctionWithName:@"nndesk_area_downsample"];
  if (!kernelFn) {
    return nil;
  }
  NSError *pipelineError = nil;
  _pipeline = [_device newComputePipelineStateWithFunction:kernelFn error:&pipelineError];
  if (!_pipeline || pipelineError) {
    return nil;
  }

  CVReturn cacheStatus =
      CVMetalTextureCacheCreate(kCFAllocatorDefault, NULL, _device, NULL, &_textureCache);
  if (cacheStatus != kCVReturnSuccess || _textureCache == NULL) {
    return nil;
  }
  return self;
}

/// On dealloc, releases the reused `CVPixelBufferPool` and `CVMetalTextureCache` in a pair.
- (void)dealloc {
  if (_pixelPool != NULL) {
    CVPixelBufferPoolRelease(_pixelPool);
    _pixelPool = NULL;
  }
  if (_textureCache != NULL) {
    CFRelease(_textureCache);
    _textureCache = NULL;
  }
}

/// Lazily creates or hot rebuilds a `CVPixelBufferPool` with `IOSurface` and Metal compatibility
/// flags for the target width, height and pixel format (`420v` / `420f`).
- (BOOL)ensurePixelPoolLockedForWidth:(uint32_t)width
                               height:(uint32_t)height
                          pixelFormat:(OSType)pixelFormat {
  if (_pixelPool != NULL && _poolWidth == width && _poolHeight == height &&
      _poolFormat == pixelFormat) {
    return YES;
  }
  if (_pixelPool != NULL) {
    CVPixelBufferPoolRelease(_pixelPool);
    _pixelPool = NULL;
  }

  NSDictionary *poolAttrs = @{
    (__bridge NSString *)kCVPixelBufferPoolMinimumBufferCountKey : @4,
  };
  NSDictionary *bufferAttrs = @{
    (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(pixelFormat),
    (__bridge NSString *)kCVPixelBufferWidthKey : @(width),
    (__bridge NSString *)kCVPixelBufferHeightKey : @(height),
    (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{},
    (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey : @YES,
  };

  CVPixelBufferPoolRef createdPool = NULL;
  CVReturn status = CVPixelBufferPoolCreate(kCFAllocatorDefault,
                                            (__bridge CFDictionaryRef)poolAttrs,
                                            (__bridge CFDictionaryRef)bufferAttrs,
                                            &createdPool);
  if (status != kCVReturnSuccess || createdPool == NULL) {
    return NO;
  }
  _pixelPool = createdPool;
  _poolWidth = width;
  _poolHeight = height;
  _poolFormat = pixelFormat;
  return YES;
}

/// Builds a zero-copy `CVMetalTextureRef` wrapper view for the given `CVPixelBuffer` plane.
- (CVMetalTextureRef)createPlaneTextureLocked:(CVPixelBufferRef)pixelBuffer
                                        plane:(size_t)planeIndex
                                  metalFormat:(MTLPixelFormat)metalFormat {
  if (_textureCache == NULL || pixelBuffer == NULL) {
    return NULL;
  }
  size_t planeW = CVPixelBufferGetWidthOfPlane(pixelBuffer, planeIndex);
  size_t planeH = CVPixelBufferGetHeightOfPlane(pixelBuffer, planeIndex);
  if (planeW == 0 || planeH == 0) {
    return NULL;
  }
  CVMetalTextureRef textureOut = NULL;
  CVReturn st = CVMetalTextureCacheCreateTextureFromImage(kCFAllocatorDefault,
                                                          _textureCache,
                                                          pixelBuffer,
                                                          NULL,
                                                          metalFormat,
                                                          planeW,
                                                          planeH,
                                                          planeIndex,
                                                          &textureOut);
  if (st != kCVReturnSuccess) {
    return NULL;
  }
  return textureOut;
}

/// Downscales a two-plane `420v`/`420f` source frame on the GPU by area averaging to
/// `(dstWidth, dstHeight)`, returning a `+1` held `CVPixelBufferRef`.
- (CVPixelBufferRef)createScaled420vFrom:(CVPixelBufferRef)srcBuffer
                                   width:(uint32_t)dstWidth
                                  height:(uint32_t)dstHeight
                                gridTaps:(int32_t)gridTaps {
  if (!srcBuffer || dstWidth < 2 || dstHeight < 2 || (dstWidth & 1u) != 0 ||
      (dstHeight & 1u) != 0) {
    return NULL;
  }
  OSType srcFormat = CVPixelBufferGetPixelFormatType(srcBuffer);
  if ((srcFormat != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
       srcFormat != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) ||
      CVPixelBufferGetPlaneCount(srcBuffer) < 2) {
    return NULL;
  }

  [_lock lock];
  if (![self ensurePixelPoolLockedForWidth:dstWidth height:dstHeight pixelFormat:srcFormat]) {
    [_lock unlock];
    return NULL;
  }

  CVPixelBufferRef dstBuffer = NULL;
  if (CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, _pixelPool, &dstBuffer) !=
          kCVReturnSuccess ||
      dstBuffer == NULL) {
    [_lock unlock];
    return NULL;
  }

  // Fully propagates the source frame's color space, YCbCrMatrix and gamut attachments, so
  // VideoToolbox encodes with zero color shift.
  CVBufferPropagateAttachments(srcBuffer, dstBuffer);

  CVMetalTextureRef srcY =
      [self createPlaneTextureLocked:srcBuffer plane:0 metalFormat:MTLPixelFormatR8Unorm];
  CVMetalTextureRef srcUV =
      [self createPlaneTextureLocked:srcBuffer plane:1 metalFormat:MTLPixelFormatRG8Unorm];
  CVMetalTextureRef dstY =
      [self createPlaneTextureLocked:dstBuffer plane:0 metalFormat:MTLPixelFormatR8Unorm];
  CVMetalTextureRef dstUV =
      [self createPlaneTextureLocked:dstBuffer plane:1 metalFormat:MTLPixelFormatRG8Unorm];

  id<MTLTexture> sYTex = srcY ? CVMetalTextureGetTexture(srcY) : nil;
  id<MTLTexture> sUVTex = srcUV ? CVMetalTextureGetTexture(srcUV) : nil;
  id<MTLTexture> dYTex = dstY ? CVMetalTextureGetTexture(dstY) : nil;
  id<MTLTexture> dUVTex = dstUV ? CVMetalTextureGetTexture(dstUV) : nil;
  id<MTLCommandBuffer> cmdBuf = [_commandQueue commandBuffer];
  id<MTLComputeCommandEncoder> encoder = cmdBuf ? [cmdBuf computeCommandEncoder] : nil;

  BOOL ok = NO;
  if (sYTex && sUVTex && dYTex && dUVTex && cmdBuf && encoder) {
    int taps = gridTaps < 1 ? 1 : (gridTaps > 4 ? 4 : (int)gridTaps);
    [encoder setComputePipelineState:_pipeline];
    [encoder setBytes:&taps length:sizeof(int) atIndex:0];

    MTLSize threadgroup = MTLSizeMake(16, 16, 1);

    [encoder setTexture:sYTex atIndex:0];
    [encoder setTexture:dYTex atIndex:1];
    MTLSize gridY = MTLSizeMake((dYTex.width + 15) / 16, (dYTex.height + 15) / 16, 1);
    [encoder dispatchThreadgroups:gridY threadsPerThreadgroup:threadgroup];

    [encoder setTexture:sUVTex atIndex:0];
    [encoder setTexture:dUVTex atIndex:1];
    MTLSize gridUV = MTLSizeMake((dUVTex.width + 15) / 16, (dUVTex.height + 15) / 16, 1);
    [encoder dispatchThreadgroups:gridUV threadsPerThreadgroup:threadgroup];

    [encoder endEncoding];
    [cmdBuf commit];
    [cmdBuf waitUntilCompleted];
    ok = (cmdBuf.status == MTLCommandBufferStatusCompleted);
  } else if (encoder) {
    [encoder endEncoding];
  }

  if (srcY) CFRelease(srcY);
  if (srcUV) CFRelease(srcUV);
  if (dstY) CFRelease(dstY);
  if (dstUV) CFRelease(dstUV);

  _flushTick += 1;
  if ((_flushTick & 31u) == 0 && _textureCache != NULL) {
    CVMetalTextureCacheFlush(_textureCache, 0);
  }
  [_lock unlock];

  if (!ok) {
    CVPixelBufferRelease(dstBuffer);
    return NULL;
  }
  return dstBuffer;
}

@end

/// Creates the Metal two-plane area-average downscaler handle; returns `NULL` if the current device
/// has no usable Metal pipeline.
void *nndesk_metal_scaler_create(void) {
  @autoreleasepool {
    NNDeskMetalAreaDownscaler *scaler = [[NNDeskMetalAreaDownscaler alloc] init];
    if (!scaler) {
      return NULL;
    }
    return (__bridge_retained void *)scaler;
  }
}

/// Downscales the source `420v` `CVPixelBufferRef` on the GPU to `(dst_width, dst_height)`,
/// returning a `CVPixelBufferRef` exclusively owned (`+1`) by the caller.
void *nndesk_metal_scaler_scale_420v(void *handle,
                                     void *src_pixel_buffer,
                                     uint32_t dst_width,
                                     uint32_t dst_height,
                                     int32_t grid_taps) {
  if (!handle || !src_pixel_buffer) {
    return NULL;
  }
  @autoreleasepool {
    NNDeskMetalAreaDownscaler *scaler = (__bridge NNDeskMetalAreaDownscaler *)handle;
    return (void *)[scaler createScaled420vFrom:(CVPixelBufferRef)src_pixel_buffer
                                          width:dst_width
                                         height:dst_height
                                       gridTaps:grid_taps];
  }
}

/// Destroys the Metal downscaler handle and releases the underlying command queue, texture cache
/// and buffer pool.
void nndesk_metal_scaler_destroy(void *handle) {
  if (!handle) {
    return;
  }
  @autoreleasepool {
    NNDeskMetalAreaDownscaler *scaler = (__bridge_transfer NNDeskMetalAreaDownscaler *)handle;
    (void)scaler;
  }
}
