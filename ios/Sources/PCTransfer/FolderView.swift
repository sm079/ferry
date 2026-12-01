import PhotosUI
import QuickLook
import SwiftUI
import UniformTypeIdentifiers

struct FolderView: View {
    @Environment(AppModel.self) private var model
    let path: String

    @AppStorage("sortKey") private var sortKey: SortKey = .date
    @AppStorage("sortAscending") private var ascending = false
    @AppStorage("gridView") private var gridView = false
    @AppStorage("foldersFirst") private var foldersFirst = true

    @State private var search = ""
    @State private var filter: KindFilter = .all
    @State private var loaded: [FileItem] = []
    @State private var selecting = false
    @State private var selection = Set<String>()

    @State private var previewURL: URL?
    @State private var renaming: FileItem?
    @State private var newName = ""
    @State private var moving: [FileItem] = []
    @State private var info: FileItem?
    @State private var conflict: ConflictPair?
    @State private var showSettings = false
    @State private var showPairing = false
    @State private var showPhotos = false
    @State private var photoItems: [PhotosPickerItem] = []
    @State private var showImporter = false

    private var isRoot: Bool { path.isEmpty }
    private var title: String { isRoot ? "PC Transfer" : (path as NSString).lastPathComponent }

    private var items: [FileItem] {
        let filtered = loaded.filter { item in
            switch filter {
            case .all: true
            case .notSynced: !item.isDirectory && model.isPending(item.rel)
            default: !item.isDirectory && filter.matches(item.kind)
            }
        }
        return sortItems(filtered, by: sortKey, ascending: ascending, foldersFirst: foldersFirst)
    }

    private var selectedItems: [FileItem] { items.filter { selection.contains($0.id) } }

    var body: some View {
        withSheets
            .onChange(of: model.pairingRequest) { _, request in
                if isRoot, request != nil, !showSettings { showPairing = true }
            }
            .photosPicker(isPresented: $showPhotos, selection: $photoItems,
                          matching: .any(of: [.images, .videos]), preferredItemEncoding: .current)
            .onChange(of: photoItems) { _, picked in
                guard !picked.isEmpty else { return }
                photoItems = []
                Task { await importPhotos(picked) }
            }
            .fileImporter(isPresented: $showImporter, allowedContentTypes: [.item], allowsMultipleSelection: true) { result in
                if case let .success(urls) = result { model.importFiles(urls, into: path, securityScoped: true) }
            }
    }

    private var core: some View {
        Group {
            if gridView { grid } else { list }
        }
        .navigationTitle(title)
        .toolbarTitleDisplayMode(.inlineLarge)
        .toolbar { toolbar }
        .safeAreaInset(edge: .bottom) { bottomBar }
        .task(id: "\(model.revision)|\(search)|\(path)") { load() }
    }

