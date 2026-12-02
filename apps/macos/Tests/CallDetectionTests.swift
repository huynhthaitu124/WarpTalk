import XCTest
@testable import WarpTalk

/// Call auto-detect (`CallWindows.detect`): Google Meet, Teams desktop and Teams on the web.
final class CallDetectionTests: XCTestCase {
    private let chrome = "com.google.Chrome"
    private let teams = "com.microsoft.teams2"

    // MARK: Teams desktop

    func testTeamsDesktopMicIsTheCall() {
        let c = CallWindows.detect(bundleID: teams, titles: ["Chat | Alice | Microsoft Teams"], tabURLs: nil, usingMic: true)
        XCTAssertEqual(c, .init(open: true, code: nil, provider: "teams"))
    }

    func testTeamsDesktopWithoutMicAndOnlyChatsIsNoCall() {
        let titles = ["Chat | Weekly meeting | Microsoft Teams", "Calls | Microsoft Teams", "Calendar | Microsoft Teams"]
        XCTAssertEqual(CallWindows.detect(bundleID: teams, titles: titles, tabURLs: nil, usingMic: false), .init(open: false))
    }

    func testTeamsDesktopCallEndsWhenMicIsReleased() {
        // Unreadable titles (no Screen Recording) still give a definite answer from the mic.
        XCTAssertEqual(CallWindows.detect(bundleID: teams, titles: nil, tabURLs: nil, usingMic: false).open, false)
        XCTAssertEqual(CallWindows.detect(bundleID: "com.microsoft.teams", titles: nil, tabURLs: nil, usingMic: true).open, true)
    }

    func testTeamsDesktopMeetingWindowTitleWithoutMic() {
        let c = CallWindows.detect(bundleID: teams, titles: ["Meeting with Bob | Microsoft Teams"], tabURLs: nil, usingMic: false)
        XCTAssertEqual(c.open, true)
        XCTAssertEqual(c.provider, "teams")
    }

    func testTeamsDesktopCallTitles() {
        XCTAssertTrue(CallWindows.isTeamsDesktopCallTitle("Meeting in \"General\" | Microsoft Teams"))
        XCTAssertTrue(CallWindows.isTeamsDesktopCallTitle("Call with Alice | Microsoft Teams"))
        XCTAssertTrue(CallWindows.isTeamsDesktopCallTitle("Meet now | Microsoft Teams"))
        XCTAssertFalse(CallWindows.isTeamsDesktopCallTitle("Calls | Microsoft Teams"))
        XCTAssertFalse(CallWindows.isTeamsDesktopCallTitle("Calendar | Microsoft Teams"))
        XCTAssertFalse(CallWindows.isTeamsDesktopCallTitle("Chat | Meeting notes | Microsoft Teams"))
        XCTAssertFalse(CallWindows.isTeamsDesktopCallTitle(""))
    }

    // MARK: Teams on the web

    func testTeamsWebTabPlusMicIsTheCall() {
        let c = CallWindows.detect(bundleID: chrome, titles: ["Weekly sync | Microsoft Teams"], tabURLs: nil, usingMic: true)
        XCTAssertEqual(c, .init(open: true, code: nil, provider: "teams"))
    }

    func testTeamsWebTabWithoutMicIsNoCall() {
        let c = CallWindows.detect(bundleID: chrome, titles: ["Chat | Microsoft Teams"], tabURLs: nil, usingMic: false)
        XCTAssertEqual(c, .init(open: false))
    }

    func testTeamsWebFromTabURLs() {
        let urls = ["https://example.com/", "https://teams.microsoft.com/v2/"]
        XCTAssertEqual(CallWindows.detect(bundleID: "com.microsoft.edgemac", titles: nil, tabURLs: urls, usingMic: true).provider, "teams")
        XCTAssertEqual(CallWindows.detect(bundleID: chrome, titles: nil, tabURLs: urls, usingMic: false).open, false)
        XCTAssertTrue(CallWindows.isTeamsWebURL("https://teams.live.com/meet/9876543210"))
        XCTAssertTrue(CallWindows.isTeamsWebURL("https://teams.cloud.microsoft/"))
        XCTAssertFalse(CallWindows.isTeamsWebURL("https://www.microsoft.com/microsoft-teams"))
    }

    func testBrowserUsingMicOnAnotherTabAsksForURLs() {
        XCTAssertTrue(CallWindows.needsTabURLs(titles: nil, usingMic: false))
        XCTAssertTrue(CallWindows.needsTabURLs(titles: ["Inbox - Gmail"], usingMic: true))
        XCTAssertFalse(CallWindows.needsTabURLs(titles: ["Inbox - Gmail"], usingMic: false))
        XCTAssertFalse(CallWindows.needsTabURLs(titles: ["Weekly sync | Microsoft Teams"], usingMic: true))
    }

    // MARK: Google Meet (unchanged behaviour)

    func testMeetFromTitle() {
        let c = CallWindows.detect(bundleID: chrome, titles: ["Meet - abc-defg-hij"], tabURLs: nil, usingMic: false)
        XCTAssertEqual(c, .init(open: true, code: "abc-defg-hij", provider: "google_meet"))
    }

    func testMeetWinsOverTeamsTab() {
        let urls = ["https://teams.microsoft.com/v2/", "https://meet.google.com/abc-defg-hij"]
        XCTAssertEqual(CallWindows.detect(bundleID: chrome, titles: nil, tabURLs: urls, usingMic: true).provider, "google_meet")
    }

    func testUnreadableBrowserIsUnknown() {
        XCTAssertNil(CallWindows.detect(bundleID: chrome, titles: nil, tabURLs: nil, usingMic: true).open)
    }

    func testSplitOsascriptURLs() {
        XCTAssertEqual(BrowserTabs.splitURLs("https://a.com/, missing value, https://teams.microsoft.com/v2/\n"),
                       ["https://a.com/", "https://teams.microsoft.com/v2/"])
    }

    func testZoomUnchanged() {
        XCTAssertEqual(CallWindows.detect(bundleID: "us.zoom.xos", titles: ["Zoom Meeting"], tabURLs: nil, usingMic: false).open, true)
        XCTAssertNil(CallWindows.detect(bundleID: "us.zoom.xos", titles: nil, tabURLs: nil, usingMic: true).open)
    }
}
