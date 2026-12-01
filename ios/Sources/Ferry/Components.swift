import QuickLookThumbnailing
import SwiftUI

extension Color {
    /// Ferry's accent: the deep ocean blue from the app icon, lifted a little in dark mode.
    static let ferry = Color(UIColor { traits in
        traits.userInterfaceStyle == .dark
            ? UIColor(red: 0.24, green: 0.55, blue: 1.0, alpha: 1)    // #3D8CFF
            : UIColor(red: 0.0, green: 0.38, blue: 0.94, alpha: 1)    // #0061F0
    })
}

extension FileKind {
    var color: Color {
        switch self {
        case .folder: .ferry
        case .photo: .pink
        case .video: .orange
        case .document: .indigo
        case .app: .cyan
        case .archive: .gray
        case .other: .gray
        }
    }
}

extension Direction {
    var color: Color { self == .down ? .ferry : .green }
    var arrow: String { self == .down ? "↓" : "↑" }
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
        case .toPhone: .ferry
        case .updated: .orange
        case .conflict: .red
        case .moved: .purple
        case .deleted: .gray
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

/// A thin progress bar.
struct ThinBar: View {
    let fraction: Double
    let color: Color

    var body: some View {
        GeometryReader { geo in
            ZStack(alignment: .leading) {
                Capsule().fill(.primary.opacity(0.1))
                Capsule().fill(color).frame(width: max(0, min(1, fraction)) * geo.size.width)
            }
        }
        .frame(height: 4)
    }
}

struct FileRow: View {
    let item: FileItem
    let activity: Activity?
    let isConflict: Bool
    let state: TransferState
    /// For folders: what still has to move inside, and how many items it holds.
    var folder: AppModel.FolderProgress? = nil
    var itemCount: Int? = nil
    var syncKnown = false
    var togglePause: () -> Void = {}

    private func amount(_ done: Int64, _ total: Int64) -> String {
        "\(Format.size(done)) of \(Format.size(total))"
    }

    private func files(_ n: Int) -> String { n == 1 ? "1 file" : "\(n) files" }

    private var meta: Text {
        if item.isDirectory { return folderMeta }
        switch state {
        case .moving(let dir, let done, let total):
            let pct = total > 0 ? Int(Double(done) / Double(total) * 100) : 100
            return Text(verbatim: "\(dir.arrow) \(amount(done, total)) · \(pct)%")
        case .paused(_, let done, let total):
            return Text(verbatim: done > 0 ? "Paused · \(amount(done, total))" : "Paused · \(Format.size(total))")
        case .queued:
            return Text(verbatim: "Next · " + Format.size(item.size))
        case .waiting(_, let remote) where remote:
            return Text(verbatim: "On PC · " + Format.size(item.size))
        default:
            if isConflict { return Text(verbatim: Format.shortDate(item.modified) + " · changed on both") }
            return Text(verbatim: Format.shortDate(item.modified) + " · " + Format.size(item.size))
        }
    }

    private var folderMeta: Text {
        guard let f = folder else {
            if item.isRemote { return Text(verbatim: "On PC") }
            let n = itemCount ?? 0
            return Text(verbatim: n == 1 ? "1 item" : "\(n) items")
        }
        if let dir = f.moving, !f.allPaused {
            let pct = Int(f.fraction * 100)
            return Text(verbatim: "\(dir.arrow) \(f.filesDone) of \(files(f.files)) · \(amount(f.done, f.bytes)) · \(pct)%")
        }
        if f.allPaused {
            let paused = Text("Paused").foregroundStyle(.orange)
            return Text("\(paused) · \(files(f.left)) left · \(Format.size(f.leftBytes))")
        }
        if f.paused > 0 {
            return Text(verbatim: "\(f.paused) paused · \(f.left - f.paused) waiting")
        }
        if item.isRemote {
            return Text(verbatim: "On PC · \(files(f.left)) · \(Format.size(f.leftBytes))")
        }
        return Text(verbatim: "\(f.direction.arrow) \(files(f.left)) waiting · \(Format.size(f.leftBytes))")
    }

    private var bar: (Double, Color)? {
        if item.isDirectory {
            guard let f = folder else { return nil }
            if let dir = f.moving, !f.allPaused { return (f.fraction, dir.color) }
            if f.paused > 0 && f.done > 0 { return (f.fraction, .gray) }
            return nil
        }
        switch state {
        case .moving(let dir, let done, let total):
            return (total > 0 ? Double(done) / Double(total) : 1, dir.color)
        case .paused(_, let done, let total) where done > 0:
            return (total > 0 ? Double(done) / Double(total) : 0, .gray)
        default:
            return nil
        }
    }

