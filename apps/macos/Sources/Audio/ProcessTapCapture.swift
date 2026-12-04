import AVFoundation
import CoreAudio

/// Captures the audio of a meeting app with a Core Audio process tap (macOS 14.2+):
///   CATapDescription -> AudioHardwareCreateProcessTap -> private aggregate device (tap in its tap list)
///   -> IOProc -> AVAudioPCMBuffer -> Resampler (48 kHz mono f32) -> onBuffer.
///
/// - Taps only the target app's audio processes (Chrome renders audio in helper processes, so we tap all
///   matching process objects). WarpTalk's own process is never included, so dubbed audio cannot loop back.
/// - `muteBehavior = .unmuted`: the user still hears the meeting normally.
/// - The tap's process list is fixed at creation, so a watchdog rebuilds the tap when new helper processes
///   appear (e.g. Chrome spawns an audio process only once a tab starts playing).
/// Sources: macOS 14.5 SDK headers CoreAudio/CATapDescription.h, AudioHardwareTapping.h (API_AVAILABLE macos(14.2)), AudioHardware.h
/// (aggregate-device keys, `kAudioTapPropertyFormat`), and Apple-pattern sample insidegui/AudioCap `ProcessTap.swift`.
/// - Needs TCC "Audio Recording"/system audio permission (NSAudioCaptureUsageDescription); the prompt shows on first start.
/// - Sample rate: `kAudioTapPropertyFormat` is NOT the rate the IOProc delivers. The aggregate device runs on the clock of the
///   default output device and the tap is converted to it: measured 2026-12-04 with a Bluetooth headset in call (HFP) mode,
///   tap format 48 kHz stereo but aggregate nominal rate 24 kHz and ~23 850 frames/s delivered. Labelling those buffers 48 kHz
///   made the meeting audio half speed and choppy (STT returned gibberish in random languages). So buffers are labelled with
///   the aggregate's nominal rate, the tap is rebuilt when the default output device or its rate changes, and `TapRateMeter`
///   re-labels if the delivered frame rate still disagrees.
final class ProcessTapCapture: AudioCaptureSource, @unchecked Sendable {
    let displayName = "Core Audio process tap"
    var onBuffer: (@Sendable (AVAudioPCMBuffer) -> Void)?
    var onError: (@Sendable (Error) -> Void)?

    private let queue = DispatchQueue(label: "warptalk.processtap", qos: .userInteractive)
    private let lock = NSLock()
    private var target: CaptureTarget?
    private var tapID = AudioObjectID(kAudioObjectUnknown)
    private var aggregateID = AudioObjectID(kAudioObjectUnknown)
    private var procID: AudioDeviceIOProcID?
    private var resampler = Resampler()
    /// Format the IOProc buffers are read with. Written before the IOProc starts and afterwards only on `queue`.
    private var ioFormat: AVAudioFormat?
    private var meter = TapRateMeter()
    private var activeObjects: Set<AudioObjectID> = []
    private var watchdog: Task<Void, Never>?
    /// Device-change listeners (default output device, the aggregate's nominal rate). Fire on `control`.
    private let control = DispatchQueue(label: "warptalk.processtap.control")
    private var listeners: [(AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertyListenerBlock)] = []

