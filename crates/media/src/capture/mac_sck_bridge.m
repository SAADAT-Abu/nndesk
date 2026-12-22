/**
 * @file crates/media/src/capture/mac_sck_bridge.m
 * @brief macOS ScreenCaptureKit (SCStream) zero-copy capture stream controller, automatic hot updates on source size changes and the privacy generation exclusion implementation.
 *
 * @author kongweiguang
 */

#import "mac_sck_bridge_common.h"

#import <CoreVideo/CoreVideo.h>

#include <string.h>

API_AVAILABLE(macos(12.3))
@interface NNDeskSckCapturer : NSObject <SCStreamDelegate, SCStreamOutput, NNDeskSckFilterTarget>
@property(nonatomic, assign) CGDirectDisplayID displayID;
@property(nonatomic, assign) uint64_t activeFilterEpoch;
@end

API_AVAILABLE(macos(12.3))
@implementation NNDeskSckCapturer {
  int32_t _frameRate;
  OSType _pixelFormat;
  uint32_t _sourceWidth, _sourceHeight, _targetWidth, _targetHeight, _geometryPollCounter;
  uint16_t _displayHz;
  BOOL _reconfigInFlight, _stopping, _streamFailed;
  BOOL _showsCursor, _cursorConfigInFlight, _cursorConfigIndeterminate, _cursorRecoveryInFlight;
  uint64_t _cursorConfigEpoch, _latestSampleCursorEpoch, _cursorConfigRequestId;
  NSArray<NSNumber *> *_excludedWindows;
  SCShareableContent *_shareableContent;
  SCContentFilter *_contentFilter;
  SCStreamConfiguration *_streamConfig;
  SCStream *_stream;
  CMSampleBufferRef _latestSampleBuffer;
  uint64_t _latestSampleEpoch;
  dispatch_semaphore_t _frameSignal;
  dispatch_queue_t _sampleQueue, _configQueue;
}

/// Initializes the capturer, automatically inheriting the current global excluded window list so
/// new/recovered streams leak nothing.
- (instancetype)initWithDisplay:(CGDirectDisplayID)displayID
                    targetWidth:(uint32_t)targetWidth
                   targetHeight:(uint32_t)targetHeight
                      frameRate:(int32_t)frameRate
                    pixelFormat:(OSType)pixelFormat
                    showsCursor:(BOOL)showsCursor {
  self = [super init];
  if (!self) return nil;

  _displayID = displayID;
  _showsCursor = showsCursor;
  _cursorConfigEpoch = 1;
  _latestSampleCursorEpoch = _cursorConfigEpoch;
  _cursorConfigRequestId = 0;
  _cursorConfigIndeterminate = NO;
  _cursorRecoveryInFlight = NO;
  _frameRate = frameRate > 0 ? frameRate : 60;
  _pixelFormat = pixelFormat != 0 ? pixelFormat : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
  _targetWidth = (targetWidth & ~1u);
  _targetHeight = (targetHeight & ~1u);
  nndesk_query_display_metrics(displayID, NULL, &_sourceWidth, &_sourceHeight, &_displayHz);

  uint64_t inheritedEpoch = 0;
  _excludedWindows = nndesk_register_capturer_and_copy_excluded(self, &inheritedEpoch);
  _activeFilterEpoch = inheritedEpoch;

  _frameSignal = dispatch_semaphore_create(0);
  _sampleQueue = dispatch_queue_create(
      "com.nndesk.sck.sample",
      dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0));
  _configQueue = dispatch_queue_create(
      "com.nndesk.sck.config",
      dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0));

  NSInteger err = 0;
  _shareableContent = nndesk_copy_shareable_content(&err);
  return self;
}

/// On dealloc, stops the capture stream synchronously and releases the underlying reference counted
/// buffers.
- (void)dealloc {
  [self stopCapture];
}

/// Releases the latest `CMSampleBufferRef` cached in the single slot, assuming
/// `@synchronized(self)` is already held.
- (void)clearLatestSampleLocked {
  if (_latestSampleBuffer != NULL) {
    CFRelease(_latestSampleBuffer);
    _latestSampleBuffer = NULL;
  }
}

