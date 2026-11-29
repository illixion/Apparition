import RAVEUI
import SwiftUI

/// The main window's tabs: in RAVEUI's ornament tab bar on visionOS, a TabView elsewhere.
enum AppTab: String, CaseIterable {
    case library = "Library"
    case browse = "Browse"
    case developer = "Developer"
    case tools = "Tools"
    case setup = "Setup"
    case settings = "Settings"
    case diagnostics = "Diagnostics"

    /// The tab's title as shown; `rawValue` stays English for state and accessibility.
    var localizedTitle: LocalizedStringResource {
        switch self {
        case .library: LocalizedStringResource("Library", comment: "Tab title: the installed apps")
        case .browse: LocalizedStringResource("Browse", comment: "Tab title: apps from sources to install")
        case .developer: LocalizedStringResource("Developer", comment: "Tab title: the build service and projects")
        case .tools: LocalizedStringResource("Tools", comment: "Tab title: device tools (processes, console, location)")
        case .setup: LocalizedStringResource("Setup", comment: "Tab title: first-run setup steps")
        case .settings: LocalizedStringResource("Settings", comment: "Tab title")
        case .diagnostics: LocalizedStringResource("Diagnostics", comment: "Tab title: connection diagnostics")
        }
    }

    var systemImage: String {
        switch self {
        case .library: "square.grid.2x2"
        case .browse: "magnifyingglass"
        case .developer: "hammer"
        case .tools: "wrench.and.screwdriver"
        case .setup: "checklist"
        case .settings: "gearshape"
        case .diagnostics: "stethoscope"
        }
    }

}

#if os(visionOS)
extension AppTab: RAVETabItem {
    /// Pinned to the case name, not the display title.
    var accessibilityIdentifier: String { RAVEA11y.tab(String(describing: self)) }
}
#endif

/// The main window: one screen per tab, the tab bar below it, and what's running beside the tabs.
struct RootView: View {
    static let setupFinishedKey = "setupFinished"
    static let showDiagnosticsKey = "showDiagnostics"

    let model: ProbeModel
    let account: AccountModel
    let library: LibraryModel
    let companions: CompanionFinder
    let debugAccess: DebugAccessModel
    /// The build service, which project each app belongs to, and installing a project's build here.
    @State private var developer: DeveloperModel
    /// The Developer tab's navigation: a project opens its page, on a tab.
    @State private var developerPath: [DeveloperRoute] = []
    /// The Tools tab's process controls, monitoring sessions, simulated location and console.
    @State private var tools: DeviceToolsModel

    @AppStorage(RootView.showDiagnosticsKey) private var showDiagnostics = false
    @AppStorage(RootView.setupFinishedKey) private var setupFinished = false
    /// Setup was asked for ("Run Setup Again", a prompt to pair or sign in): its tab stays until
    /// Setup is left with Finish or Go to Library, even when everything is already done.
    @State private var setupRequested = false
    /// Opens on the Library once setup is complete, on Setup on first run or while anything
    /// is missing (whether or not Setup was dismissed with Finish Later).
    @State private var tab: AppTab
    @Environment(\.scenePhase) private var scenePhase
    #if os(visionOS)
    @Environment(\.openWindow) private var openWindow
    #endif

    init(model: ProbeModel, account: AccountModel, library: LibraryModel, companions: CompanionFinder,
         debugAccess: DebugAccessModel) {
        self.model = model
        self.account = account
        self.library = library
        self.companions = companions
        self.debugAccess = debugAccess
        _developer = State(initialValue: DeveloperModel(service: BuildService(), library: library, probe: model))
        _tools = State(initialValue: DeviceToolsModel(probe: model))
        _tab = State(initialValue: SetupStatus.opensOnLibrary(model: model, account: account) ? .library : .setup)
        _setupHidden = State(initialValue: SetupStatus.opensOnLibrary(model: model, account: account))
    }

    /// Setup has its tab until it's complete, and again whenever something in it breaks (the
    /// pairing is rejected, say) or it's asked for. It stays while it's the tab on screen, so
    /// the last step finishing doesn't take it away before "All set" is read.
    private var setupWantsHiding: Bool {
        !setupRequested && tab != .setup && SetupStatus.opensOnLibrary(model: model, account: account)
    }

