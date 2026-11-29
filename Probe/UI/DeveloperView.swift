import SwiftUI

/// The sections of the Developer screen, the same four the desktop app has.
enum DeveloperSection: String, CaseIterable, Identifiable {
    case projects = "Projects"
    case activity = "Activity"
    case reports = "Reports"
    case service = "Service"
    var id: String { rawValue }

    /// The segment's title as shown; `rawValue` stays English.
    var localizedTitle: LocalizedStringResource {
        switch self {
        case .projects: LocalizedStringResource("Projects", comment: "Developer screen segment: the build service's projects")
        case .activity: LocalizedStringResource("Activity", comment: "Developer screen segment: the build queue")
        case .reports: LocalizedStringResource("Reports", comment: "Developer screen segment: crash logs and traces")
        case .service: LocalizedStringResource("Service", comment: "Developer screen segment: the connection to the Mac's build service")
        }
    }
}

/// Where your own projects live: a Mac running Apparition Store builds them, installs them on your
/// devices and collects their crash logs and traces. Before connecting this explains what that
/// is and how to set it up; once connected it shows the projects (each opens its own page),
/// the build queue, reports grouped by app, and the connection itself.
/// A project's page, and the tab to open it on.
struct DeveloperRoute: Hashable {
    var project: String
    var tab: ProjectTab = .overview
}

struct DeveloperView: View {
    let developer: DeveloperModel
    let library: LibraryModel
    /// Projects' pages, so the Library can open one (on a tab).
    @Binding var path: [DeveloperRoute]
    @State private var section: DeveloperSection = .projects
    @State private var resigning: ResignTarget?
    @Environment(\.scenePhase) private var scenePhase

    private var service: BuildService { developer.service }

    var body: some View {
        NavigationStack(path: $path) {
            Group {
                if service.connected { connected }
                else if service.isRestoring { ProgressView("Connecting to the build service…").frame(maxWidth: .infinity, maxHeight: .infinity) }
                else { DeveloperConnectView(service: service) }
            }
            .navigationTitle("Developer")
            .navigationDestination(for: DeveloperRoute.self) { route in
                ProjectDetailView(developer: developer, library: library, name: route.project, resigning: $resigning,
                                  initialTab: route.tab)
            }
            .toolbar {
                if service.connected { Button { Task { await service.refresh() } } label: { Label { Text("Reload", comment: "Button: reload this list") } icon: { Image(systemName: "arrow.clockwise") } } }
            }
        }
        .sheet(item: $resigning) { ResignSheet(service: service, target: $0) }
        .task { await service.restoreConnection() }
        .task(id: service.connected && scenePhase == .active) {
            while service.connected && scenePhase == .active && !Task.isCancelled {
                await service.refresh()
                try? await Task.sleep(for: .seconds(5))
            }
        }
    }

    private var connected: some View {
        VStack(spacing: 0) {
            Picker("Section", selection: $section) {
                ForEach(DeveloperSection.allCases) { item in title(item).tag(item) }
            }
            .pickerStyle(.segmented)
            .padding(.horizontal, 24)
            .padding(.vertical, 12)
            .accessibilityIdentifier("developerSection")
            switch section {
            case .projects: projects
            case .activity: DeveloperActivityView(service: service)
            case .reports: Form { DeveloperReportsList(service: service, bundleIds: nil) }
            case .service: DeveloperServiceView(service: service)
            }
        }
    }

    private func title(_ item: DeveloperSection) -> Text {
        switch item {
        case .activity:
            let running = (service.state?.builds ?? []).filter(\.active).count
            return running > 0 ? Text("Activity · \(running)", comment: "Developer screen segment with how many builds are running") : Text(item.localizedTitle)
        case .reports:
            let total = service.crashLogs.count + service.traces.count
            return total > 0 ? Text("Reports · \(total)", comment: "Developer screen segment with how many crash logs and traces there are") : Text(item.localizedTitle)
        default: return Text(item.localizedTitle)
        }
    }

