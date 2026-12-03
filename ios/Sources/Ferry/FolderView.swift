import PhotosUI
import QuickLook
import SwiftUI
import UniformTypeIdentifiers

struct FolderView: View {
    @Environment(AppModel.self) private var model
    /// The folder on show. Folders open in place, so everything above the list stays put.
    @State private var path = ""
    @State private var goingDeeper = true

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
    @State private var placing: Placement?
    @State private var undo: UndoMove?
    /// The folder (or breadcrumb) a drag is over, and the timer that opens it.
    @State private var dropTarget: String?
    @State private var springTask: Task<Void, Never>?
    @State private var swipe: SwipeSelect?
    @State private var frames = FrameBox()
    @State private var info: FileItem?
    @State private var conflict: ConflictPair?
    @State private var showSettings = false
    @State private var showPairing = false
    @State private var showPhotos = false
    @State private var photoItems: [PhotosPickerItem] = []
    @State private var showImporter = false
    /// the importer picks a folder to sync instead of files to add
    @State private var pickingFolder = false
    @State private var folderCandidate: URL?

    private var isRoot: Bool { path.isEmpty }
    private var folderName: String { (path as NSString).lastPathComponent }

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
                if request != nil, !showSettings { showPairing = true }
            }
            .photosPicker(isPresented: $showPhotos, selection: $photoItems,
                          matching: .any(of: [.images, .videos]), preferredItemEncoding: .current)
            .onChange(of: photoItems) { _, picked in
                guard !picked.isEmpty else { return }
                photoItems = []
                Task { await importPhotos(picked) }
            }
            // one importer for both: a view can only have one
            .fileImporter(isPresented: $showImporter, allowedContentTypes: pickingFolder ? [.folder] : [.item],
                          allowsMultipleSelection: !pickingFolder) { result in
                let forFolder = pickingFolder
                pickingFolder = false
                guard case let .success(urls) = result else { return }
                if forFolder {
                    if let url = urls.first { folderCandidate = model.pickedFolder(url) }
                } else {
                    model.importFiles(urls, into: path, securityScoped: true)
                }
            }
            .folderChoiceAlert(candidate: $folderCandidate) { chooseFolder() }
    }

    private var core: some View {
        Group {
            if gridView { grid } else { list }
        }
        .navigationTitle("Ferry")
        .toolbar { toolbar }
        .safeAreaInset(edge: .bottom) { bottomBar }
        .simultaneousGesture(edgeSwipe)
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
        .alert("Ferry", isPresented: Binding(get: { model.alert != nil }, set: { if !$0 { model.alert = nil } })) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(model.alert ?? "")
        }
    }

    private var withSheets: some View {
        withAlerts
        .sheet(item: $placing) { placement in
            PlaceSheet(items: placement.items, copying: placement.copying, start: path) { folder in
                placing = nil
                if placement.copying {
                    model.copy(placement.items, to: folder)
                    endSelection()
                } else {
                    moveItems(placement.items, to: folder)
                }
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

    /// Runs a menu item's action once the menu has closed: a picker (or the paste prompt) opened
    /// while the menu is still closing is sometimes dropped, so the tap seems to do nothing.
    private func afterMenu(_ action: @escaping () -> Void) {
        Task { @MainActor in
            try? await Task.sleep(for: .milliseconds(350))
            action()
        }
    }

    private func chooseFolder() {
        pickingFolder = true
        showImporter = true
    }

    private func endSelection() {
        selecting = false
        selection = []
        swipe = nil
    }

    /// Moves items and offers to undo it.
    private func moveItems(_ moving: [FileItem], to folder: String) {
        let records = model.move(moving, to: folder)
        endSelection()
        guard !records.isEmpty else { return }
        let what = records.count == 1 ? "\"\((records[0].to as NSString).lastPathComponent)\"" : "\(records.count) items"
        let place = folder.isEmpty ? "Ferry" : (folder as NSString).lastPathComponent
        withAnimation(.snappy) { undo = UndoMove(text: "Moved \(what) to \(place)", records: records) }
    }

    /// Opens a folder (or goes back up) without leaving the screen.
    private func go(to folder: String) {
        guard folder != path else { return }
        goingDeeper = folder.count > path.count
        search = ""
        endSelection()
        springTask?.cancel()
        dropTarget = nil
        withAnimation(.snappy(duration: 0.3)) {
            path = folder
            load()
        }
    }

    private func goUp() {
        guard !isRoot else { return }
        go(to: (path as NSString).deletingLastPathComponent)
    }

    /// A swipe in from the left edge goes up a level, standing in for the system back swipe.
    private var edgeSwipe: some Gesture {
        DragGesture(minimumDistance: 20, coordinateSpace: .global)
            .onEnded { value in
                guard !isRoot, value.startLocation.x < 28,
                      value.translation.width > 70, abs(value.translation.height) < 80 else { return }
                goUp()
            }
    }

    // MARK: - header

    private var header: some View {
        VStack(alignment: .leading, spacing: 12) {
            Group {
                if model.folderAccess == .unavailable {
                    LostFolderCard { chooseFolder() }
                } else {
                    SyncCard {
                        if case .notPaired = model.status { showPairing = true } else { showSettings = true }
                    }
                }
            }
            .padding(.horizontal, 16)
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
                TextField(isRoot ? "Search files" : "Search in \(folderName)", text: $search)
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

    /// "< Back   Ferry > Models > Old", shown above the list inside a folder.
    private var pathBar: some View {
        let parts = path.split(separator: "/").map(String.init)
        return HStack(spacing: 8) {
            Button(action: goUp) {
                HStack(spacing: 3) {
                    Image(systemName: "chevron.left")
                    Text("Back")
                }
                .font(.subheadline.weight(.semibold))
                .padding(.horizontal, 12)
                .frame(height: 34)
                .background(dropTarget == "‹" ? Color.ferry.opacity(0.2) : Color(.secondarySystemGroupedBackground),
                            in: Capsule())
            }
            .buttonStyle(.plain)
            .foregroundStyle(Color.ferry)
            .dropDestination(for: DraggedItems.self) { dragged, _ in
                drop(dragged, into: (path as NSString).deletingLastPathComponent)
            } isTargeted: { hover("‹", $0, opens: false) }
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    crumb("Ferry", to: "")
                    ForEach(Array(parts.enumerated()), id: \.offset) { index, part in
                        Image(systemName: "chevron.right")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.tertiary)
                        if index == parts.count - 1 {
                            Text(part).fontWeight(.semibold).lineLimit(1)
                        } else {
                            crumb(part, to: parts[...index].joined(separator: "/"))
                        }
                    }
                }
                .font(.subheadline)
            }
            .defaultScrollAnchor(.trailing)
        }
        .padding(.horizontal, 16)
        .padding(.top, 16)
    }

    private func crumb(_ name: String, to folder: String) -> some View {
        Button(name) { go(to: folder) }
            .buttonStyle(.plain)
            .foregroundStyle(Color.ferry)
            .lineLimit(1)
            .padding(.horizontal, 4)
            .background(dropTarget == "›" + folder ? Color.ferry.opacity(0.2) : .clear, in: Capsule())
            .dropDestination(for: DraggedItems.self) { dragged, _ in drop(dragged, into: folder) } isTargeted: {
                hover("›" + folder, $0, opens: false)
            }
    }

    private var listHeader: some View {
        HStack {
            if selecting {
                Button(allSelected ? "Deselect All" : "Select All") {
                    selection = allSelected ? [] : Set(selectable.map(\.id))
                }
                .disabled(selectable.isEmpty)
                Spacer()
                Button("Done") { withAnimation { endSelection() } }
            } else {
                Text(countText)
                    .foregroundStyle(.secondary)
                Spacer()
                Button("Select") { withAnimation { selecting = true } }
            }
        }
        .overlay {
            if selecting {
                Text(selection.isEmpty ? "Select Items" : "\(selection.count) Selected")
                    .fontWeight(.semibold)
                    .contentTransition(.numericText())
                    .animation(.snappy, value: selection.count)
            }
        }
        .font(.subheadline)
        .padding(.horizontal, 32)
        .padding(.top, isRoot ? 22 : 12)
        .padding(.bottom, 8)
    }

    // MARK: - list and grid

    private var list: some View {
        ScrollView(showsIndicators: false) {
            LazyVStack(alignment: .leading, spacing: 0) {
                header
                if !isRoot { pathBar }
                listHeader
                Group {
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
                .id(path)
                .transition(listTransition)
            }
            .padding(.bottom, 16)
            .coordinateSpace(.named(Self.itemSpace))
        }
        .background(Color(.systemGroupedBackground))
    }

    private var listTransition: AnyTransition {
        .asymmetric(insertion: .move(edge: goingDeeper ? .trailing : .leading).combined(with: .opacity),
                    removal: .move(edge: goingDeeper ? .leading : .trailing).combined(with: .opacity))
    }

    @ViewBuilder
    private func selectionMark(_ item: FileItem) -> some View {
        if selecting {
            let selected = selection.contains(item.id)
            Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                .font(.title3)
                .foregroundStyle(selected ? Color.ferry : Color.secondary)
                .opacity(item.isRemote ? 0.3 : 1)
                .accessibilityHidden(true)
                .padding(12)
                .contentShape(Rectangle())
                .highPriorityGesture(swipeSelect(from: item))
                .padding(-12)
        }
    }

    @ViewBuilder
    private func row(_ item: FileItem) -> some View {
        let content = HStack(spacing: 12) {
            selectionMark(item)
            fileRow(item)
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
        content
            .background(dropTarget == item.rel ? Color.ferry.opacity(0.15) : .clear)
            .onTapGesture { if item.isDirectory && !selecting { go(to: item.rel) } else { open(item) } }
            .modifier(DragAndDrop(item: item, payload: dragPayload(for: item), count: dragCount(for: item),
                                  onDrop: { drop($0, into: item.rel) },
                                  onHover: { hover(item.rel, $0, opens: true) }))
            .contextMenu { menu(for: item) }
            .onGeometryChange(for: CGRect.self) { $0.frame(in: .named(Self.itemSpace)) } action: {
                frames.rects[item.id] = $0
            }
    }

    private func fileRow(_ item: FileItem) -> FileRow {
        if item.isDirectory {
            let progress = model.folderProgress(item.rel)
            return FileRow(item: item, activity: nil, isConflict: false, state: .none,
                           folder: progress,
                           itemCount: item.isRemote ? nil : model.itemCount(in: item.rel),
                           syncKnown: model.pendingKnown) {
                model.setFolderPaused(item.rel, !(progress?.allPaused ?? false))
            }
        }
        return FileRow(item: item, activity: model.recentActivity(for: item.rel), isConflict: isUnresolved(item),
                       state: model.transferState(for: item)) { model.togglePause(item.rel) }
    }

    private var grid: some View {
        ScrollView(showsIndicators: false) {
            VStack(alignment: .leading, spacing: 0) {
                header
                if !isRoot { pathBar }
                listHeader
                Group {
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 104), spacing: 14)], spacing: 18) {
                        ForEach(items) { item in
                            gridCell(item)
                        }
                    }
                    .padding(.horizontal, 16)
                    if items.isEmpty { emptyState.padding(.top, 32) }
                }
                .id(path)
                .transition(listTransition)
            }
            .padding(.bottom, 16)
            .coordinateSpace(.named(Self.itemSpace))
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
                            .foregroundStyle(selected ? Color.ferry : .white)
                            .shadow(radius: 2)
                            .padding(6)
                            .contentShape(Rectangle())
                            .highPriorityGesture(swipeSelect(from: item))
                    } else if let label = isUnresolved(item) ? SyncLabel.conflict : model.recentActivity(for: item.rel)?.label {
                        SyncBadge(label: label).padding(6)
                    }
                }
                .overlay(alignment: .bottom) {
                    if item.isDirectory, let f = model.folderProgress(item.rel), f.moving != nil || f.done > 0 {
                        ThinBar(fraction: f.fraction, color: f.allPaused || f.moving == nil ? .gray : f.direction.color)
                            .padding(8)
                    }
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
        Button { if item.isDirectory && !selecting { go(to: item.rel) } else { open(item) } } label: { cell }
            .buttonStyle(.plain)
            .background(dropTarget == item.rel ? Color.ferry.opacity(0.15) : .clear,
                        in: RoundedRectangle(cornerRadius: 22, style: .continuous))
            .modifier(DragAndDrop(item: item, payload: dragPayload(for: item), count: dragCount(for: item),
                                  onDrop: { drop($0, into: item.rel) },
                                  onHover: { hover(item.rel, $0, opens: true) }))
            .contextMenu { menu(for: item) }
            .onGeometryChange(for: CGRect.self) { $0.frame(in: .named(Self.itemSpace)) } action: {
                frames.rects[item.id] = $0
            }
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
                    Text("Files you put in the Ferry folder on your PC appear here. Tap + to send files to the PC.")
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

    /// Pause, resume or hurry everything inside a folder.
    @ViewBuilder
    private func folderActions(for item: FileItem) -> some View {
        if let f = model.folderProgress(item.rel) {
            if f.allPaused {
                Button { model.setFolderPaused(item.rel, false) } label: { Label("Resume folder", systemImage: "play") }
            } else {
                Button { model.setFolderPaused(item.rel, true) } label: { Label("Pause folder", systemImage: "pause") }
            }
            if model.hasDownloads(under: item.rel) {
                Button { model.downloadFolderNow(item.rel) } label: {
                    Label("Download folder now", systemImage: "arrow.down.circle")
                }
            }
            Divider()
        }
    }

    @ViewBuilder
    private func menu(for item: FileItem) -> some View {
        if item.isDirectory { folderActions(for: item) }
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
        if !selecting {
            Button {
                withAnimation {
                    selecting = true
                    selection = [item.id]
                }
            } label: { Label("Select", systemImage: "checkmark.circle") }
            Divider()
        }
        pauseButton(for: item)
        if !item.isDirectory {
            Button { previewURL = item.url } label: { Label("Quick Look", systemImage: "eye") }
            ShareLink(item: item.url) { Label("Share", systemImage: "square.and.arrow.up") }
        }
        Button {
            newName = item.name
            renaming = item
        } label: { Label("Rename", systemImage: "pencil") }
        Button { placing = Placement(items: [item], copying: false) } label: { Label("Move…", systemImage: "folder") }
        Button { placing = Placement(items: [item], copying: true) } label: {
            Label("Copy…", systemImage: "doc.on.doc")
        }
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
            Button { showSettings = true } label: { Label("Settings", systemImage: "gearshape") }
        }
    }

    // MARK: - bottom bar

    private var bottomBar: some View {
        VStack(spacing: 10) {
            if let undo { undoBanner(undo) }
            buttonBar
        }
        .padding(.bottom, 8)
    }

    private func undoBanner(_ u: UndoMove) -> some View {
        HStack(spacing: 12) {
            Text(u.text).lineLimit(1)
            Spacer(minLength: 0)
            Button("Undo") {
                model.undoMoves(u.records)
                withAnimation(.snappy) { undo = nil }
            }
            .fontWeight(.semibold)
            .foregroundStyle(Color.ferry)
        }
        .font(.subheadline)
        .padding(.horizontal, 18)
        .frame(height: 46)
        .glassEffect(.regular, in: .capsule)
        .padding(.horizontal, 20)
        .transition(.move(edge: .bottom).combined(with: .opacity))
        .task(id: u.id) {
            try? await Task.sleep(for: .seconds(5))
            if undo?.id == u.id { withAnimation(.snappy) { undo = nil } }
        }
    }

    private var buttonBar: some View {
        GlassEffectContainer(spacing: 12) {
            HStack(spacing: 12) {
                if selecting {
                    selectionBar
                } else {
                    syncButton

                    Menu {
                        Button { afterMenu { showPhotos = true } } label: { Label("Photos & Videos", systemImage: "photo.on.rectangle") }
                        Button { afterMenu { pickingFolder = false; showImporter = true } } label: { Label("Files", systemImage: "folder") }
                        Button { afterMenu { model.paste(into: path) } } label: { Label("Paste", systemImage: "doc.on.clipboard") }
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
            Button { placing = Placement(items: chosen, copying: false) } label: {
                Label("Move", systemImage: "folder").frame(height: 44).padding(.horizontal, 10)
            }
            .disabled(chosen.isEmpty)
            Button { placing = Placement(items: chosen, copying: true) } label: {
                Label("Copy", systemImage: "doc.on.doc").frame(height: 44).padding(.horizontal, 10)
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

    // MARK: - swipe to select, drag and drop

    private static let itemSpace = "items"

    /// What can be ticked: everything here except files still on the PC.
    private var selectable: [FileItem] { items.filter { !$0.isRemote } }
    private var allSelected: Bool { !selectable.isEmpty && selectable.allSatisfy { selection.contains($0.id) } }

    /// Dragging across the circles ticks (or unticks, if it started on a ticked one) every item
    /// between where it started and where the finger is, like Photos.
    private func swipeSelect(from item: FileItem) -> some Gesture {
        DragGesture(minimumDistance: 6, coordinateSpace: .named(Self.itemSpace))
            .onChanged { value in
                let order = selectable
                guard let start = order.firstIndex(where: { $0.id == item.id }) else { return }
                if swipe == nil {
                    swipe = SwipeSelect(base: selection, adding: !selection.contains(item.id), last: start)
                }
                guard var s = swipe else { return }
                s.last = index(at: value.location, in: order) ?? s.last
                swipe = s
                var next = s.base
                for i in min(start, s.last)...max(start, s.last) {
                    if s.adding { next.insert(order[i].id) } else { next.remove(order[i].id) }
                }
                if next != selection { selection = next }
            }
            .onEnded { _ in swipe = nil }
    }

    /// The item under a point: the one it's in, or in the list, the row at that height.
    private func index(at point: CGPoint, in order: [FileItem]) -> Int? {
        if let i = order.firstIndex(where: { frames.rects[$0.id]?.contains(point) == true }) { return i }
        guard !gridView else { return nil }
        return order.firstIndex { frames.rects[$0.id].map { point.y >= $0.minY && point.y <= $0.maxY } ?? false }
    }

    /// A ticked item carries the whole selection with it; anything else goes on its own.
    private func dragPayload(for item: FileItem) -> DraggedItems {
        DraggedItems(paths: selecting && selection.contains(item.id) ? selectedItems.map(\.rel) : [item.rel])
    }

    private func dragCount(for item: FileItem) -> Int {
        selecting && selection.contains(item.id) ? selection.count : 1
    }

    private func drop(_ dragged: [DraggedItems], into folder: String) -> Bool {
        springTask?.cancel()
        dropTarget = nil
        let moving = model.items(at: dragged.flatMap(\.paths))
            .filter { $0.folder != folder && !($0.isDirectory && AppModel.contains($0.rel, folder)) }
        guard !moving.isEmpty else { return false }
        moveItems(moving, to: folder)
        return true
    }

    /// Highlights what a drag is over. Holding over a folder for a moment opens it.
    private func hover(_ target: String, _ over: Bool, opens: Bool) {
        if over {
            guard dropTarget != target else { return }
            springTask?.cancel()
            dropTarget = target
            guard opens else { return }
            springTask = Task { @MainActor in
                try? await Task.sleep(for: .seconds(1))
                guard !Task.isCancelled, dropTarget == target else { return }
                go(to: target)
            }
        } else if dropTarget == target {
            springTask?.cancel()
            dropTarget = nil
        }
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
                .background(selected ? AnyShapeStyle(Color.ferry) : AnyShapeStyle(Color(.secondarySystemGroupedBackground)),
                            in: Capsule())
        }
        .buttonStyle(.plain)
    }
}

/// Where the move/copy sheet was opened for.
struct Placement: Identifiable {
    let id = UUID()
    let items: [FileItem]
    let copying: Bool
}

/// The last move, kept for a few seconds so it can be undone.
struct UndoMove: Identifiable {
    let id = UUID()
    let text: String
    let records: [MoveRecord]
}

/// A swipe across the circles: the selection it started from, and whether it ticks or unticks.
struct SwipeSelect {
    let base: Set<String>
    let adding: Bool
    var last: Int
}

/// Where each row or cell sits, for swipe-to-select. A plain class, so filling it in doesn't
/// redraw the screen.
final class FrameBox {
    var rects: [String: CGRect] = [:]
}

/// Lets local items be dragged, and folders take drops.
struct DragAndDrop: ViewModifier {
    let item: FileItem
    let payload: DraggedItems
    let count: Int
    let onDrop: ([DraggedItems]) -> Bool
    let onHover: (Bool) -> Void

    func body(content: Content) -> some View {
        if item.isRemote {
            content
        } else if item.isDirectory {
            content
                .draggable(payload) { preview }
                .dropDestination(for: DraggedItems.self) { dragged, _ in onDrop(dragged) } isTargeted: { onHover($0) }
        } else {
            content.draggable(payload) { preview }
        }
    }

    private var preview: some View {
        HStack(spacing: 10) {
            FileIcon(kind: item.kind, size: 32)
            Text(item.name).font(.subheadline).lineLimit(1)
        }
        .padding(10)
        .frame(maxWidth: 240, alignment: .leading)
        .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .overlay(alignment: .topTrailing) {
            if count > 1 {
                Text("\(count)")
                    .font(.caption.weight(.bold))
                    .foregroundStyle(.white)
                    .padding(.horizontal, 7)
                    .frame(minWidth: 22, minHeight: 22)
                    .background(.red, in: Capsule())
                    .offset(x: 8, y: -8)
            }
        }
    }
}
