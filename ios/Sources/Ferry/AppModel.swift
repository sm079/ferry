import BackgroundTasks
import CryptoKit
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
    /// not reachable over Wi-Fi, but the named PC is syncing this folder over the USB cable
    case cable(String)
    case failed(String)
}

enum ConflictChoice { case keepPC, keepPhone, keepBoth }

@MainActor
@Observable
final class AppModel {
    static let refreshTaskID = "dev.pctransfer.app.refresh"
    static let keepReplaced: TimeInterval = 30 * 24 * 3600
    static let keepPartial: TimeInterval = 7 * 24 * 3600
    static let maxParallel = 2
    static let uploadChunk = 8 << 20
    /// how long a badge like "To PC" stays before the file just shows as synced
    static let badgeLifetime: TimeInterval = 24 * 3600

    /// The synced folder (normally On My iPhone › Pages › Ferry); the app's own Documents until one is picked.
    private(set) var docs: URL
    private(set) var folderAccess: FolderAccess = .notChosen
    private let support: URL
    private let stateURL: URL
    /// Files kept for 30 days and unfinished downloads live in the synced folder's hidden .ferry,
    /// next to the ones the PC's cable sync keeps there.
    private var replacedURL: URL { docs.appendingPathComponent(".ferry/replaced", isDirectory: true) }
    private var partialURL: URL { docs.appendingPathComponent(".ferry/partial", isDirectory: true) }
    /// where they were before the folder moved out of the app
    private var oldReplacedURL: URL { support.appendingPathComponent("Replaced", isDirectory: true) }

    private(set) var saved: SavedState
    private(set) var status: LinkStatus = .idle
    private(set) var isSyncing = false
    /// Bumped whenever files change, so lists reload.
    private(set) var revision = 0
    /// Set when a PC is found that this phone isn't paired with; the pairing sheet watches it.
    var pairingRequest: String?
    var alert: String?

    /// What still has to move, from the last plan, by path.
    private(set) var pending: [String: PendingTransfer] = [:]
    /// True once a plan has come back, so files not pending can be shown as synced.
    private(set) var pendingKnown = false
    /// Files moving right now.
    private(set) var activePaths: Set<String> = []
    /// Bytes done per file in the current (or last paused) sync, for the bars and the total.
    private(set) var progress: [String: Int64] = [:]
    /// The transfers the current sync started with, for the totals.
    private(set) var batch: [String: PendingTransfer] = [:]
    private(set) var batchDone: Set<String> = []
    private(set) var bytesPerSecond: Double?

    @ObservationIgnored private var base: URL?
    @ObservationIgnored private var tasks: [String: Task<Void, Never>] = [:]
    @ObservationIgnored private var wakeUp: AsyncStream<Void>.Continuation?
    @ObservationIgnored private var priority: [String] = []
    @ObservationIgnored private var failedThisRun: Set<String> = []
    @ObservationIgnored private var runReceived: [(String, Int64, Int64)] = []
    @ObservationIgnored private var runSummary: [String: Int] = [:]
    @ObservationIgnored private var runError: Error?
    @ObservationIgnored private var speedSamples: [(Date, Int64)] = []
    /// the folder Ferry is holding access to (a security-scoped bookmark)
    @ObservationIgnored private var accessing: URL?
    @ObservationIgnored private var cableWatch: Task<Void, Never>?
    /// The PC connected by cable, while its note is fresh.
    private(set) var cablePCName: String?
    @ObservationIgnored private var folderFingerprint: [Int64] = []
    @ObservationIgnored private var pcWatch: Task<Void, Never>?
    /// The folder as the last sync left it, to notice changes made outside the app.
    @ObservationIgnored private var syncedFingerprint: [Int64]?

