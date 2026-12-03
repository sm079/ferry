import SwiftUI

// MARK: - conflict

struct ConflictSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let pair: ConflictPair
    let choose: (ConflictChoice) -> Void

    private func version(_ tag: String, _ rel: String) -> some View {
        let url = model.url(for: rel)
        let values = try? url.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey])
        let kind = FileKind(url: url, isDirectory: false)
        return HStack(spacing: 12) {
            FileIcon(kind: kind)
            VStack(alignment: .leading, spacing: 2) {
                Text(tag)
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                    .textCase(.uppercase)
                Text(url.lastPathComponent).lineLimit(1).truncationMode(.middle)
                if let values {
                    Text("Edited \(Format.shortDate(values.contentModificationDate ?? .now)) · \(Format.size(Int64(values.fileSize ?? 0)))")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                } else {
                    Text("Not on this iPhone").font(.footnote).foregroundStyle(.secondary)
                }
            }
            Spacer()
        }
        .padding(12)
        .background(.background.secondary, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("\((pair.original as NSString).lastPathComponent) changed on both")
                .font(.title3.bold())
                .padding(.top, 24)
            Text("Both copies were kept so nothing was lost.")
                .foregroundStyle(.secondary)
            version("From PC", pair.original)
            version("From iPhone", pair.copy)
            Group {
                VStack(spacing: 10) {
                    HStack(spacing: 10) {
                        Button { choose(.keepPC) } label: { Text("Keep PC's").frame(maxWidth: .infinity, minHeight: 36) }
                            .buttonStyle(.bordered)
                        Button { choose(.keepPhone) } label: { Text("Keep iPhone's").frame(maxWidth: .infinity, minHeight: 36) }
                            .buttonStyle(.bordered)
                    }
                    Button { choose(.keepBoth) } label: { Text("Keep both").frame(maxWidth: .infinity, minHeight: 36) }
                        .buttonStyle(.borderedProminent)
                }
            }
            .font(.headline)
            .padding(.top, 8)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 20)
        .presentationDetents([.medium])
        .presentationDragIndicator(.visible)
    }
}

// MARK: - move and copy

/// Picks where to move or copy items to, one folder at a time like the Files app. It opens in
/// `start`, with the folders above it to go back to.
struct PlaceSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let items: [FileItem]
    let copying: Bool
    let start: String
    let place: (String) -> Void

    @State private var stack: [String] = []
    @State private var creatingIn: String?
    @State private var folderName = ""

    /// A folder can't go inside itself, so those folders can't be opened here.
    private func allowed(_ folder: String) -> Bool {
        !items.contains { $0.isDirectory && AppModel.contains($0.rel, folder) }
    }

    private var prompt: String {
        let verb = copying ? "Copy" : "Move"
        return items.count == 1 ? "\(verb) \"\(items[0].name)\"" : "\(verb) \(items.count) Items"
    }

    var body: some View {
        NavigationStack(path: $stack) {
            level("")
                .navigationDestination(for: String.self) { level($0) }
        }
        .onAppear {
            let parts = start.split(separator: "/").map(String.init)
            stack = Array(parts.indices.map { parts[...$0].joined(separator: "/") }.prefix(while: allowed))
        }
        .alert("New Folder", isPresented: Binding(get: { creatingIn != nil }, set: { if !$0 { creatingIn = nil } })) {
            TextField("Name", text: $folderName)
            Button("Create") {
                if let parent = creatingIn, let rel = model.createFolder(named: folderName, in: parent) {
                    stack.append(rel)
                }
                folderName = ""
            }
            Button("Cancel", role: .cancel) { folderName = "" }
        }
    }

    private func level(_ folder: String) -> some View {
        let _ = model.revision
        let entries = sortItems(model.entries(in: folder), by: .name, ascending: true, foldersFirst: true)
        let alreadyHere = !copying && items.allSatisfy { $0.folder == folder }
        return List {
            ForEach(entries) { item in
                if item.isDirectory && allowed(item.rel) {
                    NavigationLink(value: item.rel) { entry(item) }
                } else {
                    entry(item).opacity(0.4)
                }
            }
        }
        .overlay {
            if entries.isEmpty { ContentUnavailableView("Empty Folder", systemImage: "folder") }
        }
        .navigationTitle(folder.isEmpty ? "Ferry" : (folder as NSString).lastPathComponent)
        .navigationSubtitle(prompt)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarLeading) {
                if folder.isEmpty { Button("Cancel", role: .cancel) { dismiss() } }
            }
            ToolbarItemGroup(placement: .topBarTrailing) {
                Button { creatingIn = folder } label: { Label("New Folder", systemImage: "folder.badge.plus") }
                if !folder.isEmpty { Button("Cancel", role: .cancel) { dismiss() } }
            }
        }
        .safeAreaInset(edge: .bottom) {
            Button { place(folder) } label: {
                Text(copying ? "Copy Here" : "Move Here")
                    .font(.headline)
                    .frame(maxWidth: .infinity)
                    .frame(height: 50)
            }
            .buttonStyle(.glassProminent)
            .disabled(alreadyHere)
            .padding(.horizontal, 20)
            .padding(.bottom, 8)
        }
    }

    private func entry(_ item: FileItem) -> some View {
        HStack(spacing: 12) {
            FileIcon(kind: item.kind, size: 30)
            Text(item.name).lineLimit(1)
        }
    }
}

