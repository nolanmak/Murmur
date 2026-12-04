import AVFoundation
import SoundAnalysis

@available(macOS 12.0, *)
private final class MusicObserver: NSObject, SNResultsObserving {
    let finished = DispatchSemaphore(value: 0)
    var musicOnly = true
    var confidentSpeech = false
    var coveredUntil = 0.0
    var failed = false

    func request(_ request: SNRequest, didProduce result: SNResult) {
        guard let result = result as? SNClassificationResult else {
            failed = true
            return
        }
        let music = max(result.classification(forIdentifier: "music")?.confidence ?? 0,
                        result.classification(forIdentifier: "singing")?.confidence ?? 0)
        let speech = result.classification(forIdentifier: "speech")?.confidence ?? 0
        confidentSpeech = confidentSpeech || speech >= 0.7
        // Any window with speech, uncertain evidence, or a gap keeps the entire clip.
        musicOnly = musicOnly && music >= 0.8 && speech < 0.1
            && result.timeRange.start.seconds <= coveredUntil + 0.001
        coveredUntil = result.timeRange.end.seconds
    }

    func request(_ request: SNRequest, didFailWithError error: Error) {
        failed = true
        finished.signal()
    }

    func requestDidComplete(_ request: SNRequest) {
        finished.signal()
    }
}

@available(macOS 12.0, *)
private final class MusicClassifier {
    let request: SNClassifySoundRequest
    let speechProbe: SNClassifySoundRequest
    let format = AVAudioFormat(commonFormat: .pcmFormatInt16, sampleRate: 16_000,
                               channels: 1, interleaved: true)!

    init?() {
        guard let request = try? SNClassifySoundRequest(classifierIdentifier: .version1),
              let speechProbe = try? SNClassifySoundRequest(classifierIdentifier: .version1),
              Set(["speech", "music", "singing"]).isSubset(of: Set(request.knownClassifications))
        else { return nil }
        request.overlapFactor = 0.5
        speechProbe.windowDuration = CMTime(seconds: 0.5, preferredTimescale: 16_000)
        self.request = request
        self.speechProbe = speechProbe
    }

    func classify(_ pcm: UnsafeRawPointer, frames: Int) -> Int32 {
        let windowFrames = Int((request.windowDuration.seconds * format.sampleRate).rounded())
        guard windowFrames > 0, frames >= windowFrames else { return -1 }
        // The short probe can preserve clear speech before full analysis. Its
        // result can never cause audio to be dropped.
        let probeFrames = Int((speechProbe.windowDuration.seconds * format.sampleRate).rounded())
        if probeFrames > 0, probeFrames <= frames,
           let first = analyze(speechProbe, pcm, frames: probeFrames, paddedFrames: probeFrames),
           first.confidentSpeech { return 0 }
        // Pad to a complete final analysis window so the tail can veto rejection.
        let hop = max(1, windowFrames / 2)
        let paddedFrames = windowFrames + ((frames - windowFrames + hop - 1) / hop) * hop
        guard let result = analyze(request, pcm, frames: frames, paddedFrames: paddedFrames)
        else { return -1 }
        return result.musicOnly ? 1 : 0
    }

    private func analyze(_ request: SNClassifySoundRequest, _ pcm: UnsafeRawPointer,
                         frames: Int, paddedFrames: Int) -> MusicObserver? {
        guard let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(paddedFrames)),
              let samples = buffer.int16ChannelData?[0] else { return nil }
        buffer.frameLength = AVAudioFrameCount(paddedFrames)
        let bytesPerFrame = MemoryLayout<Int16>.size
        let destination = UnsafeMutableRawPointer(samples)
        destination.copyMemory(from: pcm, byteCount: frames * bytesPerFrame)
        if paddedFrames > frames {
            destination.advanced(by: frames * bytesPerFrame)
                .initializeMemory(as: UInt8.self, repeating: 0,
                                  count: (paddedFrames - frames) * bytesPerFrame)
        }

        let analyzer = SNAudioStreamAnalyzer(format: format)
        let observer = MusicObserver()
        do {
            try analyzer.add(request, withObserver: observer)
        } catch {
            return nil
        }
        defer { analyzer.removeAllRequests() }
        analyzer.analyze(buffer, atAudioFramePosition: 0)
        analyzer.completeAnalysis()
        guard observer.finished.wait(timeout: .now() + .seconds(1)) == .success,
              !observer.failed,
              observer.coveredUntil + 0.001 >= Double(frames) / format.sampleRate
        else { return nil }
        return observer
    }
}

@_cdecl("murmur_music_create")
public func createMusicClassifier() -> UnsafeMutableRawPointer? {
    guard #available(macOS 12.0, *), let classifier = MusicClassifier() else { return nil }
    return Unmanaged.passRetained(classifier).toOpaque()
}

@_cdecl("murmur_music_classify")
public func classifyMusic(_ handle: UnsafeMutableRawPointer, _ pcm: UnsafeRawPointer,
                          _ frames: Int) -> Int32 {
    guard #available(macOS 12.0, *), frames > 0, frames <= 16_000 * 120 + 3_200
    else { return -1 }
    return autoreleasepool {
        Unmanaged<MusicClassifier>.fromOpaque(handle).takeUnretainedValue().classify(pcm, frames: frames)
    }
}