    /// Whether the Setup tab is out of the tab bar now. It follows `setupWantsHiding`, but never
    /// changes while the tab on screen comes after it (Settings, Diagnostics): taking a tab out
    /// from in front of the selected one made the TabView rebuild that tab, which popped
    /// Settings' pushed page and once left the tab empty. It catches up when the person leaves.
    @State private var setupHidden: Bool

    private func syncSetupTab() {
        guard setupHidden != setupWantsHiding, tab != .settings, tab != .diagnostics else { return }
        setupHidden = setupWantsHiding
    }

    private var visibleTabs: [AppTab] {
        #if os(iOS)
        // An iPhone's tab bar holds five tabs and folds the rest under More, which would put Setup
        // there on first run: Tools, which needs what Setup sets up, waits until Setup's tab goes.
        let toolsShown = setupHidden
        #else
        let toolsShown = true
        #endif
        return AppTab.allCases.filter {
            ($0 != .diagnostics || showDiagnostics) && ($0 != .setup || !setupHidden) && ($0 != .tools || toolsShown)
        }
    }

    private func openSetup() {
        setupRequested = true
        tab = .setup
    }

    var body: some View {
        tabs
            .onChange(of: setupWantsHiding) { syncSetupTab() }
            .onChange(of: tab) { syncSetupTab() }
            .onChange(of: showDiagnostics) { _, shown in
                if !shown && tab == .diagnostics { tab = .settings }
            }
            .onAppear { model.startBrowsing() }
            // Tell the build service Apparition is open here, so it lets this device install its own
            // builds and keeps the Xcode tunnel for when Apparition is closed.
            .task(id: scenePhase == .active) {
                guard scenePhase == .active else { return }
                await developer.keepPresent(while: { scenePhase == .active })
            }
            // Certificates and profiles: put in Files > Apparition > Signing, or shared or opened here.
            .onChange(of: scenePhase, initial: true) { _, phase in
                if phase == .active { Task { await library.signing.scanInbox() } }
            }
            .onOpenURL { url in
                if let request = LibraryModel.jitRequest(url) {
                    model.refreshPairing()
                    if model.pairingProblem == .missing {
                        // Nothing to connect with: say so, instead of asking or "debugging".
                        model.jitFailure = ProbeModel.JITFailure(bundleId: request.bundleId,
                                                                 message: PairingRecord.message(.missing), problem: .missing)
                    } else if !request.needsAsking(managed: library.isManaged(request.bundleId)) {
                        attach(request)
                    } else {
                        library.pendingJITRequest = request
                        #if os(visionOS)
                        if !Self.jitInAlerts { openWindow(id: JITRequestScene.windowID) }
                        #endif
                    }
                } else if let source = LibraryModel.sourceLink(url) {
                    library.linkedSource = source
                    tab = .browse
                } else if LibraryModel.isAppFile(url) {
                    // An .ipa or .deb from Files or Safari's share sheet: the library offers to install it.
                    tab = .library
                    Task { await library.receiveAppFile(url) }
                } else {
                    Task { await library.signing.receive(url) }
                }
            }
            #if os(visionOS)
            // A request that couldn't be served: the JIT request window says why, or the alert below.
            .onChange(of: model.jitFailure?.id) { _, failure in
                if failure != nil, !Self.jitInAlerts { openWindow(id: JITRequestScene.windowID) }
            }
            #endif
            .modifier(JITAlerts(model: model, library: library, openSetup: openSetup, attach: attach))
            .panel(isPresented: Binding(get: { library.incoming != nil }, set: {
                if !$0 {
                    guard !library.busy else { return }
                    if library.installReview != nil { library.finishInstallReview(nil) }
                    library.discardIncoming()
                }
            })) {
                IncomingAppSheet(library: library) { tab = .library }
            }
            .panel(isPresented: Binding(get: { library.signerChoice != nil }, set: { if !$0 { library.cancelSignerChoice() } })) {
                if let choice = library.signerChoice {
                    InstallSignerSheet(library: library, choice: choice)
                }
            }
            .panel(isPresented: Binding(get: { library.incoming == nil && library.installReview != nil }, set: { if !$0 { library.finishInstallReview(nil) } })) {
                if let review = library.installReview {
                    InstallReviewView(library: library, review: review)
                }
            }
            .panel(isPresented: Binding(get: { library.signing.hasIncoming }, set: { if !$0 { library.signing.dismissIncoming() } })) {
                IncomingSigningSheet(signing: library.signing)
            }
            // A sign-in started away from Setup (an install, a refresh) asks for its 2FA code here,
            // unless the screen it started from shows the prompt itself. Closing the sheet cancels it.
            .panel(isPresented: Binding(get: { account.twoFactor != nil && account.twoFactorHosts == 0 },
                                        set: { if !$0, account.twoFactor != nil { account.answerTwoFactor("abort") } })) {
                TwoFactorSheet(account: account)
            }
            .panel(isPresented: Binding(get: { model.pinRequested },
                                        set: { if !$0, model.pinRequested { model.cancelPin() } })) {
                DevicePairingPinSheet(model: model)
            }
            #if !APPARITION_RELEASE
            .onChange(of: DebugScreens.shared.tab) { _, wanted in
                guard let wanted else { return }
                tab = wanted
                DebugScreens.shared.tab = nil
            }
            .panel(isPresented: Binding(get: { DebugScreens.shared.panel != nil }, set: { if !$0 { DebugScreens.shared.panel = nil } })) {
                debugPanel
            }
            #endif
    }