    private var withAlerts: some View {
        core
        .quickLookPreview($previewURL, in: items.filter { !$0.isDirectory && !$0.isRemote }.map(\.url))
        .alert("Rename", isPresented: Binding(get: { renaming != nil }, set: { if !$0 { renaming = nil } })) {
            TextField("Name", text: $newName)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
            Button("Rename") { if let item = renaming { model.rename(item, to: newName) } }
            Button("Cancel", role: .cancel) {}
        }
        .alert("PC Transfer", isPresented: Binding(get: { model.alert != nil }, set: { if !$0 { model.alert = nil } })) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(model.alert ?? "")
        }
    }

    private var withSheets: some View {
        withAlerts
        .sheet(isPresented: Binding(get: { !moving.isEmpty }, set: { if !$0 { moving = [] } })) {
            MoveSheet(items: moving) { folder in
                model.move(moving, to: folder)
                moving = []
                endSelection()
            }
        }
        .sheet(item: $info) { FileInfoSheet(item: $0) }
        .sheet(item: $conflict) { pair in
            ConflictSheet(pair: pair) { choice in
                model.resolveConflict(original: pair.original, copy: pair.copy, choice: choice)
                conflict = nil
            }
        }
        .sheet(isPresented: $showSettings) { SettingsView() }
        .sheet(isPresented: $showPairing) { PairingSheet() }
    }

    private func load() {
        loaded = search.isEmpty
            ? model.entries(in: path) + model.remoteEntries(in: path)
            : (model.allFiles(under: path) + model.remoteFiles(under: path))
                .filter { $0.name.localizedStandardContains(search) }
        selection.formIntersection(Set(loaded.map(\.id)))
    }

    private func endSelection() {
        selecting = false
        selection = []
    }

    // MARK: - header

    private var header: some View {
        VStack(alignment: .leading, spacing: 12) {
            if isRoot {
                Group {
                    if model.hasTransfers || (model.saved.pausedAll && !model.pending.isEmpty) {
                        TotalCard()
                    } else {
                        StatusPill {
                            if case .notPaired = model.status { showPairing = true } else { showSettings = true }
                        }
                    }
                }
                .padding(.horizontal, 16)
            }
            searchRow
                .padding(.horizontal, 16)
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(KindFilter.allCases) { option in
                        FilterChip(title: option.title, selected: filter == option) {
                            withAnimation(.snappy) { filter = option }
                        }
                    }
                }
            }
            .contentMargins(.horizontal, 16, for: .scrollContent)
        }
    }

    private var searchRow: some View {
        HStack(spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass")
                    .foregroundStyle(.secondary)
                TextField("Search files", text: $search)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .submitLabel(.search)
                if !search.isEmpty {
                    Button { search = "" } label: {
                        Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, 14)
            .frame(height: 44)
            .background(Color(.secondarySystemGroupedBackground), in: Capsule())
            sortMenu
        }
    }

    private var sortMenu: some View {
        Menu {
            Section("Sort by") {
                ForEach(SortKey.allCases) { key in
                    Button {
                        if sortKey == key { ascending.toggle() } else {
                            sortKey = key
                            ascending = key.defaultAscending
                        }
                    } label: {
                        if sortKey == key {
                            Label(key.title, systemImage: ascending ? "chevron.up" : "chevron.down")
                        } else {
                            Text(key.title)
                        }
                    }
                }
            }
            Section {
                Picker("View", selection: $gridView) {
                    Label("List", systemImage: "list.bullet").tag(false)
                    Label("Grid", systemImage: "square.grid.2x2").tag(true)
                }
                .pickerStyle(.inline)
            }
            Section {
                Toggle(isOn: $foldersFirst) { Label("Folders first", systemImage: "folder") }
            }
        } label: {
            Image(systemName: "arrow.up.arrow.down")
                .font(.body.weight(.semibold))
                .foregroundStyle(.primary)
                .frame(width: 44, height: 44)
                .background(Color(.secondarySystemGroupedBackground), in: Circle())
        }
        .menuStyle(.button)
        .buttonStyle(.plain)
        .accessibilityLabel("Sort and view")
    }

    private var countText: String {
        let n = items.count
        let noun = items.allSatisfy(\.isDirectory) && n > 0 ? (n == 1 ? "folder" : "folders") : (n == 1 ? "item" : "items")
        return "\(n) \(noun) · \(sortKey.describe(ascending: ascending))"
    }

    private var listHeader: some View {
        HStack {
            Text(countText)
                .foregroundStyle(.secondary)
            Spacer()
            Button(selecting ? "Done" : "Select") {
                withAnimation { selecting ? endSelection() : (selecting = true) }
            }
        }
        .font(.subheadline)
        .padding(.horizontal, 32)
        .padding(.top, 22)
        .padding(.bottom, 8)
    }

    // MARK: - list and grid

    private var list: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                header
                listHeader
                if items.isEmpty {
                    emptyState.padding(.top, 32)
                } else {
                    VStack(spacing: 0) {
                        ForEach(Array(items.enumerated()), id: \.element.id) { index, item in
                            if index > 0 { Divider().padding(.leading, selecting ? 100 : 62) }
                            row(item)
                        }
                    }
                    .background(Color(.secondarySystemGroupedBackground),
                                in: RoundedRectangle(cornerRadius: 22, style: .continuous))
                    .padding(.horizontal, 16)
                }
            }
            .padding(.bottom, 16)
        }
        .background(Color(.systemGroupedBackground))
    }

    @ViewBuilder
    private func selectionMark(_ item: FileItem) -> some View {
        if selecting {
            let selected = selection.contains(item.id)
            Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                .font(.title3)
                .foregroundStyle(selected ? Color.accentColor : Color.secondary)
                .opacity(item.isRemote ? 0.3 : 1)
                .accessibilityHidden(true)
        }
    }

    @ViewBuilder
    private func row(_ item: FileItem) -> some View {
        let content = HStack(spacing: 12) {
            selectionMark(item)
            FileRow(item: item, activity: model.recentActivity(for: item.rel), isConflict: isUnresolved(item),
                    state: model.transferState(for: item)) { model.togglePause(item.rel) }
            if item.isDirectory && !selecting {
                Image(systemName: "chevron.right")
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(.tertiary)
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .contentShape(.contextMenuPreview, RoundedRectangle(cornerRadius: 22, style: .continuous))
        .contentShape(Rectangle())
        Group {
            if item.isDirectory && !selecting {
                NavigationLink(value: item.rel) { content }
                    .buttonStyle(.plain)
            } else {
                content.onTapGesture { open(item) }
            }
        }
        .contextMenu { menu(for: item) }
    }

    private var grid: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                header
                listHeader
                LazyVGrid(columns: [GridItem(.adaptive(minimum: 104), spacing: 14)], spacing: 18) {
                    ForEach(items) { item in
                        gridCell(item)
                    }
                }
                .padding(.horizontal, 16)
                if items.isEmpty { emptyState.padding(.top, 32) }
            }
            .padding(.bottom, 16)
        }
        .background(Color(.systemGroupedBackground))
    }

    @ViewBuilder
    private func gridCell(_ item: FileItem) -> some View {
        let selected = selection.contains(item.id)
        let cell = VStack(spacing: 6) {
            Thumbnail(item: item)
                .overlay(alignment: .topTrailing) {
                    if selecting {
                        Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                            .font(.title3)
                            .foregroundStyle(selected ? Color.accentColor : .white)
                            .shadow(radius: 2)
                            .padding(6)
                    } else if let label = isUnresolved(item) ? SyncLabel.conflict : model.recentActivity(for: item.rel)?.label {
                        SyncBadge(label: label).padding(6)
                    }
                }
                .overlay(alignment: .bottom) {
                    switch model.transferState(for: item) {
                    case .moving(let dir, let done, let total):
                        ThinBar(fraction: total > 0 ? Double(done) / Double(total) : 1, color: dir.color).padding(8)
                    case .paused(_, let done, let total) where done > 0:
                        ThinBar(fraction: total > 0 ? Double(done) / Double(total) : 0, color: .gray).padding(8)
                    default:
                        EmptyView()
                    }
                }
            Text(item.name)
                .font(.caption)
                .lineLimit(2)
                .multilineTextAlignment(.center)
                .frame(maxWidth: 104)
        }
        Group {
            if item.isDirectory && !selecting {
                NavigationLink(value: item.rel) { cell }
            } else {
                Button { open(item) } label: { cell }
            }
        }
        .buttonStyle(.plain)
        .contextMenu { menu(for: item) }
    }

    private var emptyState: some View {
        Group {
            if !search.isEmpty {
                ContentUnavailableView.search(text: search)
            } else if filter != .all {
                ContentUnavailableView("No \(filter.title)", systemImage: "line.3.horizontal.decrease.circle")
            } else {
                ContentUnavailableView {
                    Label("No files yet", systemImage: "arrow.left.arrow.right")
                } description: {
                    Text("Files you put in the PC Transfer folder on your PC appear here. Tap + to send files to the PC.")
                }
            }
        }
        .allowsHitTesting(false)
    }

    /// A file kept both ways whose conflict hasn't been settled yet.
    private func isUnresolved(_ item: FileItem) -> Bool {
        if model.isConflictCopy(item.rel) { return true }
        return model.activity(for: item.rel)?.label == .conflict && model.conflictPair(for: item.rel) != nil
    }

    private func open(_ item: FileItem) {
        if selecting {
            guard !item.isRemote else { return }
            if selection.contains(item.id) { selection.remove(item.id) } else { selection.insert(item.id) }
            return
        }
        if item.isRemote {
            model.transferNow(item.rel)
            return
        }
        if isUnresolved(item), let pair = model.conflictPair(for: item.rel) {
            conflict = ConflictPair(original: pair.original, copy: pair.copy)
            return
        }
        previewURL = item.url
    }

    // MARK: - menus

    @ViewBuilder
    private func pauseButton(for item: FileItem) -> some View {
        switch model.transferState(for: item) {
        case .moving, .queued, .waiting:
            Button { model.togglePause(item.rel) } label: { Label("Pause", systemImage: "pause") }
        case .paused:
            Button { model.togglePause(item.rel) } label: { Label("Resume", systemImage: "play") }
        default:
            EmptyView()
        }
    }

    @ViewBuilder
    private func menu(for item: FileItem) -> some View {
        if item.isRemote {
            if !item.isDirectory {
                Button { model.transferNow(item.rel) } label: { Label("Download now", systemImage: "arrow.down.circle") }
                pauseButton(for: item)
            }
        } else {
            localMenu(for: item)
        }
    }

    @ViewBuilder
    private func localMenu(for item: FileItem) -> some View {
        pauseButton(for: item)
        if !item.isDirectory {
            Button { previewURL = item.url } label: { Label("Quick Look", systemImage: "eye") }
            ShareLink(item: item.url) { Label("Share", systemImage: "square.and.arrow.up") }
        }
        Button {
            newName = item.name
            renaming = item
        } label: { Label("Rename", systemImage: "pencil") }
        Button { moving = [item] } label: { Label("Move to Folder", systemImage: "folder") }
        Button { model.duplicate(item) } label: { Label("Duplicate", systemImage: "plus.square.on.square") }
        Button { info = item } label: { Label("Info", systemImage: "info.circle") }
        Divider()
        Button(role: .destructive) { model.delete([item]) } label: {
            Label("Delete", systemImage: "trash")
        }
    }

    @ToolbarContentBuilder
    private var toolbar: some ToolbarContent {
        ToolbarItemGroup(placement: .topBarTrailing) {
            if isRoot {
                Button { showSettings = true } label: { Label("Settings", systemImage: "gearshape") }
            }
        }
    }

    // MARK: - bottom bar

    private var bottomBar: some View {
        GlassEffectContainer(spacing: 12) {
            HStack(spacing: 12) {
                if selecting {
                    selectionBar
                } else {
                    syncButton

                    Menu {
                        Button { showPhotos = true } label: { Label("Photos & Videos", systemImage: "photo.on.rectangle") }
                        Button { showImporter = true } label: { Label("Files", systemImage: "folder") }
                        Button { model.paste(into: path) } label: { Label("Paste", systemImage: "doc.on.clipboard") }
                    } label: {
                        Image(systemName: "plus")
                            .font(.title2.weight(.semibold))
                            .frame(width: 50, height: 50)
                    }
                    .accessibilityLabel("Add files")
                    .menuStyle(.button)
                    .buttonStyle(.glass)
                    .buttonBorderShape(.circle)
                }
            }
        }
        .padding(.bottom, 8)
    }

    private func barLabel(_ text: String, _ symbol: String, spinning: Bool = false) -> some View {
        HStack(spacing: 10) {
            if spinning { ProgressView().tint(.white) } else { Image(systemName: symbol) }
            Text(text)
        }
        .font(.headline)
        .padding(.horizontal, 16)
        .frame(height: 50)
    }

    @ViewBuilder
    private var syncButton: some View {
        if model.saved.pausedAll && !model.pending.isEmpty {
            Button { model.resumeAll() } label: { barLabel("Resume all", "play.fill") }
                .buttonStyle(.glassProminent)
        } else if model.hasTransfers {
            Button { model.pauseAll() } label: { barLabel("Pause all", "pause.fill") }
                .buttonStyle(.glass)
        } else if model.isSyncing {
            Button {} label: { barLabel("Syncing…", "", spinning: true) }
                .buttonStyle(.glassProminent)
                .disabled(true)
        } else {
            Button { Task { await model.sync() } } label: { barLabel("Sync now", "arrow.triangle.2.circlepath") }
                .buttonStyle(.glassProminent)
        }
    }

    private var selectionBar: some View {
        let chosen = selectedItems
        let files = chosen.filter { !$0.isDirectory }.map(\.url)
        return HStack(spacing: 4) {
            ShareLink(items: files) {
                Label("Share", systemImage: "square.and.arrow.up").frame(height: 44).padding(.horizontal, 10)
            }
            .disabled(files.isEmpty)
            Button { moving = chosen } label: {
                Label("Move", systemImage: "folder").frame(height: 44).padding(.horizontal, 10)
            }
            .disabled(chosen.isEmpty)
            Button(role: .destructive) {
                model.delete(chosen)
                endSelection()
            } label: {
                Label("Delete", systemImage: "trash").frame(height: 44).padding(.horizontal, 10)
            }
            .disabled(chosen.isEmpty)
        }
        .labelStyle(.titleAndIcon)
        .padding(.horizontal, 8)
        .glassEffect(.regular.interactive(), in: .capsule)
    }

    // MARK: - importing

    private func importPhotos(_ picked: [PhotosPickerItem]) async {
        var urls: [URL] = []
        var failed = 0
        for item in picked {
            if let file = try? await item.loadTransferable(type: PickedFile.self) { urls.append(file.url) } else { failed += 1 }
        }
        if failed > 0 { model.alert = "\(failed) item\(failed == 1 ? "" : "s") couldn't be added." }
        guard !urls.isEmpty else { return }
        model.importFiles(urls, into: path, securityScoped: false)
        for url in urls { try? FileManager.default.removeItem(at: url.deletingLastPathComponent()) }
    }
}

/// A photo or video from the picker, copied out to a temporary folder under its own name.
struct PickedFile: Transferable {
    let url: URL

    static var transferRepresentation: some TransferRepresentation {
        FileRepresentation(importedContentType: .item) { received in
            let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            let dest = dir.appendingPathComponent(received.file.lastPathComponent)
            try FileManager.default.copyItem(at: received.file, to: dest)
            return PickedFile(url: dest)
        }
    }
}

struct ConflictPair: Identifiable {
    let original: String
    let copy: String
    var id: String { copy }
}

/// A filter button under the search field.
struct FilterChip: View {
    let title: String
    let selected: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Text(title)
                .font(.subheadline.weight(selected ? .semibold : .regular))
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .foregroundStyle(selected ? Color.white : Color.primary)
                .background(selected ? AnyShapeStyle(Color.accentColor) : AnyShapeStyle(Color(.secondarySystemGroupedBackground)),
                            in: Capsule())
        }
        .buttonStyle(.plain)
    }
}