// MARK: - info

struct FileInfoSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let item: FileItem

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    HStack(spacing: 14) {
                        Thumbnail(item: item, side: 64)
                        Text(item.name).font(.headline).lineLimit(3)
                    }
                }
                Section {
                    LabeledContent("Kind", value: item.isDirectory ? "Folder" : (item.url.pathExtension.uppercased() + " file"))
                    if !item.isDirectory { LabeledContent("Size", value: Format.size(item.size)) }
                    LabeledContent("Modified", value: item.modified.formatted(date: .abbreviated, time: .shortened))
                    LabeledContent("Where", value: item.folder.isEmpty ? "Ferry" : "Ferry › " + item.folder.replacingOccurrences(of: "/", with: " › "))
                }
                if let activity = model.activity(for: item.rel) {
                    Section("Last sync") {
                        LabeledContent(activity.label.title, value: activity.date.formatted(date: .abbreviated, time: .shortened))
                    }
                }
            }
            .navigationTitle("Info")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } }
            }
        }
        .presentationDetents([.medium, .large])
    }
}

// MARK: - pairing

struct PairingSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var code = ""
    @State private var asked = false
    @State private var working = false
    @State private var error: String?
    @FocusState private var focused: Bool

    private var pcName: String {
        if case let .notPaired(name) = model.status { return name }
        return model.pcDisplayName
    }

    var body: some View {
        NavigationStack {
            VStack(spacing: 18) {
                Image(systemName: "laptopcomputer.and.iphone")
                    .font(.system(size: 54))
                    .foregroundStyle(.tint)
                    .padding(.top, 12)
                Text("Pair with \(pcName)")
                    .font(.title2.bold())
                Text(asked
                     ? "Enter the 6-digit code shown in the notification on the PC."
                     : "The PC will show a code in a notification. You only need to do this once.")
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.secondary)
                if asked {
                    TextField("000000", text: $code)
                        .keyboardType(.numberPad)
                        .textContentType(.oneTimeCode)
                        .font(.system(size: 34, weight: .semibold, design: .monospaced))
                        .multilineTextAlignment(.center)
                        .padding(.vertical, 10)
                        .background(Color(.secondarySystemGroupedBackground),
                                    in: RoundedRectangle(cornerRadius: 18, style: .continuous))
                        .focused($focused)
                        .onChange(of: code) { _, new in
                            code = String(new.filter(\.isNumber).prefix(6))
                        }
                }
                if let error {
                    Text(error).font(.footnote).foregroundStyle(.red).multilineTextAlignment(.center)
                }
                Spacer()
                Button {
                    Task { await go() }
                } label: {
                    HStack {
                        if working { ProgressView().tint(.white) }
                        Text(asked ? "Pair" : "Show code on PC")
                    }
                    .font(.headline)
                    .frame(maxWidth: .infinity, minHeight: 40)
                }
                .buttonStyle(.borderedProminent)
                .disabled(working || (asked && code.count != 6))
                if asked {
                    Button("Send a new code") {
                        asked = false
                        code = ""
                        Task { await go() }
                    }
                    .font(.subheadline)
                }
            }
            .padding(24)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Not now", role: .cancel) {
                        model.pairingRequest = nil
                        dismiss()
                    }
                }
            }
        }
        .presentationDetents([.medium, .large])
        .interactiveDismissDisabled(working)
    }

    private func go() async {
        working = true
        error = nil
        defer { working = false }
        do {
            if asked {
                try await model.confirmPairing(code: code)
                dismiss()
                await model.sync()
            } else {
                try await model.requestPairingCode()
                asked = true
                focused = true
            }
        } catch {
            self.error = (error as? LocalizedError)?.errorDescription ?? error.localizedDescription
        }
    }
}

