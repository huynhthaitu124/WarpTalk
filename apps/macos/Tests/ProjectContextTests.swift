import XCTest
@testable import WarpTalk

#if canImport(CopilotCore)
/// Native side of "project folder as meeting context": index a temp folder, check what is left out and
/// that search returns `label/relative` paths with no secret text (docs/architecture/local-folder-context.md).
final class ProjectContextTests: XCTestCase {
    private var root: URL!
    private var cache: URL!

    override func setUpWithError() throws {
        let base = FileManager.default.temporaryDirectory.appendingPathComponent("ctx-\(UUID().uuidString)")
        root = base.appendingPathComponent("proj")
        cache = base.appendingPathComponent("cache")
        try FileManager.default.createDirectory(at: root.appendingPathComponent("src"), withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: cache, withIntermediateDirectories: true)
        try """
        /// Suggestion decide gate: one LLM decide call per cooldown window.
        pub const DECIDE_COOLDOWN_SECS: u64 = 20;
        pub fn decide_gate_allows(elapsed: u64) -> bool { elapsed >= DECIDE_COOLDOWN_SECS }
        """.write(to: root.appendingPathComponent("src/gate.rs"), atomically: true, encoding: .utf8)
        try "# Billing\nInvoices are issued monthly by the billing service.\n"
            .write(to: root.appendingPathComponent("README.md"), atomically: true, encoding: .utf8)
        try "OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwxyz0123456789\n"
            .write(to: root.appendingPathComponent(".env"), atomically: true, encoding: .utf8)
        try "{\"lockfileVersion\": 3}\n".write(to: root.appendingPathComponent("package-lock.json"), atomically: true, encoding: .utf8)
    }

    override func tearDownWithError() throws {
        try? FileManager.default.removeItem(at: root.deletingLastPathComponent())
    }

    private var folder: ContextFolder { ContextFolder(id: "f1", label: "proj", path: root.path, addedAt: Date()) }

    func testIndexExcludesSecretsAndSearchReturnsRelativePaths() async throws {
        let w = ContextWorker(cacheDir: cache.path)
        let synced = try await w.sync(folder)
        XCTAssertEqual(synced["files"] as? Int, 2, "gate.rs + README.md")

        let status = try await w.status(folder)
        let excluded = status["excluded"] as? [[String: String]] ?? []
        XCTAssertTrue(excluded.contains { $0["path"] == ".env" && $0["reason"] == "secret" }, "\(excluded)")
        XCTAssertTrue(excluded.contains { $0["path"] == "package-lock.json" && $0["reason"] == "lockfile" }, "\(excluded)")

        await w.embedPending(folder)   // no-op when the on-device model is not installed
        let hits = try await w.search(folder, text: "what is the decide gate cooldown", k: 3)
        let top = try XCTUnwrap(hits.first)
        XCTAssertEqual(top["path"] as? String, "proj/src/gate.rs")
        for h in hits {
            let p = h["path"] as? String ?? ""
            XCTAssertTrue(p.hasPrefix("proj/"), p)
            XCTAssertFalse(p.contains(root.path), "absolute path leaked: \(p)")
            XCTAssertFalse((h["text"] as? String ?? "").contains("sk-proj-"), "secret leaked")
        }

        // Re-sync after an edit picks up the change; removing the folder clears its index.
        try "Refunds take 5 business days.\n".write(to: root.appendingPathComponent("refunds.md"), atomically: true, encoding: .utf8)
        let again = try await w.sync(folder)
        XCTAssertEqual(again["added"] as? Int, 1)
        await w.drop(folder)
    }
}
#endif
