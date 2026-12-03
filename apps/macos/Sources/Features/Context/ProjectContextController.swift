import AppKit
import CoreServices
import Foundation
import NaturalLanguage
#if canImport(CopilotCore)
import CopilotCore
#endif

/// Local project folders used as meeting context (docs/architecture/local-folder-context.md).
/// The index (BM25 + on-device embeddings) lives in Application Support and never leaves the Mac;
/// the web app only receives the few snippets `search` returns (relative `label/path`, never an absolute path).
struct ContextFolder: Codable, Equatable {
    var id: String
    var label: String
    var path: String
    var addedAt: Date
}

@MainActor
final class ProjectContextController {
    /// Event sink (`context-status` events for the settings page).
    var emit: ((String, [String: Any]) -> Void)?

    private(set) var folders: [ContextFolder] = []
    private(set) var attachedId: String?
    private let baseDir: URL
    private let worker: ContextWorker
    private var watcher: FolderWatcher?
    private var syncTask: Task<Void, Never>?

    static var isAvailable: Bool {
        #if canImport(CopilotCore)
        return true
        #else
        return false
        #endif
    }

    init() {
        let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory())
        baseDir = support.appendingPathComponent("WarpTalk/context", isDirectory: true)
        try? FileManager.default.createDirectory(at: baseDir, withIntermediateDirectories: true)
        worker = ContextWorker(cacheDir: baseDir.appendingPathComponent("index", isDirectory: true).path)
        if let data = try? Data(contentsOf: foldersFile),
           let list = try? JSONDecoder.iso.decode([ContextFolder].self, from: data) {
            folders = list.filter { FileManager.default.fileExists(atPath: $0.path) }
        }
    }

    /// The folder of the last meeting ("" = the user chose none); the next meeting starts with it.
    private static let lastUsedKey = "contextLastFolderId"
    private var lastUsedId: String? { UserDefaults.standard.string(forKey: Self.lastUsedKey) }

    private var foldersFile: URL { baseDir.appendingPathComponent("folders.json") }

    private func save() {
        if let data = try? JSONEncoder.iso.encode(folders) { try? data.write(to: foldersFile, options: .atomic) }
    }

    // MARK: Bridge methods

    func list() -> [[String: Any]] {
        folders.map { row($0) }
    }

    /// Folder picker; returns the new (or existing) folder, `NSNull` when cancelled.
    func add() async throws -> Any {
        try Self.requireCore()
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.prompt = "Dùng làm ngữ cảnh"
        panel.message = "Chọn thư mục dự án. WarpTalk lập chỉ mục trên máy; chỉ vài đoạn liên quan được gửi khi cần, không gửi .env/secrets."
        NSApp.activate(ignoringOtherApps: true)
        guard panel.runModal() == .OK, let url = panel.url?.standardizedFileURL else { return NSNull() }
        if let existing = folders.first(where: { $0.path == url.path }) { return row(existing) }
        var label = url.lastPathComponent.replacingOccurrences(of: "/", with: "-")
        if label.isEmpty { label = "project" }
        var n = 2
        let base = label
        while folders.contains(where: { $0.label == label }) { label = "\(base)-\(n)"; n += 1 }
        let f = ContextFolder(id: UUID().uuidString.lowercased(), label: label, path: url.path, addedAt: Date())
        folders.append(f)
        save()
        scheduleSync(f, reason: "added")
        return row(f)
    }

    func remove(id: String) async throws -> Any {
        guard let f = folders.first(where: { $0.id == id }) else { throw Self.notFound() }
        if attachedId == id { _ = try await attach(id: nil) } else if lastUsedId == id { UserDefaults.standard.set("", forKey: Self.lastUsedKey) }
        folders.removeAll { $0.id == id }
        save()
        await worker.drop(f)
        return NSNull()
    }

    func status(id: String) async throws -> Any {
        guard let f = folders.first(where: { $0.id == id }) else { throw Self.notFound() }
        try Self.requireCore()
        return try await worker.status(f)
    }

    /// Picks the folder used for this meeting (`nil` detaches). Returns `{label}` or `NSNull`.
    func attach(id: String?) async throws -> Any {
        watcher?.stop(); watcher = nil
        guard let id else {
            attachedId = nil
            UserDefaults.standard.set("", forKey: Self.lastUsedKey)
            return NSNull()
        }
        guard let f = folders.first(where: { $0.id == id }) else { throw Self.notFound() }
        try Self.requireCore()
        attachedId = id
        UserDefaults.standard.set(id, forKey: Self.lastUsedKey)
        scheduleSync(f, reason: "attached")
        watcher = FolderWatcher(path: f.path) { [weak self] in
            Task { @MainActor in
                guard let self, self.attachedId == f.id else { return }
                self.scheduleSync(f, reason: "changed")
            }
        }
        return ["id": f.id, "label": f.label]
    }

    func attached() -> Any {
        guard let id = attachedId, let f = folders.first(where: { $0.id == id }) else { return NSNull() }
        return ["id": f.id, "label": f.label]
    }

    /// Top-k snippets of the attached folder for `text`; `[]` when nothing is attached.
    func search(text: String, k: Int) async throws -> Any {
        guard let id = attachedId, let f = folders.first(where: { $0.id == id }) else { return [Any]() }
        try Self.requireCore()
        return try await worker.search(f, text: text, k: k)
    }

    // MARK: Sync

    private func scheduleSync(_ f: ContextFolder, reason: String) {
        syncTask?.cancel()
        let delay: UInt64 = reason == "changed" ? 2_000_000_000 : 0   // FSEvents debounce
        syncTask = Task { [weak self, worker] in
            if delay > 0 { try? await Task.sleep(nanoseconds: delay) }
            if Task.isCancelled { return }
            self?.emit?("context-status", ["id": f.id, "state": "indexing"])
            do {
                var status = try await worker.sync(f)
                status["id"] = f.id
                status["state"] = "ready"
                self?.emit?("context-status", status)
                await worker.embedPending(f)
            } catch {
                self?.emit?("context-status", ["id": f.id, "state": "error", "message": error.localizedDescription])
            }
        }
    }

    private func row(_ f: ContextFolder) -> [String: Any] {
        ["id": f.id, "label": f.label, "path": f.path, "addedAt": APIDates.string(f.addedAt), "attached": f.id == attachedId, "lastUsed": f.id == lastUsedId]
    }

    private static func requireCore() throws {
        guard isAvailable else {
            throw BridgeError(code: "ENGINE_UNAVAILABLE", message: "Bản build này không có CopilotCore (chạy `make core`).")
        }
    }

    private static func notFound() -> BridgeError {
        BridgeError(code: "NOT_FOUND", message: "Không tìm thấy thư mục ngữ cảnh.")
    }
}

