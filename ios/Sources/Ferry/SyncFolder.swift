import Foundation

/// Whether Ferry can use its folder right now.
enum FolderAccess: Equatable {
    /// no folder picked yet: the setup screen shows
    case notChosen
    case ready
    /// picked before, but it's gone or can't be opened (moved, deleted, or Pages removed)
    case unavailable
}

/// The folder Ferry syncs, picked by the user and remembered as a bookmark.
///
/// It's normally On My iPhone › Pages › Ferry: a folder inside another app survives Ferry being
/// deleted, and the PC can reach a folder inside Pages over the USB cable.
enum SyncFolder {
    static let pagesAppStore = URL(string: "https://apps.apple.com/app/id361309726")!
    /// the hidden folder for Ferry's own files, shared with the PC's cable sync
    static let metaName = ".ferry"

    private static var bookmarkFile: URL {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("folder.bookmark")
    }

    static var isChosen: Bool { FileManager.default.fileExists(atPath: bookmarkFile.path) }

    /// Remembers a folder from the folder picker. The caller is already accessing it.
    static func remember(_ url: URL) throws {
        try url.bookmarkData().write(to: bookmarkFile, options: .atomic)
    }

    /// The remembered folder, resolved; nil if none was picked or it can't be found.
    static func resolve() -> URL? {
        guard let data = try? Data(contentsOf: bookmarkFile) else { return nil }
        var stale = false
        guard let url = try? URL(resolvingBookmarkData: data, bookmarkDataIsStale: &stale) else { return nil }
        if stale, url.startAccessingSecurityScopedResource() {
            try? remember(url)
            url.stopAccessingSecurityScopedResource()
        }
        return url
    }

    /// True when the folder looks like On My iPhone › Pages › Ferry: a "Ferry" folder at the top of
    /// another app's own folder. (Which app can't be told from the path, only that it's an app's.)
    static func looksLikePages(_ url: URL) -> Bool {
        let path = url.standardizedFileURL.path
        let ownDocs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0].standardizedFileURL.path
        return url.lastPathComponent == "Ferry"
            && url.deletingLastPathComponent().lastPathComponent == "Documents"
            && path.contains("/Containers/Data/Application/")
            && !path.hasPrefix(ownDocs)
    }

    /// How the folder is named in Settings.
    static func displayName(_ url: URL) -> String {
        looksLikePages(url) ? "Pages › Ferry" : url.lastPathComponent
    }

    /// The folder's id, shared with the PC so Wi-Fi and cable syncs keep one record. Made the first time.
    static func id(of root: URL) -> String? {
        let file = root.appendingPathComponent(metaName).appendingPathComponent("id")
        if let text = try? String(contentsOf: file, encoding: .utf8) {
            let id = text.trimmingCharacters(in: .whitespacesAndNewlines)
            if !id.isEmpty { return id }
        }
        let id = UUID().uuidString
        do {
            try FileManager.default.createDirectory(at: file.deletingLastPathComponent(), withIntermediateDirectories: true)
            try Data(id.utf8).write(to: file, options: .atomic)
            return id
        } catch {
            return nil
        }
    }
}
