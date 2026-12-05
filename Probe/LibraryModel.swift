import BackgroundTasks
import DebugTrace
import Foundation
import Observation
import UIKit

private let log = DebugLogger(subsystem: Bundle.main.bundleIdentifier ?? "Apparition", category: "Library")

/// Spike 5: sources, the apps installed from them, and keeping those apps signed.
///
/// Installing downloads the IPA into Documents/apps (kept, so a refresh never needs the
/// network for it), signs it for this device and installs it through the LocalDevVPN tunnel.
/// A refresh re-signs the kept IPA and reinstalls it over the old copy, which keeps its data.
@MainActor @Observable
final class LibraryModel {
    struct InstalledApp: Codable, Sendable, Identifiable {
        /// The source app's id: its bundle identifier, or `github:owner/repo`.
        let id: String
        let source: String
        var name: String
        var version: String
        var ipaFile: String
        var stripExtensions: Bool
        /// After signing, e.g. com.utmapp.UTM.<team>: what launchJIT needs.
        var installedBundleId: String?
        var signedAt: String?
        var expiresAt: String?
        /// The last failure, kept until a refresh succeeds; `lastErrorAt` says when it happened
        /// (nil in records saved before it was kept).
        var lastError: String? { didSet { lastErrorAt = lastError == nil ? nil : DebugTime.iso(Date()) } }
        var lastErrorAt: String?
        /// What signs it: `SigningStore.appleID`, an imported certificate's id, or nil for the default.
        var signWith: String?
        /// What signed the installed copy, for the card: "Apple ID" or the certificate's name.
        var signedWith: String?
        /// A copy of this app under another bundle ID (signed by another team) whose data the next
        /// install takes over, chosen when installing. Retained until every file arrives and the old copy is removed.
        var takeOver: String?
        /// Persisted signing plan; nil selections preserve the behavior of older installs.
        var selectedExtensions: [String]?
        var assignedBundleId: String?
        var assignedTeam: String?
        var sourceBundleId: String?
        var discardDestinationData: Bool?
        var needsInstallReview: Bool?
        var reviewedBundleId: String?
        /// The Apparition Store build this was installed from (a project's build the Mac kept), so a later
        /// build is recognised as an update. nil for apps from a source or a file.
        var storeBuildId: String?
        /// The watch app Apparition installed on the Watches in `watchUDIDs`, so removing the app
        /// can remove it there too (a watch app installed this way isn't tied to its iPhone app).
        var watchAppId: String?
        var watchUDIDs: [String]?
        /// The profile an imported certificate signs it with: the one its build was made for, the
        /// one chosen at review, or the one Apparition picked (`profileChosenBy`: build, person,
        /// automatic). A build's wins over an automatic pick, never over a person's.
        var profileHint: ProfileHint?
        var profileChosenBy: String?
    }

    /// Which provisioning profile signs an app (`ProfileHint` in core/src/identity.rs): by UUID,
    /// else the same App ID and team, so a renewed profile still matches.
    struct ProfileHint: Codable, Sendable, Equatable {
        var uuid: String?
        var name: String?
        var appIdPattern: String?
        var team: String?
        var keychainGroups: [String]?
        /// Only a preference (the installed copy's App ID): the core falls back to its best match.
        var soft: Bool?
        var json: String? { (try? JSONEncoder().encode(self)).flatMap { String(data: $0, encoding: .utf8) } }
        var label: String {
            [name, appIdPattern.map { String(localized: "App ID \($0)", comment: "A provisioning profile's App ID pattern, as in a profile's description; the argument is like com.example.*") }]
                .compactMap { $0 }.joined(separator: " · ")
        }
    }

    /// Apparition's own refreshes: it re-signs and reinstalls itself (`refreshSelf`).
    struct SelfRecord: Codable, Sendable {
        var signedAt: String?
        var signedWith: String?
        var lastError: String? { didSet { lastErrorAt = lastError == nil ? nil : DebugTime.iso(Date()) } }
        var lastErrorAt: String?
        /// Set when the update is handed to installd. installd holds an update of the running
        /// app until it closes (as for App Store updates), so the next launch finishes the record.
        var pending: PendingSelfRefresh?
    }

    struct PendingSelfRefresh: Codable, Sendable {
        let startedAt: String
        let runStartedAt: String?
        let previousExpires: String?
        /// `SelfApp.installStamp()` before installing: a different one at launch means the update took.
        let previousStamp: String?
        let signedWith: String
        /// The release being installed, when this is an update rather than a refresh.
        var version: String?
    }

    /// The latest official release, as last checked (`checkForUpdate`). Not kept across launches.
    struct UpdateCheck: Sendable {
        var latest: SelfUpdate.Latest?
        var checkedAt: Date?
        var error: String?
        var checking = false
    }

    struct RefreshRun: Codable, Sendable {
        let startedAt: String
        let trigger: String
        var finishedAt: String?
        var results: [String: String] = [:]
        /// When the system ended a background run's time before it finished.
        var expiredAt: String?
    }

    /// Short runs (about 30 s), offered often.
    nonisolated static let refreshTaskId = "com.illixion.apparition.refresh"
    /// Longer runs (minutes), typically while idle. A refresh that uploads a large app needs these.
    nonisolated static let processingTaskId = "com.illixion.apparition.refresh-processing"
    /// Test hook: the next background run refreshes everything, due or not.
    nonisolated static let forceNextBackgroundKey = "forceNextBackgroundRefresh"
    /// Free-account profiles last 7 days. This is the one number for "needs a refresh": the Library's
    /// Refresh button, background runs and Shortcuts' Refresh Apps (without "All Apps") only re-sign
    /// an app with this long or less left, and the Library says which apps are there from the
    /// stored expiry dates, with no request. Every re-sign is a round of requests to Apple (a
    /// sign-in, the certificate and the profile), so an app with days to spare costs those for
    /// nothing. What a person asks for by name (an app's own Refresh, Install update, `force`)
    /// ignores it.
    nonisolated static let refreshMargin: TimeInterval = 3 * 24 * 3600

    private(set) var sources: [Sources.Source] = []
    private(set) var installed: [InstalledApp] = []
    private var assignments = InstallAssignments()
    private(set) var busy = false {
        didSet {
            if !busy {
                removedWhileBusy.removeAll()
                stopping = false
            }
        }
    }
    /// Stop was pressed: what's under way ends at its next wait, and the run takes on nothing more.
    private(set) var stopping = false
    /// A result for work that Stop ended: not an error, and the app's last error stays as it was.
    nonisolated static let stoppedResult = "stopped"
    /// The IPA download under way, for Stop to cancel.
    private var downloading: Task<(URL, URLResponse), Error>?
    /// Apps taken out of the library while a refresh or install was running, so that run doesn't
    /// put the record back when it finishes (`upsert`).
    private var removedWhileBusy: Set<String> = []
    /// Why this refresh run's sign-in failed, once it has: the rest of the run fails with it
    /// instead of trying again for each app (an anisette server that times out would cost the
    /// wait once per app, with no way to stop the run).
    private var runSignInFailure: String?
    private var inRefreshRun = false
    /// What the Library shows about the install or refresh under way or just finished, in the person's language.
    private(set) var status: String?
    /// Whether `status` reports a failure.
    private(set) var statusIsError = false
    /// The app a refresh run is re-signing now (its library id), for Shortcuts' progress.
    private(set) var refreshingId: String?
    /// What the run under way has to say besides its result (data moved, the watch app), as sentences.
    private var runNotes: [String] = []
    private(set) var refreshRuns: [RefreshRun] = []
    private(set) var selfRecord = SelfRecord()
    private(set) var updateCheck = UpdateCheck()
    /// Set when the last install hit installd's free-profile app limit; cleared by the next
    /// install that gets past it, fails otherwise, or is dismissed.
    private(set) var appLimit: AppLimit?
    /// Set when signing stopped rather than make a second certificate, because Apparition on
    /// another device has the Apple ID's (core's check_certificate). The Library and Browse offer
    /// to get its key or make one anyway, then run the install again.
    private(set) var certificateChoice: CertificateChoice?
    /// The last install error of each source app, by bundle ID, shown under that app's row so
    /// it's in view where Install was tapped.
    private(set) var installErrors: [String: String] = [:]
    /// An app from a file (shared, opened in Apparition or picked), on its way to Install.
    private(set) var incoming: IncomingFile?

    /// Whether `status` is an install error already shown under its app's row.
    var statusIsInline: Bool {
        guard let status else { return false }
        return installErrors.values.contains { status.hasSuffix($0) }
    }
    /// This copy of Apparition, read once: its profile only changes with a reinstall, which relaunches.
    let selfApp = SelfApp.current()
    /// The result key for Apparition itself in a refresh run.
    nonisolated static let selfResultKey = "apparition"

    private let account: AccountModel
    private let probe: ProbeModel
    let signing: SigningStore

    private static var stateURL: URL { AccountModel.dataDir.appendingPathComponent("library.json") }

    private struct Stored: Codable {
        var sources: [Sources.Source]
        var installed: [InstalledApp]
        var refreshRuns: [RefreshRun]?
        var selfRecord: SelfRecord?
        var assignments: InstallAssignments?
    }

    init(account: AccountModel, probe: ProbeModel, signing: SigningStore) {
        self.account = account
        self.probe = probe
        self.signing = signing
        if let data = try? Data(contentsOf: Self.stateURL),
           let stored = try? JSONDecoder().decode(Stored.self, from: data) {
            sources = stored.sources
            installed = stored.installed
            assignments = stored.assignments ?? InstallAssignments()
            refreshRuns = stored.refreshRuns ?? []
            selfRecord = stored.selfRecord ?? SelfRecord()
        }
        finishPendingSelfRefresh()
        dropAnisetteErrors(changed: false)
        account.anisetteChanged = { [weak self] in self?.dropAnisetteErrors(changed: true) }
        probe.appName = { [weak self] bundleId in self?.displayName(of: bundleId) ?? bundleId }
    }

    /// The address an anisette error names ("…the anisette server at host:port, which…").
    /// The message is localized, so the text around the address is read from the message itself, in
    /// the language it is shown in now; the English words still match errors saved in English.
    nonisolated static func anisetteHost(in error: String) -> String? {
        let placeholder = "\u{1}"
        var markers: [(before: String, after: String)] = [("anisette server at ", "")]
        for unreachable in [true, false] {
            let template = AccountModel.AnisetteProblem(url: placeholder, unreachable: unreachable).message
            guard let at = template.range(of: placeholder) else { continue }
            markers.append((String(template[..<at.lowerBound].suffix(24)), String(template[at.upperBound...].prefix(3))))
        }
        for marker in markers where !marker.before.isEmpty {
            guard let start = error.range(of: marker.before) else { continue }
            let rest = error[start.upperBound...]
            let end = marker.after.isEmpty ? nil : rest.range(of: marker.after)?.lowerBound
            let host = (end.map { rest[..<$0] } ?? rest).prefix { !$0.isWhitespace && !",，、。)）".contains($0) }
            if !host.isEmpty { return String(host) }
        }
        return nil
    }

    /// A saved failure that blamed an anisette server stops being true once the address changes,
    /// and it would otherwise stay on the card until the next refresh succeeds. With `changed`,
    /// every such error goes; at launch, only one that names another address than the one set now.
    private func dropAnisetteErrors(changed: Bool) {
        let current = AccountModel.AnisetteProblem(url: account.anisetteURL, unreachable: false).host
        func stale(_ error: String?) -> Bool {
            guard let error, error.localizedCaseInsensitiveContains("anisette") else { return false }
            if changed { return true }
            return Self.anisetteHost(in: error).map { $0 != current } ?? false
        }
        var dropped = false
        for index in installed.indices where stale(installed[index].lastError) {
            installed[index].lastError = nil
            dropped = true
        }
        if stale(selfRecord.lastError) {
            selfRecord.lastError = nil
            dropped = true
        }
        if dropped { save() }
    }

    private func writeState(installed: [InstalledApp]) throws {
        let stored = Stored(sources: sources, installed: installed, refreshRuns: Array(refreshRuns.prefix(20)),
                            selfRecord: selfRecord, assignments: assignments)
        try JSONEncoder().encode(stored).write(to: Self.stateURL, options: .atomic)
    }

    private func save() {
        do {
            try writeState(installed: installed)
            StateVault.sync()
        } catch {
            log.error("could not save library: \(String(describing: error), privacy: .private)")
        }
    }

    // MARK: Sources

    /// A source from an `apparition://source?url=…` link, waiting for Browse to show it in Add
    /// Source. Nothing is added until the person there taps Add.
    var linkedSource: String?

    /// The source an `apparition://source?url=<source>` link names (an https URL or
    /// `github:owner/repo`), or nil for any other URL.
    nonisolated static func sourceLink(_ url: URL) -> String? {
        guard url.scheme?.lowercased() == "apparition", url.host()?.lowercased() == "source",
              let value = URLComponents(url: url, resolvingAgainstBaseURL: false)?
                  .queryItems?.first(where: { $0.name == "url" })?.value?
                  .trimmingCharacters(in: .whitespacesAndNewlines),
              !value.isEmpty
        else { return nil }
        return value
    }