/// Looks up the target `SCDisplay` with 3 wakeup backoff retries; a `-3801` permission denial
/// returns `-2` immediately.
- (SCDisplay *)findDisplayRetryingWithStatus:(int32_t *)outStatus {
  if (outStatus) *outStatus = -1;
  for (int attempt = 0; attempt <= NNDESK_WAKE_RETRY_MAX; attempt++) {
    if (attempt > 0) {
      static const double kBackoff[NNDESK_WAKE_RETRY_MAX] = {0.3, 0.6, 1.0};
      [NSThread sleepForTimeInterval:kBackoff[attempt - 1]];
      NSInteger fetchErr = 0;
      SCShareableContent *fresh = nndesk_copy_shareable_content(&fetchErr);
      if (fetchErr == -3801) {
        if (outStatus) *outStatus = -2;
        return nil;
      }
      if (!fresh) {
        if (fetchErr == -3 && outStatus) *outStatus = -3;
        continue;
      }
      _shareableContent = fresh;
    }
    for (SCDisplay *disp in _shareableContent.displays) {
      if (disp.displayID == _displayID) {
        if (outStatus) *outStatus = 0;
        return disp;
      }
    }
  }
  return nil;
}

/// Generates an `SCStreamConfiguration` from the current pixel format, resolution and frame rate.
- (SCStreamConfiguration *)makeStreamConfigWithFormat:(OSType)fmt {
  SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
  cfg.width = (size_t)((_targetWidth >= 2) ? _targetWidth : _sourceWidth);
  cfg.height = (size_t)((_targetHeight >= 2) ? _targetHeight : _sourceHeight);
  cfg.pixelFormat = fmt;
  if (fmt != kCVPixelFormatType_32BGRA) {
    cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
  }
  cfg.colorSpaceName = kCGColorSpaceSRGB;
  cfg.showsCursor = _showsCursor;
  if (@available(macOS 14.0, *)) {
    cfg.captureResolution = SCCaptureResolutionBest;
    cfg.preservesAspectRatio = YES;
  }
  cfg.minimumFrameInterval = nndesk_compute_min_frame_interval(_frameRate, _displayHz);
  cfg.queueDepth = 8;
  return cfg;
}

/// Starts a single stream with the given format config, returning
/// `0=success, -2=permission denied, -3=timeout, -4=other error`.
- (SCStream *)launchStreamWithFilter:(SCContentFilter *)filter
                              config:(SCStreamConfiguration *)cfg
                           outStatus:(int32_t *)outStatus {
  if (outStatus) *outStatus = -4;
  SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:self];
  if (!stream) return nil;
  NSError *addErr = nil;
  if (![stream addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:_sampleQueue error:&addErr] || addErr) {
    return nil;
  }
  __block NSError *startErr = nil;
  dispatch_semaphore_t sem = dispatch_semaphore_create(0);
  [stream startCaptureWithCompletionHandler:^(NSError *err) { startErr = err; dispatch_semaphore_signal(sem); }];
  if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC))) != 0) {
    [stream stopCaptureWithCompletionHandler:^(NSError *e) { (void)e; }];
    if (outStatus) *outStatus = -3;
    return nil;
  }
  if (startErr) {
    if (outStatus) *outStatus = (startErr.code == -3801) ? -2 : -4;
    return nil;
  }
  if (outStatus) *outStatus = 0;
  return stream;
}