    init() {
        let fm = FileManager.default
        docs = fm.urls(for: .documentDirectory, in: .userDomainMask)[0]
        support = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        stateURL = support.appendingPathComponent("state.json")
        try? fm.createDirectory(at: support, withIntermediateDirectories: true)
        saved = (try? JSONDecoder().decode(SavedState.self, from: Data(contentsOf: stateURL))) ?? SavedState()
        // a reinstall finds its pairing in the Keychain, so it needn't pair again
        if let kept = PairingKeychain.load() {
            saved.deviceID = kept.deviceID
            if saved.token == nil, let token = kept.token {
                saved.token = token
                saved.pcName = saved.pcName ?? kept.pcName
            }
        }
        save()
        storePairing()
        // unfinished downloads from before the folder moved out of the app can't be resumed
        try? fm.removeItem(at: support.appendingPathComponent("Partial", isDirectory: true))
        purgeReplaced(in: oldReplacedURL)
        openFolder()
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

    private func storePairing() {
        PairingKeychain.save(.init(deviceID: saved.deviceID, token: saved.token, pcName: saved.pcName))
    }

    // MARK: - folder

    /// How the synced folder is named in Settings.
    var folderName: String { SyncFolder.displayName(docs) }

    /// Opens the remembered folder, if one was picked, and keeps access to it while Ferry runs.
    func openFolder() {
        guard SyncFolder.isChosen else { folderAccess = .notChosen; return }
        guard let url = SyncFolder.resolve() else { folderAccess = .unavailable; return }
        if accessing?.standardizedFileURL != url.standardizedFileURL {
            accessing?.stopAccessingSecurityScopedResource()
            accessing = url.startAccessingSecurityScopedResource() ? url : nil
        }
        docs = url
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory), isDirectory.boolValue else {
            folderAccess = .unavailable
            return
        }
        if folderAccess != .ready {
            try? FileManager.default.createDirectory(at: partialURL, withIntermediateDirectories: true)
            purgeReplaced(in: replacedURL)
            folderAccess = .ready
            touched()
        }
    }

    /// A folder from the folder picker: used at once if it looks like Pages › Ferry, otherwise
    /// handed back so the user can be asked first.
    func pickedFolder(_ url: URL) -> URL? {
        guard SyncFolder.looksLikePages(url) else { return url }
        chooseFolder(url)
        return nil
    }

    /// Starts syncing a picked folder. Nothing is moved: the next sync compares it with the PC.
    func chooseFolder(_ url: URL) {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        do {
            try SyncFolder.remember(url)
        } catch {
            alert = "Couldn't use that folder: \(error.localizedDescription)"
            return
        }
        let previous = folderAccess == .notChosen ? nil : Self.standard(docs)
        folderAccess = .unavailable  // so openFolder sets it up afresh
        openFolder()
        if previous != Self.standard(docs) { forgetFolderRecords() }
        touched()
        Task { await sync() }
    }