    /// An app asking for JIT for its running process: `apparition://enable-jit?bundle-id=…&pid=…`,
    /// or the same link under StikDebug's schemes (`stikdebug`, `stikjit`), which apps such as
    /// Madeira open. Without a pid, the app's running process is used.
    struct JITRequest: Identifiable, Equatable {
        var id: String { "\(bundleId)|\(pid)|\(script?.utf8.count ?? 0)" }
        let bundleId: String
        /// 0: the link named no process, so the app is launched anew under the debugger, as
        /// StikDebug does (LiveContainer then starts the app it was asked to run).
        let pid: Int
        /// A StikDebug JIT script (JavaScript) to be the app's debugger, from `script-data`.
        var script: String? = nil
    }

    /// An enable-jit link from an app Apparition didn't install, waiting to be allowed.
    var pendingJITRequest: JITRequest?

    nonisolated static func jitRequest(_ url: URL) -> JITRequest? {
        guard let scheme = url.scheme?.lowercased(), ["apparition", "stikdebug", "stikjit"].contains(scheme),
              url.host()?.lowercased() == "enable-jit" else { return nil }
        let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []
        func value(_ names: String...) -> String? {
            items.first { item in names.contains { $0.caseInsensitiveCompare(item.name) == .orderedSame } }?
                .value?.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        guard let bundleId = value("bundle-id", "bundleId", "bundleID", "bundle_id"), !bundleId.isEmpty else { return nil }
        let pid = value("pid").flatMap(Int.init) ?? 0
        let script = value("script-data", "scriptData", "script_data").flatMap(jitScript)
        return JITRequest(bundleId: bundleId, pid: max(pid, 0), script: script)
    }

    /// A `script-data` value: base64 or base64url of UTF-8 JavaScript, as StikDebug reads it.
    nonisolated static func jitScript(_ value: String) -> String? {
        var base64 = value.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        base64 += String(repeating: "=", count: (4 - base64.count % 4) % 4)
        guard let data = Data(base64Encoded: base64), let script = String(data: data, encoding: .utf8),
              !script.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        return script
    }

    /// An app Apparition installed asks without a question; any other app's request waits for
    /// the person to allow it.
    func isManaged(_ bundleId: String) -> Bool {
        installed.contains { $0.installedBundleId == bundleId }
    }

    func addSource(_ id: String, assetPattern: String?, prereleases: Bool) async {
        let id = id.trimmingCharacters(in: .whitespacesAndNewlines)
        // Adding a source again takes the new options (a GitHub asset pattern, prereleases).
        if let index = sources.firstIndex(where: { $0.id == id }) {
            sources[index].assetPattern = assetPattern
            sources[index].prereleases = prereleases
        } else {
            sources.append(Sources.Source(id: id, assetPattern: assetPattern, prereleases: prereleases))
        }
        await refreshSource(id)
    }

    func removeSource(_ id: String) {
        sources.removeAll { $0.id == id }
        save()
    }

    /// Fetches every source again. Only ever asked for by hand (Browse's Reload Sources) or by
    /// `checkExternalUpdates`; nothing contacts a source on its own.
    func refreshSources() async {
        for source in sources { await refreshSource(source.id) }
    }

    private func refreshSource(_ id: String) async {
        guard let start = sources.firstIndex(where: { $0.id == id }) else { return }
        let fetched: Result<(name: String, apps: [Sources.App]), Error>
        do { fetched = .success(try await Sources.fetch(sources[start])) } catch { fetched = .failure(error) }
        // Sources can be fetched side by side, or removed meanwhile: find this one again.
        guard let index = sources.firstIndex(where: { $0.id == id }) else { return }
        switch fetched {
        case .success(let (name, apps)):
            sources[index].name = name
            sources[index].apps = apps
            sources[index].error = nil
        case .failure(let error):
            sources[index].error = "\(error)"
        }
        sources[index].fetchedAt = DebugTime.iso(Date())
        save()
    }

    /// What `checkExternalUpdates` found.
    struct ExternalCheck: Sendable {
        /// The newer Apparition that is available, if any.
        var apparition: String?
        /// Installed apps whose source lists another version, as "Name version".
        var sourceUpdates: [String] = []
        /// What could not be reached or verified.
        var failures: [String] = []
        /// The same updates, as `UpdateNotice` announces them.
        var announcements: [UpdateNotice.Item] = []

        var summary: String {
            var parts: [String] = []
            if let apparition {
                parts.append(String(localized: "Apparition \(apparition) is available.", comment: "Update check result in Shortcuts; the argument is a version number"))
            }
            if !sourceUpdates.isEmpty {
                parts.append(String(localized: "Updates: \(sourceUpdates.formatted(.list(type: .and)))", comment: "Update check result in Shortcuts; the argument lists apps with their new versions, like “UTM 4.6 and Kodi 21”"))
            }
            parts += failures
            return parts.isEmpty ? String(localized: "No updates found.", comment: "Update check result in Shortcuts") : ShortcutActions.sentences(parts)
        }
    }

    /// Asks the external servers whether anything is newer: the release site for Apparition, and the
    /// sources that installed apps came from (no other). The one place updates are looked for, and
    /// only when a person asks (Shortcuts' Check for Updates option), so nothing leaves the device
    /// on its own. The asks go out side by side and change what the Library offers: its Update
    /// buttons read the stored listings, so they are ready when it opens. A new update also gets
    /// one quiet notification (`UpdateNotice`).
    func checkExternalUpdates() async -> ExternalCheck {
        let ids = Set(installed.map(\.source)).intersection(sources.map(\.id))
        async let release: Void = checkForUpdate()
        await withTaskGroup(of: Void.self) { group in
            for id in ids { group.addTask { await self.refreshSource(id) } }
        }
        await release
        var found = ExternalCheck(apparition: availableUpdate?.version)
        if let version = found.apparition {
            found.announcements.append(.init(key: "apparition|\(version)", title: "Apparition \(version)"))
        }
        if let error = updateCheck.error {
            found.failures.append(String(localized: "Couldn't check for a new Apparition: \(error)", comment: "Update check result in Shortcuts; the argument is the reason"))
        }
        for source in sources where ids.contains(source.id) {
            if let error = source.error { found.failures.append("\(source.name ?? source.id): \(error)") }
            for record in installed where record.source == source.id {
                if let listed = source.apps.first(where: { $0.id == record.id }), listed.version != record.version {
                    found.sourceUpdates.append("\(record.name) \(listed.version)")
                    found.announcements.append(.init(key: "\(source.id)|\(record.id)|\(listed.version)", title: "\(record.name) \(listed.version)"))
                }
            }
        }
        // Once per update, quietly, unless Settings turned it off.
        await UpdateNotice.announce(found.announcements)
        return found
    }

    // MARK: Install and refresh

    /// Downloads (if this version isn't kept yet), signs and installs `appId` from `sourceId`.
    /// `signer` and `takeOver` come from the install-time choice (`requestInstall`): what signs it
    /// from now on, and a copy under another bundle ID whose data it takes over.
    func install(sourceId: String, appId: String, stripExtensions: Bool, signer: String? = nil, takeOver: String? = nil) async {
        guard let app = sources.first(where: { $0.id == sourceId })?.apps.first(where: { $0.id == appId }) else {
            showMissingApp(appId, in: sourceId)
            return
        }
        guard app.marketplace != true else {
            status = String(localized: "\(app.name) is an EU App Marketplace (AltStore PAL) listing, not an IPA, so it can't be sideloaded.", comment: "Library status when Install is tapped on an EU marketplace listing; the argument is the app's name")
            statusIsError = true
            return
        }
        installErrors[app.id] = nil
        let result = await exclusive(.install(app.name)) {
            let file = try await self.download(app)
            let previousFile = self.installed.first { $0.id == app.id }?.ipaFile
            var record = self.installed.first { $0.id == app.id }
                ?? InstalledApp(id: app.id, source: sourceId, name: app.name, version: app.version,
                                ipaFile: file, stripExtensions: stripExtensions)
            record.version = app.version
            record.ipaFile = file
            record.stripExtensions = stripExtensions
            if let signer { record.signWith = signer }
            if let takeOver { record.takeOver = takeOver }
            guard try await self.reviewInstall(&record) else { return "cancelled" }
            if let previousFile, previousFile != file {
                try? FileManager.default.removeItem(at: AccountModel.appsDir.appendingPathComponent(previousFile))
            }
            let outcome = await self.signAndInstall(&record)
            self.upsert(record)
            return outcome
        }
        noteInstallError(result, for: app.id)
    }

    /// Keeps an install's failure for the app's row in Browse, unless a card (the app limit,
    /// another device's certificate) says it instead.
    private func noteInstallError(_ result: String?, for id: String) {
        guard appLimit == nil, certificateChoice == nil, let result, result.hasPrefix("error: ") else { return }
        installErrors[id] = String(result.dropFirst(7))
    }

    private func showMissingApp(_ appId: String, in sourceId: String) {
        status = String(localized: "\(sourceId) no longer lists \(appId). Reload the source and try again.", comment: "Library status when the app to install is gone from its source; the arguments are the source's address and the app's ID")
        statusIsError = true
    }

    // MARK: Choosing the signer at install time

    /// An install waiting for the person to choose what signs it.
    struct SignerChoice: Identifiable, Equatable {
        let id = UUID()
        let sourceId: String
        let appId: String
        let appName: String
        /// The app's own bundle ID, when the source lists one (a GitHub release doesn't).
        let bundleId: String?
        let stripExtensions: Bool
    }

    private(set) var signerChoice: SignerChoice?
    var installReview: InstallReview?
    private var reviewContinuation: CheckedContinuation<InstallDecision?, Never>?

    func finishInstallReview(_ decision: InstallDecision?) {
        installReview = nil
        let continuation = reviewContinuation
        reviewContinuation = nil
        continuation?.resume(returning: decision)
    }


    /// Installs an app from a source. A new app, with more than one way to sign it (the Apple ID
    /// and an imported certificate, say), asks first what signs it: an installed app can't be
    /// replaced by a copy signed by another team, so it is chosen before the first install. An app
    /// already in the library keeps its signer (its menu changes it), and one way to sign it needs no asking.
    func requestInstall(sourceId: String, appId: String, stripExtensions: Bool) {
        guard let app = sources.first(where: { $0.id == sourceId })?.apps.first(where: { $0.id == appId }) else {
            showMissingApp(appId, in: sourceId)
            return
        }
        let choices = signing.signerOptions(account: account).filter { $0.unusable == nil }
        guard !installed.contains(where: { $0.id == appId }), choices.count > 1, !busy else {
            Task { await install(sourceId: sourceId, appId: appId, stripExtensions: stripExtensions) }
            return
        }
        signerChoice = SignerChoice(sourceId: sourceId, appId: appId, appName: app.name,
                                    bundleId: app.id.hasPrefix("github:") ? nil : app.id, stripExtensions: stripExtensions)
    }

    func cancelSignerChoice() {
        signerChoice = nil
    }

    /// Runs the install `requestInstall` held back, with what the person chose.
    func confirmSignerChoice(signer: String, takeOver: String?) async {
        guard let choice = signerChoice else { return }
        signerChoice = nil
        await install(sourceId: choice.sourceId, appId: choice.appId, stripExtensions: choice.stripExtensions,
                      signer: signer, takeOver: takeOver)
    }

    /// Copies of the app whose own bundle ID is `bundleId` that are on the device under another
    /// bundle ID, as the last app listing has them: the same app signed by another team (an Apple ID
    /// adds its team ID to the bundle ID). Only development-signed ones, since only their data can be read.
    func otherCopies(of bundleId: String) -> [ProbeModel.DeviceApp] {
        probe.deviceApps.filter { app in
            guard app.debuggable, app.bundleId != Bundle.main.bundleIdentifier else { return false }
            if app.bundleId == bundleId { return true }
            guard app.bundleId.hasPrefix(bundleId + ".") else { return false }
            let suffix = app.bundleId.dropFirst(bundleId.count + 1)
            return suffix.count == 10 && suffix.allSatisfy { $0.isASCII && ($0.isUppercase || $0.isNumber) }
        }
    }

    /// The app's team on the device if `bundleId` is installed there under a team other than `team`:
    /// installd refuses to replace such a copy. Reads the device's apps again before saying so.
    func conflictingTeam(bundleId: String, team: String) async -> String? {
        func clash() -> String? {
            probe.deviceApps.first { $0.bundleId == bundleId && $0.teamId != nil && $0.teamId != team }?.teamId
        }
        guard clash() != nil else { return nil }
        await refreshDeviceApps()
        return clash()
    }

    /// The ways to sign an app now (`SigningStore.signerOptions`).
    var signerOptions: [SigningStore.SignerOption] { signing.signerOptions(account: account) }

    /// The app on the device with this bundle ID, as the last app listing has it.
    func installedOnDevice(_ bundleId: String) -> ProbeModel.DeviceApp? {
        probe.deviceApps.first { $0.bundleId == bundleId }
    }

    /// The profile to sign `record` with: its own, else a preference for the App ID of the copy
    /// already on the device. A record from before profiles were kept then re-signs the way that
    /// copy was signed (an explicit profile for another App ID, say) instead of guessing a
    /// wildcard, which installd refuses as an upgrade (MismatchedApplicationIdentifierEntitlement).
    private func profileHint(for record: InstalledApp) async -> ProfileHint? {
        if let hint = record.profileHint { return hint }
        let target = record.reviewedBundleId ?? record.installedBundleId ?? record.id
        if installedOnDevice(target)?.applicationIdentifier == nil {
            _ = await probe.listApps(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort)
        }
        guard let identifier = installedOnDevice(target)?.applicationIdentifier,
              let dot = identifier.firstIndex(of: ".") else { return nil }
        return ProfileHint(appIdPattern: String(identifier[identifier.index(after: dot)...]), team: String(identifier[..<dot]), soft: true)
    }

    /// Copies one installed app's data to another's, nothing more (the debug endpoint's use).
    func migrateData(from: String, to: String) async -> (outcome: String, move: ProbeModel.DataMove?) {
        await probe.migrateData(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort, from: from, to: to)
    }

    /// Reads the device's apps through the tunnel again.
    func refreshDeviceApps() async {
        await probe.listApps(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort)
    }

    // MARK: Apps from a file

    /// What the library lists as the source of an app that came from a file.
    nonisolated static let fileSource = "a file"

    /// An .ipa or .deb the person gave Apparition, from reading it to asking whether to install it.
    enum IncomingFile: Equatable {
        case reading(String)
        case ready(IncomingApp)
        case failed(file: String, message: String)
    }

    struct IncomingApp: Equatable {
        let bundleId: String
        let name: String
        let version: String
        /// The kept copy, in the apps folder, as an IPA whatever it arrived as.
        let ipaFile: String
        let fileName: String
    }

    nonisolated static func isAppFile(_ url: URL) -> Bool {
        ["ipa", "deb"].contains(url.pathExtension.lowercased())
    }

    /// Keeps a copy of an .ipa, or the app a .deb package holds (repacked as an IPA), and reads what
    /// app it is. Nothing is signed or installed until `installIncoming`, which the person confirms.
    func receiveAppFile(_ url: URL) async {
        let fileName = url.lastPathComponent
        guard !busy else {
            incoming = .failed(file: fileName, message: String(localized: "Apparition is busy with another install. Open the file again when it finishes.", comment: "Error when an app file is opened during an install"))
            return
        }
        discardIncoming()
        incoming = .reading(fileName)
        do {
            incoming = .ready(try await keepAppFile(url, fileName: fileName))
            log.info("received an app file")
        } catch {
            incoming = .failed(file: fileName, message: "\(error)")
            log.error("could not read an app file: \(String(describing: error))")
        }
        account.refreshDownloads()
    }

    /// Copies an .ipa (or the app in a .deb) into the apps folder as an IPA and reads which app it is.
    private func keepAppFile(_ url: URL, fileName: String) async throws -> IncomingApp {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        let folder = AccountModel.appsDir
        let part = folder.appendingPathComponent("incoming-\(UUID().uuidString).part")
        let kept = folder.appendingPathComponent("incoming-\(UUID().uuidString).kept")
        defer {
            try? FileManager.default.removeItem(at: part)
            try? FileManager.default.removeItem(at: kept)
        }
        // Off the main actor: an app is hundreds of megabytes to copy, and a package is repacked.
        try await Task.detached {
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            try FileManager.default.copyItem(at: url, to: part)
            try await Self.keepAsIPA(part, to: kept, subject: .file(fileName))
        }.value
        let info = await Task.detached { AccountModel.call(apparition_app_info(kept.path)) }.value
        guard info["ok"] as? Bool == true, let bundleId = info["bundleId"] as? String else {
            if let error = info["error"] as? String { throw IDevice.ProbeError("\(fileName): \(error)") }
            throw IDevice.ProbeError(String(localized: "\(fileName) has no app in it.", comment: "Error reading an app file someone opened; the argument is the file's name"))
        }
        let name = info["name"] as? String ?? bundleId
        let version = info["version"] as? String ?? ""
        let safe = bundleId.replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: ":", with: "_")
        let file = "file_\(safe)-\(version).ipa"
        let destination = folder.appendingPathComponent(file)
        try? FileManager.default.removeItem(at: destination)
        try FileManager.default.moveItem(at: kept, to: destination)
        return IncomingApp(bundleId: bundleId, name: name, version: version, ipaFile: file, fileName: fileName)
    }