/// Starts the capture stream: supports native `420v` capture and graceful hardware format fallbacks
/// `x420 -> 420v` and `444v -> 32BGRA`.
- (int32_t)startCapture {
  uint64_t startRequestId = 0;
  @synchronized(self) {
    startRequestId = _cursorConfigRequestId;
    [self clearLatestSampleLocked];
    _stopping = NO;
    _streamFailed = NO;
  }
  nndesk_query_display_metrics(_displayID, NULL, &_sourceWidth, &_sourceHeight, &_displayHz);
  if (_excludedWindows.count > 0) {
    NSInteger err = 0;
    SCShareableContent *fresh = nndesk_copy_shareable_content(&err);
    if (fresh) _shareableContent = fresh;
  }
  int32_t findStatus = -1;
  SCDisplay *display = [self findDisplayRetryingWithStatus:&findStatus];
  if (!display) return findStatus != 0 ? findStatus : -1;

  SCContentFilter *filter = nndesk_build_content_filter_excluding(
      display, _shareableContent, _excludedWindows, NULL);
  SCStreamConfiguration *cfg = [self makeStreamConfigWithFormat:_pixelFormat];
  int32_t status = -4;
  SCStream *stream = [self launchStreamWithFilter:filter config:cfg outStatus:&status];
  if (!stream && status != -2) {
    OSType fallback = 0;
    if (_pixelFormat == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange) {
      fallback = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    } else if (_pixelFormat == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange) {
      fallback = kCVPixelFormatType_32BGRA;
    }
    if (fallback != 0) {
      _pixelFormat = fallback;
      cfg = [self makeStreamConfigWithFormat:fallback];
      stream = [self launchStreamWithFilter:filter config:cfg outStatus:&status];
    }
  }
  if (!stream) return status != 0 ? status : -4;

  BOOL discardStream = NO;
  @synchronized(self) {
    if (_cursorConfigRequestId != startRequestId || _stopping) {
      // Superseded during startup by a newer command or a stop request; a stale recovery stream
      // must not be installed as the current stream.
      discardStream = YES;
    } else {
      BOOL recovering = _cursorConfigIndeterminate;
      _contentFilter = filter;
      _streamConfig = cfg;
      _stream = stream;
      _cursorConfigRequestId += 1;
      _cursorConfigInFlight = NO;
      if (recovering) {
        // Only when the new stream really started and uses the last committed mode may isolation be
        // lifted and the epoch advanced.
        _cursorConfigIndeterminate = NO;
        _cursorConfigEpoch += 1;
        _latestSampleCursorEpoch = _cursorConfigEpoch;
        [self clearLatestSampleLocked];
      }
    }
  }
  if (discardStream) {
    [stream stopCaptureWithCompletionHandler:^(NSError *err) { (void)err; }];
    return -4;
  }
  return 0;
}

/// Dynamically hot reconfigures the target width and height (`0` means the native source physical
/// size) and the target frame rate.
- (int32_t)updateTargetWidth:(uint32_t)width height:(uint32_t)height frameRate:(int32_t)fps {
  SCStream *stream = nil;
  SCStreamConfiguration *cfg = nil;
  @synchronized(self) {
    _targetWidth = (width & ~1u);
    _targetHeight = (height & ~1u);
    if (fps > 0) _frameRate = fps;
    nndesk_query_display_metrics(_displayID, NULL, &_sourceWidth, &_sourceHeight, &_displayHz);
    stream = _stream;
    if (_stream) {
      cfg = [self makeStreamConfigWithFormat:_pixelFormat];
      _streamConfig = cfg;
    }
  }
  if (stream && cfg) {
    dispatch_async(_configQueue, ^{
      @synchronized(self) {
        // Reads the latest cursor mode when the config block actually runs, so a hot switch while
        // queued is not overwritten by the old config.
        cfg.showsCursor = self->_showsCursor;
      }
      [stream updateConfiguration:cfg completionHandler:^(NSError *err) { (void)err; }];
    });
  }
  return 0;
}

/// Completes the config queue, updateConfiguration and flushing of old samples within the same
/// 1500ms absolute deadline.
/// Each call has its own requestId and completion semaphore; a timeout or a later request
/// invalidates the old completion,
/// so a late callback can neither commit `_showsCursor` nor clear the in-flight state of a new
/// request.
- (int32_t)setShowsCursor:(BOOL)showsCursor {
  return [self setShowsCursor:showsCursor expectedRequest:0];
}