    func start(target: CaptureTarget) async throws {
        guard #available(macOS 14.2, *) else { throw CaptureError.unsupportedOS }
        self.target = target
        let objects = DeviceManager.processObjects(for: target)
        guard !objects.isEmpty else { throw CaptureError.noAudioProcess(target.name) }
        try build(objects: objects)
        watchdog = Task.detached { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 4_000_000_000)
                self?.refreshIfNeeded()
            }
        }
    }

    func stop() {
        watchdog?.cancel(); watchdog = nil
        lock.lock(); defer { lock.unlock() }
        target = nil
        teardownLocked()
    }

    // MARK: Build / teardown

    @available(macOS 14.2, *)
    private func build(objects: [AudioObjectID]) throws {
        lock.lock(); defer { lock.unlock() }
        teardownLocked()

        // CATapDescription.h declares `initStereoMixdownOfProcesses:(NSArray<NSNumber*>*)` as NS_REFINED_FOR_SWIFT; the Swift
        // overlay takes `[AudioObjectID]` (same call as insidegui/AudioCap ProcessTap.swift:`CATapDescription(stereoMixdownOfProcesses: [objectID])`).
        let desc = CATapDescription(stereoMixdownOfProcesses: objects)
        desc.uuid = UUID()
        desc.name = "WarpTalk tap"
        desc.isPrivate = true
        desc.muteBehavior = .unmuted

        var tap = AudioObjectID(kAudioObjectUnknown)
        var st = AudioHardwareCreateProcessTap(desc, &tap)
        guard st == noErr else {
            // -> 'what' ≈ permission not granted (system shows prompt on first call) or no such process.
            throw CaptureError.coreAudio("AudioHardwareCreateProcessTap", st)
        }
        tapID = tap

        // Tap stream format
        var fmtAddr = AudioObjectPropertyAddress(mSelector: kAudioTapPropertyFormat, mScope: kAudioObjectPropertyScopeGlobal,
                                                 mElement: kAudioObjectPropertyElementMain)
        var asbd = AudioStreamBasicDescription()
        var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        st = AudioObjectGetPropertyData(tap, &fmtAddr, 0, nil, &size, &asbd)
        guard st == noErr, let fmt = AVAudioFormat(streamDescription: &asbd) else {
            teardownLocked(); throw CaptureError.coreAudio("kAudioTapPropertyFormat", st)
        }
        _ = fmt   // validates the tap format; the rate used for the buffers is the aggregate's (below)

        // Private aggregate device holding the tap. Clock = default output device.
        guard let out = DeviceManager.defaultOutputDevice() else { teardownLocked(); throw CaptureError.formatUnavailable }
        let dict: [String: Any] = [
            kAudioAggregateDeviceNameKey: "WarpTalk Tap",
            kAudioAggregateDeviceUIDKey: UUID().uuidString,
            kAudioAggregateDeviceMainSubDeviceKey: out.uid,   // AudioHardware.h:1583 (value "master"); same dictionary as AudioCap
            kAudioAggregateDeviceIsPrivateKey: true,
            kAudioAggregateDeviceIsStackedKey: false,
            kAudioAggregateDeviceTapAutoStartKey: true,
            kAudioAggregateDeviceSubDeviceListKey: [[kAudioSubDeviceUIDKey: out.uid]],
            kAudioAggregateDeviceTapListKey: [[
                kAudioSubTapDriftCompensationKey: true,
                kAudioSubTapUIDKey: desc.uuid.uuidString,
            ]],
        ]
        var agg = AudioObjectID(kAudioObjectUnknown)
        st = AudioHardwareCreateAggregateDevice(dict as CFDictionary, &agg)
        guard st == noErr else { teardownLocked(); throw CaptureError.coreAudio("AudioHardwareCreateAggregateDevice", st) }
        aggregateID = agg

        // Buffers carry the tap's sample layout at the aggregate device's clock rate (see the type comment).
        var ioDesc = asbd
        let aggRate = Self.nominalRate(agg)
        if aggRate > 0 { ioDesc.mSampleRate = aggRate }
        guard let ioFmt = AVAudioFormat(streamDescription: &ioDesc) else { teardownLocked(); throw CaptureError.formatUnavailable }
        NSLog("[WarpTalk] process tap: tap format %.0f Hz %u ch, output %@ at %.0f Hz -> reading buffers at %.0f Hz",
              asbd.mSampleRate, asbd.mChannelsPerFrame, out.uid, aggRate, ioFmt.sampleRate)
        queue.sync {
            ioFormat = ioFmt
            meter = TapRateMeter()
            resampler = Resampler()
        }

        var pid: AudioDeviceIOProcID?
        st = AudioDeviceCreateIOProcIDWithBlock(&pid, agg, queue) { [weak self] _, inInputData, _, _, _ in
            self?.handle(inInputData)
        }
        guard st == noErr, let pid else { teardownLocked(); throw CaptureError.coreAudio("AudioDeviceCreateIOProcIDWithBlock", st) }
        procID = pid

        st = AudioDeviceStart(agg, pid)
        guard st == noErr else { teardownLocked(); throw CaptureError.coreAudio("AudioDeviceStart", st) }
        activeObjects = Set(objects)
        addListenersLocked(aggregate: agg)
    }

    private static func nominalRate(_ dev: AudioObjectID) -> Double {
        var addr = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyNominalSampleRate, mScope: kAudioObjectPropertyScopeGlobal,
                                              mElement: kAudioObjectPropertyElementMain)
        var rate = Float64(0)
        var size = UInt32(MemoryLayout<Float64>.size)
        return AudioObjectGetPropertyData(dev, &addr, 0, nil, &size, &rate) == noErr ? rate : 0
    }

    /// Rebuild the tap when the default output device changes (Bluetooth connect/disconnect) or the aggregate's clock rate
    /// changes (Bluetooth A2DP 48 kHz <-> HFP 16/24 kHz when a call opens the headset mic).
    private func addListenersLocked(aggregate: AudioObjectID) {
        let watch: [(AudioObjectID, AudioObjectPropertySelector)] = [
            (AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultOutputDevice),
            (aggregate, kAudioDevicePropertyNominalSampleRate),
        ]
        for (obj, sel) in watch {
            var addr = AudioObjectPropertyAddress(mSelector: sel, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
            let block: AudioObjectPropertyListenerBlock = { [weak self] _, _ in self?.deviceChanged() }
            if AudioObjectAddPropertyListenerBlock(obj, &addr, control, block) == noErr { listeners.append((obj, addr, block)) }
        }
    }

    private func removeListenersLocked() {
        for (obj, addr, block) in listeners {
            var a = addr
            AudioObjectRemovePropertyListenerBlock(obj, &a, control, block)
        }
        listeners.removeAll()
    }

    /// On `control`. Debounced: a Bluetooth profile switch fires several notifications within a few hundred ms.
    private var rebuildPending = false
    private func deviceChanged() {
        guard !rebuildPending else { return }
        rebuildPending = true
        control.asyncAfter(deadline: .now() + 0.4) { [weak self] in
            guard let self else { return }
            self.rebuildPending = false
            self.refreshIfNeeded(force: true)
        }
    }

    private func teardownLocked() {
        removeListenersLocked()
        if aggregateID != kAudioObjectUnknown {
            if let procID { AudioDeviceStop(aggregateID, procID); AudioDeviceDestroyIOProcID(aggregateID, procID) }
            AudioHardwareDestroyAggregateDevice(aggregateID)
        }
        procID = nil
        aggregateID = AudioObjectID(kAudioObjectUnknown)
        if tapID != kAudioObjectUnknown {
            if #available(macOS 14.2, *) { AudioHardwareDestroyProcessTap(tapID) }
        }
        tapID = AudioObjectID(kAudioObjectUnknown)
        activeObjects = []
    }

    private func refreshIfNeeded(force: Bool = false) {
        guard let target else { return }
        let now = Set(DeviceManager.processObjects(for: target))
        lock.lock(); let same = (now == activeObjects); lock.unlock()
        guard force || !same, !now.isEmpty else { return }
        if force { NSLog("[WarpTalk] process tap: output device or rate changed, rebuilding") }
        if #available(macOS 14.2, *) {
            do { try build(objects: Array(now)) } catch { onError?(error) }
        }
    }

    // MARK: IO

    /// On `queue`.
    private func handle(_ list: UnsafePointer<AudioBufferList>) {
        guard let fmt = ioFormat,
              let buf = AVAudioPCMBuffer(pcmFormat: fmt, bufferListNoCopy: list, deallocator: nil),
              buf.frameLength > 0 else { return }
        if let rate = meter.add(frames: Int(buf.frameLength), now: ProcessInfo.processInfo.systemUptime, labelled: fmt.sampleRate) {
            // The device delivers at a different rate than it reports: re-label from the next buffer on.
            var desc = fmt.streamDescription.pointee
            desc.mSampleRate = rate
            if let fixed = AVAudioFormat(streamDescription: &desc) {
                NSLog("[WarpTalk] process tap: delivered rate is %.0f Hz, not %.0f Hz; re-labelling", rate, fmt.sampleRate)
                ioFormat = fixed
            }
        }
        guard let out = resampler.convert(buf) else { return }   // convert copies, so the no-copy buffer is not retained
        onBuffer?(out)
    }
}