    /// Signs and installs the app `receiveAppFile` read, and keeps it refreshed like any other.
    func installIncoming(signer: String? = nil, takeOver: String? = nil) async {
        guard case .ready(let app) = incoming else { return }
        await installKept(app, source: Self.fileSource, buildId: nil, signer: signer, takeOver: takeOver, reviewing: .always)
        // Keep the file panel presented while the install review is active. Once the operation
        // finishes, discardIncoming preserves the IPA if it became a library entry, or removes it
        // if the person cancelled before installation.
        discardIncoming()
    }

    /// Whether an install shows the review of which App IDs it takes.
    private enum Review {
        /// Every time: a foreground install of a file or a source's app.
        case always
        /// Only the first time. An app that already has a reviewed plan is re-signed with it, as a
        /// refresh is, so updating a project's app from a new build asks nothing.
        case unlessPlanned
    }

    @discardableResult
    private func installKept(_ app: IncomingApp, source: String, buildId: String?, signer: String?, takeOver: String?, reviewing: Review,
                             signing: ProfileHint? = nil) async -> String? {
        installErrors[app.bundleId] = nil
        let result = await exclusive(.install(app.name)) {
            // The same app from a source keeps its source; a file just replaces the kept copy.
            let existing = self.installed.first { $0.id == app.bundleId }
            var record = existing ?? InstalledApp(id: app.bundleId, source: source, name: app.name, version: app.version,
                                                  ipaFile: app.ipaFile, stripExtensions: true)
            record.version = app.version
            record.ipaFile = app.ipaFile
            if let buildId { record.storeBuildId = buildId }
            if let signer { record.signWith = signer }
            if let takeOver { record.takeOver = takeOver }
            // The profile the build was made for, unless a person chose another for this app.
            if let signing, record.profileChosenBy != "person" {
                record.profileHint = signing
                record.profileChosenBy = "build"
            }
            let planned = existing?.reviewedBundleId != nil && existing?.needsInstallReview != true
            if reviewing == .always || !planned {
                guard try await self.reviewInstall(&record, unattended: reviewing == .unlessPlanned) else { return "cancelled" }
            }
            if let old = existing?.ipaFile, old != app.ipaFile {
                try? FileManager.default.removeItem(at: AccountModel.appsDir.appendingPathComponent(old))
            }
            let outcome = await self.signAndInstall(&record)
            self.upsert(record)
            self.account.refreshDownloads()
            return outcome
        }
        noteInstallError(result, for: app.bundleId)
        return result
    }

    // MARK: Builds from an Apparition Store project

    /// What the library lists as the source of an app a project's kept build made.
    nonisolated static func projectSource(_ project: String) -> String { "Apparition Store: \(project)" }

    enum ProjectInstall: Equatable {
        case installed(String)
        /// The person turned the review down.
        case cancelled
        case failed(String)
    }

    /// Installs a build the Mac kept for a project: reads the IPA, signs it with this device's signer
    /// and installs it through Apparition's own route, and keeps it refreshed like any app. It shows
    /// nothing of its own: the review of App IDs appears only the first time, and nothing is shown
    /// for an app that is already planned. `buildId` is the kept build, remembered so a newer one
    /// reads as an update.
    func installProjectBuild(_ file: URL, project: String, buildId: String, signing: ProfileHint? = nil) async -> ProjectInstall {
        guard !busy else { return .failed(String(localized: "Apparition is busy with another install.", comment: "Error installing a project's build while another install runs")) }
        let app: IncomingApp
        do { app = try await keepAppFile(file, fileName: file.lastPathComponent) }
        catch { return .failed("\(error)") }
        account.refreshDownloads()
        guard let outcome = await installKept(app, source: Self.projectSource(project), buildId: buildId,
                                              signer: nil, takeOver: nil, reviewing: .unlessPlanned, signing: signing) else {
            return .failed(String(localized: "Apparition is busy with another install.", comment: "Error installing a project's build while another install runs"))
        }
        if outcome.hasPrefix("ok") { return .installed(app.name) }
        if outcome == "cancelled" { return .cancelled }
        return .failed(outcome.hasPrefix("error: ") ? String(outcome.dropFirst(7)) : outcome)
    }

    /// Drops the app `receiveAppFile` read, and its kept copy unless the library uses it.
    func discardIncoming() {
        if case .ready(let app) = incoming, !installed.contains(where: { $0.ipaFile == app.ipaFile }) {
            try? FileManager.default.removeItem(at: AccountModel.appsDir.appendingPathComponent(app.ipaFile))
            account.refreshDownloads()
        }
        incoming = nil
    }

    /// Re-signs and reinstalls every kept app that expires within `refreshMargin` (all of them with
    /// `force`). Called by the background task, by Shortcuts and by the Library's button. With
    /// nothing due it ends without signing in or contacting Apple at all.
    @discardableResult
    func refresh(force: Bool, trigger: String) async -> RefreshRun {
        var run = RefreshRun(startedAt: DebugTime.iso(Date()), trigger: trigger)
        refreshRuns.insert(run, at: 0)
        save()
        let due = installed.filter { force || Self.isDue($0) }
        // Apparition itself only when due, even with force: each update waits for the app to close.
        let selfDue = selfIsDue
        if due.isEmpty && !selfDue {
            run.results["-"] = "nothing due"
        } else if busy {
            run.results["-"] = "busy"
        } else {
            busy = true
            inRefreshRun = true
            defer { inRefreshRun = false; runSignInFailure = nil }
            for var record in due {
                guard !stopping else {
                    run.results[record.id] = Self.stoppedResult
                    continue
                }
                status = Work.refresh(record.name).progress
                statusIsError = false
                refreshingId = record.id
                run.results[record.id] = await signAndInstall(&record)
                upsert(record)
            }
            if selfDue && !stopping {
                // Last: its update waits in installd until Apparition closes.
                status = Work.refreshSelf.progress
                refreshingId = Self.selfResultKey
                run.results[Self.selfResultKey] = await signAndInstallSelf(runStartedAt: run.startedAt)
            }
            busy = false
            status = nil
            refreshingId = nil
        }
        run.finishedAt = DebugTime.iso(Date())
        if let index = refreshRuns.firstIndex(where: { $0.startedAt == run.startedAt && $0.trigger == trigger }) {
            run.expiredAt = refreshRuns[index].expiredAt
            refreshRuns[index] = run
        } else {
            refreshRuns.insert(run, at: 0)
        }
        save()
        scheduleRefresh()
        log.info("refresh (\(trigger, privacy: .public)): \(run.results.count, privacy: .public) results")
        return run
    }

    /// Whether the app has `refreshMargin` or less of its signature left. One that was never signed
    /// has no expiry and needs signing, so it counts.
    nonisolated static func isDue(_ app: InstalledApp, now: Date = Date()) -> Bool {
        guard let expires = expiryDate(app) else { return true }
        return expires.timeIntervalSince(now) <= refreshMargin
    }

    /// How many apps (Apparition itself included) are due, from the stored expiry dates alone.
    var dueCount: Int { installed.filter { Self.isDue($0) }.count + (selfIsDue ? 1 : 0) }

    /// Whether a refresh run has anything to do: an app, or Apparition itself, that is due.
    var hasDue: Bool { dueCount > 0 }

    /// When the app's signing profile runs out, if it was signed here.
    nonisolated static func expiryDate(_ app: InstalledApp) -> Date? {
        app.expiresAt.flatMap { try? Date($0, strategy: Date.ISO8601FormatStyle(includingFractionalSeconds: true)) }
    }

    /// Re-signs and reinstalls one app now, due or not (the Library's per-app Refresh).
    func refresh(appId: String) async {
        guard let found = installed.first(where: { $0.id == appId }) else { return }
        var record = found
        var run = RefreshRun(startedAt: DebugTime.iso(Date()), trigger: "app")
        await exclusive(.refresh(record.name)) {
            let outcome = await self.signAndInstall(&record)
            self.upsert(record)
            run.results[record.id] = outcome
            return outcome
        }
        guard !run.results.isEmpty else { return }  // busy: nothing ran
        run.finishedAt = DebugTime.iso(Date())
        refreshRuns.insert(run, at: 0)
        save()
    }

    /// When Apparition opened, for telling a device app listing taken since from an older one.
    nonisolated static let launchedAt = Date()

    /// Whether the device's apps, listed since Apparition opened, no longer include this app: it
    /// was deleted from the Home Screen. An older listing, or none, says nothing, and neither does
    /// one taken before the app was last installed (the listing doesn't have it yet).
    func isMissingFromDevice(_ app: InstalledApp) -> Bool {
        guard let bundleId = app.installedBundleId,
              let listed = Date.iso(probe.deviceAppsFetchedAt), listed >= Self.launchedAt else { return false }
        if let signed = Date.iso(app.signedAt), listed < signed { return false }
        return !probe.deviceApps.contains { $0.bundleId == bundleId }
    }

    /// Forgets an installed app: Apparition stops refreshing it and deletes its kept IPA. The
    /// app itself stays on the device until its profile expires (or the user deletes it).
    /// Works while a refresh runs (a stuck one would otherwise keep a deleted app in the library);
    /// that run then leaves the record out.
    func removeInstalled(_ id: String) throws {
        let removed = installed.filter { $0.id == id }
        let remaining = installed.filter { $0.id != id }
        // Persist first, so a failed write cannot make the app appear removed until relaunch.
        try writeState(installed: remaining)
        if busy { removedWhileBusy.insert(id) }
        installed = remaining
        StateVault.sync()
        for file in Set(removed.map(\.ipaFile)) where !remaining.contains(where: { $0.ipaFile == file }) {
            do {
                try FileManager.default.removeItem(at: AccountModel.appsDir.appendingPathComponent(file))
            } catch let error as CocoaError where error.code == .fileNoSuchFile {
                continue
            } catch {
                log.error("could not delete a removed app's kept copy: \(String(describing: error), privacy: .private)")
            }
        }
        account.refreshDownloads()
        log.info("removed an app from the library")
    }