/// When `expectedRequest` is non-zero, checking and incrementing the request ID completes
/// atomically, so an old recovery task cannot overwrite a new command.
- (int32_t)setShowsCursor:(BOOL)showsCursor expectedRequest:(uint64_t)expectedRequest {
  __block int32_t result = -4;
  __block BOOL finished = NO;
  __block BOOL submitted = NO;
  __block uint64_t requestId = 0;
  SCStream *stream = nil;
  SCStreamConfiguration *cfg = nil;
  dispatch_time_t deadline =
      dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1500 * NSEC_PER_MSEC));

  @synchronized(self) {
    if (expectedRequest != 0 && _cursorConfigRequestId != expectedRequest) return -4;
    if (_showsCursor == showsCursor && !_cursorConfigInFlight && !_cursorConfigIndeterminate) return 0;
    if (!_stream || _stopping) return -4;
    _cursorConfigRequestId += 1;
    requestId = _cursorConfigRequestId;
    _cursorConfigInFlight = YES;
    stream = _stream;
    cfg = [self makeStreamConfigWithFormat:_pixelFormat];
    cfg.showsCursor = showsCursor;
  }

  dispatch_semaphore_t done = dispatch_semaphore_create(0);
  dispatch_async(_configQueue, ^{
    void (^finish)(int32_t) = ^(int32_t code) {
      @synchronized(self) {
        if (code == -3 && submitted && requestId == self->_cursorConfigRequestId) {
          // A timeout after updateConfiguration has been committed has an indeterminate result, and
          // must be isolated rather than keep emitting frames in the old mode.
          code = -5;
          self->_cursorConfigIndeterminate = YES;
        }
        if (requestId == self->_cursorConfigRequestId) self->_cursorConfigInFlight = NO;
        result = code;
        finished = YES;
      }
      dispatch_semaphore_signal(done);
    };

    @synchronized(self) {
      if (requestId != self->_cursorConfigRequestId || self->_stopping ||
          self->_stream != stream) {
        finish(-4);
        return;
      }
    }

    __block NSError *updateError = nil;
    __block BOOL completionAccepted = NO;
    dispatch_semaphore_t updated = dispatch_semaphore_create(0);
    @synchronized(self) {
      if (requestId != self->_cursorConfigRequestId) {
        finish(-4);
        return;
      }
      submitted = YES;
    }
    [stream updateConfiguration:cfg completionHandler:^(NSError *err) {
      @synchronized(self) {
        if (requestId == self->_cursorConfigRequestId) {
          updateError = err;
          completionAccepted = YES;
        }
      }
      // Only this request's waiter is woken; an ignored stale completion must not answer another
      // command_id.
      dispatch_semaphore_signal(updated);
    }];
    long updateWait = dispatch_semaphore_wait(updated, deadline);
    NSError *confirmedError = nil;
    BOOL accepted = NO;
    BOOL current = NO;
    @synchronized(self) {
      confirmedError = updateError;
      accepted = completionAccepted;
      current = (requestId == self->_cursorConfigRequestId);
    }
    if (updateWait != 0) {
      finish(-3);
      return;
    }
    if (!accepted || !current) {
      finish(-4);
      return;
    }
    if (confirmedError != nil) {
      finish(confirmedError.code != 0 ? (int32_t)confirmedError.code : -4);
      return;
    }

    // An async barrier replaces the unbounded dispatch_sync; it shares the deadline with the update
    // wait, so even a hung queue cannot exceed the limit.
    dispatch_semaphore_t flushed = dispatch_semaphore_create(0);
    dispatch_async(self->_sampleQueue, ^{ dispatch_semaphore_signal(flushed); });
    if (dispatch_semaphore_wait(flushed, deadline) != 0) {
      finish(-3);
      return;
    }

    @synchronized(self) {
      if (requestId != self->_cursorConfigRequestId || self->_stopping ||
          self->_stream != stream) {
        result = -4;
      } else {
        // Only a request that is still the latest and fully succeeded may commit the mode, lift
        // isolation, increment the epoch and clear old samples.
        self->_cursorConfigIndeterminate = NO;
        self->_showsCursor = showsCursor;
        self->_streamConfig = cfg;
        self->_cursorConfigEpoch += 1;
        self->_latestSampleCursorEpoch = self->_cursorConfigEpoch;
        [self clearLatestSampleLocked];
        result = 0;
      }
      if (requestId == self->_cursorConfigRequestId) self->_cursorConfigInFlight = NO;
      finished = YES;
    }
    dispatch_semaphore_signal(done);
  });

  long doneWait = dispatch_semaphore_wait(done, deadline);
  int32_t finalResult = -3;
  @synchronized(self) {
    if (finished || doneWait == 0) {
      finalResult = result;
    } else {
      if (submitted) {
        // The caller's deadline matches the config block's deadline; committed but unconfirmed must
        // return a separate indeterminate state.
        _cursorConfigIndeterminate = YES;
        finalResult = -5;
      }
      if (requestId == _cursorConfigRequestId) {
        // Makes a completion that has not arrived yet stale immediately, forbidding it from
        // modifying already returned Rust state after a timeout.
        _cursorConfigRequestId += 1;
        _cursorConfigInFlight = NO;
      }
    }
  }
  return finalResult;
}

