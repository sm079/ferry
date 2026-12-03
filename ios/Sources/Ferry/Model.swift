import CoreTransferable
import Foundation
import UniformTypeIdentifiers

/// What the last sync did to a file, as shown in its badge.
enum SyncLabel: String, Codable {
    case toPC = "to_pc"
    case toPhone = "to_phone"
    case updated
    case conflict
    case moved
    case deleted

    var title: String {
        switch self {
        case .toPC: "To PC"
        case .toPhone: "To iPhone"
        case .updated: "Updated"
        case .conflict: "Kept both"
        case .moved: "Moved"
        case .deleted: "Deleted"
        }
    }
}

enum Direction: String, Codable {
    case down, up
}

/// A file the last plan said still has to move.
struct PendingTransfer: Equatable {
    let path: String
    let direction: Direction
    let size: Int64
    let mtime: Int64
    let label: SyncLabel
}

/// How a file's sync looks right now, for its row.
enum TransferState: Equatable {
    case none
    case synced
    /// waiting for the next sync; `remote` when the file is only on the PC so far
    case waiting(Direction, remote: Bool)
    /// waiting its turn in the running sync
    case queued(Direction)
    case moving(Direction, done: Int64, total: Int64)
    case paused(Direction, done: Int64, total: Int64)
}

struct Activity: Codable, Equatable {
    var label: SyncLabel
    var date: Date
}

/// A change made in the app that the PC should repeat at the next sync.
struct PendingOp: Codable, Equatable {
    enum Kind: String, Codable { case rename, delete }
    var kind: Kind
    var path: String
    var to: String?
}

/// Everything the app remembers between launches.
struct SavedState: Codable {
    var deviceID = UUID().uuidString
    var token: String?
    var pcName: String?
    var customPCName: String?
    var manualAddress: String?
    var lastSync: Date?
    var activity: [String: Activity] = [:]
    /// iPhone copy path -> original path, for files kept both ways until resolved
    var conflicts: [String: String] = [:]
    var pendingOps: [PendingOp] = []
    /// files paused one by one, and "Pause all"
    var paused: Set<String> = []
    var pausedAll = false

    init() {}

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        deviceID = try c.decodeIfPresent(String.self, forKey: .deviceID) ?? UUID().uuidString
        token = try c.decodeIfPresent(String.self, forKey: .token)
        pcName = try c.decodeIfPresent(String.self, forKey: .pcName)
        customPCName = try c.decodeIfPresent(String.self, forKey: .customPCName)
        manualAddress = try c.decodeIfPresent(String.self, forKey: .manualAddress)
        lastSync = try c.decodeIfPresent(Date.self, forKey: .lastSync)
        activity = try c.decodeIfPresent([String: Activity].self, forKey: .activity) ?? [:]
        conflicts = try c.decodeIfPresent([String: String].self, forKey: .conflicts) ?? [:]
        pendingOps = try c.decodeIfPresent([PendingOp].self, forKey: .pendingOps) ?? []
        paused = try c.decodeIfPresent(Set<String>.self, forKey: .paused) ?? []
        pausedAll = try c.decodeIfPresent(Bool.self, forKey: .pausedAll) ?? false
    }
}

enum FileKind: String, CaseIterable {
    case folder, photo, video, document, app, archive, other

    init(url: URL, isDirectory: Bool) {
        if isDirectory { self = .folder; return }
        let ext = url.pathExtension.lowercased()
        if ["ipa", "apk", "exe", "msi", "dmg", "appx", "msix"].contains(ext) { self = .app; return }
        guard let type = UTType(filenameExtension: ext) else { self = .other; return }
        if type.conforms(to: .image) { self = .photo }
        else if type.conforms(to: .audiovisualContent) { self = .video }
        else if type.conforms(to: .archive) { self = .archive }
        else if type.conforms(to: .text) || type.conforms(to: .pdf) || type.conforms(to: .presentation)
                    || type.conforms(to: .spreadsheet) || type.conforms(to: .compositeContent)
                    || type.conforms(to: .rtf) || ["doc", "docx", "pages", "numbers", "key", "epub"].contains(ext) {
            self = .document
        } else { self = .other }
    }

    var symbol: String {
        switch self {
        case .folder: "folder.fill"
        case .photo: "photo"
        case .video: "play.fill"
        case .document: "doc.text"
        case .app: "app.badge"
        case .archive: "archivebox"
        case .other: "doc"
        }
    }