    private var projects: some View {
        Form {
            if service.state == nil {
                Section { HStack(spacing: 12) { ProgressView(); Text("Loading projects…").foregroundStyle(.secondary) } }
            }
            if !service.message.isEmpty {
                Section { Text(service.message).accessibilityIdentifier("buildServiceStatus") }
            }
            Section {
                ForEach(service.state?.repos ?? []) { project in
                    NavigationLink(value: DeveloperRoute(project: project.name)) { ProjectRow(service: service, project: project) }
                }
                if service.state?.repos.isEmpty == true {
                    Text("No projects yet. Register one from Apparition on the Mac, or add it to Apparition Store's config.json.")
                        .foregroundStyle(.secondary)
                }
            } header: {
                Text("Projects")
            } footer: {
                Text("Each project lists the devices it installs on. Open one to build, install, re-sign or read its reports.")
            }
            let sent = service.sentBuilds
            if !sent.isEmpty {
                Section {
                    ForEach(sent) { build in SentBuildRow(developer: developer, build: build) }
                } header: {
                    Text("Sent from your computers")
                } footer: {
                    Text("Apps built on another computer and sent to the Mac with apparition deploy. Install signs them here, with this \(ThisDevice.noun)'s own signing.")
                }
            }
        }
    }
}

/// A build another computer sent: what it is, where it came from, and Install.
private struct SentBuildRow: View {
    let developer: DeveloperModel
    let build: BuildService.Artifact

    var body: some View {
        let phase = developer.sentPhase(build)
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(build.app.name ?? build.app.bundleId).font(.headline)
                    Text(detail).font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                if phase?.isWorking == true {
                    ProgressView()
                } else {
                    Button("Install") { Task { await developer.installSent(build) } }
                        .buttonStyle(.bordered)
                        .accessibilityIdentifier("installSent-\(build.app.bundleId)")
                }
            }
            switch phase {
            case .done(let message)?: Text(message).font(.caption).foregroundStyle(.green)
            case .failed(let reason, _)?: Text(reason).font(.caption).foregroundStyle(.red)
            default: EmptyView()
            }
        }
    }

    private var detail: String {
        var parts: [String] = []
        if let version = build.app.version { parts.append(build.app.build.map { "\(version) (\($0))" } ?? version) }
        if let computer = build.origin?.computer {
            parts.append(String(localized: "from \(computer)", comment: "A build sent from another computer: which computer, in a list joined by ·"))
        }
        if let device = build.origin?.device {
            parts.append(String(localized: "for \(device)", comment: "A build sent from another computer: the device it was built for, in a list joined by ·"))
        }
        return parts.joined(separator: " · ")
    }
}

/// A project in the list: its checkout, and one line per target saying what is installed there.
private struct ProjectRow: View {
    let service: BuildService
    let project: BuildService.Project

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline) {
                Text(project.name).font(.headline)
                if let label = project.gitLabel { Text(label).font(.caption.monospaced()).foregroundStyle(.secondary) }
            }
            ForEach(project.platforms, id: \.self) { target in
                HStack(alignment: .top, spacing: 9) {
                    Circle()
                        .fill(statusColor(for: target))
                        .frame(width: 9, height: 9)
                        .padding(.top, 5)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("\(target.device) · \(target.platform)")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.primary)
                        Text(service.installSummary(project: project, target: target))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(2)
                    }
                }
            }
            if let job = service.jobs(for: project).first {
                Text(verbatim: "\(job.kind) #\(job.id) · \(job.status)").font(.caption).foregroundStyle(job.active ? .orange : .secondary)
            }
        }
        .padding(.vertical, 6)
    }

    private func statusColor(for target: BuildService.Target) -> Color {
        guard let install = service.install(for: target) else { return .gray }
        guard let head = project.git?.commit, !head.isEmpty else { return .blue }
        if install.branch == project.git?.branch, install.commit == head { return .green }
        if install.branch == project.git?.branch { return .orange }
        return .purple
    }
}