    // MARK: The free-profile app limit

    func dismissAppLimit() {
        appLimit = nil
    }

    /// Deletes `bundleId` from the device to free a slot under the app limit, then retries the
    /// install that hit it. A library app removed this way is forgotten too, or its next
    /// refresh would take the slot back. Never Apparition itself.
    func removeForAppLimit(_ bundleId: String) async {
        guard let limit = appLimit, bundleId != Bundle.main.bundleIdentifier, !busy else { return }
        appLimit?.removalError = nil
        var outcome = "busy"
        await exclusive(.remove(displayName(of: bundleId))) {
            outcome = await self.probe.uninstall(host: self.probe.defaultTunnelHost, port: self.probe.defaultTunnelPort,
                                                 bundleId: bundleId)
            return outcome
        }
        guard outcome == "ok" else {
            appLimit?.removalError = outcome.hasPrefix("error: ") ? String(outcome.dropFirst(7)) : outcome
            log.error("removing an app for the app limit failed")
            return
        }
        assignments.remove(target: bundleId)
        save()
        log.info("removed \(bundleId, privacy: .private(mask: .hash)) for the app limit")
        if let managed = installed.first(where: { $0.installedBundleId == bundleId }) {
            do {
                try removeInstalled(managed.id)
            } catch {
                appLimit?.removalError = String(localized: "The app was removed from the device, but not from the library: \(error.localizedDescription)", comment: "Error on the app-limit card; the argument is the reason")
                log.error("could not remove an app from the library: \(String(describing: error), privacy: .private)")
                return
            }
        }
        appLimit = nil
        await retry(limit.retry)
    }

    /// Runs the install that hit the limit again (after the user deleted an app themselves).
    func retryAfterAppLimit() async {
        guard let limit = appLimit, !busy else { return }
        await retry(limit.retry)
    }

    // MARK: Another Apparition's certificate

    struct CertificateChoice: Sendable, Equatable {
        /// The app that wasn't signed, as the user knows it.
        let appName: String
        let retry: AppLimit.Retry
    }

    nonisolated static let sharedCertificateMessage = String(localized: "Needs the certificate Apparition made on another device. Tap Get It from Another Device above.", comment: "Error under an app when signing stopped rather than make a second certificate for the Apple ID; the notice with the buttons is above it")

    func dismissCertificateChoice() {
        certificateChoice = nil
    }

    /// Runs the signing that stopped again, once the other device's key is here.
    func retryAfterCertificateChoice() async {
        guard let choice = certificateChoice, !busy else { return }
        certificateChoice = nil
        await retry(choice.retry)
    }

    /// Lets the core make a certificate of this install's own, then runs the signing again.
    func makeNewCertificate() async {
        guard let choice = certificateChoice, !busy, let email = account.email ?? account.lastAppleID else { return }
        _ = await Task.detached { AccountModel.call(apparition_allow_new_certificate(email)) }.value
        log.notice("making a new certificate, as chosen")
        certificateChoice = nil
        await retry(choice.retry)
    }

    private func retry(_ retry: AppLimit.Retry) async {
        switch retry {
        case .app(let id): await refresh(appId: id)
        case .selfRefresh: await refreshSelf()
        case .selfUpdate: await updateSelf()
        }
    }

    #if DEBUG
    /// Shows the app-limit card for `error` as if installing `appId` (default: the first
    /// library app) hit it. Returns the parsed bundle IDs, or nil when it isn't that error.
    func showAppLimit(_ error: String, appId: String?) -> [String]? {
        guard let blocking = AppLimit.blockingApps(in: error) else { return nil }
        let record = installed.first { $0.id == appId } ?? installed.first
        appLimit = AppLimit(blocking: blocking, appName: record?.name ?? "UTM", retry: .app(id: record?.id ?? appId ?? "-"))
        return blocking
    }
    #endif

    /// What the user calls an app on the device: the library's name, the last app listing's,
    /// or the bundle ID.
    func displayName(of bundleId: String) -> String {
        if bundleId == Bundle.main.bundleIdentifier { return "Apparition" }
        return installed.first { $0.installedBundleId == bundleId }?.name
            ?? probe.deviceApps.first { $0.bundleId == bundleId }?.name
            ?? bundleId
    }

    /// The icon a library app's source lists, for an app on the device.
    func iconURL(of bundleId: String) -> URL? {
        installed.first { $0.installedBundleId == bundleId }
            .flatMap(sourceApp(for:))?.iconURL.flatMap(URL.init(string:))
    }

    /// Chooses what signs an app from its next refresh on (nil: the default).
    /// Chooses what signs an app, and opens its review so the change (and the profile, for a
    /// certificate) is settled now rather than failing the next refresh.
    func setSigner(_ signer: String?, for id: String) {
        guard !busy, let index = installed.firstIndex(where: { $0.id == id }) else { return }
        guard installed[index].signWith != signer else {
            Task { await reviewInstalledApp(id) }
            return
        }
        installed[index].signWith = signer
        installed[index].needsInstallReview = true
        // A profile picked for the old certificate needn't fit the new one; the build's still applies.
        if installed[index].profileChosenBy != "build" {
            installed[index].profileHint = nil
            installed[index].profileChosenBy = nil
        }
        save()
        Task { await reviewInstalledApp(id) }
    }

    /// The source's listing for an installed app (icon, newest version), if its source is still added.
    func sourceApp(for app: InstalledApp) -> Sources.App? {
        sources.first { $0.id == app.source }?.apps.first { $0.id == app.id }
    }

    private static let noUDID = String(localized: "Can't read this device's UDID. Is it paired, and is LocalDevVPN connected or the companion running?", comment: "Error when Apparition can't identify the device it installs on")

    /// Why nothing can be installed right now, when there's no pairing: checked before signing,
    /// so an install or refresh says so at once instead of after signing.
    private var missingPairing: String? {
        probe.refreshPairing()
        return probe.pairingProblem == .missing ? PairingRecord.message(.missing) : nil
    }

    /// Why the device's UDID couldn't be read: the pairing when that's what's wrong.
    private var noUDIDReason: String {
        probe.pairingProblem.map(PairingRecord.message) ?? Self.noUDID
    }

    /// The watch app the install in progress put on a Watch, for its library record.
    private var lastWatchInstall: (appId: String, udids: [String])?

    /// Removes an app from the device (and its watch app from the Watches Apparition put it on),
    /// then from the library. Every step runs whatever the others do, and the library entry goes
    /// last no matter what: a device that can't be reached must not leave an app stuck in the
    /// list. Returns what didn't come off the device, for the status, or nil when all did.
    func removeFromDeviceAndLibrary(_ id: String) async -> String? {
        guard let app = installed.first(where: { $0.id == id }) else { return nil }
        var problems: [String] = []
        let watchId = app.watchAppId, watchUDIDs = app.watchUDIDs ?? []
        let bundleId = app.installedBundleId
        let missing = isMissingFromDevice(app)
        let ran = await exclusive(.remove(app.name)) {
            if let watchId {
                for udid in watchUDIDs {
                    let outcome = await self.probe.uninstallWatchApp(host: self.probe.defaultTunnelHost, port: self.probe.defaultTunnelPort,
                                                                     watchUDID: udid, bundleId: watchId) { [weak self] in
                        Task { @MainActor in
                            self?.status = String(localized: "Tap Trust on the Watch to let Apparition remove \(app.name) there.", comment: "Library status while removing an app's watch app; the argument is the app's name")
                        }
                    }
                    if outcome != "ok" {
                        problems.append(String(localized: "\(app.name) is still on the Apple Watch: \(Self.installFailure(outcome))", comment: "Part of the message after removing an app; the arguments are the app's name and the reason"))
                    }
                }
            }
            if let bundleId, bundleId != Bundle.main.bundleIdentifier, !missing {
                let outcome = await self.probe.uninstall(host: self.probe.defaultTunnelHost, port: self.probe.defaultTunnelPort, bundleId: bundleId)
                if outcome == "ok" {
                    self.assignments.remove(target: bundleId)
                    self.save()
                } else {
                    problems.append(String(localized: "\(app.name) is still on this \(ThisDevice.noun): \(Self.installFailure(outcome))", comment: "Part of the message after removing an app; the arguments are the app's name, the device (iPhone, iPad, Apple TV or headset) and the reason"))
                }
            }
            return problems.isEmpty ? "ok" : "partial"
        }
        if ran == nil { return String(localized: "Apparition is busy. Try again in a moment.", comment: "Error removing an app while an install or refresh runs") }
        do {
            try removeInstalled(id)
        } catch {
            problems.append(String(localized: "\(app.name) couldn't be taken out of the library: \(error.localizedDescription)", comment: "Part of the message after removing an app; the arguments are the app's name and the reason"))
        }
        if !problems.isEmpty { log.error("removal left \(problems.count, privacy: .public) parts behind") }
        return problems.isEmpty ? nil
            : ShortcutActions.sentences(problems + [String(localized: "Delete what is left by hand.", comment: "Ends the message after removing an app left parts of it behind")])
    }

    /// Whether the IPA or app at `path` carries a watch app, by the install inventory.
    nonisolated static func hasWatchApp(_ path: String) -> Bool {
        let reply = AccountModel.call(apparition_install_inventory(path))
        guard reply["ok"] as? Bool == true, let raw = reply["inventory"],
              let data = try? JSONSerialization.data(withJSONObject: raw),
              let inventory = try? JSONDecoder().decode(InstallInventory.self, from: data) else { return false }
        return inventory.watchOnly == true || inventory.extensions.contains { $0.watch == true }
    }

    /// Installs the signed watch app inside `signedPath` on each Apple Watch the signing
    /// registered (`signed["watches"]`), through the iPhone. iOS only copies a watch app over
    /// itself for App Store and paid-team profiles, so a free account's goes this way. Returns a
    /// note for the status, or nil when the app has no watch app to install.
    private func installWatchApp(signed: [String: Any], signedPath: String, appName: String) async -> String? {
        lastWatchInstall = nil
        guard let watches = signed["watches"] as? [[String: Any]], !watches.isEmpty else { return nil }
        let watchDir = URL(fileURLWithPath: signedPath).appendingPathComponent("Watch")
        let app: URL
        if signed["watchOnly"] as? Bool == true {
            app = URL(fileURLWithPath: signedPath)
        } else if let inside = (try? FileManager.default.contentsOfDirectory(at: watchDir, includingPropertiesForKeys: nil))?
            .first(where: { $0.pathExtension == "app" }) {
            app = inside
        } else {
            return nil
        }
        var notes: [String] = []
        let watchId = (NSDictionary(contentsOf: app.appendingPathComponent("Info.plist")))?["CFBundleIdentifier"] as? String
        var installedOn: [String] = []
        defer { if let watchId, !installedOn.isEmpty { lastWatchInstall = (watchId, installedOn) } }
        for watch in watches {
            guard let udid = watch["udid"] as? String else { continue }
            let name = watch["name"] as? String ?? "Apple Watch"
            status = String(localized: "Installing \(appName) on \(name)…", comment: "Library status while a watch app installs; the arguments are the app's name and the Apple Watch's name")
            let outcome = await probe.installWatchApp(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort,
                                                      watchUDID: udid, appPath: app.path) { [weak self] in
                Task { @MainActor in
                    self?.status = String(localized: "Tap Trust on \(name) to let Apparition install there.", comment: "Library status while a watch app installs; the argument is the Apple Watch's name")
                }
            }
            if outcome == "ok" { installedOn.append(udid) }
            notes.append(outcome == "ok"
                ? String(localized: "The watch app is installed on \(name).", comment: "Note after installing an app with a watch app; the argument is the Apple Watch's name")
                : String(localized: "The watch app didn't install on \(name): \(Self.installFailure(outcome))", comment: "Note after installing an app with a watch app; the arguments are the Apple Watch's name and the reason"))
        }
        return ShortcutActions.sentences(notes)
    }

    private func deviceUDID() async -> String? {
        if UserDefaults.standard.string(forKey: "pairedUDID") == nil {
            await probe.identify(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort)
        }
        return UserDefaults.standard.string(forKey: "pairedUDID")
    }

    /// Ends the refresh or install under way (core/src/stop.rs): the sign-in, signing, tunnel or
    /// install running now stops at its next wait, a 2FA prompt is answered with a cancel, and a
    /// refresh run skips the apps it hadn't reached. What the device already received stays.
    func stop() {
        guard busy, !stopping else { return }
        stopping = true
        status = String(localized: "Stopping…", comment: "Library status after Stop is tapped, until the install or refresh ends")
        if account.twoFactor != nil { account.answerTwoFactor("abort") }
        downloading?.cancel()
        finishInstallReview(nil)
        apparition_stop()
        log.notice("stop requested")
    }

    /// The core's message for work Stop ended (`STOPPED` in core/src/stop.rs).
    nonisolated static let stoppedText = "Stopped before it finished"

    /// Signs in for work that signs with the Apple ID: nil when there's a session, else why not.
    /// Within a refresh run, only the first app tries; the others get the same reason.
    private func signInFailure() async -> String? {
        if let runSignInFailure { return runSignInFailure }
        if await account.signInWithRememberedPassword() { return nil }
        let reason = account.notSignedInReason
        if inRefreshRun { runSignInFailure = reason }
        return reason
    }

