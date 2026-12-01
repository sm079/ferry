import BackgroundTasks
import Foundation
import Observation
import SwiftUI
import UIKit

/// The connection state shown in the status pill.
enum LinkStatus: Equatable {
    case idle
    case looking
    case found
    case notPaired(String)
    case syncing(done: Int, total: Int)
    case failed(String)
}

enum ConflictChoice { case keepPC, keepPhone, keepBoth }

@MainActor
@Observable
final class AppModel {
    static let refreshTaskID = "dev.pctransfer.app.refresh"
    static let keepReplaced: TimeInterval = 30 * 24 * 3600

    let docs: URL
    private let support: URL
    private let stateURL: URL
    private let replacedURL: URL

    private(set) var saved: SavedState
    private(set) var status: LinkStatus = .idle
    private(set) var isSyncing = false
    /// Bumped whenever files change, so lists reload.
    private(set) var revision = 0
    /// Set when a PC is found that this phone isn't paired with; the pairing sheet watches it.
    var pairingRequest: String?
    var alert: String?

    @ObservationIgnored private var base: URL?

    init() {
        let fm = FileManager.default
        docs = fm.urls(for: .documentDirectory, in: .userDomainMask)[0]
        support = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        stateURL = support.appendingPathComponent("state.json")
        replacedURL = support.appendingPathComponent("Replaced", isDirectory: true)
        try? fm.createDirectory(at: support, withIntermediateDirectories: true)
        try? fm.createDirectory(at: docs, withIntermediateDirectories: true)
        saved = (try? JSONDecoder().decode(SavedState.self, from: Data(contentsOf: stateURL))) ?? SavedState()
        save()
        purgeReplaced()
    }

    var pcDisplayName: String {
        if let custom = saved.customPCName, !custom.isEmpty { return custom }
        return saved.pcName ?? "PC"
    }

    var isPaired: Bool { saved.token != nil }

    private func save() {
        if let data = try? JSONEncoder().encode(saved) { try? data.write(to: stateURL, options: .atomic) }
    }

    private func update(_ body: (inout SavedState) -> Void) {
        body(&saved)
        save()
    }

    func setCustomPCName(_ name: String) { update { $0.customPCName = name.isEmpty ? nil : name } }

    func setManualAddress(_ address: String) {
        let trimmed = address.trimmingCharacters(in: .whitespaces)
        update { $0.manualAddress = trimmed.isEmpty ? nil : trimmed }
        base = nil
    }

    func forgetPC() {
        update {
            $0.token = nil
            $0.pcName = nil
            $0.customPCName = nil
        }
        base = nil
        status = .idle
    }

    // MARK: - paths

    private static func standard(_ url: URL) -> String {
        url.standardizedFileURL.resolvingSymlinksInPath().path
    }

    func url(for rel: String) -> URL {
        rel.isEmpty ? docs : docs.appendingPathComponent(rel)
    }

    private func rel(of url: URL) -> String {
        let root = Self.standard(docs)
        let path = Self.standard(url)
        guard path.hasPrefix(root) else { return url.lastPathComponent }
        return String(path.dropFirst(root.count)).trimmingCharacters(in: CharacterSet(charactersIn: "/"))
    }

    private static func skip(_ name: String) -> Bool {
        name.hasPrefix(".") || name.hasSuffix(".part")
    }

    private func item(at url: URL) -> FileItem? {
        let keys: Set<URLResourceKey> = [.isDirectoryKey, .fileSizeKey, .contentModificationDateKey]
        guard let v = try? url.resourceValues(forKeys: keys) else { return nil }
        let dir = v.isDirectory ?? false
        return FileItem(rel: rel(of: url), url: url, isDirectory: dir, size: Int64(v.fileSize ?? 0),
                        modified: v.contentModificationDate ?? .distantPast,
                        kind: FileKind(url: url, isDirectory: dir))
    }

    /// The files and folders directly inside `folder`.
    func entries(in folder: String) -> [FileItem] {
        let urls = (try? FileManager.default.contentsOfDirectory(
            at: url(for: folder), includingPropertiesForKeys: [.isDirectoryKey, .fileSizeKey, .contentModificationDateKey],
            options: [.skipsHiddenFiles])) ?? []
        return urls.filter { !Self.skip($0.lastPathComponent) }.compactMap(item(at:))
    }

