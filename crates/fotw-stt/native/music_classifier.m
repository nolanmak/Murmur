#import <AVFAudio/AVFAudio.h>
#import <SoundAnalysis/SoundAnalysis.h>

static const int32_t sampleRate = 16000;
// Chosen on one public corpus and measured on another
// (docs/benchmarks/music-gate-m3.md). Three seconds, because in a one-second
// window a pause in speech over music looks the same as a sung line.
static const int64_t windowSamples = 3 * sampleRate;
static const double speechFloor = 0.70;
static const double musicFloor = 0.30;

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
    double rapping = [classification classificationForIdentifier:@"rapping"].confidence;
    // Speech wins whenever it is also there: losing someone's words is worse
    // than transcribing a lyric.
    if (MAX(speech, whispering) >= speechFloor ||
        MAX(MAX(music, rapping), MAX(singing, choir)) < musicFloor) {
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
            request.windowDuration = CMTimeMake(windowSamples, sampleRate);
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

// Classify `count` samples, a whole number of windows. False on any failure.
API_AVAILABLE(macos(12.0))
static bool analyzeWindows(SNClassifySoundRequest *request, const float *pcm, int64_t count,
                           NSArray<NSValue *> **regions) {
    if (count > UINT32_MAX) {
        return false;
    }
    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:sampleRate
                                                                         channels:1];
    AVAudioPCMBuffer *buffer = [[AVAudioPCMBuffer alloc] initWithPCMFormat:format
                                                             frameCapacity:(uint32_t)count];
    if (buffer == nil) {
        return false;
    }
    buffer.frameLength = (uint32_t)count;
    memcpy(buffer.floatChannelData[0], pcm, count * sizeof(float));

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
    *regions = observer.regions;
    return true;
}

bool fotw_music_analyze(void *handle, const float *pcm, uint32_t count,
                        FOTWMusicRegion region, void *context) {
    @autoreleasepool {
        if (@available(macOS 12.0, *)) {
            SNClassifySoundRequest *request = (__bridge SNClassifySoundRequest *)handle;
            int64_t whole = count / windowSamples * windowSamples;
            NSArray<NSValue *> *regions = nil;
            if (whole > 0) {
                if (!analyzeWindows(request, pcm, whole, &regions)) {
                    return false;
                }
                for (NSValue *value in regions) {
                    NSRange range = value.rangeValue;
                    region(context, range.location, NSMaxRange(range));
                }
            }
            if (whole == count) {
                return true;
            }
            // Judge what is left with the audio before it, or repeated when
            // there is none. Padding it with silence would lower the speech
            // score and could drop the last words.
            NSMutableData *tail = [NSMutableData dataWithLength:windowSamples * sizeof(float)];
            float *samples = tail.mutableBytes;
            for (int64_t i = 0; i < windowSamples; i++) {
                samples[i] = whole > 0 ? pcm[count - windowSamples + i] : pcm[i % count];
            }
            if (!analyzeWindows(request, samples, windowSamples, &regions)) {
                return false;
            }
            if (regions.count > 0) {
                region(context, whole, count);
            }
            return true;
        }
        return false;
    }
}