private extension JSONDecoder {
    static var iso: JSONDecoder { let d = JSONDecoder(); d.dateDecodingStrategy = .iso8601; return d }
}

private extension JSONEncoder {
    static var iso: JSONEncoder { let e = JSONEncoder(); e.dateEncodingStrategy = .iso8601; e.outputFormatting = .prettyPrinted; return e }
}

// MARK: Worker (indexes + on-device embedder, off the main thread)

actor ContextWorker {
    private let cacheDir: String
    #if canImport(CopilotCore)
    private var indexes: [String: ContextIndex] = [:]
    #endif
    private let embedder = OnDeviceEmbedder()

    init(cacheDir: String) { self.cacheDir = cacheDir }

    #if canImport(CopilotCore)
    private func index(_ f: ContextFolder) throws -> ContextIndex {
        if let i = indexes[f.id] { return i }
        let i = try ContextIndex.open(root: f.path, cacheDir: cacheDir, label: f.label)
        indexes[f.id] = i
        return i
    }
    #endif

    func sync(_ f: ContextFolder) throws -> [String: Any] {
        #if canImport(CopilotCore)
        let i = try index(f)
        let r = try i.sync()
        var out = Self.stats(i.stats())
        out["added"] = Int(r.added); out["updated"] = Int(r.updated); out["removed"] = Int(r.removed)
        out["excludedCount"] = Int(r.excluded); out["tookMs"] = Int(r.tookMs)
        return out
        #else
        _ = f
        return [:]
        #endif
    }

    func status(_ f: ContextFolder) throws -> [String: Any] {
        #if canImport(CopilotCore)
        let i = try index(f)
        var out = Self.stats(i.stats())
        out["id"] = f.id
        out["excluded"] = i.excluded().map { ["path": $0.path, "reason": $0.reason] }
        out["embedder"] = embedder.available
        return out
        #else
        _ = f
        return [:]
        #endif
    }

    func search(_ f: ContextFolder, text: String, k: Int) throws -> [[String: Any]] {
        #if canImport(CopilotCore)
        let i = try index(f)
        let qv = embedder.embed(text)
        return i.search(text: text, k: UInt32(max(1, min(k, 20))), queryVector: qv).map {
            ["path": $0.path, "lineStart": Int($0.lineStart), "lineEnd": Int($0.lineEnd),
             "language": $0.language, "text": $0.text, "score": Double($0.score)]
        }
        #else
        _ = (f, text, k)
        return []
        #endif
    }

    /// Embeds chunks that have no vector yet, in small batches so a search can interleave.
    func embedPending(_ f: ContextFolder) async {
        #if canImport(CopilotCore)
        guard embedder.available, let i = try? index(f) else { return }
        while !Task.isCancelled {
            let batch = i.pendingEmbeddings(max: 32)
            if batch.isEmpty { return }
            let vecs = batch.compactMap { req in embedder.embed(req.text).map { ChunkEmbedding(chunkHash: req.chunkHash, vector: $0) } }
            if vecs.isEmpty { return }   // model failed on every chunk: lexical search only
            try? i.setEmbeddings(items: vecs)
            await Task.yield()
        }
        #else
        _ = f
        #endif
    }

    func drop(_ f: ContextFolder) {
        #if canImport(CopilotCore)
        if let i = try? index(f) { try? i.clear() }
        indexes[f.id] = nil
        #else
        _ = f
        #endif
    }

    #if canImport(CopilotCore)
    private static func stats(_ s: ContextStats) -> [String: Any] {
        ["label": s.label, "files": Int(s.files), "chunks": Int(s.chunks), "embedded": Int(s.embedded),
         "bytes": Int(s.bytes), "lastSyncMs": Int(s.lastSyncMs), "truncated": s.truncated]
    }
    #endif
}