/// The build queue: running and queued first, then recent ones, each with its log.
private struct DeveloperActivityView: View {
    let service: BuildService
    @State private var showAll = false

    var body: some View {
        let jobs = service.state?.builds ?? []
        let active = jobs.filter(\.active)
        let finished = jobs.filter { !$0.active }
        Form {
            if !active.isEmpty {
                Section("Running") { ForEach(active) { DeveloperJobRow(service: service, job: $0) } }
            }
            Section {
                ForEach(showAll ? finished : Array(finished.prefix(8))) { DeveloperJobRow(service: service, job: $0) }
                if !showAll && finished.count > 8 {
                    Button("Show \(finished.count - 8) older") { showAll = true }
                }
                if jobs.isEmpty { Text("No builds yet. Start one from a project.").foregroundStyle(.secondary) }
            } header: {
                Text("Recent", comment: "Developer screen, Activity: header of the recently finished builds")
            } footer: {
                Text("Builds for one project run one at a time.")
            }
            if !service.detail.isEmpty {
                Section("Log") { DeveloperLogText(text: service.detail) }
            }
        }
    }
}

struct DeveloperJobRow: View {
    let service: BuildService
    let job: BuildService.Job

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline) {
                Text(verbatim: "\(job.kind) #\(job.id)").font(.headline)
                Text(job.status.capitalized).font(.caption.weight(.semibold))
                    .foregroundStyle(job.active ? .orange : job.status == "success" ? .green : job.status == "failed" ? .red : .secondary)
            }
            Text([job.repo, job.platform, job.device, job.commit.map { "\(job.builtBranch ?? "")@\($0)" }].compactMap { $0 }.joined(separator: " · "))
                .font(.callout).foregroundStyle(.secondary)
            if let error = job.error { Text(error).font(.footnote).foregroundStyle(.red) }
            HStack {
                Button("Read log") { Task { await service.log(job) } }
                if job.cancellable { Button("Cancel", role: .destructive) { Task { await service.cancel(job) } } }
            }
            .buttonStyle(.bordered)
        }
        .padding(.vertical, 4)
    }
}

struct DeveloperLogText: View {
    let text: String
    var body: some View {
        Text(text).font(.system(.caption, design: .monospaced))
            #if !os(tvOS)
            .textSelection(.enabled)
            #endif
    }
}

/// Crash logs and traces, one section per app; `bundleIds` limits it to a project's apps.
struct DeveloperReportsList: View {
    let service: BuildService
    let bundleIds: Set<String>?