    private var dimmed: Bool {
        guard item.isRemote else { return false }
        if item.isDirectory { return folder?.moving == nil }
        if case .moving = state { return false }
        return true
    }

    private func stateText(_ text: String, _ color: Color) -> some View {
        Text(text).font(.caption.weight(.semibold)).foregroundStyle(color).fixedSize()
    }

    @ViewBuilder
    private var folderTrailing: some View {
        if let f = folder {
            if f.allPaused {
                controlButton("play.fill", label: "Resume")
            } else if f.moving != nil || f.paused > 0 {
                controlButton("pause.fill", label: "Pause")
            } else if item.isRemote {
                stateText("↓ On PC", Direction.down.color)
            } else {
                stateText("\(f.direction.arrow) Waiting", f.direction.color)
            }
        } else if syncKnown && !item.isRemote {
            Image(systemName: "checkmark").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                .accessibilityLabel("Synced")
        }
    }

    @ViewBuilder
    private var trailing: some View {
        if item.isDirectory {
            folderTrailing
        } else {
            switch state {
            case .moving:
                controlButton("pause.fill", label: "Pause")
            case .paused:
                controlButton("play.fill", label: "Resume")
            case .queued(let dir):
                stateText("\(dir.arrow) Waiting", dir.color)
            case .waiting(let dir, let remote):
                stateText(remote ? "↓ On PC" : "\(dir.arrow) Waiting", dir.color)
            case .synced, .none:
                if isConflict {
                    SyncBadge(label: .conflict)
                } else if let activity {
                    SyncBadge(label: activity.label)
                } else if state == .synced {
                    Image(systemName: "checkmark").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        .accessibilityLabel("Synced")
                }
            }
        }
    }

    private func controlButton(_ symbol: String, label: String) -> some View {
        Button(action: togglePause) {
            Image(systemName: symbol)
                .font(.system(size: 12, weight: .bold))
                .frame(width: 30, height: 30)
                .background(.primary.opacity(0.08), in: Circle())
                .frame(width: 44, height: 44)  // a comfortable tap target around the small circle
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .foregroundStyle(.primary)
        .accessibilityLabel("\(label) \(item.name)")
    }

    var body: some View {
        HStack(spacing: 12) {
            FileIcon(kind: item.kind)
                .opacity(dimmed ? 0.55 : 1)
            VStack(alignment: .leading, spacing: 2) {
                Text(item.name)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .opacity(dimmed ? 0.55 : 1)
                meta
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .monospacedDigit()
                if let (fraction, color) = bar {
                    ThinBar(fraction: fraction, color: color).padding(.top, 4)
                }
            }
            Spacer(minLength: 8)
            trailing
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
        .opacity(item.isRemote ? 0.55 : 1)
        .task(id: item.modified) {
            guard !item.isDirectory, !item.isRemote else { return }
            let request = QLThumbnailGenerator.Request(
                fileAt: item.url, size: CGSize(width: side, height: side),
                scale: scale, representationTypes: .thumbnail)
            image = try? await QLThumbnailGenerator.shared.generateBestRepresentation(for: request).uiImage
        }
    }
}

/// The card at the top of the screen. It's always there: while files have to move it shows the
/// sync's progress (or that it's paused, connecting or waiting); otherwise the PC's status.
struct SyncCard: View {
    @Environment(AppModel.self) private var model
    var action: () -> Void

    private func timeLeft(_ seconds: Double) -> String {
        if seconds < 60 { return "less than a minute left" }
        let minutes = Int((seconds / 60).rounded())
        if minutes < 60 { return "about \(minutes) min left" }
        let hours = Double(minutes) / 60
        return String(format: "about %.1f h left", hours)
    }

    private var hasWork: Bool { !model.pending.isEmpty || model.hasTransfers }
    private var paused: Bool { model.saved.pausedAll && !model.pending.isEmpty }

    private var dotColor: Color {
        if paused { return .orange }
        switch model.status {
        case .failed: return .red
        case .notPaired: return .orange
        case .looking, .idle: return model.isSyncing ? .green : .gray
        case .found, .syncing, .cable: return .green
        }
    }

    /// The PC's status, when nothing has to move.
    private var statusText: String {
        let name = model.pcDisplayName
        switch model.status {
        case .idle:
            if model.isSyncing { return "Looking for your PC…" }
            if let last = model.saved.lastSync { return "Synced \(Format.ago(last))" }
            return model.isPaired ? "Not connected" : "Looking for your PC…"
        case .looking:
            return "Looking for your PC…"
        case .found, .syncing:
            if model.isSyncing { return "Checking \(name) for changes…" }
            if let last = model.saved.lastSync { return "\(name) found · synced \(Format.ago(last))" }
            return "\(name) found"
        case .notPaired(let pc):
            return "Tap to pair with \(pc)"
        case .cable(let pc):
            let name = pc == model.saved.pcName ? model.pcDisplayName : pc
            return "Connected to \(name) by cable"
        case .failed(let message):
            return message
        }
    }

    private enum Phase: Equatable { case status, paused, moving, connecting, stopped }

    private var phase: Phase {
        if !hasWork { return .status }
        if paused { return .paused }
        if !model.activePaths.isEmpty { return .moving }
        if model.isSyncing { return .connecting }
        return .stopped
    }

    var body: some View {
        Button(action: action) {
            TimelineView(.periodic(from: .now, by: 30)) { _ in
                content
            }
        }
        .buttonStyle(.plain)
        .padding(.horizontal, 16)
        .padding(.vertical, 14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemGroupedBackground),
                    in: RoundedRectangle(cornerRadius: 22, style: .continuous))
        .animation(.snappy, value: phase)
    }

    private var dot: some View {
        Circle()
            .fill(dotColor)
            .frame(width: 9, height: 9)
            .background(Circle().fill(dotColor.opacity(0.25)).padding(-3))
            .padding(.trailing, 2)
    }

    @ViewBuilder
    private var content: some View {
        let t = model.totals
        let phase = phase
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                dot.alignmentGuide(.firstTextBaseline) { $0[VerticalAlignment.center] + 4 }
                Group {
                    switch phase {
                    case .status:
                        Text(statusText).font(.subheadline)
                    case .paused:
                        Text("Paused · \(t.filesDone) of \(t.files) done").foregroundStyle(.orange)
                    case .moving:
                        Text("Syncing \(min(t.filesDone + 1, t.files)) of \(t.files)")
                    case .connecting:
                        Text("Connecting to \(model.pcDisplayName)…")
                    case .stopped:
                        if case .failed(let message) = model.status {
                            Text(message)
                        } else {
                            Text("Waiting · \(t.filesDone) of \(t.files) done")
                        }
                    }
                }
                .lineLimit(1)
                Spacer(minLength: 8)
                Group {
                    switch phase {
                    case .paused, .stopped:
                        Text("\(Format.size(t.bytes - t.done)) left")
                    case .moving:
                        if let speed = model.bytesPerSecond, speed > 0 {
                            Text(timeLeft(Double(t.bytes - t.done) / speed))
                        }
                    default:
                        EmptyView()
                    }
                }
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .lineLimit(1)
            }
            .font(.headline)

            if phase != .status {
                progress(t, phase: phase)
            }
        }
    }