    /// Badges, pauses, conflicts and queued moves belong to the old folder.
    private func forgetFolderRecords() {
        for task in tasks.values { task.cancel() }
        pending = [:]
        pendingKnown = false
        batch = [:]
        batchDone = []
        progress = [:]
        priority = []
        update {
            $0.activity = [:]
            $0.conflicts = [:]
            $0.pendingOps = []
            $0.paused = []
            $0.pausedAll = false
        }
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
        storePairing()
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

    /// Files only on the PC so far, shown dimmed in `folder` (and folders that only exist on the PC).
    func remoteEntries(in folder: String) -> [FileItem] {
        let fm = FileManager.default
        let prefix = folder.isEmpty ? "" : folder + "/"
        var out: [FileItem] = []
        var folders: Set<String> = []
        for item in pending.values where item.direction == .down && item.path.hasPrefix(prefix) {
            guard !fm.fileExists(atPath: url(for: item.path).path) else { continue }
            let rest = item.path.dropFirst(prefix.count)
            if let slash = rest.firstIndex(of: "/") {
                let sub = prefix + rest[..<slash]
                if !fm.fileExists(atPath: url(for: sub).path) { folders.insert(sub) }
            } else {
                out.append(remoteItem(item))
            }
        }
        for sub in folders {
            out.append(FileItem(rel: sub, url: url(for: sub), isDirectory: true, size: 0, modified: .distantPast,
                                kind: .folder, isRemote: true))
        }
        return out
    }

    /// Every PC-only file under `folder`, for search.
    func remoteFiles(under folder: String) -> [FileItem] {
        let prefix = folder.isEmpty ? "" : folder + "/"
        return pending.values
            .filter { $0.direction == .down && $0.path.hasPrefix(prefix)
                && !FileManager.default.fileExists(atPath: url(for: $0.path).path) }
            .map(remoteItem)
    }

    private func remoteItem(_ item: PendingTransfer) -> FileItem {
        let u = url(for: item.path)
        return FileItem(rel: item.path, url: u, isDirectory: false, size: item.size,
                        modified: Date(timeIntervalSince1970: Double(item.mtime) / 1e9),
                        kind: FileKind(url: u, isDirectory: false), isRemote: true)
    }

    func activity(for rel: String) -> Activity? { saved.activity[rel] }

    /// A recent badge worth showing ("To PC", "Moved"...), or nil once it's old.
    func recentActivity(for rel: String) -> Activity? {
        guard let a = saved.activity[rel], Date.now.timeIntervalSince(a.date) < Self.badgeLifetime else { return nil }
        return a
    }

    func isPending(_ rel: String) -> Bool { pending[rel] != nil }

    func transferState(for item: FileItem) -> TransferState {
        guard !item.isDirectory else { return .none }
        guard let p = pending[item.rel] else { return pendingKnown ? .synced : .none }
        let done = progress[item.rel] ?? partialSize(p)
        if activePaths.contains(item.rel) { return .moving(p.direction, done: done, total: p.size) }
        if saved.pausedAll || saved.paused.contains(item.rel) { return .paused(p.direction, done: done, total: p.size) }
        if isSyncing && batch[item.rel] != nil { return .queued(p.direction) }
        return .waiting(p.direction, remote: item.isRemote)
    }

    struct Totals {
        var files = 0, filesDone = 0
        var bytes: Int64 = 0, done: Int64 = 0
        var downBytes: Int64 = 0, downDone: Int64 = 0
        var upBytes: Int64 = 0, upDone: Int64 = 0
        var paused = 0
    }

    var totals: Totals {
        var t = Totals()
        for (path, item) in batch {
            // with only some files paused, the card counts the rest and says how many are paused
            if !saved.pausedAll && saved.paused.contains(path) && pending[path] != nil {
                t.paused += 1
                continue
            }
            let finished = batchDone.contains(path)
            let done = finished ? item.size : min(progress[path] ?? 0, item.size)
            t.files += 1
            if finished { t.filesDone += 1 }
            t.bytes += item.size
            t.done += done
            if item.direction == .down {
                t.downBytes += item.size
                t.downDone += done
            } else {
                t.upBytes += item.size
                t.upDone += done
            }
        }
        return t
    }

    /// "3 to download, 1 to upload · 1.4 GB", or nil when nothing is waiting.
    var pendingSummary: String? {
        guard !pending.isEmpty else { return nil }
        let down = pending.values.filter { $0.direction == .down }.count
        let up = pending.values.filter { $0.direction == .up }.count
        var parts: [String] = []
        if down > 0 { parts.append("\(down) to download") }
        if up > 0 { parts.append("\(up) to upload") }
        let bytes = pending.values.reduce(Int64(0)) { $0 + $1.size }
        return parts.joined(separator: ", ") + " · " + Format.size(bytes)
    }

    /// True while files are actually moving (or waiting their turn) in a sync.
    var hasTransfers: Bool { !activePaths.isEmpty || (isSyncing && batchDone.count < batch.count) }

    /// Files that still have to move under a folder, at any depth.
    struct FolderProgress {
        var files = 0, filesDone = 0
        var bytes: Int64 = 0, done: Int64 = 0
        /// Still to move, in total and by direction.
        var left = 0, leftDown = 0, leftUp = 0
        var leftBytes: Int64 = 0
        var paused = 0
        var moving: Direction?

        var allPaused: Bool { left > 0 && paused == left }
        var fraction: Double { bytes > 0 ? Double(done) / Double(bytes) : 0 }
        /// The direction most of what's left is going.
        var direction: Direction { leftUp > leftDown ? .up : .down }
    }

    private func isPaused(_ path: String) -> Bool { saved.pausedAll || saved.paused.contains(path) }

    private func pendingPaths(under folder: String) -> [String] {
        let prefix = folder + "/"
        return pending.keys.filter { $0.hasPrefix(prefix) }
    }

    /// Progress of everything under `folder`, or nil when nothing there has to move.
    func folderProgress(_ folder: String) -> FolderProgress? {
        let prefix = folder + "/"
        var f = FolderProgress()
        var paths = Set(pending.keys.filter { $0.hasPrefix(prefix) })
        guard !paths.isEmpty else { return nil }
        paths.formUnion(batch.keys.filter { $0.hasPrefix(prefix) })
        for path in paths {
            guard let item = pending[path] ?? batch[path] else { continue }
            let finished = pending[path] == nil
            f.files += 1
            f.bytes += item.size
            if finished {
                f.filesDone += 1
                f.done += item.size
                continue
            }
            f.done += min(progress[path] ?? partialSize(item), item.size)
            f.left += 1
            f.leftBytes += item.size
            if item.direction == .down { f.leftDown += 1 } else { f.leftUp += 1 }
            if activePaths.contains(path) { f.moving = item.direction }
            if isPaused(path) { f.paused += 1 }
        }
        return f
    }

    /// Pauses or resumes every file under a folder.
    func setFolderPaused(_ folder: String, _ pause: Bool) {
        let paths = pendingPaths(under: folder)
        guard !paths.isEmpty else { return }
        if pause {
            update { $0.paused.formUnion(paths) }
            for path in paths { tasks[path]?.cancel() }
            mergePauses()
        } else {
            let inside = Set(paths)
            let others = pending.keys.filter { !inside.contains($0) }
            update {
                $0.paused.subtract(inside)
                if $0.pausedAll {
                    // resuming one folder while everything is paused: the rest stay paused
                    $0.paused.formUnion(others)
                    $0.pausedAll = false
                }
            }
            if isSyncing { wake() } else { Task { await sync() } }
        }
        touched()
    }

    /// Moves a folder's downloads to the front of the queue (and resumes them if paused).
    func downloadFolderNow(_ folder: String) {
        let paths = pendingPaths(under: folder)
            .filter { pending[$0]?.direction == .down }
            .sorted { $0.localizedStandardCompare($1) == .orderedAscending }
        guard !paths.isEmpty else { return }
        let set = Set(paths)
        priority.removeAll { set.contains($0) }
        priority.insert(contentsOf: paths, at: 0)
        if paths.contains(where: isPaused) {
            setFolderPaused(folder, false)
        } else if isSyncing { wake() } else { Task { await sync() } }
    }

    func hasDownloads(under folder: String) -> Bool {
        pendingPaths(under: folder).contains { pending[$0]?.direction == .down }
    }

    /// How many files and folders sit directly inside a local folder.
    func itemCount(in folder: String) -> Int {
        let names = (try? FileManager.default.contentsOfDirectory(atPath: url(for: folder).path)) ?? []
        return names.filter { !$0.hasPrefix(".") && !Self.skip($0) }.count
    }

    func isConflictCopy(_ rel: String) -> Bool { saved.conflicts[rel] != nil }

    /// For a file kept both ways: (PC's version, iPhone's copy).
    func conflictPair(for rel: String) -> (original: String, copy: String)? {
        if let original = saved.conflicts[rel] { return (original, rel) }
        if let copy = saved.conflicts.first(where: { $0.value == rel })?.key { return (rel, copy) }
        return nil
    }

    private func touched() { revision += 1 }

    func reload() {
        openFolder()
        touched()
    }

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
            if saved.token != nil {
                update { $0.token = nil }
                storePairing()
            }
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
        storePairing()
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
        guard !isSyncing else { wake(); return }
        openFolder()
        guard folderAccess == .ready else { return }
        isSyncing = true
        let task = UIApplication.shared.beginBackgroundTask(withName: "sync")
        defer {
            isSyncing = false
            UIApplication.shared.endBackgroundTask(task)
        }
        do {
            let client = try await connect()
            try await flushPendingOps(client)
            try await refreshPlan(client)
            try await runTransfers(client)
            syncedFingerprint = fingerprint()
            status = .found
        } catch let error as PCError where error.kind == .notPaired {
            // the status already says so
        } catch where isCancellation(error) {
            status = .idle
        } catch {
            if let pc = cablePC() {
                showCable(pc)
            } else {
                status = .failed(Self.describe(error))
            }
        }
        touched()
    }