/// `NLContextualEmbedding` (Latin script covers English/Vietnamese and code identifiers), mean-pooled and
/// L2-normalised. Best effort: `nil` when the model assets are not on the Mac yet (they are requested once).
final class OnDeviceEmbedder {
    private var model: NLContextualEmbedding?
    private var loaded = false
    private var requested = false

    var available: Bool { ensure() != nil }

    private func ensure() -> NLContextualEmbedding? {
        if loaded { return model }
        guard let m = model ?? NLContextualEmbedding(script: .latin) else { return nil }
        model = m
        if !m.hasAvailableAssets {
            if !requested { requested = true; m.requestAssets { _, _ in } }
            return nil
        }
        do { try m.load(); loaded = true; return m } catch { return nil }
    }

    func embed(_ text: String) -> [Float]? {
        guard let m = ensure() else { return nil }
        let t = String(text.prefix(1500))
        guard !t.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              let r = try? m.embeddingResult(for: t, language: nil) else { return nil }
        var sum = [Double](repeating: 0, count: m.dimension)
        var n = 0
        r.enumerateTokenVectors(in: t.startIndex..<t.endIndex) { v, _ in
            if v.count == sum.count { for j in 0..<v.count { sum[j] += v[j] }; n += 1 }
            return true
        }
        guard n > 0 else { return nil }
        let mean = sum.map { $0 / Double(n) }
        let norm = sqrt(mean.reduce(0) { $0 + $1 * $1 })
        guard norm > 0 else { return nil }
        return mean.map { Float($0 / norm) }
    }
}

// MARK: FSEvents

/// Recursive FSEvents watch of one folder; `onChange` runs on a background queue.
final class FolderWatcher {
    private var stream: FSEventStreamRef?
    private let onChange: () -> Void
    private let queue = DispatchQueue(label: "warptalk.context.fsevents")

    init(path: String, onChange: @escaping () -> Void) {
        self.onChange = onChange
        var ctx = FSEventStreamContext(version: 0, info: Unmanaged.passUnretained(self).toOpaque(),
                                       retain: nil, release: nil, copyDescription: nil)
        let cb: FSEventStreamCallback = { _, info, _, _, _, _ in
            guard let info else { return }
            Unmanaged<FolderWatcher>.fromOpaque(info).takeUnretainedValue().onChange()
        }
        guard let s = FSEventStreamCreate(nil, cb, &ctx, [path] as CFArray, FSEventStreamEventId(kFSEventStreamEventIdSinceNow),
                                          1.0, FSEventStreamCreateFlags(kFSEventStreamCreateFlagNoDefer)) else { return }
        FSEventStreamSetDispatchQueue(s, queue)
        FSEventStreamStart(s)
        stream = s
    }

    func stop() {
        guard let s = stream else { return }
        FSEventStreamStop(s)
        FSEventStreamInvalidate(s)
        FSEventStreamRelease(s)
        stream = nil
    }

    deinit { stop() }
}