    @ViewBuilder
    private func progress(_ t: AppModel.Totals, phase: Phase) -> some View {
        let grey = phase == .paused || phase == .stopped
        GeometryReader { geo in
            let total = max(Double(t.bytes), 1)
            HStack(spacing: 0) {
                if grey {
                    Rectangle().fill(.gray).frame(width: geo.size.width * Double(t.done) / total)
                } else {
                    Rectangle().fill(Color.ferry).frame(width: geo.size.width * Double(t.downDone) / total)
                    Rectangle().fill(.green).frame(width: geo.size.width * Double(t.upDone) / total)
                }
                Spacer(minLength: 0)
            }
            .background(.primary.opacity(0.1))
            .clipShape(Capsule())
        }
        .frame(height: 8)
        .padding(.top, 10)

        HStack {
            Text("\(Format.size(t.done)) of \(Format.size(t.bytes))")
            Spacer()
            if phase == .paused {
                Text("Resumes where it stopped")
            } else if t.paused > 0 {
                Text("\(t.paused) file\(t.paused == 1 ? "" : "s") paused")
            } else if phase == .moving, let speed = model.bytesPerSecond, speed > 0 {
                Text("\(Format.size(Int64(speed)))/s")
            }
        }
        .font(.footnote)
        .foregroundStyle(.secondary)
        .monospacedDigit()
        .padding(.top, 8)

        if !grey && t.downBytes > 0 && t.upBytes > 0 {
            HStack(spacing: 14) {
                legend(.ferry, "↓ \(Format.size(t.downDone)) of \(Format.size(t.downBytes))")
                legend(.green, "↑ \(Format.size(t.upDone)) of \(Format.size(t.upBytes))")
            }
            .padding(.top, 8)
        }
    }

    private func legend(_ color: Color, _ text: String) -> some View {
        HStack(spacing: 5) {
            Circle().fill(color).frame(width: 8, height: 8)
            Text(text)
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .monospacedDigit()
    }
}
