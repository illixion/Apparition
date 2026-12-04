import RAVEUI
import SwiftUI

/// Sources and the apps they offer, with Install. A source is an AltStore/SideStore JSON URL
/// or `github:owner/repo` (the newest release with a matching .ipa or .deb asset).
struct BrowseView: View {
    let model: ProbeModel
    let account: AccountModel
    let library: LibraryModel
    let onSetup: () -> Void

    @State private var addingSource = false
    /// What Add Source opens with: a source from an apparition://source link, or empty.
    @State private var sourceToAdd = ""
    @State private var refreshing = false
    @State private var pendingRemoval: Sources.Source?

    var body: some View {
        NavigationStack {
            Group {
                if library.sources.isEmpty {
                    ContentUnavailableView {
                        Label("No Sources", systemImage: "tray")
                    } description: {
                        Text("Add an AltStore or SideStore source URL, or github:owner/repo for apps published only as release assets (UTM's \(ThisDevice.os) build is github:utmapp/UTM).")
                    } actions: {
                        Button("Add Source") { addingSource = true }
                            .buttonStyle(.borderedProminent)
                    }
                } else {
                    list
                }
            }
            .raveScreenTitle(String(localized: "Browse", comment: "Screen title of the Browse tab: apps from sources"))
            .toolbar {
                ToolbarItemGroup(placement: .primaryAction) {
                    Button {
                        refreshing = true
                        Task { await library.refreshSources(); refreshing = false }
                    } label: {
                        if refreshing { ProgressView() } else { Label("Reload Sources", systemImage: "arrow.clockwise") }
                    }
                    .disabled(refreshing || library.sources.isEmpty)
                    .help("Fetch every source again")
                    Button {
                        addingSource = true
                    } label: {
                        Label("Add Source", systemImage: "plus")
                    }
                    .help("Add a source")
                }
            }
            .panel(isPresented: $addingSource) {
                AddSourceSheet(library: library, initialURL: sourceToAdd)
            }
            .onChange(of: library.linkedSource, initial: true) { _, linked in
                guard let linked else { return }
                library.linkedSource = nil
                sourceToAdd = linked
                addingSource = true
            }
            .onChange(of: addingSource) { _, shown in
                if !shown { sourceToAdd = "" }
            }
        }
    }

    /// What the person has to deal with at the top of Browse; changes when a different notice appears.
    private var attentionKey: String? {
        if library.busy { return nil }
        if let limit = library.appLimit { return "limit:\(limit.appName)" }
        if let choice = library.certificateChoice { return "certificate:\(choice.appName)" }
        if let status = library.status, library.statusIsError, !library.statusIsInline { return "error:\(status)" }
        return nil
    }

    private var list: some View {
        ScrollViewReader { proxy in
        List {
            RAVEScreenHeading(String(localized: "Browse", comment: "Screen title of the Browse tab: apps from sources"))
            if library.busy, let status = library.status {
                Section {
                    HStack(spacing: 12) {
                        ProgressView()
                        Text(status).foregroundStyle(.secondary)
                        Spacer(minLength: 0)
                        StopButton(library: library)
                    }
                    .focusRow()
                }
            } else if let limit = library.appLimit {
                Section {
                    AppLimitView(model: model, library: library, limit: limit)
                        .attentionNotice()
                }
            } else if let choice = library.certificateChoice {
                Section {
                    SharedCertificateView(account: account, library: library, choice: choice)
                        .attentionNotice()
                }
            } else if let status = library.status, library.statusIsError, !library.statusIsInline {
                Section {
                    VStack(alignment: .leading, spacing: 8) {
                        Note(text: status, kind: .error)
                        if DeveloperSlots.isSlotError(status) {
                            SlotErrorActions(account: account, library: library, error: status, onSetup: onSetup)
                        }
                    }
                    .attentionNotice()
                }
            }
            ForEach(library.sources) { source in
                Section {
                    if let error = source.error {
                        Note(text: error, kind: .error)
                    }
                    if !source.apps.isEmpty && source.apps.allSatisfy({ $0.marketplace == true }) {
                        Note(text: "This is an AltStore PAL source: its apps install only through the EU App Marketplace, not by sideloading, so Apparition can't install them.", kind: .info)
                    }
                    if source.apps.isEmpty && source.error == nil {
                        Text(source.fetchedAt == nil ? "Not fetched yet" : "This source lists no apps")
                            .foregroundStyle(.secondary)
                    }
                    ForEach(source.apps) { app in
                        row(app, in: source)
                        if let error = library.installErrors[app.id] {
                            Note(text: error, kind: .error)
                        }
                    }
                } header: {
                    header(source)
                }
            }
        }
        .scrollsToAttention(proxy, key: attentionKey)
        }
    }