    private var apps: [(bundleId: String, name: String)] {
        var seen: [String: String] = [:]
        for crash in service.crashLogs where bundleIds?.contains(crash.bundleId) ?? true { seen[crash.bundleId] = seen[crash.bundleId] ?? crash.appName ?? crash.bundleId }
        for trace in service.traces where bundleIds?.contains(trace.app.bundleId) ?? true { seen[trace.app.bundleId] = seen[trace.app.bundleId] ?? trace.app.name ?? trace.app.bundleId }
        return seen.map { ($0.key, $0.value) }.sorted { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
    }

    var body: some View {
        if apps.isEmpty {
            if bundleIds == nil {
                Section { Text("No reports yet. Crash logs are pulled from your devices, and apps that link DebugTrace upload traces.").foregroundStyle(.secondary) }
            }
        } else {
            ForEach(apps, id: \.bundleId) { app in
                Section("Reports · \(app.name)") { reports(app.bundleId) }
            }
        }
    }

    @ViewBuilder
    private func reports(_ bundleId: String) -> some View {
        ForEach(service.crashLogs.filter { $0.bundleId == bundleId }) { crash in
            VStack(alignment: .leading, spacing: 6) {
                Text(crash.exception ?? String(localized: "Crash report", comment: "A crash log with no exception name"))
                Text(verbatim: "\(crash.device ?? String(localized: "Device", comment: "A crash log's device, when it isn't known")) · \(crash.build ?? String(localized: "unknown build", comment: "A report's build, when it isn't known"))")
                    .font(.caption).foregroundStyle(.secondary)
                if crash.symbolicated != nil {
                    Button(service.reportDetailID == "crash:\(crash.id)" ? "Hide report" : "Read symbolicated report") {
                        Task { await service.readCrash(crash) }
                    }
                }
            }
        }
        ForEach(service.traces.filter { $0.app.bundleId == bundleId }) { trace in
            VStack(alignment: .leading, spacing: 6) {
                Text("Trace · \(trace.build?.buildId ?? trace.app.build ?? String(localized: "unknown build", comment: "A report's build, when it isn't known"))",
                     comment: "A debug trace in the reports list, with its build")
                ForEach(trace.files.filter { [".txt", ".log", ".json", ".md"].contains("." + URL(fileURLWithPath: $0.path).pathExtension.lowercased()) }) { file in
                    let reportID = "trace:\(trace.id):\(file.path)"
                    Button(service.reportDetailID == reportID ? "Hide \(file.path)" : "Read \(file.path)") {
                        Task { await service.readTraceFile(trace, file: file) }
                    }
                }
            }
        }
        if service.reportDetailOwnerBundleId == bundleId, !service.reportDetail.isEmpty {
            if service.reportDetail.contains("? +0x") {
                Note(text: "Some frames are address-only because this report doesn't identify them as symbols from the app binary. The Apparition Store has symbols for kept builds, but they can't resolve frames the crash log attributes to other binaries.", kind: .info)
            }
            Text(service.reportDetail)
                .font(.system(.caption, design: .monospaced))
                .lineLimit(30)
                #if !os(tvOS)
                .textSelection(.enabled)
                #endif
        }
    }
}

/// The connection, the devices the Mac can install to, and what Apparition Store is.
private struct DeveloperServiceView: View {
    @Bindable var service: BuildService

    var body: some View {
        Form {
            Section("Mac build service") {
                LabeledContent("Connected to", value: service.state?.host ?? service.address)
                Toggle("Remember password on this device", isOn: $service.rememberPassword)
                Button("Disconnect", role: .destructive) { Task { await service.disconnect() } }
            }
            Section {
                ForEach(service.state?.devices?.list ?? []) { device in
                    LabeledContent(device.name, value: [device.model,
                                                        device.reachable ? String(localized: "reachable", comment: "A device the Mac can install to is reachable now")
                                                                         : String(localized: "not reachable", comment: "A device the Mac can install to isn't reachable now")]
                        .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · "))
                }
                if service.state?.devices?.list.isEmpty ?? true {
                    Text("No devices yet. Pair one with the Mac in Xcode.").foregroundStyle(.secondary)
                }
            } header: {
                Text("Devices the Mac installs to")
            } footer: {
                Text("Simulators are not listed.")
            }
            StoreAbout()
        }
    }
}

/// Before connecting: what Apparition Store is, how to set it up, and the connection form.
private struct DeveloperConnectView: View {
    @Bindable var service: BuildService
    @State private var password = ""

    var body: some View {
        Form {
            StoreAbout(steps: true)
            Section("Connect") {
                TextField(text: $service.address) { Text(verbatim: "https://your-mac.example.com") }
                    .textContentType(.URL)
                    .autocorrectionDisabled()
                SecureField("Service password", text: $password)
                Button("Connect") {
                    let value = password
                    password = ""
                    Task {
                        if value.isEmpty { await service.connectWithRememberedPassword() }
                        else { await service.connect(password: value) }
                    }
                }
                .disabled(service.busy || (password.isEmpty && !service.hasRememberedPassword) || service.address.isEmpty)
                Toggle("Remember password on this device", isOn: $service.rememberPassword)
                Text("Use the HTTPS address the Mac is reachable at (for example through Tailscale) and the password set with node server.js set-password. Remembered passwords stay in this device's Keychain; Disconnect forgets it.")
                    .font(.footnote).foregroundStyle(.secondary)
                if !service.message.isEmpty { Text(service.message).accessibilityIdentifier("buildServiceStatus") }
            }
        }
    }
}

/// Apparition Store in a few sentences, with where to get it.
private struct StoreAbout: View {
    var steps = false
    static let repository = URL(string: "https://github.com/illixion/Apparition/tree/main/store")!