    var sortOrder: Int { FileKind.allCases.firstIndex(of: self) ?? 0 }
}

/// The filter buttons under the search bar.
enum KindFilter: String, CaseIterable, Identifiable {
    case all, notSynced, media, documents, apps, other
    var id: String { rawValue }

    var title: String {
        switch self {
        case .all: "All"
        case .notSynced: "Not synced"
        case .media: "Photos & Videos"
        case .documents: "Documents"
        case .apps: "Apps"
        case .other: "Other"
        }
    }

    func matches(_ kind: FileKind) -> Bool {
        switch self {
        case .all, .notSynced: true
        case .media: kind == .photo || kind == .video
        case .documents: kind == .document
        case .apps: kind == .app
        case .other: kind == .archive || kind == .other
        }
    }
}

enum SortKey: String, CaseIterable, Identifiable {
    case name, date, size, kind
    var id: String { rawValue }

    var title: String {
        switch self {
        case .name: "Name"
        case .date: "Date modified"
        case .size: "Size"
        case .kind: "Kind"
        }
    }

    /// The order a key starts in when first picked.
    var defaultAscending: Bool { self == .name || self == .kind }

    func describe(ascending: Bool) -> String {
        switch self {
        case .name: ascending ? "A to Z" : "Z to A"
        case .date: ascending ? "Oldest first" : "Newest first"
        case .size: ascending ? "Smallest first" : "Largest first"
        case .kind: "By kind"
        }
    }
}

struct FileItem: Identifiable, Hashable {
    /// Path relative to the synced folder, with "/" separators.
    let rel: String
    let url: URL
    let isDirectory: Bool
    let size: Int64
    let modified: Date
    let kind: FileKind
    /// only on the PC so far (shown dimmed until downloaded)
    var isRemote = false

    var id: String { rel }
    var name: String { url.lastPathComponent }
    var folder: String { rel.contains("/") ? String(rel[..<rel.lastIndex(of: "/")!]) : "" }
}

/// Where a moved item went, kept so the move can be undone.
struct MoveRecord: Hashable {
    let from: String
    let to: String
}

/// Files and folders dragged within Ferry, by path.
struct DraggedItems: Codable, Transferable {
    let paths: [String]

    static var transferRepresentation: some TransferRepresentation {
        CodableRepresentation(contentType: .ferryItems)
    }
}

extension UTType {
    static let ferryItems = UTType(exportedAs: "dev.pctransfer.app.items")
}

func sortItems(_ items: [FileItem], by key: SortKey, ascending: Bool, foldersFirst: Bool) -> [FileItem] {
    items.sorted { a, b in
        if foldersFirst && a.isDirectory != b.isDirectory { return a.isDirectory }
        let ordered: Bool
        switch key {
        case .name:
            let r = a.name.localizedStandardCompare(b.name)
            if r == .orderedSame { return false }
            ordered = r == .orderedAscending
        case .date:
            if a.modified == b.modified { return a.name.localizedStandardCompare(b.name) == .orderedAscending }
            ordered = a.modified < b.modified
        case .size:
            if a.size == b.size { return a.name.localizedStandardCompare(b.name) == .orderedAscending }
            ordered = a.size < b.size
        case .kind:
            if a.kind == b.kind { return a.name.localizedStandardCompare(b.name) == .orderedAscending }
            ordered = a.kind.sortOrder < b.kind.sortOrder
        }
        return ascending ? ordered : !ordered
    }
}

// MARK: - formatting

enum Format {
    static func size(_ bytes: Int64) -> String {
        ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file)
    }

    /// "Today 9:40", "Yesterday", "28 Nov"
    static func shortDate(_ date: Date) -> String {
        let cal = Calendar.current
        if cal.isDateInToday(date) { return "Today " + date.formatted(date: .omitted, time: .shortened) }
        if cal.isDateInYesterday(date) { return "Yesterday" }
        if cal.isDate(date, equalTo: .now, toGranularity: .year) {
            return date.formatted(.dateTime.day().month(.abbreviated))
        }
        return date.formatted(.dateTime.day().month(.abbreviated).year())
    }

    static func ago(_ date: Date) -> String {
        if Date.now.timeIntervalSince(date) < 60 { return "just now" }
        let f = RelativeDateTimeFormatter()
        f.unitsStyle = .short
        return f.localizedString(for: date, relativeTo: .now)
    }
}