    private func signAndInstall(_ record: inout InstalledApp) async -> String {
        if removedWhileBusy.contains(record.id) { return Self.stoppedResult }
        if record.needsInstallReview == true { return fail(&record, String(localized: "Review Install Options before refreshing with a different signer.", comment: "Error on an app's card after its signer changed; Install Options is the app's review screen")) }
        if let missingPairing { return fail(&record, missingPairing) }
        // Before signing: an anisette server on the companion moves with it.
        await probe.prepareRoute(host: probe.defaultTunnelHost)
        guard let udid = await deviceUDID() else {
            return fail(&record, noUDIDReason)
        }
        let name = UserDefaults.standard.string(forKey: "pairedName") ?? ThisDevice.name
        let path = AccountModel.appsDir.appendingPathComponent(record.ipaFile).path
        var signingPath = path
        if let selection = record.selectedExtensions {
            let reply = await Task.detached { AccountModel.call(apparition_install_inventory(path)) }.value
            guard reply["ok"] as? Bool == true, let raw = reply["inventory"],
                  let data = try? JSONSerialization.data(withJSONObject: raw),
                  let inventory = try? JSONDecoder().decode(InstallInventory.self, from: data) else {
                return fail(&record, reply["error"] as? String ?? String(localized: "Couldn't inspect the app's extensions.", comment: "Error on an app's card"))
            }
            let retained = selection.filter { id in inventory.extensions.contains { $0.id == id } }
            let json = String(data: (try? JSONEncoder().encode(retained)) ?? Data(), encoding: .utf8) ?? "[]"
            let prepared = await Task.detached { AccountModel.call(apparition_select_extensions(path, json)) }.value
            guard prepared["ok"] as? Bool == true, let selectedPath = prepared["path"] as? String else {
                return fail(&record, prepared["error"] as? String ?? String(localized: "Couldn't prepare the app's extensions.", comment: "Error on an app's card"))
            }
            signingPath = selectedPath
        }
        let signer = signing.signer(for: record)
        if record.selectedExtensions != nil, let chosen = record.signWith, chosen != signer {
            return fail(&record, String(localized: "The chosen signer is no longer available. Review Install Options before refreshing.", comment: "Error on an app's card; Install Options is the app's review screen"))
        }
        // The copy whose data this install takes over: the one chosen at install time, else the one
        // the library installed before, when the signer changed.
        let previousId = record.selectedExtensions != nil ? record.takeOver : record.takeOver ?? (signing.movesData ? record.installedBundleId : nil)
        if record.takeOver == nil, previousId != record.assignedBundleId { record.takeOver = previousId }
        upsert(record)
        let signed: [String: Any]
        if signer == SigningStore.appleID {
            if let reason = await signInFailure() { return fail(&record, reason) }
            // A watch app needs the paired Watch registered on the team; only the iPhone can say which.
            if ThisDevice.noun == "iPhone", Self.hasWatchApp(signingPath) {
                status = String(localized: "Asking \(ThisDevice.name) about its Apple Watch…", comment: "Library status before signing an app with a watch app; the argument is the iPhone's name")
                _ = await probe.pairedWatches(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort)
            }
            if let target = record.assignedBundleId {
                guard record.assignedTeam == account.team?.id else { return fail(&record, String(localized: "This App ID is assigned to another team. Review the install with the selected Apple ID first.", comment: "Error on an app's card")) }
                let selectedPath = signingPath
                signed = await Task.detached { AccountModel.call(apparition_sign_assigned(selectedPath, udid, name, target)) }.value
            } else {
                signed = await AccountModel.signFile(signingPath, udid: udid, deviceName: name, stripExtensions: record.selectedExtensions == nil && record.stripExtensions)
            }
        } else {
            // An imported certificate signs on its own: no sign-in, no anisette, no slots.
            signed = await SigningStore.signFile(signingPath, identityId: signer, udid: udid, stripExtensions: record.selectedExtensions == nil && record.stripExtensions,
                                                 profile: await profileHint(for: record))
        }
        guard signed["ok"] as? Bool == true, let signedPath = signed["signedPath"] as? String else {
            if signed["code"] as? String == "sharedCertificate" {
                certificateChoice = CertificateChoice(appName: record.name, retry: .app(id: record.id))
                return fail(&record, Self.sharedCertificateMessage, logged: "stopped before making a second certificate")
            }
            return fail(&record, Self.signFailure(signed))
        }
        if signer == SigningStore.appleID { certificateChoice = nil }
        let main = AccountModel.inspect(URL(fileURLWithPath: signedPath), udid: udid).first
        // installd can't replace an app with a copy from another team, and says so cryptically.
        if record.discardDestinationData != true, let bundleId = main?.bundleId, let team = main?.profileTeam,
           let other = await conflictingTeam(bundleId: bundleId, team: team) {
            try? FileManager.default.removeItem(atPath: signedPath)
            return fail(&record, String(localized: "This \(ThisDevice.noun) already has \(bundleId) signed by team \(other), and \(ThisDevice.os) won't replace it with a copy signed by team \(team). Sign it with team \(other)'s certificate, or delete the app from the \(ThisDevice.home) first (its data goes with it).", comment: "Error on an app's card; the arguments are the device (iPhone, iPad, Apple TV or headset), a bundle ID, the installed copy's team ID, the OS name, the new team ID, the installed team ID again and the Home Screen's name"),
                        logged: "installed copy belongs to another team")
        }
        if let expected = record.reviewedBundleId, main?.bundleId != expected {
            try? FileManager.default.removeItem(atPath: signedPath)
            return fail(&record, String(localized: "The provisioning profile now uses a different App ID. Review Install Options before installing.", comment: "Error on an app's card; Install Options is the app's review screen"))
        }
        if record.discardDestinationData == true, let target = main?.bundleId {
            guard target != Bundle.main.bundleIdentifier else { return fail(&record, String(localized: "Apparition can't replace itself with another app.", comment: "Error on an app's card")) }
            let listing = await probe.listApps(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort)
            guard listing == "ok" else { return fail(&record, String(localized: "Couldn't check the app on the device before deleting its data: \(listing)", comment: "Error on an app's card; the argument is the reason")) }
            if installedOnDevice(target) != nil {
                let removed = await probe.uninstall(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort, bundleId: target)
                guard removed == "ok" else { return fail(&record, String(localized: "Couldn't delete the data of the app on the device: \(removed)", comment: "Error on an app's card; the argument is the reason")) }
            }
            record.discardDestinationData = nil
            upsert(record)
        }
        let watchOnly = signed["watchOnly"] as? Bool == true
        // A bare Watch app goes only to the Watch, through the iPhone.
        let outcome = watchOnly ? "ok" : await probe.install(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort, appPath: signedPath,
                                          sourceIPA: path)
        var watchNote: String?
        if outcome == "ok" || outcome == "queued" {
            watchNote = await installWatchApp(signed: signed, signedPath: signedPath, appName: record.name)
        }
        try? FileManager.default.removeItem(atPath: signedPath)
        if let blocking = AppLimit.blockingApps(in: outcome) {
            appLimit = AppLimit(blocking: blocking, appName: record.name, retry: .app(id: record.id))
            return fail(&record, Self.appLimitMessage(blocking), logged: "free-profile app limit reached")
        }
        appLimit = nil
        guard outcome == "ok" else {
            return fail(&record, Self.installFailure(outcome))
        }
        if watchOnly, lastWatchInstall == nil {
            return fail(&record, watchNote.flatMap { $0.isEmpty ? nil : $0 }
                        ?? String(localized: "The watch app didn't install on the Apple Watch.", comment: "Error on an app's card"))
        }
        if let target = main?.bundleId, let team = main?.profileTeam {
            assignments.complete(target: target, team: team)
        }
        // Keep the profile that worked, so later refreshes don't depend on the device's listing.
        if signer != SigningStore.appleID, record.profileHint == nil, let uuid = signed["profile"] as? String,
           let profile = signing.profiles.first(where: { $0.uuid == uuid }) {
            record.profileHint = ProfileHint(uuid: uuid, name: profile.name, appIdPattern: profile.appIdPattern, team: profile.teamId)
            record.profileChosenBy = "automatic"
        }
        // A bare Watch app isn't on the iPhone: only its watch record says where it is.
        record.installedBundleId = watchOnly ? nil : main?.bundleId
        if let watch = lastWatchInstall {
            record.watchAppId = watch.appId
            record.watchUDIDs = watch.udids
        }
        record.signedAt = DebugTime.iso(Date())
        record.expiresAt = main?.profileExpires
        record.signedWith = signing.signerName(signer)
        record.lastError = nil
        var notes: [String] = []
        if let previousId, let newId = main?.bundleId, previousId != newId {
            let transfer = await moveData(from: previousId, to: newId)
            if !transfer.message.isEmpty { notes.append(transfer.message) }
            if transfer.complete { record.takeOver = nil }
        } else {
            record.takeOver = nil
        }
        if let watchNote, !watchNote.isEmpty { notes.append(watchNote) }
        runNotes += notes
        return "ok, expires \(record.expiresAt ?? "?")" + notes.map { "; " + $0 }.joined()
    }

    /// Copies the data of `previousId`, the app's copy under another bundle ID, to the copy just
    /// installed as `newId`, then removes the old one once everything arrived. The new copy hasn't
    /// run yet. Returns what to add to the install's result:
    /// nothing when the old copy is gone, and the reason when its data stayed behind (the old copy
    /// is then still installed).
    private func moveData(from previousId: String, to newId: String) async -> (message: String, complete: Bool) {
        let own = Bundle.main.bundleIdentifier
        guard previousId != own, newId != own else { return ("", true) }
        let listing = await probe.listApps(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort)
        guard listing == "ok" else {
            return (String(localized: "Couldn't check the previous copy (\(listing)), so its data hasn't moved yet.", comment: "Note after installing an app over a copy signed by another team; the argument is the reason"), false)
        }
        guard let old = probe.deviceApps.first(where: { $0.bundleId == previousId }) else { return ("", true) }
        let name = displayName(of: previousId)
        guard old.debuggable else {
            log.notice("old copy isn't development-signed; data left")
            return (String(localized: "\(name)'s data stayed in the old copy (\(previousId)): it isn't development-signed, so its data can't be read.", comment: "Note after installing an app over a copy signed by another team; the arguments are the app's name and the old copy's bundle ID"), false)
        }
        let host = probe.defaultTunnelHost, port = probe.defaultTunnelPort
        let (outcome, move) = await probe.migrateData(host: host, port: port, from: previousId, to: newId)
        guard outcome == "ok", let move else {
            log.error("data move failed")
            let reason = outcome.hasPrefix("error: ") ? String(outcome.dropFirst(7)) : outcome
            return (String(localized: "\(name)'s data didn't move: \(reason). The old copy (\(previousId)) is still installed.", comment: "Note after installing an app over a copy signed by another team; the arguments are the app's name, the reason and the old copy's bundle ID"), false)
        }
        guard move.complete else {
            log.error("data move incomplete: \(move.failed.count, privacy: .public) files")
            return (ShortcutActions.sentences([
                String(localized: "Some of \(name)'s data didn't copy, so the old copy (\(previousId)) is still installed.", comment: "Note after installing an app over a copy signed by another team; the arguments are the app's name and the old copy's bundle ID"),
                String(localized: "\(move.failed.count) files didn't copy.", comment: "Note after moving an app's data to its new copy; the argument is a number of files"),
            ]), false)
        }
        let removed = await probe.uninstall(host: host, port: port, bundleId: previousId)
        log.info("moved \(move.summary, privacy: .public) of data to the new copy")
        let size = ByteCountFormatter.string(fromByteCount: Int64(move.bytes), countStyle: .file)
        if removed == "ok" {
            assignments.remove(target: previousId)
            return (String(localized: "Moved \(size) of data from the copy signed by team \(old.teamId ?? "?") and removed that copy.", comment: "Note after installing an app over a copy signed by another team; the arguments are a size like 12 MB and a team ID"), true)
        }
        return (String(localized: "Moved \(size) of data, but couldn't remove the old copy (\(previousId)). Delete it from the \(ThisDevice.home).", comment: "Note after installing an app over a copy signed by another team; the arguments are a size like 12 MB, the old copy's bundle ID and the Home Screen's name (Home View on Vision Pro)"), false)
    }


    // MARK: Apparition itself

    /// What re-signs Apparition: the imported certificate its profile names, else the Apple ID.
    /// Either way it keeps the installed bundle ID and team, or the refresh is refused.
    var selfSigner: String {
        signing.identities.first { !$0.expired && selfApp?.certificateIds.contains($0.id) == true }?.id ?? SigningStore.appleID
    }

    var selfIsDue: Bool {
        guard let expires = selfApp?.expires else { return false }
        return expires.timeIntervalSinceNow <= Self.refreshMargin
    }

    /// A newer release this copy can install: one for this platform, signed by a release key.
    var availableUpdate: SelfUpdate.Latest? {
        guard let latest = updateCheck.latest, latest.appSize != nil,
              SelfUpdate.isNewer(latest.version, than: SelfUpdate.currentVersion) else { return nil }
        return latest
    }

    /// Asks apparition.illixion.com for the latest release. Only when a person asks (the card's
    /// Check for Update, Shortcuts' Check for Updates option): Apparition never contacts the release
    /// site on its own.
    func checkForUpdate() async {
        if updateCheck.checking { return }
        updateCheck.checking = true
        defer { updateCheck.checking = false }
        do {
            updateCheck.latest = try await SelfUpdate.latest()
            updateCheck.error = nil
            log.info("latest release \(self.updateCheck.latest?.version ?? "?", privacy: .public), this is \(SelfUpdate.currentVersion, privacy: .public)")
        } catch {
            // What failed to verify isn't offered, even if an earlier check had it.
            updateCheck.latest = nil
            updateCheck.error = "\(error)"
            log.error("update check failed: \(error, privacy: .private)")
        }
        updateCheck.checkedAt = Date()
    }