    #if !APPARITION_RELEASE
    /// What `showScreen` asked for, as the buttons that open it present it.
    @ViewBuilder
    private var debugPanel: some View {
        let close = { DebugScreens.shared.panel = nil }
        switch DebugScreens.shared.panel {
        case .getSigning:
            ReceiveSigningSheet(signing: library.signing, email: account.email ?? account.lastAppleID) { _ in close() }
        case .shareSigning:
            ShareSigningSheet(signing: library.signing, account: account, email: account.email ?? account.lastAppleID ?? "", teamId: account.team?.id, onDone: close)
        case .certificates:
            NavigationStack {
                DeveloperSlotsView(account: account, library: library, onSignIn: close)
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) { Button("Done", action: close) }
                    }
            }
        case nil:
            EmptyView()
        }
    }
    #endif

    /// Whether JIT requests and failures ask in an alert: on iPhone, iPad and Apple TV, and on a
    /// headset before visionOS 26, which has no `Window` for `JITRequestWindow` (a confirmation
    /// dialog there is a popover that can land out of reach, but an alert is centered).
    static var jitInAlerts: Bool {
        #if os(visionOS)
        if #available(visionOS 26.0, *) { return false }
        #endif
        return true
    }

    private func attach(_ request: LibraryModel.JITRequest) {
        Task { await model.answerJIT(request) }
    }

    #if os(visionOS)
    private var tabs: some View {
        screen(tab)
            .id(tab)
            .transition(.opacity)
            .animation(.smooth(duration: 0.25), value: tab)
            .ornament(attachmentAnchor: .scene(.bottomFront), contentAlignment: .top) {
                RAVETabBar(tabs: visibleTabs, selection: $tab) {
                    activity
                }
            }
    }
    #else
    private var tabs: some View {
        TabView(selection: $tab) {
            ForEach(visibleTabs, id: \.self) { item in
                // `.tabItem` rather than iOS 18's `Tab`, for the iOS 17 floor.
                screen(item)
                    .tabItem { Label { Text(item.localizedTitle) } icon: { Image(systemName: item.systemImage) } }
                    .tag(item)
            }
        }
        #if os(iOS)
        .modifier(ActivityAccessory(active: activityText != nil || !model.jitSessions.isEmpty || tools.location.running
                                    || tools.activityRunning || tools.networkRunning || tools.conditionRunning) { activity })
        #endif
    }
    #endif

    @ViewBuilder
    private func screen(_ shown: AppTab) -> some View {
            switch shown {
            case .library:
                LibraryView(model: model, account: account, library: library,
                            developer: developer,
                            onDeveloper: { developerPath = []; tab = .developer },
                            onOpenProject: { project, section in developerPath = [DeveloperRoute(project: project, tab: section)]; tab = .developer },
                            onBrowse: { tab = .browse }, onSetup: openSetup)
            case .browse:
                BrowseView(model: model, account: account, library: library, onSetup: openSetup)
            case .developer:
                DeveloperView(developer: developer, library: library, path: $developerPath)
            case .tools:
                ToolsView(model: model, account: account, tools: tools, onSetup: openSetup)
            case .setup:
                SetupView(model: model, account: account, companions: companions) {
                    setupFinished = true
                    setupRequested = false
                    tab = .library
                }
            case .settings:
                SettingsView(model: model, account: account, library: library, companions: companions,
                             debugAccess: debugAccess, onSetup: openSetup)
            case .diagnostics:
                DiagnosticsView(model: model, account: account, library: library, companions: companions)
            }
    }

    /// Long work (a refresh, a sign-in, a tunnel) shown past the tabs, so it's visible from any
    /// tab, and the apps Apparition is debugging, each with a Stop.
    @ViewBuilder
    private var activity: some View {
        if activityText != nil || !model.jitSessions.isEmpty || tools.location.running
            || tools.activityRunning || tools.networkRunning || tools.conditionRunning {
            #if os(visionOS)
            Divider().frame(height: 28)
            #endif
            HStack(spacing: 10) {
                if let text = activityText {
                    ProgressView().controlSize(.small)
                    Text(text)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .frame(maxWidth: 320, alignment: .leading)
                }
                if !model.jitSessions.isEmpty {
                    jitSessions
                }
                if let place = tools.location.place {
                    simulatedLocation(place)
                }
                if tools.activityRunning {
                    Label("Monitoring Activity", systemImage: "gauge.with.dots.needle.67percent")
                        .font(.callout).lineLimit(1)
                    Button(String(localized: "Stop", comment: "Button that stops a running activity (JIT session, monitoring, simulated location)")) { tools.stopActivity() }.buttonStyle(.bordered).controlSize(.small)
                }
                if tools.networkRunning {
                    Label("Monitoring Network", systemImage: "network")
                        .font(.callout).lineLimit(1)
                    Button(String(localized: "Stop", comment: "Button that stops a running activity (JIT session, monitoring, simulated location)")) { tools.stopNetwork() }.buttonStyle(.bordered).controlSize(.small)
                }
                if tools.conditionRunning, let condition = tools.activeCondition {
                    Label(condition, systemImage: "antenna.radiowaves.left.and.right")
                        .font(.callout).lineLimit(1)
                    Button(String(localized: "Stop", comment: "Button that stops a running activity (JIT session, monitoring, simulated location)")) { tools.stopCondition() }.buttonStyle(.bordered).controlSize(.small)
                }
            }
            .padding(.horizontal, 8)
            .transition(.opacity)
        }
    }

    /// The simulated location and a Stop that puts the real one back.
    @ViewBuilder
    private func simulatedLocation(_ place: SimulatedPlace) -> some View {
        Label { Text("At \(place.name)", comment: "The simulated location in the activity bar: the place's name") } icon: { Image(systemName: "location.fill") }
            .font(.callout)
            .lineLimit(1)
            .frame(maxWidth: 220, alignment: .leading)
        Button(String(localized: "Stop", comment: "Button that stops a running activity (JIT session, monitoring, simulated location)"), role: .destructive) { tools.stopLocation() }
            .buttonStyle(.bordered)
            .controlSize(.small)
            .accessibilityIdentifier("stopLocation")
    }

    /// "Debugging Madeira" and a Stop for it; with several apps, Stop asks which.
    @ViewBuilder
    private var jitSessions: some View {
        let sessions = model.jitSessions.sorted()
        Label(sessions.count == 1 ? "Debugging \(library.displayName(of: sessions[0]))" : "Debugging \(sessions.count) apps",
              systemImage: "bolt.fill")
            .font(.callout)
            .lineLimit(1)
            .accessibilityIdentifier("jitSession")
        if sessions.count == 1 {
            Button(String(localized: "Stop", comment: "Button that stops a running activity (JIT session, monitoring, simulated location)"), role: .destructive) { model.stopJIT(bundleId: sessions[0]) }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .accessibilityIdentifier("stopJIT")
        } else {
            Menu(String(localized: "Stop", comment: "Button that stops a running activity (JIT session, monitoring, simulated location)")) {
                ForEach(sessions, id: \.self) { bundleId in
                    Button(library.displayName(of: bundleId), role: .destructive) { model.stopJIT(bundleId: bundleId) }
                }
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
            .accessibilityIdentifier("stopJIT")
        }
    }

    private var activityText: String? {
        if library.busy { return library.status ?? String(localized: "Working…", comment: "Activity bar: Apparition is busy") }
        if account.busy {
            return account.twoFactor != nil ? String(localized: "Waiting for the 2FA code", comment: "Activity bar during sign-in")
                : (account.downloadProgress ?? String(localized: "Signing in…", comment: "Activity bar"))
        }
        if model.busy {
            switch model.latestAttempt(model.attempts.first?.action ?? "")?.action {
            case "pair": return model.pinRequested ? String(localized: "Waiting for the pairing code", comment: "Activity bar while pairing with the device")
                : String(localized: "Pairing…", comment: "Activity bar: pairing with this device")
            case "install": return String(localized: "Installing…", comment: "Activity bar")
            default: return String(localized: "Talking to the \(ThisDevice.noun)…", comment: "Activity bar: Apparition is working with this device's services; the argument is iPhone, iPad, Apple TV or headset")
            }
        }
        return nil
    }
}

