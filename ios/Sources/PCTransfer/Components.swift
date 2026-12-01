import QuickLookThumbnailing
import SwiftUI

extension FileKind {
    var color: Color {
        switch self {
        case .folder: .blue
        case .photo: .pink
        case .video: .orange
        case .document: .indigo
        case .app: .cyan
        case .archive: .gray
        case .other: .gray
        }
    }
}

struct FileIcon: View {
    let kind: FileKind
    var size: CGFloat = 34

    var body: some View {
        RoundedRectangle(cornerRadius: size * 0.27, style: .continuous)
            .fill(kind.color.gradient)
            .frame(width: size, height: size)
            .overlay {
                Image(systemName: kind.symbol)
                    .font(.system(size: size * 0.48, weight: .semibold))
                    .foregroundStyle(.white)
            }
    }
}

struct SyncBadge: View {
    let label: SyncLabel

    private var color: Color {
        switch label {
        case .toPC: .green
        case .toPhone: .blue
        case .updated: .orange
        case .conflict: .red
        }
    }

    var body: some View {
        Text(label.title)
            .font(.caption.weight(.semibold))
            .foregroundStyle(color)
            .padding(.horizontal, 8)
            .padding(.vertical, 3)
            .background(color.opacity(0.15), in: Capsule())
            .fixedSize()
    }
}

struct FileRow: View {
    let item: FileItem
    let activity: Activity?
    let isConflict: Bool

    private var meta: String {
        if item.isDirectory { return "Folder" }
        if isConflict { return Format.shortDate(item.modified) + " · changed on both" }
        return Format.shortDate(item.modified) + " · " + Format.size(item.size)
    }

    var body: some View {
        HStack(spacing: 12) {
            FileIcon(kind: item.kind)
            VStack(alignment: .leading, spacing: 2) {
                Text(item.name)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(meta)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer(minLength: 8)
            if isConflict {
                SyncBadge(label: .conflict)
            } else if let activity {
                SyncBadge(label: activity.label)
            }
        }
        .contentShape(Rectangle())
    }
}

struct Thumbnail: View {
    let item: FileItem
    var side: CGFloat = 104
    @Environment(\.displayScale) private var scale
    @State private var image: UIImage?

    var body: some View {
        ZStack {
            Rectangle().fill(.fill.tertiary)
            if let image {
                Image(uiImage: image).resizable().scaledToFill()
            } else {
                FileIcon(kind: item.kind, size: side * 0.42)
            }
        }
        .frame(width: side, height: side)
        .clipShape(RoundedRectangle(cornerRadius: 18, style: .continuous))
        .task(id: item.modified) {
            guard !item.isDirectory else { return }
            let request = QLThumbnailGenerator.Request(
                fileAt: item.url, size: CGSize(width: side, height: side),
                scale: scale, representationTypes: .thumbnail)
            image = try? await QLThumbnailGenerator.shared.generateBestRepresentation(for: request).uiImage
        }
    }
}

/// "Laptop found · synced 2 min ago" and friends.
struct StatusPill: View {
    @Environment(AppModel.self) private var model
    var action: () -> Void

    private var dotColor: Color {
        switch model.status {
        case .found, .syncing: .green
        case .looking, .idle: .gray
        case .notPaired: .orange
        case .failed: .red
        }
    }

    private func text(now: Date) -> String {
        let name = model.pcDisplayName
        switch model.status {
        case .idle:
            if let last = model.saved.lastSync { return "Synced \(Format.ago(last))" }
            return model.isPaired ? "Not connected" : "Looking for your PC…"
        case .looking:
            return "Looking for your PC…"
        case .found:
            if let last = model.saved.lastSync { return "\(name) found · synced \(Format.ago(last))" }
            return "\(name) found"
        case .notPaired(let pc):
            return "Tap to pair with \(pc)"
        case .syncing(let done, let total):
            return total > 0 ? "Syncing \(min(done + 1, total)) of \(total)…" : "Syncing…"
        case .failed(let message):
            return message
        }
    }

    var body: some View {
        Button(action: action) {
            TimelineView(.periodic(from: .now, by: 30)) { context in
                HStack(spacing: 8) {
                    Circle()
                        .fill(dotColor)
                        .frame(width: 9, height: 9)
                        .background(Circle().fill(dotColor.opacity(0.25)).padding(-3))
                    Text(text(now: context.date))
                        .font(.subheadline)
                        .lineLimit(1)
                        .foregroundStyle(.primary)
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
            }
        }
        .buttonStyle(.plain)
        .glassEffect(.regular.interactive(), in: .capsule)
    }
}