/// Restores the last committed mode serially in the background; on recovery failure it rebuilds the
/// SCStream, keeping samples isolated throughout.
/// This method only registers the task and returns immediately, avoiding stacking a second
/// synchronous deadline on a call that already used up 1500ms.
- (void)scheduleCursorRecovery {
  uint64_t recoveryRequestId = 0;
  BOOL committedShowsCursor = NO;
  @synchronized(self) {
    if (_stopping || _cursorRecoveryInFlight || !_cursorConfigIndeterminate) return;
    _cursorRecoveryInFlight = YES;
    _cursorConfigRequestId += 1;
    recoveryRequestId = _cursorConfigRequestId;
    committedShowsCursor = _showsCursor;
  }

  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    // expectedRequest and the request ID increment are under the same lock, so an old recovery
    // cannot overwrite a later explicit command.
    int32_t rc = [self setShowsCursor:committedShowsCursor expectedRequest:recoveryRequestId];
    BOOL recreate = NO;
    @synchronized(self) {
      BOOL expectedId = self->_cursorConfigRequestId == recoveryRequestId + 1 ||
          (self->_cursorConfigRequestId == recoveryRequestId && self->_stream == nil);
      recreate = rc != 0 && expectedId && self->_cursorConfigIndeterminate && !self->_stopping;
    }
    if (recreate) {
      // The old stream must be stopped first, so after a successful recovery the old and new
      // SCStream do not both produce pictures with different cursor modes.
      [self stopCapture];
      // startCapture only clears isolation and advances the epoch after the new stream is
      // confirmed; on failure isolation stays.
      (void)[self startCapture];
    }
    @synchronized(self) { self->_cursorRecoveryInFlight = NO; }
  });
}

/// Returns the native isolation flag, for the pure Rust state machine to decide whether sampling is
/// still forbidden.
- (BOOL)cursorConfigIndeterminate {
  @synchronized(self) { return _cursorConfigIndeterminate; }
}

/// Returns the cursor compositing mode the new stream actually committed; Rust only switches the
/// handle generation when it matches the last confirmed policy.
- (BOOL)cursorConfigShowsCursor {
  @synchronized(self) { return _showsCursor; }
}

/// Returns the natively confirmed config epoch, which must be strictly greater than the value
/// before isolation before a same-handle recovery is cleared.
- (uint64_t)cursorConfigEpoch {
  @synchronized(self) { return _cursorConfigEpoch; }
}

/// Updates the privacy excluded windows and, once `updateContentFilter:` completes and old frames
/// are cleared, increments and returns the monotonic effective `filter_epoch`.
- (uint64_t)applyExcludedWindowNumbers:(NSArray<NSNumber *> *)windowNumbers {
  NSArray<NSNumber *> *copied = [windowNumbers copy] ?: @[];
  uint64_t nextEpoch = nndesk_next_filter_epoch();
  SCStream *stream = nil;
  @synchronized(self) {
    _excludedWindows = copied;
    stream = _stream;
    if (!stream) {
      [self clearLatestSampleLocked];
      _activeFilterEpoch = nextEpoch;
      return nextEpoch;
    }
  }

  SCContentFilter *newFilter = nil;
  for (int attempt = 0; attempt < 10; attempt++) {
    NSInteger err = 0;
    SCShareableContent *content = nndesk_copy_shareable_content(&err);
    if (content) {
      for (SCDisplay *d in content.displays) {
        if (d.displayID == _displayID) {
          NSUInteger matched = 0;
          newFilter = nndesk_build_content_filter_excluding(d, content, copied, &matched);
          if (matched >= copied.count || attempt == 9) attempt = 10;
          break;
        }
      }
    }
    if (attempt < 9) [NSThread sleepForTimeInterval:0.04];
  }
  if (!newFilter) return 0;

  __block BOOL updateOk = NO;
  dispatch_semaphore_t sem = dispatch_semaphore_create(0);
  [stream updateContentFilter:newFilter completionHandler:^(NSError *err) {
    updateOk = (err == nil);
    dispatch_semaphore_signal(sem);
  }];
  long waited = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
  if (waited != 0 || !updateOk) return 0;

  @synchronized(self) {
    _contentFilter = newFilter;
    [self clearLatestSampleLocked];
    _activeFilterEpoch = nextEpoch;
  }
  return nextEpoch;
}