    private func header(_ source: Sources.Source) -> some View {
        HStack(alignment: .firstTextBaseline) {
            VStack(alignment: .leading, spacing: 2) {
                Text(source.name ?? source.id)
                    .font(.title3.weight(.semibold))
                    .foregroundStyle(.primary)
                Text(source.id)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            Spacer()
            Button(role: .destructive) {
                pendingRemoval = source
            } label: {
                Label("Remove", systemImage: "trash")
                    .labelStyle(.iconOnly)
            }
            .buttonStyle(.borderless)
            .help("Remove this source")
            .confirmation("Remove \(source.name ?? source.id)?", item: $pendingRemoval, for: source.id) { source in
                Button("Remove Source", role: .destructive) { library.removeSource(source.id) }
            } message: { _ in
                Text("Apps you installed from it stay in your library and keep being refreshed.")
            }
        }
        .focusRow()
        .textCase(nil)
    }

    private func row(_ app: Sources.App, in source: Sources.Source) -> some View {
        let installed = library.installed.first { $0.id == app.id }
        return HStack(spacing: 16) {
            AppIconView(url: app.iconURL.flatMap(URL.init(string:)), name: app.name, size: 56)
            VStack(alignment: .leading, spacing: 4) {
                Text(app.name).font(.headline)
                Text(details(app))
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer()
            if app.marketplace == true {
                Text("EU marketplace only")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            } else {
                installButton(app, source: source, installed: installed)
            }
        }
        .focusRow()
        .padding(.vertical, 6)
    }

    private func details(_ app: Sources.App) -> String {
        var parts = [app.version]
        if let developer = app.developer { parts.append(developer) }
        if let size = app.size { parts.append(ByteCountFormatter.string(fromByteCount: Int64(size), countStyle: .file)) }
        if let minOS = app.minOSVersion {
            parts.append(String(localized: "needs \(minOS)+", comment: "An app's details, in a list joined by ·: the lowest OS version it runs on, e.g. 'needs 17.0+'"))
        }
        return parts.joined(separator: " · ")
    }

    @ViewBuilder
    private func installButton(_ app: Sources.App, source: Sources.Source, installed: LibraryModel.InstalledApp?) -> some View {
        let label: LocalizedStringKey = switch installed {
        case nil: "Install"
        case let record? where record.version != app.version: "Update"
        default: "Reinstall"
        }
        HStack(spacing: 12) {
            if installed?.version == app.version {
                Label("Installed", systemImage: "checkmark.circle.fill")
                    .labelStyle(.iconOnly)
                    .foregroundStyle(.green)
                    .help("Installed")
            }
            let button = Button(label) {
                // Free accounts can't sign app extensions, so they're dropped.
                library.requestInstall(sourceId: source.id, appId: app.id, stripExtensions: installed?.stripExtensions ?? true)
            }
            .disabled(library.busy || model.busy)
            if installed == nil {
                button.buttonStyle(.borderedProminent)
            } else {
                button.buttonStyle(.bordered)
            }
        }
        .focusRow()
    }
}

/// Adding a source: a URL or github:owner/repo, plus the release-asset options github: takes.
struct AddSourceSheet: View {
    let library: LibraryModel
    @Environment(\.dismiss) private var dismiss
    @State private var url: String

    init(library: LibraryModel, initialURL: String = "") {
        self.library = library
        _url = State(initialValue: initialURL)
    }
    @State private var assetPattern = ThisDevice.utmAssetPattern
    @State private var prereleases = true
    @State private var adding = false
    @State private var account = GitHubAccount.shared

    private var trimmed: String { url.trimmingCharacters(in: .whitespacesAndNewlines) }
    private var isGitHub: Bool { trimmed.hasPrefix("github:") }
    private var isValid: Bool {
        if isGitHub { return trimmed.dropFirst("github:".count).split(separator: "/").count == 2 }
        return URL(string: trimmed).map { $0.scheme == "https" || $0.scheme == "http" } ?? false
    }

    var body: some View {
        NavigationStack {
            Form {
                RAVEScreenHeading(String(localized: "Add Source", comment: "Title of the sheet that adds an app source"))
                Section {
                    TextField(text: $url) {
                        Text("https://example.com/source.json or github:owner/repo",
                             comment: "Placeholder of the source field: keep the URL and github:owner/repo as they are")
                    }
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .textFieldTapTarget()
                        .onSubmit(add)
                } header: {
                    Text("Source", comment: "Add Source sheet: header of the field for the source's URL (an app source, as in AltStore)")
                } footer: {
                    Text("An AltStore or SideStore source URL, or github: followed by a repository for apps published only as GitHub release assets.")
                }
                if isGitHub {
                    Section {
                        TextField("Asset name contains", text: $assetPattern)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .textFieldTapTarget()
                        Toggle("Include prereleases", isOn: $prereleases)
                    } header: {
                        Text("Release asset")
                    } footer: {
                        Text("The newest release with an .ipa whose name contains this text is used; the shortest match wins, so \"visionOS\" picks UTM-visionOS.ipa over UTM-Remote-visionOS.ipa. A name ending in .ipa matches exactly. A release with only a .deb package (how Kodi is published) is unpacked, and its app installed.")
                    }
                }
                if isGitHub {
                    GitHubAccountSection(account: account)
                }
                Section("Suggestions") {
                    Button("UTM for \(ThisDevice.os) (github:utmapp/UTM)") {
                        url = "github:utmapp/UTM"
                        assetPattern = ThisDevice.utmAssetPattern
                        prereleases = true
                    }
                }
            }
            .raveScreenTitle(String(localized: "Add Source", comment: "Title of the sheet that adds an app source"))
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    if adding {
                        ProgressView()
                    } else {
                        Button("Add", action: add).disabled(!isValid)
                    }
                }
            }
        }
        .sheetFrame(minWidth: 640, minHeight: 520)
    }