// MARK: - settings

struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var address = ""
    @State private var showPairing = false
    @State private var copied = false
    @State private var confirmForget = false
    @State private var pickingFolder = false
    @State private var folderCandidate: URL?

    private var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? ""
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    LabeledContent("Synced folder", value: model.folderName)
                    Button("Choose Another Folder…") { pickingFolder = true }
                } header: {
                    Text("Folder")
                } footer: {
                    Text("Files stay in this folder if you delete Ferry. Your PC also syncs it over the cable.")
                }

                Section {
                    TextField(model.saved.pcName ?? "PC", text: $name)
                        .onSubmit { model.setCustomPCName(name) }
                    LabeledContent("Status", value: model.isPaired ? "Paired" : "Not paired")
                    if model.isPaired {
                        Button("Forget This PC", role: .destructive) { confirmForget = true }
                    } else {
                        Button("Pair with PC") { showPairing = true }
                    }
                } header: {
                    Text("PC name")
                } footer: {
                    Text("Shown in the status at the top. Leave empty to use the PC's own name.")
                }

                Section {
                    TextField("Find automatically", text: $address)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .onSubmit { model.setManualAddress(address) }
                } header: {
                    Text("PC address")
                } footer: {
                    Text("Leave empty to find the PC on your Wi-Fi automatically. Otherwise enter its address, like 192.168.1.20.")
                }

                Section {
                    Text("Ferry syncs when you open it, when you tap Sync now, and now and then in the background.")
                    Text("To sync whenever you get home: in the Shortcuts app, go to Automation › New Automation › Wi-Fi, choose your network and Run Immediately, then add the Open URLs action with this link:")
                    HStack {
                        Text(verbatim: "ferry://sync").font(.body.monospaced())
                        Spacer()
                        Button(copied ? "Copied" : "Copy") {
                            UIPasteboard.general.string = "ferry://sync"
                            copied = true
                        }
                    }
                } header: {
                    Text("Automatic sync")
                }

                Section {
                    LabeledContent("Version", value: version)
                } footer: {
                    Text("Needs the PC and iPhone on the same Wi-Fi. Deleted and replaced files are kept for 30 days.")
                }
            }
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") {
                        model.setCustomPCName(name)
                        model.setManualAddress(address)
                        dismiss()
                    }
                }
            }
            .confirmationDialog("Forget this PC?", isPresented: $confirmForget, titleVisibility: .visible) {
                Button("Forget", role: .destructive) { model.forgetPC() }
            } message: {
                Text("You'll need to pair again to sync. Files on both sides stay where they are.")
            }
            .sheet(isPresented: $showPairing) { PairingSheet() }
            .fileImporter(isPresented: $pickingFolder, allowedContentTypes: [.folder]) { result in
                if case let .success(url) = result { folderCandidate = model.pickedFolder(url) }
            }
            .folderChoiceAlert(candidate: $folderCandidate) { pickingFolder = true }
            .onAppear {
                name = model.saved.customPCName ?? ""
                address = model.saved.manualAddress ?? ""
            }
        }
    }
}