    /// Downloads the latest release, signs it like a self-refresh and installs it over this copy,
    /// keeping its data. It applies when Apparition next closes.
    func updateSelf() async {
        await runSelf(trigger: "update", work: .updateSelf) { runStartedAt in
            let downloaded: SelfUpdate.Downloaded
            do {
                downloaded = try await SelfUpdate.download()
            } catch {
                return self.selfFail(String(localized: "Couldn't download the update: \(String(describing: error))", comment: "Error on Apparition's card; the argument is the reason"))
            }
            defer { SelfUpdate.cleanUp() }
            guard SelfUpdate.isNewer(downloaded.version, than: SelfUpdate.currentVersion) else {
                return self.selfFail(String(localized: "The site's latest release is \(downloaded.version), which isn't newer than this copy (\(SelfUpdate.currentVersion)).", comment: "Error on Apparition's card; the arguments are version numbers"))
            }
            return await self.signAndInstallSelf(runStartedAt: runStartedAt, update: downloaded)
        }
    }

    /// Re-signs Apparition now, due or not; the update applies when the app next closes.
    func refreshSelf() async {
        await runSelf(trigger: "self", work: .refreshSelf) { runStartedAt in
            await self.signAndInstallSelf(runStartedAt: runStartedAt)
        }
    }

    private func runSelf(trigger: String, work: Work, _ body: @escaping (String) async -> String) async {
        var run = RefreshRun(startedAt: DebugTime.iso(Date()), trigger: trigger)
        refreshRuns.insert(run, at: 0)
        save()
        await exclusive(work) {
            let outcome = await body(run.startedAt)
            run.results[Self.selfResultKey] = outcome
            return outcome
        }
        run.finishedAt = DebugTime.iso(Date())
        if let index = refreshRuns.firstIndex(where: { $0.startedAt == run.startedAt && $0.trigger == trigger }) {
            if run.results.isEmpty { run.results["-"] = "busy" }
            refreshRuns[index] = run
        }
        save()
    }

    /// Copies the installed bundle (or `update`'s, a newer release), signs it with `selfSigner`
    /// under the same bundle ID and team, and installs it over the running copy, which keeps
    /// the app's data.
    private func signAndInstallSelf(runStartedAt: String?, update: SelfUpdate.Downloaded? = nil) async -> String {
        await probe.prepareRoute(host: probe.defaultTunnelHost)
        guard let me = selfApp, let team = me.teamId else {
            return selfFail(String(localized: "This copy of Apparition has no provisioning profile to renew.", comment: "Error on Apparition's card"))
        }
        if let missingPairing { return selfFail(missingPairing) }
        guard let udid = await deviceUDID() else { return selfFail(noUDIDReason) }
        let name = UserDefaults.standard.string(forKey: "pairedName") ?? ThisDevice.name
        let signer = selfSigner
        var signingId: String?
        if signer == SigningStore.appleID {
            if let reason = await signInFailure() { return selfFail(reason) }
            guard account.team?.id == team else {
                return selfFail(String(localized: "Apparition was installed by team \(team), but the Apple ID signs for team \(account.team?.id ?? "?"), so it would install as a second copy. Sign in with the Apple ID that installed it, or import the certificate that signed it.", comment: "Error on Apparition's card; the arguments are team IDs"))
            }
            // isideload appends the team ID itself.
            guard let base = me.appleIDBaseBundleId(team: team) else {
                return selfFail(String(localized: "Apparition's bundle ID (\(me.bundleId)) doesn't end in its team ID, so the Apple ID would rename it. Import the certificate that signed it.", comment: "Error on Apparition's card; the argument is a bundle ID"))
            }
            signingId = base
        }

        let copy: URL
        do {
            // A release is built as the plain bundle ID; it has to install as this copy's.
            copy = if let update {
                try SelfApp.copyBundle(from: update.appURL, bundleId: signingId ?? me.bundleId)
            } else {
                try SelfApp.copyBundle(bundleId: signingId)
            }
        } catch {
            return selfFail(String(localized: "Couldn't copy Apparition for signing: \(String(describing: error))", comment: "Error on Apparition's card; the argument is the reason"))
        }
        defer { try? FileManager.default.removeItem(at: copy.deletingLastPathComponent()) }
        let signed: [String: Any] = if signer == SigningStore.appleID {
            await AccountModel.signFile(copy.path, udid: udid, deviceName: name, stripExtensions: false)
        } else {
            // An update is unsigned, so the Keychain groups to keep come from the running copy.
            await SigningStore.signFile(copy.path, identityId: signer, udid: udid, stripExtensions: false,
                                        previousApp: update == nil ? nil : Bundle.main.bundleURL.path)
        }
        guard signed["ok"] as? Bool == true, let signedPath = signed["signedPath"] as? String else {
            if signed["code"] as? String == "sharedCertificate" {
                certificateChoice = CertificateChoice(appName: "Apparition", retry: update == nil ? .selfRefresh : .selfUpdate)
                return selfFail(Self.sharedCertificateMessage, logged: "stopped before making a second certificate")
            }
            return selfFail(Self.signFailure(signed))
        }
        if signer == SigningStore.appleID { certificateChoice = nil }
        let main = AccountModel.inspect(URL(fileURLWithPath: signedPath), udid: udid).first
        guard main?.bundleId == me.bundleId, main?.profileTeam == team else {
            return selfFail(String(localized: "Signing gave \(main?.bundleId ?? "?") (team \(main?.profileTeam ?? "?")) instead of \(me.bundleId) (team \(team)), which would install a second copy, so it wasn't installed.", comment: "Error on Apparition's card; the arguments are a bundle ID, a team ID, Apparition's bundle ID and its team ID"))
        }

        let signedWith = signing.signerName(signer)
        selfRecord.pending = PendingSelfRefresh(startedAt: DebugTime.iso(Date()), runStartedAt: runStartedAt,
                                                previousExpires: me.expires.map(DebugTime.iso),
                                                previousStamp: SelfApp.installStamp(), signedWith: signedWith,
                                                version: update?.version)
        save()
        log.info("installing over itself")
        // installd waits for Apparition to close before applying the update, so don't wait for that.
        let outcome = await probe.install(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort, appPath: signedPath,
                                          detachAfterMs: 20_000)
        if outcome == "queued" {
            let what = update.map { "install \($0.version)" } ?? "apply the update"
            // installd applies the update once Apparition closes, and a visionOS app can't be closed from outside it,
            // so close it here, as an install of any other app closes that app: at once when nobody is using
            // Apparition (a refresh the system started), after asking when they are. Never under a JIT session, which
            // would end with it.
            if probe.jitSessions.isEmpty {
                if UIApplication.shared.applicationState == .background {
                    log.info("closing Apparition so its queued update applies")
                    closeToApplyUpdate()
                    return "ok, closing Apparition to \(what) (expires \(main?.profileExpires ?? "?"))"
                }
                closeToApply = what
            }
            return "ok, waiting: close Apparition to \(what) (expires \(main?.profileExpires ?? "?"))"
        }
        selfRecord.pending = nil
        if let blocking = AppLimit.blockingApps(in: outcome) {
            appLimit = AppLimit(blocking: blocking, appName: "Apparition", retry: update == nil ? .selfRefresh : .selfUpdate)
            return selfFail(Self.appLimitMessage(blocking), logged: "free-profile app limit reached")
        }
        appLimit = nil
        guard outcome == "ok" else {
            return selfFail(Self.installFailure(outcome))
        }
        selfRecord.signedAt = DebugTime.iso(Date())
        selfRecord.signedWith = signedWith
        selfRecord.lastError = nil
        save()
        return "ok, expires \(main?.profileExpires ?? "?") (applies when Apparition next opens)"
    }

    /// Set while Apparition's own update waits in installd and Apparition is in use: what closing would do
    /// ("install 1.0.1"), for the Library to ask about.
    var closeToApply: String?

    /// Ends Apparition so installd applies its queued update, the way closing the app from the app switcher would.
    /// The state is saved first, and the exit waits a moment for the log and the last results to be written.
    func closeToApplyUpdate() {
        closeToApply = nil
        save()
        Task {
            try? await Task.sleep(for: .seconds(1))
            exit(0)
        }
    }

    /// `logged` replaces the message in the log when it names other apps.
    private func selfFail(_ message: String, logged: String? = nil) -> String {
        if stopping || message.contains(Self.stoppedText) { return Self.stoppedResult }
        selfRecord.lastError = message
        save()
        log.error("Apparition: \(LogScrub.text(logged ?? message), privacy: .public)")
        return "error: \(message)"
    }

    /// After a self-refresh ended the app: the profile now embedded says whether it took.
    private func finishPendingSelfRefresh() {
        guard let pending = selfRecord.pending else { return }
        selfRecord.pending = nil
        let outcome: String
        let replaced = pending.previousStamp.map { $0 != SelfApp.installStamp() }
            ?? Date.iso(pending.previousExpires).map { previous in selfApp?.expires.map { $0 > previous } ?? false } ?? false
        if replaced, let expires = selfApp?.expires {
            selfRecord.signedAt = pending.startedAt
            selfRecord.signedWith = pending.signedWith
            selfRecord.lastError = nil
            outcome = (pending.version == nil ? "ok" : "ok, updated to \(SelfUpdate.currentVersion)") + ", expires \(DebugTime.iso(expires))"
        } else {
            selfRecord.lastError = String(localized: "The reinstall didn't take: this is still the copy from before.", comment: "Error on Apparition's card after a self-refresh or update didn't apply")
            outcome = "error: \(selfRecord.lastError!)"
        }
        if let index = refreshRuns.firstIndex(where: { $0.startedAt == pending.runStartedAt }) {
            refreshRuns[index].results[Self.selfResultKey] = outcome
            refreshRuns[index].finishedAt = refreshRuns[index].finishedAt ?? pending.startedAt
        }
        save()
        log.info("self-refresh finished after relaunch: \(outcome.hasPrefix("ok") ? "ok" : "failed", privacy: .public)")
    }

    /// `logged` replaces the message in the log when it names other apps.
    private func fail(_ record: inout InstalledApp, _ message: String, logged: String? = nil) -> String {
        if stopping || message.contains(Self.stoppedText) { return Self.stoppedResult }
        record.lastError = message
        log.error("\(record.name, privacy: .public): \(LogScrub.text(logged ?? message), privacy: .public)")
        return "error: \(message)"
    }

    /// Blames LocalDevVPN or the companion only when the tunnel or the service connection
    /// failed; past that, installd answered and its reason is the whole story.
    private static func installFailure(_ outcome: String) -> String {
        let reason = outcome.hasPrefix("error: ") ? String(outcome.dropFirst(7)) : outcome
        // No pairing, or one the device turned down: the message says what to do.
        if PairingRecord.problem(in: outcome) != nil { return reason }
        return ProbeModel.isUnreachable(reason)
            ? String(localized: "Install failed (is LocalDevVPN connected, or the companion running?): \(reason)", comment: "Error when the device couldn't be reached to install; the argument is the reason")
            : String(localized: "Install failed: \(reason)", comment: "Error when the device refused an install; the argument is its reason")
    }

    /// The signer's failure, as an app's card shows it.
    private static func signFailure(_ signed: [String: Any]) -> String {
        guard let error = signed["error"] as? String else {
            return String(localized: "Signing failed.", comment: "Error on an app's card when the signer gave no reason")
        }
        return String(localized: "Signing failed: \(error)", comment: "Error on an app's card; the argument is the signer's reason")
    }

    private static func appLimitMessage(_ blocking: [String]) -> String {
        blocking.isEmpty
            ? String(localized: "This \(ThisDevice.noun) already has as many apps signed by free Apple IDs as \(ThisDevice.os) allows. Remove one, then try again.", comment: "Error when installd's limit of three free-profile apps is reached; the arguments are the device (iPhone, iPad, Apple TV or headset) and the OS name")
            : String(localized: "This \(ThisDevice.noun) already has as many apps signed by free Apple IDs as \(ThisDevice.os) allows: \(blocking.joined(separator: ", "))", comment: "Error when installd's limit of three free-profile apps is reached; the arguments are the device (iPhone, iPad, Apple TV or headset), the OS name and the bundle IDs holding the slots")
    }

