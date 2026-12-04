import XCTest
@testable import WarpTalk

final class TapRateMeterTests: XCTestCase {
    /// Feeds `seconds` of 10 ms buffers delivered at `actual` Hz; returns the last re-label the meter asked for.
    private func run(actual: Double, labelled: Double, seconds: Double = 5) -> Double? {
        var m = TapRateMeter()
        var result: Double?
        let n = Int(actual / 100)
        var t = 0.0
        while t <= seconds {
            if let r = m.add(frames: n, now: t, labelled: labelled) { result = r }
            t += 0.01
        }
        return result
    }

    func testBluetoothCallModeIsRelabelled() {
        // Measured 2026-12-04: tap says 48 kHz, an HFP headset clocks the aggregate at 24 kHz.
        XCTAssertEqual(run(actual: 24000, labelled: 48000), 24000)
        XCTAssertEqual(run(actual: 16000, labelled: 48000), 16000)
        XCTAssertEqual(run(actual: 48000, labelled: 24000), 48000)
    }

    func testMatchingRateIsLeftAlone() {
        XCTAssertNil(run(actual: 48000, labelled: 48000))
        XCTAssertNil(run(actual: 44100, labelled: 44100))
    }

    func testNeedsAFullWindow() {
        XCTAssertNil(run(actual: 24000, labelled: 48000, seconds: 1.5))
    }

    func testSnap() {
        XCTAssertEqual(TapRateMeter.snap(23850), 24000)
        XCTAssertEqual(TapRateMeter.snap(44000), 44100)
        XCTAssertNil(TapRateMeter.snap(30000))
        XCTAssertNil(TapRateMeter.snap(0))
    }
}