/// Atomically takes the latest `CVPixelBufferRef` (handing a `+1` `CFRetain` to the caller and
/// releasing the outer `CMSampleBuffer` immediately).
- (int32_t)copyLatestFrameWithTimeoutMs:(uint32_t)timeoutMs
                              outResult:(NNDeskSckFrameResult *)outResult {
  CMSampleBufferRef sample = NULL;
  uint64_t sampleEpoch = 0;
  uint64_t sampleCursorEpoch = 0;
  BOOL failed = NO, stopping = NO, indeterminate = NO;
  memset(outResult, 0, sizeof(*outResult));
  @synchronized(self) {
    indeterminate = _cursorConfigIndeterminate;
    if (indeterminate) {
      [self clearLatestSampleLocked];
      return -5;
    }
    sample = _latestSampleBuffer;
    _latestSampleBuffer = NULL;
    sampleEpoch = _latestSampleEpoch;
    sampleCursorEpoch = _latestSampleCursorEpoch;
    if (sample != NULL && sampleCursorEpoch != _cursorConfigEpoch) {
      CFRelease(sample);
      sample = NULL;
    }
    failed = _streamFailed;
    stopping = _stopping;
  }
  if (sample == NULL && !failed && !stopping && !indeterminate && timeoutMs > 0 && _frameSignal) {
    dispatch_semaphore_wait(
        _frameSignal, dispatch_time(DISPATCH_TIME_NOW, (int64_t)timeoutMs * (int64_t)NSEC_PER_MSEC));
    @synchronized(self) {
      if (_cursorConfigIndeterminate) {
        [self clearLatestSampleLocked];
        return -5;
      }
      sample = _latestSampleBuffer;
      _latestSampleBuffer = NULL;
      sampleEpoch = _latestSampleEpoch;
      sampleCursorEpoch = _latestSampleCursorEpoch;
      if (sample != NULL && sampleCursorEpoch != _cursorConfigEpoch) {
        CFRelease(sample);
        sample = NULL;
      }
      failed = _streamFailed;
      stopping = _stopping;
    }
  }
  if (sample != NULL) {
    CVImageBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image) {
      CFRelease(sample);
      nndesk_fill_frame_cursor_metrics(_displayID, outResult);
      return 0;
    }
    CFRetain(image);
    CFRelease(sample);
    @synchronized(self) {
      if (_cursorConfigIndeterminate) {
        CFRelease(image);
        return -5;
      }
    }

    memset(outResult, 0, sizeof(*outResult));
    outResult->pixel_buffer = (void *)image;
    outResult->width = (uint32_t)CVPixelBufferGetWidth(image);
    outResult->height = (uint32_t)CVPixelBufferGetHeight(image);
    outResult->pixel_format = (uint32_t)CVPixelBufferGetPixelFormatType(image);
    outResult->filter_epoch = sampleEpoch;
    outResult->capture_timestamp_us =
        (uint64_t)((CFAbsoluteTimeGetCurrent() + kCFAbsoluteTimeIntervalSince1970) * 1000000.0);
    nndesk_fill_frame_cursor_metrics(_displayID, outResult);
    return 1;
  }
  // Even when a static desktop has no new video sample, it returns this round's real cursor
  // position and visibility, so upstream can publish only cursor deltas.
  nndesk_fill_frame_cursor_metrics(_displayID, outResult);
  return failed ? -1 : (stopping ? -2 : 0);
}

/// Stops `SCStream` capture synchronously and clears leftover frame buffers in the single slot,
/// waking any waiting frame pull calls.
- (void)stopCapture {
  SCStream *stream = nil;
  @synchronized(self) {
    _stopping = YES;
    // Stopping also invalidates unfinished cursor configs, so a late callback after stop cannot
    // commit the old mode.
    _cursorConfigRequestId += 1;
    _cursorConfigInFlight = NO;
    stream = _stream;
    _stream = nil;
    _contentFilter = nil;
    _streamConfig = nil;
    [self clearLatestSampleLocked];
    if (_frameSignal) dispatch_semaphore_signal(_frameSignal);
  }
  if (stream) {
    dispatch_semaphore_t stopped = dispatch_semaphore_create(0);
    [stream stopCaptureWithCompletionHandler:^(NSError *err) {
      (void)err;
      dispatch_semaphore_signal(stopped);
    }];
    dispatch_semaphore_wait(stopped, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC)));
  }
}