    private func add() {
        guard isValid, !adding else { return }
        adding = true
        let pattern = assetPattern.trimmingCharacters(in: .whitespaces)
        Task {
            await library.addSource(trimmed, assetPattern: isGitHub && !pattern.isEmpty ? pattern : nil,
                                    prereleases: isGitHub && prereleases)
            adding = false
            dismiss()
        }
    }
}

/// Signing in to GitHub, for a `github:` source that is a private repository. GitHub's device flow:
/// this shows a short code, the person types it at github.com/login/device on any device and
/// approves, and the token stays in this device's Keychain.
private struct GitHubAccountSection: View {
    let account: GitHubAccount

    var body: some View {
        Section {
            switch account.phase {
            case .signedOut:
                Button("Sign in to GitHub", action: account.signIn)
            case .waiting(let userCode, let verificationURI):
                VStack(alignment: .leading, spacing: 8) {
                    Text("Go to \(verificationURI) on any device and enter:", comment: "GitHub sign-in: the argument is a web address; the code follows below it")
                    Text(userCode)
                        .font(.title.monospaced().bold())
                    HStack {
                        ProgressView()
                        Text("Waiting for you to approve…", comment: "GitHub sign-in: shown while the app waits for the person to approve the code")
                            .foregroundStyle(.secondary)
                    }
                }
                Button("Cancel", role: .cancel, action: account.cancel)
            case .failed(let message):
                Text(message).foregroundStyle(.red)
                Button("Try again", action: account.signIn)
            case .signedIn:
                Label("Signed in to GitHub", systemImage: "checkmark.circle.fill")
                Button("Sign out", role: .destructive, action: account.signOut)
            }
        } header: {
            Text("GitHub account", comment: "Add Source sheet: header of the section that signs in to GitHub")
        } footer: {
            Text("Only for a private repository. Apparition asks for GitHub's \"repo\" access, which is how GitHub lets anything read private releases; the token stays in this device's Keychain and is sent only to GitHub. GitHub's approval screen names the GitHub Copilot CLI, whose sign-in this borrows. Revoke it any time at github.com/settings/applications.",
                 comment: "Add Source sheet: what signing in to GitHub does and where the token goes")
        }
    }
}