    private func download(_ app: Sources.App) async throws -> String {
        let safe = app.id.replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: ":", with: "_")
        let file = "\(safe)-\(app.version).ipa"
        let destination = AccountModel.appsDir.appendingPathComponent(file)
        if FileManager.default.fileExists(atPath: destination.path) { return file }
        guard let url = URL(string: app.downloadURL) else {
            throw IDevice.ProbeError(String(localized: "The source's download link for \(app.name) isn't a valid address.", comment: "Install error; the argument is the app's name"))
        }
        guard url.scheme == "https" else {
            throw IDevice.ProbeError(String(localized: "\(app.name)'s download isn't over https://, so anyone on the way could change it. Apparition doesn't take it.", comment: "Install error; the argument is the app's name"))
        }
        status = String(localized: "Downloading \(app.name) \(app.version)…", comment: "Library status; the arguments are the app's name and version")
        // Held so Stop can cancel it: the core's stop doesn't reach URLSession.
        let request = Sources.downloadRequest(for: url, token: GitHubAccount.token())
        let fetch = Task { try await SafeSession.download(for: request) }
        downloading = fetch
        defer { downloading = nil }
        let (temporary, response) = try await fetch.value
        let code = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard code == 200 else {
            switch code {
            case 404, 410:
                throw IDevice.ProbeError(String(localized: "\(app.name)'s download is gone (HTTP \(code)): the source still lists a file its developer removed. Try another source for it.", comment: "Install error; the arguments are the app's name and an HTTP status code"))
            case 401, 403:
                throw IDevice.ProbeError(String(localized: "The server refused \(app.name)'s download (HTTP \(code)). The source may need its own app or account.", comment: "Install error; the arguments are the app's name and an HTTP status code"))
            default:
                throw IDevice.ProbeError(String(localized: "Downloading \(app.name) failed (HTTP \(code)).", comment: "Install error; the arguments are the app's name and an HTTP status code"))
            }
        }
        try await Self.keepAsIPA(temporary, to: destination, subject: .download(app.name))
        account.refreshDownloads()
        return file
    }

    /// Keeps a download as the app's IPA. An IPA is a zip. A .deb package holds the app inside
    /// (Kodi and many older apps are published that way): it's repacked as an IPA, so signing and
    /// refreshing work as for any app. Anything else: say what a source linked instead, rather than
    /// the signer's zip error.
    /// What `keepAsIPA` is keeping, for its errors: a file someone opened, or an app's download.
    private enum KeptFile {
        case file(String)
        case download(String)

        var noApp: String {
            switch self {
            case .file(let name): String(localized: "\(name) is a package with no app Apparition can unpack", comment: "Error reading an opened .deb file; the argument is the file's name; a reason follows")
            case .download(let app): String(localized: "\(app)'s download is a package with no app Apparition can unpack", comment: "Install error for a .deb download; the argument is the app's name; a reason follows")
            }
        }
        var marketplace: String {
            switch self {
            case .file(let name): String(localized: "\(name) is an EU App Marketplace (AltStore PAL) package manifest, not an IPA, so it can't be sideloaded.", comment: "Error reading an opened file; the argument is the file's name")
            case .download(let app): String(localized: "\(app)'s download is an EU App Marketplace (AltStore PAL) package manifest, not an IPA, so it can't be sideloaded.", comment: "Install error; the argument is the app's name")
            }
        }
        var webPage: String {
            switch self {
            case .file(let name): String(localized: "\(name) is a web page, not an IPA: the link behind it needs a browser.", comment: "Error reading an opened file; the argument is the file's name")
            case .download(let app): String(localized: "\(app)'s download is a web page, not an IPA: the link behind it needs a browser.", comment: "Install error; the argument is the app's name")
            }
        }
        var unknown: String {
            switch self {
            case .file(let name): String(localized: "\(name) isn't an IPA or a .deb package.", comment: "Error reading an opened file; the argument is the file's name")
            case .download(let app): String(localized: "\(app)'s download isn't an IPA or a .deb package.", comment: "Install error; the argument is the app's name")
            }
        }
    }

    private static func keepAsIPA(_ file: URL, to destination: URL, subject: KeptFile) async throws {
        let handle = try FileHandle(forReadingFrom: file)
        let head = (try? handle.read(upToCount: 512)) ?? Data()
        try? handle.close()
        if head.starts(with: [0x50, 0x4B]) {
            try FileManager.default.moveItem(at: file, to: destination)
            return
        }
        if head.starts(with: Array("!<arch>\n".utf8)) {
            let reply = await Task.detached { AccountModel.call(apparition_convert_package(file.path, destination.path)) }.value
            try? FileManager.default.removeItem(at: file)
            guard reply["ok"] as? Bool == true else {
                throw IDevice.ProbeError("\(subject.noApp): \(reply["error"] as? String ?? "?")")
            }
            return
        }
        let text = String(decoding: head, as: UTF8.self).lowercased()
        if text.contains("manifestschemaversion") || text.contains("distributionpackage") {
            throw IDevice.ProbeError(subject.marketplace)
        }
        if text.contains("<html") || text.contains("<!doctype") {
            throw IDevice.ProbeError(subject.webPage)
        }
        throw IDevice.ProbeError(subject.unknown)
    }

    private func upsert(_ record: InstalledApp) {
        guard !removedWhileBusy.contains(record.id) else { return }
        if let index = installed.firstIndex(where: { $0.id == record.id }) {
            installed[index] = record
        } else {
            installed.append(record)
        }
        save()
    }

    /// Runs one install or refresh at a time. Returns what it ended with (also kept in `status`), or
    /// nil when another was already running and nothing ran.
    @discardableResult
    private func exclusive(_ work: Work, _ body: () async throws -> String) async -> String? {
        guard !busy else {
            status = String(localized: "Apparition is busy with another install or refresh.", comment: "Library status when an install or refresh is asked for while another runs")
            statusIsError = false
            return nil
        }
        busy = true
        status = work.progress
        statusIsError = false
        runNotes = []
        defer { busy = false }
        let result: String
        do {
            result = try await body()
        } catch {
            result = stopping ? Self.stoppedResult : "error: \(error)"
        }
        status = work.finished(result, notes: runNotes)
        statusIsError = result.hasPrefix("error")
        log.info("\(work.logLabel, privacy: .public): \(LogScrub.text(result), privacy: .public)")
        return result
    }

    /// What a run under `exclusive` does: its words for the status line (localized) and the log (English).
    private enum Work {
        case install(String)
        case refresh(String)
        case remove(String)
        case updateSelf
        case refreshSelf

        var logLabel: String {
            switch self {
            case .install(let name): "install \(name)"
            case .refresh(let name): "refresh \(name)"
            case .remove(let name): "remove \(name)"
            case .updateSelf: "update Apparition"
            case .refreshSelf: "refresh Apparition"
            }
        }

        var progress: String {
            switch self {
            case .install(let name): String(localized: "Installing \(name)…", comment: "Library status while an app installs; the argument is the app's name")
            case .refresh(let name): String(localized: "Refreshing \(name)…", comment: "Library status while an app is re-signed and reinstalled; the argument is the app's name")
            case .remove(let name): String(localized: "Removing \(name)…", comment: "Library status while an app is deleted from the device; the argument is the app's name")
            case .updateSelf: String(localized: "Updating Apparition…", comment: "Library status while Apparition downloads and installs its own update")
            case .refreshSelf: String(localized: "Refreshing Apparition…", comment: "Library status while Apparition re-signs itself")
            }
        }

        /// The status line once the run ended with `result` (an internal result: "ok…", "error: …").
        func finished(_ result: String, notes: [String]) -> String {
            if result.hasPrefix("error") {
                let reason = result.hasPrefix("error: ") ? String(result.dropFirst(7)) : result
                switch self {
                case .install(let name): return String(localized: "Couldn't install \(name): \(reason)", comment: "Library status after an install failed; the arguments are the app's name and the reason")
                case .refresh(let name): return String(localized: "Couldn't refresh \(name): \(reason)", comment: "Library status after a refresh failed; the arguments are the app's name and the reason")
                case .remove(let name): return String(localized: "Couldn't remove \(name): \(reason)", comment: "Library status after deleting an app from the device failed; the arguments are the app's name and the reason")
                case .updateSelf: return String(localized: "Couldn't update Apparition: \(reason)", comment: "Library status after Apparition's own update failed; the argument is the reason")
                case .refreshSelf: return String(localized: "Couldn't refresh Apparition: \(reason)", comment: "Library status after Apparition's own refresh failed; the argument is the reason")
                }
            }
            if result == LibraryModel.stoppedResult {
                return String(localized: "Stopped before it finished.", comment: "Library status after Stop ended an install or refresh")
            }
            if result == "cancelled" {
                switch self {
                case .install(let name): return String(localized: "Installing \(name) was cancelled.", comment: "Library status after the install review was cancelled; the argument is the app's name")
                default: return String(localized: "Cancelled.", comment: "Library status after a run was cancelled")
                }
            }
            if result == "partial", case .remove(let name) = self {
                return String(localized: "Not all of \(name) came off the device.", comment: "Library status when removing an app left part of it (its watch app, say) behind; the argument is the app's name")
            }
            let done: String
            switch self {
            case .install(let name): done = String(localized: "Installed \(name).", comment: "Library status after an install; the argument is the app's name")
            case .refresh(let name): done = String(localized: "Refreshed \(name).", comment: "Library status after a refresh; the argument is the app's name")
            case .remove(let name): done = String(localized: "Removed \(name).", comment: "Library status after deleting an app from the device; the argument is the app's name")
            case .updateSelf:
                done = result.contains("closing") ? String(localized: "Closing Apparition to install the update.", comment: "Library status: the update is signed and waits for Apparition to close, which it does now")
                    : result.contains("waiting") ? String(localized: "The update is ready. Close Apparition to install it.", comment: "Library status: the update is signed and waits for Apparition to close")
                    : String(localized: "Updated Apparition.", comment: "Library status after Apparition's own update")
            case .refreshSelf:
                done = result.contains("closing") ? String(localized: "Closing Apparition to apply its refresh.", comment: "Library status: the refresh is signed and waits for Apparition to close, which it does now")
                    : result.contains("waiting") ? String(localized: "Apparition is re-signed. Close it to apply the refresh.", comment: "Library status: the refresh is signed and waits for Apparition to close")
                    : String(localized: "Refreshed Apparition.", comment: "Library status after Apparition's own refresh")
            }
            return ShortcutActions.sentences([done] + notes)
        }
    }

    // MARK: Background refresh

    /// Registers both background tasks. Must run before the app finishes launching.
    func registerBackgroundTasks() {
        for id in [Self.refreshTaskId, Self.processingTaskId] {
            BGTaskScheduler.shared.register(forTaskWithIdentifier: id, using: nil) { [weak self] task in
                Task { @MainActor in self?.runBackground(task) }
            }
        }
    }

    private func runBackground(_ task: BGTask) {
        let trigger = task.identifier == Self.processingTaskId ? "background-processing" : "background"
        let force = UserDefaults.standard.bool(forKey: Self.forceNextBackgroundKey)
        UserDefaults.standard.set(false, forKey: Self.forceNextBackgroundKey)
        let work = Task { await refresh(force: force, trigger: trigger) }
        task.expirationHandler = { [weak self] in
            Task { @MainActor in self?.noteExpired(trigger: trigger) }
            work.cancel()
        }
        Task {
            let run = await work.value
            task.setTaskCompleted(success: run.expiredAt == nil && !run.results.values.contains { $0.hasPrefix("error") })
        }
    }

    private func noteExpired(trigger: String) {
        guard let index = refreshRuns.firstIndex(where: { $0.trigger == trigger && $0.finishedAt == nil })
            ?? refreshRuns.firstIndex(where: { $0.trigger == trigger }) else { return }
        refreshRuns[index].expiredAt = DebugTime.iso(Date())
        save()
        log.error("\(trigger, privacy: .public) run expired")
    }

    /// Asks for background runs: a short one about every 12 hours and a longer one when the
    /// system has time. They only succeed when the tunnel can open (the companion or
    /// LocalDevVPN) and the password is remembered; otherwise the run records why.
    func scheduleRefresh(after delay: TimeInterval = 12 * 3600) {
        let refresh = BGAppRefreshTaskRequest(identifier: Self.refreshTaskId)
        refresh.earliestBeginDate = Date(timeIntervalSinceNow: delay)
        let processing = BGProcessingTaskRequest(identifier: Self.processingTaskId)
        processing.earliestBeginDate = Date(timeIntervalSinceNow: delay)
        processing.requiresNetworkConnectivity = true
        for request in [refresh, processing] as [BGTaskRequest] {
            do {
                try BGTaskScheduler.shared.submit(request)
            } catch {
                log.error("\(request.identifier, privacy: .public) not scheduled: \(String(describing: error), privacy: .public)")
            }
        }
    }

    /// At launch: ask for runs only when none is pending, so a nearer request (from a run
    /// that already rescheduled, or the test hook) isn't pushed back 12 hours.
    func scheduleRefreshIfNeeded() async {
        let pending = await BGTaskScheduler.shared.pendingTaskRequests().map(\.identifier)
        if !pending.contains(Self.refreshTaskId) || !pending.contains(Self.processingTaskId) {
            scheduleRefresh()
        }
    }

    func pendingBackgroundTasks() async -> [[String: String]] {
        await BGTaskScheduler.shared.pendingTaskRequests().map { request in
            ["id": request.identifier, "earliest": request.earliestBeginDate.map(DebugTime.iso) ?? "-"]
        }
    }
}

#if DEBUG
extension LibraryModel {
    /// For ApparitionTests: a library as installs and a failed refresh leave it, without either.
    /// Nothing is saved. Debug builds only.
    func seedForTests(installed: [InstalledApp], status: String?) {
        self.installed = installed
        self.status = status
        self.statusIsError = status != nil
    }
}
#endif