    // MARK: - cable

    /// The PC syncing this folder over the USB cable right now, or nil. While the iPhone is plugged
    /// in, the PC leaves a note in the folder's .ferry and refreshes it every 4 seconds; once
    /// unplugged it can't, so a note older than 12 seconds means the cable is gone. While files
    /// are being copied the PC can't refresh it either, so then it counts for 3 minutes.
    func cablePC() -> String? {
        guard folderAccess == .ready,
              let data = try? Data(contentsOf: docs.appendingPathComponent(".ferry/cable.json")),
              let note = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let pc = note["pc"] as? String, let at = note["at"] as? Double else { return nil }
        let age = abs(Date.now.timeIntervalSince1970 - at)
        let copying = note["copying"] as? Bool ?? false
        return age < (copying ? 180 : 12) ? pc : nil
    }

    /// True while the PC is reachable over Wi-Fi, which wins over showing the cable.
    private var wifiConnected: Bool {
        switch status {
        case .found, .syncing: true
        default: isSyncing
        }
    }

    /// Wi-Fi can't reach the PC, but the cable is syncing: say so.
    private func showCable(_ pc: String) {
        status = .cable(pc)
        cableConnected(pc)
    }

    /// The cable is syncing this folder: what the last Wi-Fi plan said is waiting is out of date,
    /// because the cable moves it now.
    private func cableConnected(_ pc: String) {
        guard cablePCName != pc else { return }
        cablePCName = pc
        pending = [:]
        pendingKnown = false
        batch = [:]
        touched()
    }