    var body: some View {
        Section {
            Text("The Developer tools work with Apparition Store, an open-source build service you run on your own Mac. It builds your Xcode projects with your developer certificate, installs them on devices paired with the Mac, keeps every signed build, and collects crash logs and debug traces. From here you can start builds, install kept builds on this \(ThisDevice.noun), re-sign apps with another profile and read their reports.")
            if steps {
                Text("1. Get Apparition Store from GitHub and follow its README. It needs Xcode, Node 18 and a paid developer certificate with a development profile.")
                Text("2. Set a service password on the Mac: node server.js set-password.")
                Text("3. Start it, make it reachable over HTTPS (Tailscale Serve works), and connect below.")
            }
            #if os(tvOS)
            Text(verbatim: "Apparition Store: github.com/illixion/Apparition/tree/main/store").foregroundStyle(.secondary)
            #else
            Link(destination: Self.repository) { Label("Apparition Store on GitHub", systemImage: "arrow.up.right.square") }
            #endif
        } header: {
            Text(steps ? "Get started" : "About Apparition Store")
        }
    }
}

extension BuildService.Project {
    /// "main@abc1234", with a note naming what is uncommitted in the checkout
    /// ("· uncommitted: Sources/App.swift and 2 more").
    var gitLabel: String? {
        guard let commit = git?.commit, !commit.isEmpty else { return nil }
        let label = "\(git?.branch ?? "")@\(commit)"
        return git?.dirty == true ? "\(label) · \(uncommittedNote)" : label
    }

    private var uncommittedNote: String {
        let lines = git?.changes ?? []
        guard let first = lines.first else { return String(localized: "uncommitted changes", comment: "A project's checkout has uncommitted changes") }
        let file = first.count > 3 ? String(first.dropFirst(3)) : first
        let others = max(git?.changesTotal ?? lines.count, lines.count) - 1
        return others > 0
            ? String(localized: "uncommitted: \(file) and \(others) more", comment: "A project's checkout: the first uncommitted file and how many others")
            : String(localized: "uncommitted: \(file)", comment: "A project's checkout: its one uncommitted file")
    }
}

extension BuildService {
    /// What the service installed for a target, in a few words.
    func installSummary(project: Project, target: Target) -> String {
        guard let install = install(for: target) else {
            return String(localized: "not installed from the Mac yet", comment: "A project target's install summary")
        }
        // Fragments of one summary line, joined by " · ".
        var parts: [String] = []
        if let installed = install.commit ?? install.buildNo ?? install.buildId {
            parts.append(String(localized: "installed \(installed)", comment: "Install summary fragment: the commit or build number installed"))
        } else {
            parts.append(String(localized: "installed a build", comment: "Install summary fragment, when the build isn't known"))
        }
        if install.via == "apparition" {
            parts.append(String(localized: "by Apparition on the device", comment: "Install summary fragment: Apparition on the device did the install"))
        }
        if let resigned = install.resigned {
            parts.append(String(localized: "re-signed with \(resigned)", comment: "Install summary fragment: the profile or identity it was re-signed with"))
        } else if install.confirmed == false {
            parts.append(String(localized: "offered as a download", comment: "Install summary fragment: the build was offered to the device to download"))
        }
        if let head = project.git?.commit, let commit = install.commit, install.branch == project.git?.branch {
            parts.append(commit == head
                         ? String(localized: "up to date", comment: "Install summary fragment: the installed commit is the checkout's")
                         : String(localized: "checkout at \(head)", comment: "Install summary fragment: the checkout's newer commit"))
        }
        if let at = install.at { parts.append(Date(timeIntervalSince1970: at / 1000).relativeToNow) }
        return parts.joined(separator: " · ")
    }
}