#if os(iOS)
/// Long work shown above the tab bar, where iOS 26.1 can hide the accessory while idle.
private struct ActivityAccessory<Accessory: View>: ViewModifier {
    let active: Bool
    @ViewBuilder let accessory: () -> Accessory

    func body(content: Content) -> some View {
        if #available(iOS 26.1, *) {
            content.tabViewBottomAccessory(isEnabled: active) { accessory() }
        } else {
            // No accessory before 26.1: a bar above the tab bar instead.
            content.safeAreaInset(edge: .bottom) {
                if active {
                    accessory()
                        .padding(.vertical, 8)
                        .frame(maxWidth: .infinity)
                        .background(.bar)
                }
            }
        }
    }
}
#endif

/// The JIT request and failure alerts (see `RootView.jitInAlerts`), apart from the body so its
/// modifier chain still type-checks in reasonable time.
private struct JITAlerts: ViewModifier {
    let model: ProbeModel
    let library: LibraryModel
    let openSetup: () -> Void
    let attach: (LibraryModel.JITRequest) -> Void

    func body(content: Content) -> some View {
        content
            .overlay(alignment: .top) {
                if model.diskImageDownload == .downloading {
                    Label("Downloading the Developer Disk Image…", systemImage: "arrow.down.circle")
                        .padding(.horizontal, 16).padding(.vertical, 10)
                        .background(.regularMaterial, in: Capsule())
                        .padding(.top, 8)
                        .transition(.opacity)
                }
            }
            .alert(model.jitFailure.map { String(localized: "Can't Enable JIT for \(library.displayName(of: $0.bundleId))", comment: "Alert title; the argument is the app's name") } ?? "",
                   isPresented: Binding(get: { RootView.jitInAlerts && model.jitFailure != nil }, set: { if !$0 { model.jitFailure = nil } }),
                   presenting: model.jitFailure) { failure in
                if failure.problem != nil {
                    Button("Open Setup") { openSetup() }
                }
                #if os(iOS)
                if failure.message.contains(DeveloperDiskImage.marker) {
                    Button("Download and Enable JIT") {
                        Task { await model.downloadDiskImage(for: failure) }
                    }
                }
                #endif
                Button("OK", role: .cancel) {}
            } message: { failure in
                Text(failure.message)
            }
            .alert("Enable JIT for \(library.pendingJITRequest.map { library.displayName(of: $0.bundleId) } ?? "")?",
                   isPresented: Binding(get: { RootView.jitInAlerts && library.pendingJITRequest != nil }, set: { if !$0 { library.pendingJITRequest = nil } }),
                   presenting: library.pendingJITRequest) { request in
                Button("Enable JIT") { attach(request) }
                Button("Cancel", role: .cancel) {}
            } message: { request in
                Text(LibraryModel.JITRequest.message(request, managed: library.isManaged(request.bundleId)))
            }
    }
}