    /// While the app is open, notices the cable: the PC changes files in the folder without the
    /// app being involved, so the list refreshes whenever the folder's contents change, and the
    /// status says the phone is connected by cable while no Wi-Fi sync is running.
    func watchCable() {
        guard cableWatch == nil else { return }
        cableWatch = Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                if let pc = self.cablePC() {
                    self.cableConnected(pc)
                    if !self.wifiConnected { self.status = .cable(pc) }
                    let now = self.fingerprint()
                    if now != self.folderFingerprint {
                        self.folderFingerprint = now
                        self.touched()
                    }
                } else if self.cablePCName != nil {
                    // unplugged: see whether the PC is there over Wi-Fi instead
                    self.cablePCName = nil
                    self.touched()
                    if case .cable = self.status {
                        self.status = .idle
                        Task { await self.sync() }
                    }
                } else if let synced = self.syncedFingerprint, !self.isSyncing, self.fingerprint() != synced {
                    // changed outside the app (say, in the Files app): sync it now
                    self.syncedFingerprint = nil
                    await self.sync()
                }
                try? await Task.sleep(for: .seconds(2))
            }
        }
    }

    func stopWatchingCable() {
        cableWatch?.cancel()
        cableWatch = nil
        pcWatch?.cancel()
        pcWatch = nil
    }

    /// While the app is open, keeps a request waiting at the PC that it answers as soon as its
    /// folder changes, and syncs then: what lands on the PC shows up here within a second or two.
    func watchPC() {
        guard pcWatch == nil else { return }
        pcWatch = Task { [weak self] in
            var seen: UInt64?
            while !Task.isCancelled {
                guard let self else { return }
                guard let base = self.base, let token = self.saved.token else {
                    try? await Task.sleep(for: .seconds(3)) // not connected yet
                    continue
                }
                let client = PCClient(base: base, token: token)
                do {
                    let version = try await client.changes(since: seen)
                    if let old = seen, version != old {
                        // let a file finish copying on the PC before fetching it
                        try? await Task.sleep(for: .seconds(1))
                        await self.sync()
                    }
                    seen = version
                } catch {
                    if Task.isCancelled { return }
                    seen = nil
                    try? await Task.sleep(for: .seconds(5)) // PC gone, or an older Ferry on it
                }
            }
        }
    }

    /// Cheap summary of the folder's contents: number of files, total size, newest change.
    private func fingerprint() -> [Int64] {
        let files = allFiles(under: "")
        let newest = files.map { Int64($0.modified.timeIntervalSince1970 * 1000) }.max() ?? 0
        return [Int64(files.count), files.reduce(0) { $0 + $1.size }, newest]
    }

    private static func describe(_ error: Error) -> String {
        if let pc = error as? PCError { return pc.message }
        if isConnectionLoss(error) { return "Lost the connection to the PC." }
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

    private func localMeta(_ rel: String) -> (Int64, Int64)? {
        guard let item = item(at: url(for: rel)), !item.isDirectory else { return nil }
        return (item.size, Self.ns(item.modified))
    }

    /// Asks the PC what to do, carries out the quick parts (renames, moves, deletes) and
    /// records the transfers as pending.
    private func refreshPlan(_ client: PCClient) async throws {
        let local = scanForSync()
        let plan = try await client.plan(files: local, folderID: SyncFolder.id(of: docs))
        let fm = FileManager.default
        var next: [String: PendingTransfer] = [:]
        runSummary = [:]

        for action in plan.actions {
            do {
                switch action.op {
                case "rename":
                    guard let to = action.to else { continue }
                    let dest = url(for: to)
                    try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
                    try fm.moveItem(at: url(for: action.path), to: dest)
                    if action.label == .conflict {
                        update { $0.conflicts[to] = action.path }
                        runSummary["conflicts", default: 0] += 1
                    } else {
                        if action.prune == true { pruneEmptyParents(of: action.path) }
                        renameRecords(from: action.path, to: to)
                        runSummary["moved", default: 0] += 1
                    }
                case "moved_on_pc":
                    guard let to = action.to else { continue }
                    renameRecords(from: action.path, to: to)
                case "delete":
                    if fm.fileExists(atPath: url(for: action.path).path) {
                        try setAside(action.path)
                        pruneEmptyParents(of: action.path)
                    }
                    forget(action.path)
                    runSummary["deleted", default: 0] += 1
                case "deleted_on_pc":
                    forget(action.path)
                case "upload":
                    let meta: (Int64, Int64)? = local[action.path].map { ($0[0], $0[1]) } ?? localMeta(action.path)
                    guard let (size, mtime) = meta else { continue }
                    next[action.path] = PendingTransfer(path: action.path, direction: .up, size: size, mtime: mtime,
                                                        label: action.label)
                case "download":
                    next[action.path] = PendingTransfer(path: action.path, direction: .down, size: action.size ?? 0,
                                                        mtime: action.mtime ?? Self.ns(.now), label: action.label)
                default:
                    break
                }
            } catch {
                runSummary["failed", default: 0] += 1
            }
        }
        pending = next
        pendingKnown = true
        update { $0.paused = $0.paused.filter { next[$0] != nil } }
        mergePauses()
        priority.removeAll { next[$0] == nil }
        cleanPartials(keeping: next)
        batch = next
        batchDone = []
        progress = next.mapValues { partialSize($0) }
        if !plan.skipped.isEmpty {
            let n = plan.skipped.count
            alert = "\(n) file name\(n == 1 ? "" : "s") can't be stored on a PC (for example names with : or ?). Rename \(n == 1 ? "it" : "them") to sync."
        }
        touched()
    }

    /// Runs the pending transfers, a couple at a time, skipping paused ones.
    private func runTransfers(_ client: PCClient) async throws {
        runReceived = []
        runError = nil
        failedThisRun = []
        speedSamples = []
        bytesPerSecond = nil
        let (events, continuation) = AsyncStream<Void>.makeStream()
        wakeUp = continuation
        defer {
            wakeUp = nil
            continuation.finish()
        }
        var iterator = events.makeAsyncIterator()

        while true {
            if !saved.pausedAll && runError == nil {
                for item in nextEligible(limit: Self.maxParallel - tasks.count) { start(item, client) }
            }
            if tasks.isEmpty { break }
            _ = await iterator.next()
        }
        bytesPerSecond = nil

        let failed = failedThisRun.count
        if failed > 0 { runSummary["failed", default: 0] += failed }
        if !runReceived.isEmpty || !runSummary.isEmpty {
            try? await client.done(received: runReceived, summary: runSummary)
        }
        update { $0.lastSync = .now }
        if let runError { throw runError }
        if failed > 0 { alert = "\(failed) file\(failed == 1 ? "" : "s") couldn't be synced." }
    }

    private func nextEligible(limit: Int) -> [PendingTransfer] {
        guard limit > 0 else { return [] }
        let candidates = pending.values.filter {
            tasks[$0.path] == nil && !saved.paused.contains($0.path) && !failedThisRun.contains($0.path)
        }
        let ordered = candidates.sorted { a, b in
            let ia = priority.firstIndex(of: a.path) ?? Int.max
            let ib = priority.firstIndex(of: b.path) ?? Int.max
            if ia != ib { return ia < ib }
            return a.path.localizedStandardCompare(b.path) == .orderedAscending
        }
        return Array(ordered.prefix(limit))
    }

    private func wake() { wakeUp?.yield() }

    private func start(_ item: PendingTransfer, _ client: PCClient) {
        activePaths.insert(item.path)
        if batch[item.path] == nil { batch[item.path] = item }
        tasks[item.path] = Task { [weak self] in
            guard let self else { return }
            do {
                switch item.direction {
                case .down: try await self.download(item, client)
                case .up: try await self.upload(item, client)
                }
                self.finished(item)
            } catch where isCancellation(error) {
                // paused, or the sync is stopping; the partial file stays for later
            } catch let error as PCError where error.kind == .notPaired {
                self.stopAll(error)
            } catch where isConnectionLoss(error) {
                self.stopAll(error)
            } catch {
                self.failedThisRun.insert(item.path)
            }
            self.tasks[item.path] = nil
            self.activePaths.remove(item.path)
            self.wake()
        }
    }

    private func stopAll(_ error: Error) {
        if runError == nil { runError = error }
        for task in tasks.values { task.cancel() }
    }

    private func finished(_ item: PendingTransfer) {
        pending[item.path] = nil
        batchDone.insert(item.path)
        progress[item.path] = item.size
        priority.removeAll { $0 == item.path }
        switch item.label {
        case .toPC: runSummary["to_pc", default: 0] += 1
        case .toPhone: runSummary["to_phone", default: 0] += 1
        case .updated: runSummary["updated", default: 0] += 1
        default: break
        }
        update { $0.activity[item.path] = Activity(label: item.label, date: .now) }
        mergePauses()
        touched()
    }

    private func report(_ path: String, _ done: Int64) {
        progress[path] = done
        let now = Date()
        if let last = speedSamples.last, now.timeIntervalSince(last.0) < 0.5 { return }
        speedSamples.append((now, totals.done))
        speedSamples.removeAll { now.timeIntervalSince($0.0) > 8 }
        if let first = speedSamples.first, let last = speedSamples.last, last.0.timeIntervalSince(first.0) > 1 {
            bytesPerSecond = Double(last.1 - first.1) / last.0.timeIntervalSince(first.0)
        }
    }

    private func partialFile(_ item: PendingTransfer) -> URL {
        let digest = SHA256.hash(data: Data("\(item.path)|\(item.size)|\(item.mtime)".utf8))
        let key = digest.map { String(format: "%02x", $0) }.joined().prefix(24)
        return partialURL.appendingPathComponent(String(key))
    }

    private static func fileSize(_ url: URL) -> Int64 {
        Int64((try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0)
    }

    /// Bytes of a paused download already on the phone (uploads are tracked by the PC).
    private func partialSize(_ item: PendingTransfer) -> Int64 {
        item.direction == .down ? Self.fileSize(partialFile(item)) : 0
    }

    private func cleanPartials(keeping next: [String: PendingTransfer]) {
        let keep = Set(next.values.filter { $0.direction == .down }.map { partialFile($0).lastPathComponent })
        let fm = FileManager.default
        let cutoff = Date(timeIntervalSinceNow: -Self.keepPartial)
        let files = (try? fm.contentsOfDirectory(at: partialURL, includingPropertiesForKeys: [.contentModificationDateKey])) ?? []
        for file in files {
            let modified = (try? file.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
            if !keep.contains(file.lastPathComponent) || modified < cutoff { try? fm.removeItem(at: file) }
        }
    }

    private func download(_ item: PendingTransfer, _ client: PCClient) async throws {
        let fm = FileManager.default
        let partial = partialFile(item)
        let have = partialSize(item)
        let path = item.path
        let downloader = FileDownloader(request: client.downloadRequest(path: path, offset: have), partial: partial,
                                        offset: have) { [weak self] done in
            Task { @MainActor in self?.report(path, done) }
        }
        let headerMtime = try await downloader.run()
        if !fm.fileExists(atPath: partial.path) { fm.createFile(atPath: partial.path, contents: nil) }
        guard Self.fileSize(partial) == item.size else {
            try? fm.removeItem(at: partial)
            throw PCError(kind: .server, message: "The file changed on the PC while it was downloading.")
        }
        let mtime = headerMtime ?? item.mtime
        let dest = url(for: path)
        try fm.createDirectory(at: dest.deletingLastPathComponent(), withIntermediateDirectories: true)
        if fm.fileExists(atPath: dest.path) { try setAside(path) }
        try fm.moveItem(at: partial, to: dest)
        try fm.setAttributes([.modificationDate: Date(timeIntervalSince1970: Double(mtime) / 1e9)], ofItemAtPath: dest.path)
        runReceived.append((path, item.size, mtime))
    }

    private func upload(_ item: PendingTransfer, _ client: PCClient) async throws {
        let file = url(for: item.path)
        // the file may have changed since the plan; send what's there now
        let (size, mtime) = localMeta(item.path) ?? (item.size, item.mtime)
        let path = item.path
        var offset = try await client.uploadOffset(path: path, size: size, mtimeNs: mtime)
        report(path, offset)
        let handle = try FileHandle(forReadingFrom: file)
        defer { try? handle.close() }
        repeat {
            try Task.checkCancellation()
            try handle.seek(toOffset: UInt64(offset))
            let chunk = try handle.read(upToCount: Self.uploadChunk) ?? Data()
            if chunk.isEmpty && size > 0 { throw PCError(kind: .server, message: "The file changed while uploading.") }
            let start = offset
            offset = try await client.uploadChunk(path: path, data: chunk, offset: start, total: size, mtimeNs: mtime) { [weak self] sent in
                Task { @MainActor in self?.report(path, start + sent) }
            }
            report(path, offset)
        } while offset < size
    }

    // MARK: - pausing

    func togglePause(_ rel: String) {
        if saved.paused.contains(rel) || saved.pausedAll {
            let others = pending.keys.filter { $0 != rel }
            update {
                $0.paused.remove(rel)
                if $0.pausedAll {
                    // resuming one file while everything is paused: the rest stay paused
                    $0.paused.formUnion(others)
                    $0.pausedAll = false
                }
            }
            if isSyncing { wake() } else { Task { await sync() } }
        } else {
            update { $0.paused.insert(rel) }
            tasks[rel]?.cancel()
            mergePauses()
        }
        touched()
    }

    /// Once every file left is paused one by one, treat it exactly like "Pause all", so the
    /// screen shows the same paused card and "Resume all" however it got there.
    private func mergePauses() {
        guard !saved.pausedAll, !pending.isEmpty,
              pending.keys.allSatisfy({ saved.paused.contains($0) }) else { return }
        update {
            $0.pausedAll = true
            $0.paused.removeAll()
        }
    }

    func pauseAll() {
        update { $0.pausedAll = true }
        for task in tasks.values { task.cancel() }
        touched()
    }

    func resumeAll() {
        update {
            $0.pausedAll = false
            $0.paused.removeAll()
        }
        touched()
        if isSyncing { wake() } else { Task { await sync() } }
    }

    /// Moves this file before the others.
    func transferNow(_ rel: String) {
        priority.removeAll { $0 == rel }
        priority.insert(rel, at: 0)
        if saved.paused.contains(rel) || saved.pausedAll { togglePause(rel); return }
        if isSyncing { wake() } else { Task { await sync() } }
    }

    /// Stops any transfer of these paths before they're changed locally.
    private func cancelTransfers(_ rels: [String]) {
        for rel in rels {
            tasks[rel]?.cancel()
            pending[rel] = nil
            batch[rel] = nil
        }
    }

    // MARK: - records

    /// Moves badges and conflict links from an old path to a new one, and marks it moved.
    private func renameRecords(from old: String, to new: String) {
        update { state in
            state.activity[old] = nil
            state.activity[new] = Activity(label: .moved, date: .now)
            if let original = state.conflicts.removeValue(forKey: old) { state.conflicts[new] = original }
            for (copy, original) in state.conflicts where original == old { state.conflicts[copy] = new }
        }
    }

    private func forget(_ rel: String) {
        update { state in
            state.activity[rel] = nil
            state.conflicts[rel] = nil
            for (copy, original) in state.conflicts where original == rel { state.conflicts[copy] = nil }
            state.paused.remove(rel)
        }
    }

    private func pruneEmptyParents(of rel: String) {
        let fm = FileManager.default
        let root = Self.standard(docs)
        var parent = url(for: rel).deletingLastPathComponent()
        while Self.standard(parent) != root && Self.standard(parent).hasPrefix(root) {
            guard let contents = try? fm.contentsOfDirectory(atPath: parent.path), contents.isEmpty else { break }
            try? fm.removeItem(at: parent)
            parent = parent.deletingLastPathComponent()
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

    private func purgeReplaced(in replacedURL: URL) {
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
        cancelTransfers(files)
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

    /// Moves items into `folder` and says where each one went, so the move can be undone.
    @discardableResult
    func move(_ items: [FileItem], to folder: String) -> [MoveRecord] {
        var done: [MoveRecord] = []
        for item in items where item.folder != folder && !item.isRemote {
            if item.isDirectory && Self.contains(item.rel, folder) { continue }
            let newRel = join(folder, freeName(item.name, in: folder))
            do {
                try relocate(item, to: newRel)
                done.append(MoveRecord(from: item.rel, to: newRel))
            } catch {
                alert = "Couldn't move \(item.name): \(error.localizedDescription)"
            }
        }
        touched()
        Task { await sync() }
        return done
    }

    /// Puts moved items back where they were, unless something else has taken their place.
    func undoMoves(_ records: [MoveRecord]) {
        let fm = FileManager.default
        for record in records.reversed() {
            guard let item = item(at: url(for: record.to)),
                  !fm.fileExists(atPath: url(for: record.from).path) else { continue }
            do { try relocate(item, to: record.from) } catch {
                alert = "Couldn't put back \(item.name): \(error.localizedDescription)"
            }
        }
        touched()
        Task { await sync() }
    }

    /// Copies items into `folder`. The copies reach the PC as new files.
    func copy(_ items: [FileItem], to folder: String) {
        let fm = FileManager.default
        for item in items where !item.isRemote {
            if item.isDirectory && Self.contains(item.rel, folder) {
                alert = "A folder can't be copied into itself."
                continue
            }
            let dest = join(folder, freeName(item.folder == folder ? Self.copyName(item) : item.name, in: folder))
            do { try fm.copyItem(at: item.url, to: url(for: dest)) } catch {
                alert = "Couldn't copy \(item.name): \(error.localizedDescription)"
            }
        }
        touched()
        Task { await sync() }
    }

    /// "Photo.jpg" -> "Photo copy.jpg", for a copy made beside the original.
    private static func copyName(_ item: FileItem) -> String {
        let ext = (item.name as NSString).pathExtension
        let stem = (item.name as NSString).deletingPathExtension
        return ext.isEmpty || item.isDirectory ? "\(item.name) copy" : "\(stem) copy.\(ext)"
    }

    /// Whether `path` is `folder` or somewhere inside it.
    static func contains(_ folder: String, _ path: String) -> Bool {
        path == folder || path.hasPrefix(folder + "/")
    }

    /// The local items at these paths, skipping any that have gone.
    func items(at rels: [String]) -> [FileItem] {
        rels.compactMap { rel in
            FileManager.default.fileExists(atPath: url(for: rel).path) ? item(at: url(for: rel)) : nil
        }
    }

    func duplicate(_ item: FileItem) {
        copy([item], to: item.folder)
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

    /// Deletes items here (kept 30 days in Replaced); the next sync deletes them on the PC too.
    func delete(_ items: [FileItem]) {
        for item in items where !item.isRemote {
            let files = item.isDirectory ? allFiles(under: item.rel).map(\.rel) : [item.rel]
            cancelTransfers(files)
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
        Task { await sync() }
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
