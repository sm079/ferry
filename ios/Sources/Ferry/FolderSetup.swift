import SwiftUI
import UniformTypeIdentifiers

/// The first screen until a folder is picked: why Ferry's files live in Pages, and the picker.
struct FolderSetupView: View {
    @Environment(AppModel.self) private var model
    @State private var picking = false
    @State private var candidate: URL?

    var body: some View {
        ScrollView(showsIndicators: false) {
            VStack(spacing: 0) {
                hero
                reasons.padding(.top, 22)
                steps.padding(.top, 16)
            }
            .padding(.horizontal, 20)
            .padding(.bottom, 24)
        }
        .background(Color(.systemGroupedBackground))
        .safeAreaInset(edge: .bottom) {
            Button { picking = true } label: {
                Text("Choose Folder")
                    .font(.headline)
                    .frame(maxWidth: .infinity)
                    .frame(height: 50)
            }
            .buttonStyle(.glassProminent)
            .padding(.horizontal, 20)
            .padding(.bottom, 8)
        }
        .fileImporter(isPresented: $picking, allowedContentTypes: [.folder]) { result in
            if case let .success(url) = result { candidate = model.pickedFolder(url) }
        }
        .folderChoiceAlert(candidate: $candidate) { picking = true }
    }

    private var hero: some View {
        VStack(spacing: 10) {
            Image(systemName: "folder.fill")
                .font(.system(size: 30, weight: .semibold))
                .foregroundStyle(.white)
                .frame(width: 68, height: 68)
                .background(LinearGradient(colors: [Color(red: 0.24, green: 0.55, blue: 1), .ferry],
                                           startPoint: .top, endPoint: .bottom),
                            in: RoundedRectangle(cornerRadius: 17, style: .continuous))
                .padding(.bottom, 4)
            Text("Where Ferry keeps your files")
                .font(.title2.bold())
                .multilineTextAlignment(.center)
            Text("Ferry syncs a folder inside Apple's Pages app, not inside Ferry itself.")
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)
            Text("On My iPhone › Pages › Ferry")
                .font(.subheadline.weight(.semibold))
                .padding(.horizontal, 12)
                .padding(.vertical, 7)
                .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 10))
                .padding(.top, 4)
        }
        .padding(.top, 36)
    }

    private var reasons: some View {
        VStack(spacing: 0) {
            reason("checkmark.shield", "Your files stay if Ferry goes",
                   "Deleting an app deletes the files inside it. Kept in Pages, your files are safe even if Ferry is deleted or stops opening.")
            Divider().padding(.leading, 44)
            reason("cable.connector", "Syncs over the cable too",
                   "Plugged in, your PC can only reach folders inside apps like Pages. Then it syncs without Ferry open, or even installed.")
            Divider().padding(.leading, 44)
            reason("arrow.triangle.2.circlepath", "One folder, two ways",
                   "Wi-Fi and the cable sync the same folder, so it doesn't matter which one ran last.")
        }
        .padding(.horizontal, 14)
        .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
    }

    private func reason(_ symbol: String, _ title: String, _ detail: String) -> some View {
        HStack(alignment: .top, spacing: 12) {
            Image(systemName: symbol)
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(Color.ferry)
                .frame(width: 30, height: 30)
                .background(Color.ferry.opacity(0.12), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            VStack(alignment: .leading, spacing: 3) {
                Text(title).font(.subheadline.weight(.semibold))
                Text(detail).font(.footnote).foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
        }
        .padding(.vertical, 12)
    }

    private var steps: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("1.")
                Text("Get [Pages](\(SyncFolder.pagesAppStore.absoluteString)) from the App Store if you don't have it. It's free.")
            }
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("2.")
                Text("Tap Choose Folder, open **On My iPhone › Pages** and pick **Ferry**. If it isn't there, create it with the New Folder button.")
            }
        }
        .font(.footnote)
        .foregroundStyle(.secondary)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 4)
    }
}

/// Takes the place of the status card when the folder can't be opened.
struct LostFolderCard: View {
    var choose: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark")
                .font(.system(size: 13, weight: .heavy))
                .foregroundStyle(.orange)
                .frame(width: 26, height: 26)
                .background(Color.orange.opacity(0.15), in: Circle())
            VStack(alignment: .leading, spacing: 3) {
                Text("Can't open the Ferry folder").font(.subheadline.weight(.semibold))
                Text("It may have been moved or deleted, or Pages was removed. Nothing will sync until you choose it again.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                Button("Choose Folder", action: choose)
                    .font(.subheadline.weight(.semibold))
                    .padding(.top, 6)
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color(.secondarySystemGroupedBackground), in: RoundedRectangle(cornerRadius: 22, style: .continuous))
    }
}

extension View {
    /// Asks before using a picked folder that isn't Pages › Ferry.
    func folderChoiceAlert(candidate: Binding<URL?>, chooseAgain: @escaping () -> Void) -> some View {
        modifier(FolderChoiceAlert(candidate: candidate, chooseAgain: chooseAgain))
    }
}

private struct FolderChoiceAlert: ViewModifier {
    @Environment(AppModel.self) private var model
    @Binding var candidate: URL?
    var chooseAgain: () -> Void

    func body(content: Content) -> some View {
        content.alert("This folder isn't Pages › Ferry",
                      isPresented: Binding(get: { candidate != nil }, set: { if !$0 { candidate = nil } })) {
            Button("Use Anyway") {
                if let url = candidate { model.chooseFolder(url) }
                candidate = nil
            }
            Button("Choose Again") {
                candidate = nil
                // the picker can only open once the alert has gone
                Task {
                    try? await Task.sleep(for: .milliseconds(450))
                    chooseAgain()
                }
            }
        } message: {
            Text("Wi-Fi sync will work, but the cable can't reach it. Use it anyway?")
        }
    }
}