/// SCK sample output callback: the single slot overwrite releases the old frame immediately, and
/// `updateConfiguration:` is triggered automatically when the source physical size or refresh rate
/// changes.
- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
  (void)stream;
  if (type != SCStreamOutputTypeScreen || !sampleBuffer || !CMSampleBufferIsValid(sampleBuffer) ||
      CMSampleBufferGetImageBuffer(sampleBuffer) == NULL) {
    return;
  }
  BOOL checkGeometry = NO;
  @synchronized(self) {
    if (stream != _stream) return;
    if (_stopping || _cursorConfigInFlight || _cursorConfigIndeterminate) {
      // In the indeterminate state every incoming sample is dropped, and old samples possibly left
      // from before isolation are cleaned up.
      [self clearLatestSampleLocked];
      return;
    }
    BOOL shouldSignal = (_latestSampleBuffer == NULL);
    [self clearLatestSampleLocked];
    _latestSampleBuffer = (CMSampleBufferRef)CFRetain(sampleBuffer);
    _latestSampleEpoch = _activeFilterEpoch;
    _latestSampleCursorEpoch = _cursorConfigEpoch;
    _geometryPollCounter += 1;
    if ((_geometryPollCounter & 31u) == 0 && !_reconfigInFlight) checkGeometry = YES;
    if (shouldSignal && _frameSignal) dispatch_semaphore_signal(_frameSignal);
  }
  if (!checkGeometry) return;

  uint32_t curW = 0, curH = 0;
  uint16_t curHz = 60;
  nndesk_query_display_metrics(_displayID, NULL, &curW, &curH, &curHz);
  SCStream *activeStream = nil;
  SCStreamConfiguration *cfg = nil;
  @synchronized(self) {
    if (!_stopping && _stream &&
        (curW != _sourceWidth || curH != _sourceHeight || curHz != _displayHz)) {
      _sourceWidth = curW;
      _sourceHeight = curH;
      _displayHz = curHz;
      cfg = [self makeStreamConfigWithFormat:_pixelFormat];
      _streamConfig = cfg;
      _reconfigInFlight = YES;
      activeStream = _stream;
    }
  }
  if (activeStream && cfg) {
    __weak NNDeskSckCapturer *weakSelf = self;
    dispatch_async(_configQueue, ^{
      @synchronized(self) { cfg.showsCursor = self->_showsCursor; }
      [activeStream updateConfiguration:cfg
                      completionHandler:^(NSError *err) {
                        (void)err;
                        NNDeskSckCapturer *strong = weakSelf;
                        if (strong) {
                          @synchronized(strong) {
                            if (activeStream == strong->_stream) strong->_reconfigInFlight = NO;
                          }
                        }
                      }];
    });
  }
}

/// `SCStream` abnormal termination delegate callback: marks the stream invalid and wakes the frame
/// pull semaphore immediately to trigger upper layer backoff recovery.
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
  (void)stream;
  (void)error;
  @synchronized(self) {
    if (stream != _stream || _stopping) return;
    _streamFailed = YES;
    if (_frameSignal) dispatch_semaphore_signal(_frameSignal);
  }
}

@end

/// Creates an `NNDeskSckCapturer` bridge handle for the given display, resolution, frame rate and
/// pixel format.
void *nndesk_sck_create(uint32_t cg_id, uint32_t tw, uint32_t th, int32_t fps, uint32_t fourcc,
                        int shows_cursor) {
  if (@available(macOS 12.3, *)) {
    @autoreleasepool {
      NNDeskSckCapturer *c = [[NNDeskSckCapturer alloc] initWithDisplay:cg_id
                                                            targetWidth:tw
                                                           targetHeight:th
                                                              frameRate:fps
                                                            pixelFormat:fourcc
                                                            showsCursor:(shows_cursor != 0)];
      return c ? (__bridge_retained void *)c : NULL;
    }
  }
  return NULL;
}

/// Updates the cursor compositing mode synchronously on the config queue, returning 0 on success
/// and keeping the old mode with a non-zero error code on failure.
int32_t nndesk_sck_set_shows_cursor(void *h, int shows_cursor) {
  if (!h) return -1;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool {
      return [(__bridge NNDeskSckCapturer *)h setShowsCursor:(shows_cursor != 0)];
    }
  }
  return -1;
}