extension LibraryModel {
    struct InstallExtension: Codable, Identifiable, Sendable {
        let id: String
        let name: String
        let path: String
        let extensionKit: Bool
        /// A watchOS app in `Watch/`, installed on the paired Apple Watch through the iPhone.
        var watch: Bool?
    }
    struct InstallInventory: Codable, Sendable {
        let id: String
        let name: String
        let extensions: [InstallExtension]
        var watchOnly: Bool? = nil
    }
    struct InstallReview: Identifiable {
        let id = UUID()
        let inventory: InstallInventory
        let appleID: Bool
        let target: String
        let selected: [String]
        let unsupported: Set<String>
        let candidates: [DeveloperSlots.AppID]
        let available: Int?
        let signingTeam: String?
        let installed: [ProbeModel.DeviceApp]
        let owners: [String: String]
        let reserved: Set<String>
        let extensionOwners: [String: String]
        let dataSource: String?
        /// For an imported certificate: every profile it can sign this app with here, and the
        /// one it would use (`profile`), with how that was decided (`hint`: the build's or the
        /// app's chosen profile; `automatic`: the best match).
        var profiles: [ProfileOption] = []
        var profile: String?
        var profileSource: String?
    }
    /// One profile an imported certificate can sign the app with, from `apparition_offline_install_plan`.
    struct ProfileOption: Decodable, Identifiable, Hashable {
        var id: String { uuid }
        let uuid: String
        let name: String
        let teamId: String
        let appIdPattern: String
        let kind: String?
        let debuggable: Bool
        let expires: String?
        /// Entitlements only an explicit App ID grants (increased memory limit and the like).
        let grants: [String]
        /// `aps-environment` (`development` or `production`) when the profile gives the app push notifications.
        var push: String? = nil
        /// The bundle ID the app is installed under with it, and the extensions it covers.
        let target: String
        let supportedExtensions: [String]
        var hint: ProfileHint { ProfileHint(uuid: uuid, name: name, appIdPattern: appIdPattern, team: teamId) }
    }
    struct InstallDecision {
        let target: String
        let extensions: [String]
        let discard: Bool
        var profile: String? = nil
    }

    /// Every foreground install reviews the downloaded archive, including updates and file imports.
    /// Refreshes use the persisted plan without presenting UI or enabling newly added extensions.
    /// `unattended` (a project build arriving from the Mac): skips the sheet when nothing in it
    /// needs a person, see `unattendedDecision`.
    private func reviewInstall(_ record: inout InstalledApp, unattended: Bool = false) async throws -> Bool {
        guard !removedWhileBusy.contains(record.id) else { return false }
        let signer = signing.signer(for: record)
        let appleID = signer == SigningStore.appleID
        if appleID, let failure = await signInFailure() { throw IDevice.ProbeError(failure) }
        let path = AccountModel.appsDir.appendingPathComponent(record.ipaFile).path
        let reply = await Task.detached { AccountModel.call(apparition_install_inventory(path)) }.value
        guard reply["ok"] as? Bool == true, let raw = reply["inventory"] else {
            throw IDevice.ProbeError(reply["error"] as? String ?? String(localized: "Couldn't inspect the app.", comment: "Install error"))
        }
        let inventory = try JSONDecoder().decode(InstallInventory.self, from: JSONSerialization.data(withJSONObject: raw))
        let team = reply["team"] as? String ?? ""
        if appleID && team.isEmpty { throw IDevice.ProbeError(String(localized: "Sign in and choose a signing team before reviewing App IDs.", comment: "Install error")) }
        let ids = appleID ? try await DeveloperSlots.appIDs() : nil
        var certificatePlan: [String: Any] = [:]
        if !appleID {
            guard let udid = await deviceUDID() else { throw IDevice.ProbeError(noUDIDReason) }
            let data = AccountModel.dataDir.path
            let hint = await profileHint(for: record)?.json
            certificatePlan = await Task.detached { AccountModel.call(apparition_offline_install_plan(data, path, signer, udid, hint)) }.value
            guard certificatePlan["ok"] as? Bool == true else { throw IDevice.ProbeError(certificatePlan["error"] as? String ?? String(localized: "Couldn't find a provisioning profile for this app.", comment: "Install error")) }
        }
        let signingTeam = appleID ? team : certificatePlan["team"] as? String ?? ""
        let listing = await probe.listApps(host: probe.defaultTunnelHost, port: probe.defaultTunnelPort)
        guard listing == "ok" else { throw IDevice.ProbeError(String(localized: "Couldn't check the installed apps before the review: \(listing)", comment: "Install error; the argument is the reason")) }
        let managedTargets = Set(installed.flatMap { [$0.assignedBundleId, $0.reviewedBundleId, $0.installedBundleId, $0.takeOver].compactMap { $0 } })
        assignments.reconcile(installed: Set(probe.deviceApps.map(\.bundleId)), managed: managedTargets)
        save()
        var owners: [String: String] = [:]
        var reserved: Set<String> = [Bundle.main.bundleIdentifier ?? ""]
        var extensionOwners: [String: String] = [:]
        for assignment in assignments.records where assignment.team == signingTeam && assignment.source != record.id {
            owners[assignment.target] = assignment.name
            let children = assignment.claims.subtracting([assignment.target])
            reserved.formUnion(children)
            for child in children { extensionOwners[child] = assignment.target }
        }
        for other in installed where other.id != record.id {
            guard let target = other.assignedBundleId ?? other.reviewedBundleId ?? other.installedBundleId,
                  other.assignedTeam == signingTeam || installedOnDevice(target)?.teamId == signingTeam else { continue }
            owners[target] = other.name
            var source = other.sourceBundleId
            var children = other.selectedExtensions ?? []
            if other.selectedExtensions == nil {
                let oldPath = AccountModel.appsDir.appendingPathComponent(other.ipaFile).path
                let oldReply = await Task.detached { AccountModel.call(apparition_install_inventory(oldPath)) }.value
                if let raw = oldReply["inventory"], let data = try? JSONSerialization.data(withJSONObject: raw),
                   let oldInventory = try? JSONDecoder().decode(InstallInventory.self, from: data) {
                    source = oldInventory.id
                    children = oldInventory.extensions.filter { !other.stripExtensions || !$0.extensionKit }.map(\.id)
                }
            }
            for child in children {
                if let source, child.hasPrefix(source + ".") {
                    let id = target + child.dropFirst(source.count)
                    reserved.insert(id)
                    extensionOwners[id] = target
                }
            }
            if let pending = other.takeOver { reserved.insert(pending) }
        }
        let previousAssignment = assignments.records.last { $0.source == record.id && $0.team == signingTeam }
        let target = appleID ? (record.assignedTeam == team ? record.assignedBundleId : nil) ?? previousAssignment?.target ?? "\(inventory.id).\(team)" : (certificatePlan["target"] as? String ?? inventory.id)
        let supported = Set(certificatePlan["supportedExtensions"] as? [String] ?? [])
        let unsupported = Set(inventory.extensions.filter { appleID ? $0.extensionKit : !supported.contains($0.id) }.map(\.id))
        let profiles = (certificatePlan["profiles"]).flatMap { try? JSONSerialization.data(withJSONObject: $0) }
            .flatMap { try? JSONDecoder().decode([ProfileOption].self, from: $0) } ?? []
        let resolved = certificatePlan["profile"] as? [String: Any]
        var review = InstallReview(inventory: inventory, appleID: appleID, target: target,
            selected: record.selectedExtensions ?? (record.installedBundleId == nil ? [] : inventory.extensions.filter { !record.stripExtensions || !$0.extensionKit }.map(\.id)), unsupported: unsupported, candidates: ids?.appIds ?? [], available: ids?.availableQuantity, signingTeam: signingTeam,
            installed: probe.deviceApps, owners: owners, reserved: reserved, extensionOwners: extensionOwners,
            // Data to offer to keep exists only in a copy that is on the device now: the library's record of an earlier
            // install (an app since deleted, or signed under an account no longer used) is no data to choose about.
            dataSource: [record.takeOver, record.installedBundleId, previousAssignment?.target, "\(inventory.id).\(team)"]
                .compactMap { $0 }.first { installedOnDevice($0) != nil })
        review.profiles = profiles
        review.profile = resolved?["uuid"] as? String
        review.profileSource = resolved?["source"] as? String
        guard !removedWhileBusy.contains(record.id) else { return false }
        let decision: InstallDecision?
        if unattended, let automatic = Self.unattendedDecision(review) {
            log.notice("install \(record.name, privacy: .public): signing plan from the build's profile, no review needed")
            decision = automatic
        } else {
            decision = await withCheckedContinuation { continuation in
                reviewContinuation = continuation
                installReview = review
            }
        }
        guard let decision, !removedWhileBusy.contains(record.id) else { return false }
        // A certificate's plan is the chosen profile's: its bundle ID and the extensions it covers.
        let option = appleID ? nil : profiles.first { $0.uuid == decision.profile }
        if !appleID, option == nil { throw IDevice.ProbeError(String(localized: "The chosen profile is no longer available.", comment: "Install error")) }
        let allowed = option.map { choice in Set(inventory.extensions.map(\.id).filter { choice.supportedExtensions.contains($0) }) }
        guard !reserved.contains(decision.target),
              (decision.target == (option?.target ?? target) || (appleID && ids?.appIds.contains(where: { $0.identifier == decision.target }) == true)),
              decision.extensions.allSatisfy({ id in inventory.extensions.contains { $0.id == id } && (allowed.map { $0.contains(id) } ?? !unsupported.contains(id)) }) else {
            throw IDevice.ProbeError(String(localized: "The chosen signing plan is no longer available.", comment: "Install error after the install review"))
        }
        for child in decision.extensions {
            guard child.hasPrefix(inventory.id + ".") else { throw IDevice.ProbeError(String(localized: "An extension ID doesn't belong to this app.", comment: "Install error after the install review")) }
            let assigned = decision.target + child.dropFirst(inventory.id.count)
            guard (!reserved.contains(assigned) || extensionOwners[assigned] == decision.target), owners[assigned] == nil else { throw IDevice.ProbeError(String(localized: "An extension ID is assigned to another app.", comment: "Install error after the install review")) }
        }
        if appleID, let available = ids?.availableQuantity {
            let registered = Set(ids?.appIds.map(\.identifier) ?? [])
            let requested = [decision.target] + decision.extensions.map { decision.target + $0.dropFirst(inventory.id.count) }
            guard requested.filter({ !registered.contains($0) }).count <= available else {
                throw IDevice.ProbeError(String(localized: "Not enough available App IDs. Remove extensions or reuse registered IDs.", comment: "Install error after the install review"))
            }
        }
        // Claim before signing: failed portal operations can still allocate IDs. An app whose
        // identity is reassigned must never refresh over its replacement, for either signer.
        installed.removeAll { $0.id != record.id && ($0.assignedBundleId == decision.target || $0.reviewedBundleId == decision.target || $0.installedBundleId == decision.target) }
        if appleID {
            record.assignedBundleId = decision.target
            record.assignedTeam = team
        } else {
            record.assignedBundleId = nil
            record.assignedTeam = signingTeam
        }
        record.takeOver = !decision.discard && review.dataSource != decision.target ? review.dataSource : nil
        record.reviewedBundleId = decision.target
        record.sourceBundleId = inventory.id
        record.needsInstallReview = nil
        // Pin the reviewed signer so changing the global default cannot silently change identities.
        record.signWith = signer
        record.selectedExtensions = decision.extensions
        record.discardDestinationData = decision.discard
        if let option {
            if option.uuid != review.profile {
                record.profileHint = option.hint
                record.profileChosenBy = "person"
            } else if review.profileSource != "hint" {
                // Kept so refreshes sign with the same one. A hint that resolved stays as it is
                // (with a build's keychain groups), since it resolves the same way next time.
                record.profileHint = option.hint
                record.profileChosenBy = "automatic"
            }
        }
        assignments.reserve(InstallAssignment(source: record.id, bundleId: inventory.id, name: record.name,
            team: signingTeam, target: decision.target, extensions: decision.extensions))
        upsert(record)
        // The assignment must reach disk before any IDs are allocated or an installed copy changes.
        let stored = Stored(sources: sources, installed: installed, refreshRuns: Array(refreshRuns.prefix(20)), selfRecord: selfRecord, assignments: assignments)
        try JSONEncoder().encode(stored).write(to: Self.stateURL, options: .atomic)
        guard StateVault.sync().failed.isEmpty else { throw IDevice.ProbeError(String(localized: "Couldn't keep the App ID assignment in the device vault.", comment: "Install error; the device vault is Apparition's Keychain backup of its state")) }
        return true
    }

    /// The plan for a project build arriving unattended (bas, Update all), when nothing in the
    /// review needs a person: an imported certificate (no App IDs to spend) using the profile the
    /// build was made for, every extension covered, and either nothing installed under that bundle
    /// ID or a copy from the same team, which updates in place and keeps its data. Anything else
    /// (another team's copy, data under another ID, an ID taken by another app) shows the review.
    static func unattendedDecision(_ review: InstallReview) -> InstallDecision? {
        guard !review.appleID, review.profileSource == "hint" || review.profileSource == "installed",
              let option = review.profiles.first(where: { $0.uuid == review.profile }) else { return nil }
        let target = option.target
        let extensions = review.inventory.extensions.map(\.id)
        guard extensions.allSatisfy(option.supportedExtensions.contains),
              review.owners[target] == nil, !review.reserved.contains(target) else { return nil }
        if let installed = review.installed.first(where: { $0.bundleId == target }), installed.teamId != option.teamId { return nil }
        if let source = review.dataSource, source != target { return nil }
        return InstallDecision(target: target, extensions: extensions, discard: false, profile: option.uuid)
    }

    func reviewInstalledApp(_ id: String) async {
        guard var record = installed.first(where: { $0.id == id }) else { return }
        await exclusive(.install(record.name)) {
            guard try await self.reviewInstall(&record) else { return "cancelled" }
            let outcome = await self.signAndInstall(&record)
            self.upsert(record)
            return outcome
        }
    }
}
