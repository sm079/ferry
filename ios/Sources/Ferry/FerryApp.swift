import SwiftUI

@main
struct FerryApp: App {
    @State private var model = AppModel()
    @Environment(\.scenePhase) private var phase

    var body: some Scene {
        WindowGroup {
            NavigationStack {
                FolderView(path: "")
                    .navigationDestination(for: String.self) { FolderView(path: $0) }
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
                Task { await model.sync() }
            case .background:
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