    /// Every file (not folder) under `folder`, at any depth.
    func allFiles(under folder: String) -> [FileItem] {
        guard let e = FileManager.default.enumerator(
            at: url(for: folder), includingPropertiesForKeys: [.isDirectoryKey, .fileSizeKey, .contentModificationDateKey],
            options: [.skipsHiddenFiles]) else { return [] }
        var out: [FileItem] = []
        for case let url as URL in e {
            if Self.skip(url.lastPathComponent) { e.skipDescendants(); continue }
            if let item = item(at: url), !item.isDirectory { out.append(item) }
        }
        return out
    }

    /// Every folder, for "Move to Folder".
    func allFolders() -> [String] {
        guard let e = FileManager.default.enumerator(
            at: docs, includingPropertiesForKeys: [.isDirectoryKey], options: [.skipsHiddenFiles]) else { return [] }
        var out: [String] = []
        for case let url as URL in e where (try? url.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true {
            out.append(rel(of: url))
        }
        return out.sorted { $0.localizedStandardCompare($1) == .orderedAscending }
    }

    func activity(for rel: String) -> Activity? { saved.activity[rel] }

    func isConflictCopy(_ rel: String) -> Bool { saved.conflicts[rel] != nil }

    /// For a file kept both ways: (PC's version, iPhone's copy).
    func conflictPair(for rel: String) -> (original: String, copy: String)? {
        if let original = saved.conflicts[rel] { return (original, rel) }
        if let copy = saved.conflicts.first(where: { $0.value == rel })?.key { return (rel, copy) }
        return nil
    }

    private func touched() { revision += 1 }

    func reload() { touched() }

    // MARK: - connecting

    private func connect() async throws -> PCClient {
        if let manual = saved.manualAddress {
            let text = manual.contains("://") ? manual : "http://" + manual
            guard var comps = URLComponents(string: text), comps.host != nil else {
                throw PCError(kind: .badAddress, message: "The PC address in Settings isn't valid.")
            }
            if comps.port == nil { comps.port = 8765 }
            base = comps.url
        }
        // reach() only throws when the PC answers but isn't paired, which should surface as-is
        if let base, let client = try await reach(base) { return client }
        guard saved.manualAddress == nil else { throw PCError.notFound }
        status = .looking
        let found = try await Discovery.find(preferred: saved.pcName)
        let url = try await Discovery.resolve(found.endpoint)
        guard let client = try await reach(url) else { throw PCError.notFound }
        return client
    }

    /// Checks that the PC at `url` answers, and whether we're paired with it.
    private func reach(_ url: URL) async throws -> PCClient? {
        var client = PCClient(base: url, token: saved.token)
        guard let info = try? await client.info() else { return nil }
        base = url
        if !info.paired {
            client.token = nil
            if saved.token != nil { update { $0.token = nil } }
            status = .notPaired(info.name)
            pairingRequest = info.name
            throw PCError.notPaired
        }
        if saved.pcName != info.name { update { $0.pcName = info.name } }
        status = .found
        return client
    }

    // MARK: - pairing

    private var phoneName: String { UIDevice.current.name }

    func requestPairingCode() async throws {
        let client = try await clientForPairing()
        try await client.requestPairing(phoneName: phoneName)
    }

    func confirmPairing(code: String) async throws {
        let client = try await clientForPairing()
        let paired = try await client.confirmPairing(deviceID: saved.deviceID, phoneName: phoneName, code: code)
        update {
            $0.token = paired.token
            $0.pcName = paired.name
        }
        pairingRequest = nil
        status = .found
    }

    private func clientForPairing() async throws -> PCClient {
        if let base { return PCClient(base: base, token: nil) }
        do {
            _ = try await connect()
        } catch let error as PCError where error.kind == .notPaired {}
        guard let base else { throw PCError.notFound }
        return PCClient(base: base, token: nil)
    }

    // MARK: - syncing

    func sync() async {
        guard !isSyncing else { return }
        isSyncing = true
        let task = UIApplication.shared.beginBackgroundTask(withName: "sync")
        defer {
            isSyncing = false
            UIApplication.shared.endBackgroundTask(task)
        }
        do {
            let client = try await connect()
            try await flushPendingOps(client)
            try await runPlan(client)
            if case .syncing = status { status = .found }
        } catch let error as PCError where error.kind == .notPaired {
            // the status already says so
        } catch is CancellationError {
            status = .idle
        } catch {
            status = .failed(Self.describe(error))
        }
        touched()
    }

    private static func describe(_ error: Error) -> String {
        if let pc = error as? PCError { return pc.message }
        if let url = error as? URLError {
            switch url.code {
            case .timedOut, .cannotConnectToHost, .networkConnectionLost, .notConnectedToInternet:
                return "Lost the connection to the PC."
            default: break
            }
        }
        return error.localizedDescription
    }

    private func flushPendingOps(_ client: PCClient) async throws {
        while let op = saved.pendingOps.first {
            switch op.kind {
            case .rename: try await client.rename(from: op.path, to: op.to ?? op.path)
            case .delete: try await client.delete(path: op.path)
            }
            update { $0.pendingOps.removeFirst() }
        }
    }

    private static func ns(_ date: Date) -> Int64 { Int64((date.timeIntervalSince1970 * 1e9).rounded()) }

    private func scanForSync() -> [String: [Int64]] {
        var files: [String: [Int64]] = [:]
        for item in allFiles(under: "") { files[item.rel] = [item.size, Self.ns(item.modified)] }
        return files
    }

    private func runPlan(_ client: PCClient) async throws {
        let local = scanForSync()
        let plan = try await client.plan(files: local)
        let fm = FileManager.default
        let total = plan.actions.filter { $0.op != "rename" }.count
        var done = 0
        var received: [(String, Int64, Int64)] = []
        var summary: [String: Int] = [:]
        var failed = 0
        status = .syncing(done: 0, total: total)

        for action in plan.actions {
            do {
                switch action.op {
                case "rename":
                    guard let to = action.to else { continue }
                    let dest = url(for: to)
                    try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
                    try fm.moveItem(at: url(for: action.path), to: dest)
                    update { $0.conflicts[to] = action.path }
                    summary["conflicts", default: 0] += 1
                    continue
                case "upload":
                    let file = url(for: action.path)
                    let mtime = local[action.path]?[1] ?? Self.ns(item(at: file)?.modified ?? .now)
                    try await client.upload(file: file, path: action.path, mtimeNs: mtime)
                    if action.label == .toPC { summary["to_pc", default: 0] += 1 }
                case "download":
                    let (tmp, headerMtime) = try await client.download(path: action.path)
                    let mtime = headerMtime ?? action.mtime ?? Self.ns(.now)
                    let dest = url(for: action.path)
                    try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
                    if fm.fileExists(atPath: dest.path) { try setAside(action.path) }
                    try fm.moveItem(at: tmp, to: dest)
                    try fm.setAttributes([.modificationDate: Date(timeIntervalSince1970: Double(mtime) / 1e9)],
                                         ofItemAtPath: dest.path)
                    let size = Int64((try? dest.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0)
                    received.append((action.path, size, mtime))
                    if action.label == .toPhone { summary["to_phone", default: 0] += 1 }
                default:
                    continue
                }
                if action.label == .updated { summary["updated", default: 0] += 1 }
                update { $0.activity[action.path] = Activity(label: action.label, date: .now) }
            } catch let error as URLError {
                throw error
            } catch let error as PCError where error.kind == .notPaired {
                throw error
            } catch {
                failed += 1
            }
            done += 1
            status = .syncing(done: done, total: total)
            touched()
        }
        if failed > 0 { summary["failed"] = failed }
        try await client.done(received: received, summary: summary)
        update { $0.lastSync = .now }
        if failed > 0 || !plan.skipped.isEmpty {
            var parts: [String] = []
            if failed > 0 { parts.append("\(failed) file\(failed == 1 ? "" : "s") couldn't be synced.") }
            if !plan.skipped.isEmpty {
                parts.append("\(plan.skipped.count) file name\(plan.skipped.count == 1 ? "" : "s") can't be stored on a PC (for example names with : or ?). Rename \(plan.skipped.count == 1 ? "it" : "them") to sync.")
            }
            alert = parts.joined(separator: " ")
        }
    }

    // MARK: - background refresh

    func scheduleRefresh() {
        let request = BGAppRefreshTaskRequest(identifier: Self.refreshTaskID)
        request.earliestBeginDate = Date(timeIntervalSinceNow: 15 * 60)
        try? BGTaskScheduler.shared.submit(request)
    }

    // MARK: - replaced files

    /// Moves a file into Application Support/Replaced/<timestamp>/ so it can be recovered for 30 days.
    private func setAside(_ rel: String) throws {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyyMMdd-HHmmss"
        var dest = replacedURL.appendingPathComponent(f.string(from: .now)).appendingPathComponent(rel)
        let fm = FileManager.default
        try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
        if fm.fileExists(atPath: dest.path) {
            dest = dest.deletingLastPathComponent().appendingPathComponent(UUID().uuidString + "-" + dest.lastPathComponent)
        }
        try fm.moveItem(at: url(for: rel), to: dest)
    }

    private func purgeReplaced() {
        let fm = FileManager.default
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyyMMdd-HHmmss"
        let cutoff = Date(timeIntervalSinceNow: -Self.keepReplaced)
        for dir in (try? fm.contentsOfDirectory(at: replacedURL, includingPropertiesForKeys: nil)) ?? [] {
            if let date = f.date(from: dir.lastPathComponent), date < cutoff { try? fm.removeItem(at: dir) }
        }
    }

    // MARK: - file actions

    /// "name.ext" -> "name 2.ext" until the name is free in `folder`.
    private func freeName(_ name: String, in folder: String) -> String {
        let fm = FileManager.default
        guard fm.fileExists(atPath: url(for: folder).appendingPathComponent(name).path) else { return name }
        let ext = (name as NSString).pathExtension
        let stem = (name as NSString).deletingPathExtension
        var n = 2
        while true {
            let candidate = ext.isEmpty ? "\(stem) \(n)" : "\(stem) \(n).\(ext)"
            if !fm.fileExists(atPath: url(for: folder).appendingPathComponent(candidate).path) { return candidate }
            n += 1
        }
    }

    private func join(_ folder: String, _ name: String) -> String { folder.isEmpty ? name : "\(folder)/\(name)" }

    /// Copies files picked from Files or Photos into `folder`, then syncs.
    func importFiles(_ urls: [URL], into folder: String, securityScoped: Bool) {
        let fm = FileManager.default
        var failed = 0
        for src in urls {
            let scoped = securityScoped && src.startAccessingSecurityScopedResource()
            defer { if scoped { src.stopAccessingSecurityScopedResource() } }
            let name = freeName(src.lastPathComponent, in: folder)
            do { try fm.copyItem(at: src, to: url(for: join(folder, name))) } catch { failed += 1 }
        }
        if failed > 0 { alert = "\(failed) item\(failed == 1 ? "" : "s") couldn't be added." }
        touched()
        Task { await sync() }
    }

    /// Saves the clipboard's image or text as a file in `folder`.
    func paste(into folder: String) {
        let board = UIPasteboard.general
        let stamp = Date.now.formatted(.dateTime.year().month(.twoDigits).day(.twoDigits).hour().minute().second())
            .replacingOccurrences(of: "/", with: "-").replacingOccurrences(of: ":", with: ".")
        let data: Data
        let name: String
        if let image = board.image, let png = image.pngData() {
            data = png
            name = "Pasted image \(stamp).png"
        } else if let text = board.string {
            data = Data(text.utf8)
            name = "Pasted text \(stamp).txt"
        } else {
            alert = "There's nothing to paste. Copy some text or an image first."
            return
        }
        do {
            try data.write(to: url(for: join(folder, freeName(name, in: folder))))
        } catch {
            alert = "Couldn't paste: \(error.localizedDescription)"
        }
        touched()
        Task { await sync() }
    }

    /// Moves files and folders, and queues the same move for the PC.
    private func relocate(_ item: FileItem, to newRel: String) throws {
        let fm = FileManager.default
        let dest = url(for: newRel)
        try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
        let files = item.isDirectory ? allFiles(under: item.rel).map(\.rel) : [item.rel]
        try fm.moveItem(at: item.url, to: dest)
        update { state in
            for old in files {
                let new = newRel + old.dropFirst(item.rel.count)
                state.pendingOps.append(PendingOp(kind: .rename, path: old, to: new))
                if let a = state.activity.removeValue(forKey: old) { state.activity[new] = a }
                if let original = state.conflicts.removeValue(forKey: old) { state.conflicts[new] = original }
                for (copy, original) in state.conflicts where original == old { state.conflicts[copy] = new }
            }
        }
    }

    func rename(_ item: FileItem, to newName: String) {
        let name = newName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, name != item.name else { return }
        guard !name.contains("/"), !name.hasPrefix(".") else {
            alert = "Names can't contain \"/\" or start with a dot."
            return
        }
        let newRel = join(item.folder, name)
        guard !FileManager.default.fileExists(atPath: url(for: newRel).path) else {
            alert = "There's already an item called \"\(name)\"."
            return
        }
        do { try relocate(item, to: newRel) } catch { alert = "Couldn't rename: \(error.localizedDescription)" }
        touched()
        Task { await sync() }
    }

    func move(_ items: [FileItem], to folder: String) {
        for item in items where item.folder != folder {
            if item.isDirectory && (folder == item.rel || folder.hasPrefix(item.rel + "/")) { continue }
            let newRel = join(folder, freeName(item.name, in: folder))
            do { try relocate(item, to: newRel) } catch { alert = "Couldn't move \(item.name): \(error.localizedDescription)" }
        }
        touched()
        Task { await sync() }
    }

    func duplicate(_ item: FileItem) {
        let ext = (item.name as NSString).pathExtension
        let stem = (item.name as NSString).deletingPathExtension
        let base = ext.isEmpty || item.isDirectory ? "\(item.name) copy" : "\(stem) copy.\(ext)"
        let dest = join(item.folder, freeName(base, in: item.folder))
        do { try FileManager.default.copyItem(at: item.url, to: url(for: dest)) } catch {
            alert = "Couldn't duplicate: \(error.localizedDescription)"
        }
        touched()
        Task { await sync() }
    }

    func createFolder(named name: String, in folder: String) -> String? {
        let clean = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !clean.isEmpty, !clean.contains("/"), !clean.hasPrefix(".") else { return nil }
        let rel = join(folder, freeName(clean, in: folder))
        do {
            try FileManager.default.createDirectory(at: url(for: rel), withIntermediateDirectories: true)
        } catch {
            alert = "Couldn't create the folder: \(error.localizedDescription)"
            return nil
        }
        touched()
        return rel
    }

    /// Removes items from the iPhone only (kept 30 days in Replaced). The PC keeps its copies.
    func delete(_ items: [FileItem]) {
        for item in items {
            let files = item.isDirectory ? allFiles(under: item.rel).map(\.rel) : [item.rel]
            do {
                try setAside(item.rel)
                update { state in
                    for rel in files {
                        state.activity[rel] = nil
                        state.conflicts[rel] = nil
                        for (copy, original) in state.conflicts where original == rel { state.conflicts[copy] = nil }
                    }
                }
            } catch {
                alert = "Couldn't delete \(item.name): \(error.localizedDescription)"
            }
        }
        touched()
    }

    func resolveConflict(original: String, copy: String, choice: ConflictChoice) {
        let fm = FileManager.default
        do {
            switch choice {
            case .keepBoth:
                break
            case .keepPC:
                if fm.fileExists(atPath: url(for: copy).path) { try setAside(copy) }
                update {
                    $0.pendingOps.append(PendingOp(kind: .delete, path: copy))
                    $0.activity[copy] = nil
                }
            case .keepPhone:
                if fm.fileExists(atPath: url(for: original).path) { try setAside(original) }
                try fm.moveItem(at: url(for: copy), to: url(for: original))
                try fm.setAttributes([.modificationDate: Date.now], ofItemAtPath: url(for: original).path)
                update {
                    $0.pendingOps.append(PendingOp(kind: .delete, path: copy))
                    $0.activity[copy] = nil
                }
            }
            update {
                $0.conflicts[copy] = nil
                if $0.activity[original]?.label == .conflict { $0.activity[original] = nil }
                if choice == .keepBoth, $0.activity[copy]?.label == .conflict { $0.activity[copy] = nil }
            }
        } catch {
            alert = "Couldn't apply that: \(error.localizedDescription)"
        }
        touched()
        if choice != .keepBoth { Task { await sync() } }
    }
}