/// Measures the frame rate an IOProc actually delivers, in 2 s windows. Pure; unit-tested.
struct TapRateMeter {
    static let window: TimeInterval = 2
    /// Relative mismatch that triggers a re-label (buffer-size jitter over a 2 s window is ~1%).
    static let tolerance = 0.08
    static let standardRates: [Double] = [8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 88200, 96000, 176_400, 192_000]

    private var start: TimeInterval?
    private var frames = 0

    /// Feed one buffer's frame count at time `now`. Returns the standard rate to use instead of `labelled` once a full window
    /// disagrees with it by more than `tolerance`, else nil. The first buffer only starts the clock (it was captured before).
    mutating func add(frames n: Int, now: TimeInterval, labelled: Double) -> Double? {
        guard let s = start else { start = now; frames = 0; return nil }
        frames += n
        let dt = now - s
        guard dt >= Self.window else { return nil }
        let measured = Double(frames) / dt
        start = now
        frames = 0
        guard labelled > 0, abs(measured - labelled) / labelled > Self.tolerance else { return nil }
        return Self.snap(measured)
    }

    /// Nearest standard rate within 5%, else nil (a stalled or bursty device is not a rate).
    static func snap(_ measured: Double) -> Double? {
        guard let best = standardRates.min(by: { abs($0 - measured) < abs($1 - measured) }),
              abs(best - measured) / best <= 0.05 else { return nil }
        return best
    }
}
