import XCTest
@testable import WarpTalk

final class InstallLocationTests: XCTestCase {
    private func u(_ p: String) -> URL { URL(fileURLWithPath: p) }

    func testDevBuildsAreRecognised() {
        XCTAssertTrue(InstallLocationPolicy.isDevBuild(u("/Users/a/Projects/WarpTalk/apps/macos/build/Build/Products/Release/WarpTalk.app")))
        XCTAssertTrue(InstallLocationPolicy.isDevBuild(u("/Users/a/Library/Developer/Xcode/DerivedData/WarpTalk-x/Build/Products/Debug/WarpTalk.app")))
        XCTAssertTrue(InstallLocationPolicy.isDevBuild(u("/Users/a/Projects/WarpTalk/apps/macos/build/dist/WarpTalk.app")))
        XCTAssertFalse(InstallLocationPolicy.isDevBuild(u("/Applications/WarpTalk.app")))
        XCTAssertFalse(InstallLocationPolicy.isDevBuild(u("/Users/a/Downloads/WarpTalk.app")))
    }

    func testApplicationsAndTranslocation() {
        XCTAssertTrue(InstallLocationPolicy.isInApplications(u("/Applications/WarpTalk.app")))
        XCTAssertFalse(InstallLocationPolicy.isInApplications(u("/Applications/Old/WarpTalk.app")))
        XCTAssertFalse(InstallLocationPolicy.isInApplications(u("/Users/a/Downloads/WarpTalk.app")))
        XCTAssertTrue(InstallLocationPolicy.isTranslocated(u("/private/var/folders/x/T/AppTranslocation/ABC/d/WarpTalk.app")))
    }

    func testDuplicatesSkipSelfDevBuildsTrashAndRepeats() {
        let me = u("/Applications/WarpTalk.app")
        let found = InstallLocationPolicy.duplicates(of: me, among: [
            me,
            u("/Users/a/Downloads/WarpTalk.app"),
            u("/Users/a/Downloads/WarpTalk.app"),
            u("/Users/a/Downloads/WarpTalk 2.app"),
            u("/Users/a/.Trash/WarpTalk.app"),
            u("/Users/a/Projects/WarpTalk/apps/macos/build/Build/Products/Debug/WarpTalk.app"),
        ])
        XCTAssertEqual(found.map(\.path), ["/Users/a/Downloads/WarpTalk.app", "/Users/a/Downloads/WarpTalk 2.app"])
    }
}
