#import <AVFAudio/AVFAudio.h>
#import <SoundAnalysis/SoundAnalysis.h>

static const int32_t sampleRate = 16000;

API_AVAILABLE(macos(12.0))
@interface FOTWMusicObserver : NSObject <SNResultsObserving>
@property(nonatomic, strong) NSMutableArray<NSValue *> *regions;
@property(nonatomic, strong) dispatch_semaphore_t done;
@property(nonatomic) BOOL failed;
@end

@implementation FOTWMusicObserver
- (void)request:(id<SNRequest>)request didProduceResult:(id<SNResult>)result {
    if (![result isKindOfClass:SNClassificationResult.class]) {
        return;
    }
    SNClassificationResult *classification = (SNClassificationResult *)result;
    double speech = [classification classificationForIdentifier:@"speech"].confidence;
    double whispering = [classification classificationForIdentifier:@"whispering"].confidence;
    double music = [classification classificationForIdentifier:@"music"].confidence;
    double singing = [classification classificationForIdentifier:@"singing"].confidence;
    double choir = [classification classificationForIdentifier:@"choir_singing"].confidence;
    // Initial operating point for corpus evaluation. Speech takes precedence
    // whenever it is also present in the analysis window.
    if (MAX(speech, whispering) >= 0.20 || MAX(music, MAX(singing, choir)) < 0.80) {
        return;
    }

    CMTimeRange time = classification.timeRange;
    int64_t start = CMTimeConvertScale(time.start, sampleRate, kCMTimeRoundingMethod_RoundHalfAwayFromZero).value;
    int64_t end = CMTimeConvertScale(CMTimeRangeGetEnd(time), sampleRate, kCMTimeRoundingMethod_RoundHalfAwayFromZero).value;
    start = MAX(0, start);
    if (end > start) {
        [self.regions addObject:[NSValue valueWithRange:NSMakeRange(start, end - start)]];
    }
}

- (void)request:(id<SNRequest>)request didFailWithError:(NSError *)error {
    self.failed = YES;
    dispatch_semaphore_signal(self.done);
}

- (void)requestDidComplete:(id<SNRequest>)request {
    dispatch_semaphore_signal(self.done);
}
@end

void *fotw_music_create(void) {
    @autoreleasepool {
        if (@available(macOS 12.0, *)) {
            SNClassifySoundRequest *request =
                [[SNClassifySoundRequest alloc] initWithClassifierIdentifier:SNClassifierIdentifierVersion1
                                                                      error:nil];
            if (![request.knownClassifications containsObject:@"speech"] ||
                ![request.knownClassifications containsObject:@"music"] ||
                ![request.knownClassifications containsObject:@"singing"]) {
                return NULL;
            }
            request.windowDuration = CMTimeMake(1, 1);
            request.overlapFactor = 0;
            return (__bridge_retained void *)request;
        }
        return NULL;
    }
}

void fotw_music_destroy(void *handle) {
    @autoreleasepool {
        (void)CFBridgingRelease(handle);
    }
}

typedef void (*FOTWMusicRegion)(void *context, size_t start, size_t end);

bool fotw_music_analyze(void *handle, const float *pcm, uint32_t count,
                        FOTWMusicRegion region, void *context) {
    @autoreleasepool {
        if (@available(macOS 12.0, *)) {
            SNClassifySoundRequest *request = (__bridge SNClassifySoundRequest *)handle;
            AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:sampleRate
                                                                                 channels:1];
            // Include the final partial window. The Rust gate clamps results
            // to the original chunk.
            int64_t window = CMTimeConvertScale(request.windowDuration, sampleRate,
                                                kCMTimeRoundingMethod_RoundTowardPositiveInfinity).value;
            if (window <= 0) {
                return false;
            }
            int64_t padded = ((count + window - 1) / window) * window;
            if (padded > UINT32_MAX) {
                return false;
            }
            AVAudioPCMBuffer *buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format
                                                                     frameCapacity:(uint32_t)padded];
            if (buffer == nil) {
                return false;
            }
            buffer.frameLength = (uint32_t)padded;
            float *samples = buffer.floatChannelData[0];
            memcpy(samples, pcm, count * sizeof(float));
            memset(samples + count, 0, (padded - count) * sizeof(float));

            SNAudioStreamAnalyzer *analyzer = [[SNAudioStreamAnalyzer alloc] initWithFormat:format];
            FOTWMusicObserver *observer = [FOTWMusicObserver new];
            observer.regions = [NSMutableArray array];
            observer.done = dispatch_semaphore_create(0);
            if (![analyzer addRequest:request withObserver:observer error:nil]) {
                return false;
            }
            [analyzer analyzeAudioBuffer:buffer atAudioFramePosition:0];
            [analyzer completeAnalysis];
            long timedOut = dispatch_semaphore_wait(observer.done,
                                                    dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC));
            [analyzer removeRequest:request];
            if (timedOut || observer.failed) {
                return false;
            }
            for (NSValue *value in observer.regions) {
                NSRange range = value.rangeValue;
                region(context, range.location, NSMaxRange(range));
            }
            return true;
        }
        return false;
    }
}
