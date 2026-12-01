import SwiftUI

@main
struct FerryApp: App {
    @State private var model = AppModel()
    @Environment(\.scenePhase) private var phase

    var body: some Scene {
        WindowGroup {
            Group {
                if model.folderAccess == .notChosen {
                    FolderSetupView()
                } else {
                    NavigationStack {
                        FolderView()
                    }
                }
            }
            .environment(model)
            .tint(Color.ferry)
            // ferry://sync, for Shortcuts automations
            .onOpenURL { url in
                if url.host() == "sync" { Task { await model.sync() } }
            }
        }
        .onChange(of: phase) { _, phase in
            switch phase {
            case .active:
                model.reload()
                model.watchCable()
                model.watchPC()
                Task { await model.sync() }
            case .background:
                model.stopWatchingCable()
                model.scheduleRefresh()
            default:
                break
            }
        }
        .backgroundTask(.appRefresh(AppModel.refreshTaskID)) {
            await model.sync()
            await model.scheduleRefresh()
        }
    }
}