/// Registers the async recovery task and returns immediately; during recovery the native layer
/// keeps dropping every sample.
void nndesk_sck_recover_cursor(void *h) {
  if (!h) return;
  if (@available(macOS 12.3, *)) {
    [(__bridge NNDeskSckCapturer *)h scheduleCursorRecovery];
  }
}

/// Queries the native indeterminate isolation flag, for the Rust state machine to confirm recovery
/// and epoch advancement.
bool nndesk_sck_cursor_config_indeterminate(void *h) {
  if (!h) return false;
  if (@available(macOS 12.3, *)) {
    return [(__bridge NNDeskSckCapturer *)h cursorConfigIndeterminate];
  }
  return false;
}

/// Queries the natively committed cursor compositing mode, so Rust does not confirm a new handle
/// with an unapplied policy.
bool nndesk_sck_cursor_config_shows_cursor(void *h) {
  if (!h) return false;
  if (@available(macOS 12.3, *)) {
    return [(__bridge NNDeskSckCapturer *)h cursorConfigShowsCursor];
  }
  return false;
}

/// Queries the natively confirmed config epoch; Rust must not lift isolation when a same-handle
/// recovery has not strictly advanced it.
uint64_t nndesk_sck_cursor_config_epoch(void *h) {
  if (!h) return 0;
  if (@available(macOS 12.3, *)) {
    return [(__bridge NNDeskSckCapturer *)h cursorConfigEpoch];
  }
  return 0;
}

/// Starts the `NNDeskSckCapturer` screen capture stream (returning `0` on success, `-2` when the
/// TCC permission is denied).
int32_t nndesk_sck_start(void *h) {
  if (!h) return -1;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool { return [(__bridge NNDeskSckCapturer *)h startCapture]; }
  }
  return -1;
}

/// Hot updates the target resolution and frame rate of the active capture stream (delivering a
/// brand-new `SCStreamConfiguration` asynchronously with zero mutable races).
int32_t nndesk_sck_update_config(void *h, uint32_t w, uint32_t ht, int32_t fps) {
  if (!h) return -1;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool { return [(__bridge NNDeskSckCapturer *)h updateTargetWidth:w height:ht frameRate:fps]; }
  }
  return -1;
}

/// Updates the array of privacy window `CGWindowID`s the given capture stream instance must
/// exclude, returning the effective monotonic `filter_epoch`.
uint64_t nndesk_sck_set_excluded_windows(void *h, const uint32_t *ids, uint32_t count) {
  if (!h) return 0;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool {
      NSMutableArray<NSNumber *> *nums = [NSMutableArray arrayWithCapacity:count];
      if (ids) { for (uint32_t i = 0; i < count; i++) [nums addObject:@(ids[i])]; }
      return [(__bridge NNDeskSckCapturer *)h applyExcludedWindowNumbers:nums];
    }
  }
  return 0;
}

/// Queries the currently confirmed effective privacy exclusion window generation `filter_epoch` of
/// the given capture stream (or globally when passed null).
uint64_t nndesk_sck_get_active_filter_epoch(void *h) {
  if (@available(macOS 12.3, *)) {
    return h ? ((__bridge NNDeskSckCapturer *)h).activeFilterEpoch : nndesk_global_active_filter_epoch();
  }
  return 0;
}

/// Pulls the latest zero-copy `+1 CFRetain` `CVPixelBufferRef` and cursor metadata, non-blocking or
/// with a timeout.
int32_t nndesk_sck_copy_latest_frame(void *h, uint32_t timeout_ms, NNDeskSckFrameResult *out_res) {
  if (!h || !out_res) return -2;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool { return [(__bridge NNDeskSckCapturer *)h copyLatestFrameWithTimeoutMs:timeout_ms outResult:out_res]; }
  }
  return -2;
}

/// Stops and destroys the `NNDeskSckCapturer` bridge handle, returning every CoreFoundation /
/// ScreenCaptureKit resource.
void nndesk_sck_destroy(void *h) {
  if (!h) return;
  if (@available(macOS 12.3, *)) {
    @autoreleasepool { [((__bridge_transfer NNDeskSckCapturer *)h) stopCapture]; }
  }
}
