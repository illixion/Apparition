import DebugTrace
import Foundation
import Observation

private let log = DebugLogger(subsystem: Bundle.main.bundleIdentifier ?? "Apparition", category: "Signing")

/// The user's own signing certificates and provisioning profiles (core/src/identity.rs), for
/// signing without an Apple ID: a paid developer account's .p12 and year-long profiles that
/// list this headset. Which one signs an app is the app's own choice, else the default here.
@MainActor @Observable
final class SigningStore {
    struct Identity: Codable, Sendable, Identifiable, Hashable {
        /// The certificate's SHA-1 fingerprint.
        let id: String
        let name: String
        let teamId: String?
        let teamName: String?
        /// development, distribution or other.
        let kind: String
        let serialNumber: String?
        let expires: String?
        let expired: Bool
    }

    struct Profile: Codable, Sendable, Identifiable, Hashable {
        var id: String { uuid }
        let uuid: String
        let name: String
        let teamId: String
        let teamName: String?
        /// `com.example.app`, `com.example.*` or `*`.
        let appIdPattern: String
        /// development, adHoc, enterprise or appStore.
        let kind: String
        /// get-task-allow: apps signed with it can be launched with JIT.
        let debuggable: Bool
        /// `aps-environment` (`development` or `production`) when apps it signs can receive push notifications.
        var push: String? = nil
        let platforms: [String]
        /// Lists this device's OS among its platforms (or none); a tvOS-only profile can't sign here.
        let forPlatform: Bool?
        let deviceCount: Int
        let includesDevice: Bool?
        let expires: String?
        let expired: Bool
        /// The imported certificates this profile allows to sign.
        let identityIds: [String]
    }

    struct Failure: Error, CustomStringConvertible {
        let description: String
    }

    /// The signer value meaning "the signed-in Apple ID" (isideload makes the certificate
    /// and a 7-day profile).
    nonisolated static let appleID = "appleID"
    private nonisolated static let defaultSignerKey = "signWith"

    private(set) var identities: [Identity] = []
    private(set) var profiles: [Profile] = []

    /// What signs an app that hasn't chosen: `appleID` or an imported certificate's id.
    var defaultSigner: String = UserDefaults.standard.string(forKey: SigningStore.defaultSignerKey) ?? SigningStore.appleID {
        didSet { UserDefaults.standard.set(defaultSigner, forKey: Self.defaultSignerKey) }
    }

    private nonisolated static let movesDataKey = "movesDataOnSignerChange"

    /// Whether an app that comes back under another bundle ID (a different signer or team) takes
    /// the old copy's data along and replaces it. On by default: the library keeps one copy of
    /// each app, and a copy left behind would never be refreshed.
    var movesData: Bool = UserDefaults.standard.object(forKey: SigningStore.movesDataKey) as? Bool ?? true {
        didSet { UserDefaults.standard.set(movesData, forKey: Self.movesDataKey) }
    }

    /// Whether apps sign with an imported certificate by default, so setup needs no Apple ID.
    nonisolated static var signsWithOwnCertificate: Bool {
        (UserDefaults.standard.string(forKey: defaultSignerKey) ?? appleID) != appleID
    }

    private nonisolated static var dataDir: String { AccountModel.dataDir.path }
    private nonisolated static var udid: String? { UserDefaults.standard.string(forKey: "pairedUDID") }

    init() {
        load()
        nearbyReceiver.onImported = { [weak self] in self?.onAppleIDKeyImported?() }
    }

    func load() {
        let reply = AccountModel.call(apparition_signing_list(Self.dataDir, Self.udid))
        struct List: Decodable { let identities: [Identity]; let profiles: [Profile] }
        guard let list = try? Self.decode(List.self, reply) else { return }
        identities = list.identities
        profiles = list.profiles
        LogScrub.remember(identities.flatMap { [$0.name, $0.teamName] } + profiles.map(\.teamName))
        if defaultSigner != Self.appleID, identity(defaultSigner) == nil {
            defaultSigner = Self.appleID
        }
    }

    func identity(_ id: String?) -> Identity? {
        identities.first { $0.id == id }
    }

    /// The imported profiles this certificate can sign with on this headset.
    func usableProfiles(for identity: Identity) -> [Profile] {
        profiles.filter {
            $0.identityIds.contains(identity.id) && !$0.expired && $0.kind != "appStore"
                && $0.forPlatform != false && $0.includesDevice == true
        }
    }

    /// The signer for an app: its own choice while that certificate is still imported, else the default.
    func signer(for app: LibraryModel.InstalledApp) -> String {
        if let chosen = app.signWith, chosen == Self.appleID || identity(chosen) != nil { return chosen }
        return defaultSigner
    }

    func signerName(_ signer: String) -> String {
        signer == Self.appleID ? "Apple ID" : identity(signer)?.name ?? String(localized: "Removed certificate", comment: "Signer name for an app whose signing certificate was deleted")
    }

    /// One way to sign an app, for the install-time choice.
    struct SignerOption: Identifiable, Hashable {
        /// `appleID` or an imported certificate's id.
        let id: String
        let title: String
        let detail: String
        /// The team that would sign, when known (an Apple ID that isn't signed in yet has none).
        let teamId: String?
        /// Why it can't sign an app for this device, if so.
        let unusable: String?
        /// Whether the app is installed under a bundle ID with the team ID added (the Apple ID does that).
        let addsTeamToBundleId: Bool
    }

    /// What can sign an app now: the Apple ID, when there is one (signed in, or remembered), and
    /// each imported certificate.
    func signerOptions(account: AccountModel) -> [SignerOption] {
        var options: [SignerOption] = []
        if account.team != nil || account.lastAppleID != nil {
            let team = account.team
            let who = account.email ?? account.lastAppleID ?? "Apple ID"
            let detail = team.map { "\(who) · \($0.name ?? String(localized: "Personal team", comment: "Name of an Apple ID's free developer team when Apple gives none")) (\($0.id))" } ?? who
            options.append(SignerOption(id: Self.appleID, title: "Apple ID", detail: detail, teamId: team?.id,
                                        unusable: nil, addsTeamToBundleId: true))
        }
        for identity in identities {
            let unusable: String? = if identity.expired {
                String(localized: "expired", comment: "Why an imported certificate can't sign; completes \"<certificate> isn't offered: expired.\"")
            } else if usableProfiles(for: identity).isEmpty {
                String(localized: "no profile for this \(ThisDevice.noun)", comment: "Why an imported certificate can't sign; completes \"<certificate> isn't offered: …\". The argument is the device (iPhone, iPad, Apple TV, headset)")
            } else {
                nil
            }
            let team = identity.teamName.map { "\($0) (\(identity.teamId ?? "?"))" } ?? identity.teamId
                ?? String(localized: "unknown team", comment: "Signer choice: an imported certificate whose developer team isn't known")
            let detail = switch identity.kind {
            case "development": String(localized: "Development certificate · \(team)", comment: "Signer choice detail; the argument is the team")
            case "distribution": String(localized: "Distribution certificate · \(team)", comment: "Signer choice detail; the argument is the team")
            default: String(localized: "Certificate · \(team)", comment: "Signer choice detail; the argument is the team")
            }
            options.append(SignerOption(id: identity.id, title: identity.name, detail: detail,
                                        teamId: identity.teamId, unusable: unusable, addsTeamToBundleId: false))
        }
        return options
    }

    /// The option to start from: the default signer when it can sign, else the first that can.
    func preferredSigner(in options: [SignerOption]) -> String {
        if let option = options.first(where: { $0.id == defaultSigner && $0.unusable == nil }) { return option.id }
        return options.first(where: { $0.unusable == nil })?.id ?? defaultSigner
    }

    /// The bundle ID `signer` would give an app whose own is `bundleId`, and the team it signs for:
    /// the Apple ID adds the team ID, an imported certificate keeps the bundle ID. Nil team: not known yet.
    func prediction(of option: SignerOption, bundleId: String) -> (bundleId: String, teamId: String?) {
        if option.addsTeamToBundleId {
            return (option.teamId.map { "\(bundleId).\($0)" } ?? bundleId, option.teamId)
        }
        return (bundleId, option.teamId)
    }

    // MARK: Import and delete

    /// Copies the picked file out of its security scope and imports it. The password opens
    /// the .p12 in the core and is not kept anywhere.
    func importCertificate(from url: URL, password: String) async throws -> Identity {
        let path = try Self.copyIn(url)
        defer { try? FileManager.default.removeItem(atPath: path) }
        let dataDir = Self.dataDir
        let reply = await Task.detached { AccountModel.call(apparition_identity_import(dataDir, path, password)) }.value
        struct Imported: Decodable { let identity: Identity }
        let identity = try Self.decode(Imported.self, reply).identity
        log.notice("imported a signing certificate (\(identity.kind, privacy: .public))")
        load()
        return identity
    }

    func importProfile(from url: URL) async throws -> Profile {
        let path = try Self.copyIn(url)
        defer { try? FileManager.default.removeItem(atPath: path) }
        let (dataDir, udid) = (Self.dataDir, Self.udid)
        let reply = await Task.detached { AccountModel.call(apparition_profile_import(dataDir, path, udid)) }.value
        struct Imported: Decodable { let profile: Profile }
        let profile = try Self.decode(Imported.self, reply).profile
        log.notice("imported a \(profile.kind, privacy: .public) profile")
        load()
        return profile
    }

    func deleteIdentity(_ identity: Identity) throws {
        _ = try Self.decode(Empty.self, AccountModel.call(apparition_identity_delete(Self.dataDir, identity.id)))
        log.notice("deleted a signing certificate")
        load()
    }

    func deleteProfile(_ profile: Profile) throws {
        _ = try Self.decode(Empty.self, AccountModel.call(apparition_profile_delete(Self.dataDir, profile.uuid)))
        log.notice("deleted a profile")
        load()
    }

    // MARK: Files and sharing

    /// A certificate waiting for its password, from the Files inbox, a share or the picker.
    struct IncomingCertificate: Identifiable, Equatable {
        let id = UUID()
        let url: URL
    }

    /// What arrived and how it went, shown by IncomingSigningSheet until dismissed.
    struct IncomingResult: Identifiable {
        let id = UUID()
        let file: String
        let text: String
        let ok: Bool
        var identityId: String? = nil
        var profileUUID: String? = nil
    }

    /// A sealed key file from another device (.apparitionkey), waiting for the five words its
    /// sender showed.
    struct IncomingKey: Identifiable, Equatable {
        let id = UUID()
        let url: URL
        /// Who sealed it, readable without the words.
        let from: String
    }

    private(set) var pendingCertificates: [IncomingCertificate] = []
    private(set) var pendingKeys: [IncomingKey] = []
    /// After a shared Apple ID certificate key is imported. The core's session stays open and
    /// signs with it next.
    var onAppleIDKeyImported: (() -> Void)?
    /// Handing the Apple ID's certificate key to, or getting it from, Apparition on a nearby
    /// device or computer, checked by a six-digit code (NearbySigning.swift).
    let nearbyReceiver = NearbyReceiver()
    let nearbySender = NearbySender()
    private(set) var incomingResults: [IncomingResult] = []

    /// Documents/Signing, which Files shows as Apparition > Signing. Anything put there is
    /// imported the next time Apparition is in front, and removed once imported.
    nonisolated static var inboxDir: URL {
        AppFolders.documents
            .appendingPathComponent("Signing", isDirectory: true)
    }

    private enum Kind { case certificate, profile, signingFile, sealedSigningFile }

    private static func kind(of url: URL) -> Kind? {
        switch url.pathExtension.lowercased() {
        case "p12", "pfx": .certificate
        case "mobileprovision", "provisionprofile": .profile
        case "apparitionsigning": .signingFile
        case "apparitionkey": .sealedSigningFile
        default: nil
        }
    }

    /// Imports what's in the Files inbox: profiles at once, certificates once their
    /// password is typed.
    func scanInbox() async {
        try? FileManager.default.createDirectory(at: Self.inboxDir, withIntermediateDirectories: true)
        let files = (try? FileManager.default.contentsOfDirectory(at: Self.inboxDir, includingPropertiesForKeys: nil)) ?? []
        for file in files.sorted(by: { $0.lastPathComponent < $1.lastPathComponent }) {
            await receive(file)
        }
    }

    /// A file opened in or shared to Apparition, picked in Signing, or found in the inbox.
    func receive(_ url: URL) async {
        switch Self.kind(of: url) {
        case .profile:
            do {
                let profile = try await importProfile(from: url)
                removeIfOurs(url)
                let text = if profile.forPlatform == false {
                    String(localized: "Imported \(profile.name) (\(profile.appIdPattern)), but it isn't for \(ThisDevice.os)",
                           comment: "After importing a provisioning profile; arguments: profile name, its App ID, this device's OS")
                } else if profile.includesDevice == false {
                    String(localized: "Imported \(profile.name) (\(profile.appIdPattern)), but it doesn't list this \(ThisDevice.noun)",
                           comment: "After importing a provisioning profile; arguments: profile name, its App ID, the device (iPhone, iPad, Apple TV, headset)")
                } else {
                    String(localized: "Imported \(profile.name) (\(profile.appIdPattern))",
                           comment: "After importing a provisioning profile; arguments: profile name, its App ID")
                }
                report(url, text, ok: true, profileUUID: profile.uuid)
            } catch {
                report(url, "\(error)", ok: false)
            }
        case .signingFile:
            do {
                try await importKey(from: url, words: nil)
            } catch {
                report(url, "\(error)", ok: false)
            }
        case .sealedSigningFile:
            do {
                let path = try Self.copyIn(url)
                defer { try? FileManager.default.removeItem(atPath: path) }
                struct Sealed: Decodable { let from: String }
                let sealed = try Self.decode(Sealed.self, AccountModel.call(apparition_signing_file_from(path)))
                if !pendingKeys.contains(where: { $0.url.standardizedFileURL == url.standardizedFileURL }) {
                    pendingKeys.append(IncomingKey(url: url, from: sealed.from))
                }
            } catch {
                report(url, "\(error)", ok: false)
            }
        case .certificate:
            if !pendingCertificates.contains(where: { $0.url.standardizedFileURL == url.standardizedFileURL }) {
                pendingCertificates.append(IncomingCertificate(url: url))
            }
        case nil:
            if !Self.isInbox(url) { report(url, String(localized: "Not a certificate (.p12), provisioning profile or Apparition key file", comment: "Error for a file opened in Apparition that it can't import"), ok: false) }
        }
    }

    /// Imports a waiting certificate with its password. A wrong password throws and leaves it
    /// waiting, so it can be typed again.
    func importPending(_ incoming: IncomingCertificate, password: String) async throws {
        let identity = try await importCertificate(from: incoming.url, password: password)
        pendingCertificates.removeAll { $0.id == incoming.id }
        removeIfOurs(incoming.url)
        let usable = usableProfiles(for: identity).count
        let text = usable == 0
            ? String(localized: "Imported \(identity.name)", comment: "After importing a signing certificate; the argument is its name")
            : String(localized: "Imported \(identity.name), with profiles for this \(ThisDevice.noun): \(usable)",
                     comment: "After importing a signing certificate; arguments: its name, the device (iPhone, iPad, Apple TV, headset), how many usable profiles")
        report(incoming.url, text, ok: true, identityId: identity.id)
    }

    /// Imports a shared Apple ID certificate key: a plain .apparitionsigning (words nil) or a
    /// sealed .apparitionkey with its five words. Wrong words throw, and change nothing.
    private func importKey(from url: URL, words: String?) async throws {
        let path = try Self.copyIn(url)
        defer { try? FileManager.default.removeItem(atPath: path) }
        let dataDir = Self.dataDir
        let reply = await Task.detached { AccountModel.call(apparition_import_signing_file(dataDir, path, words)) }.value
        struct Imported: Decodable { let appleId: String; let from: String; let replaced: Bool }
        let imported = try Self.decode(Imported.self, reply)
        removeIfOurs(url)
        onAppleIDKeyImported?()
        let text = imported.replaced
            ? String(localized: "Apps signed with \(imported.appleId) now use the same certificate as \(imported.from). If this \(ThisDevice.noun) had a certificate of its own, it stays on the account until you revoke it in Certificates & App IDs.",
                     comment: "After importing another device's certificate key; arguments: Apple ID, the other device (\"Apparition on <name>\"), this device (iPhone, iPad, Apple TV, headset). Certificates & App IDs is a screen")
            : String(localized: "Apps signed with \(imported.appleId) now use the same certificate as \(imported.from).",
                     comment: "After importing another device's certificate key; arguments: Apple ID, the other device (\"Apparition on <name>\")")
        report(url, text, ok: true)
    }

    /// Imports the signing file a paired Mac handed over on the paired channel (CompanionKeyAsk): it is already
    /// trusted, so there are no words to type.
    func importKey(received data: Data) async throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("received-\(UUID().uuidString).apparitionsigning")
        try data.write(to: url)
        defer { try? FileManager.default.removeItem(at: url) }
        try await importKey(from: url, words: nil)
    }

    /// Imports a waiting key file with the words typed for it. Wrong words throw and leave it
    /// waiting, so they can be typed again.
    func importPendingKey(_ incoming: IncomingKey, words: String) async throws {
        try await importKey(from: incoming.url, words: words)
        pendingKeys.removeAll { $0.id == incoming.id }
    }

    func skipPendingKey(_ incoming: IncomingKey) {
        pendingKeys.removeAll { $0.id == incoming.id }
    }

    /// Folders holding files made to share, until `discardShares` deletes them.
    @ObservationIgnored private var shareFolders: [URL] = []

    private func newShareFolder() -> URL {
        let folder = FileManager.default.temporaryDirectory.appendingPathComponent("share-\(UUID().uuidString)", isDirectory: true)
        shareFolders.append(folder)
        return folder
    }

    /// Seals the Apple ID's certificate key for another device: the file to share, and the
    /// five words that open it, to show. The file is in a folder of its own under tmp; delete
    /// it (`discardShares`) once shared.
    func shareAppleIDKey(email: String, teamId: String?) async throws -> (file: URL, words: String) {
        let dataDir = Self.dataDir
        let name = UserDefaults.standard.string(forKey: "pairedName") ?? ThisDevice.name
        let from = "Apparition on \(name)"
        let folder = newShareFolder()
        let reply = await Task.detached {
            AccountModel.call(apparition_export_signing_share(dataDir, email, teamId, from, folder.path))
        }.value
        struct Shared: Decodable { let path: String; let passphrase: String }
        let shared = try Self.decode(Shared.self, reply)
        log.info("sealed the Apple ID certificate key to share")
        return (URL(fileURLWithPath: shared.path), shared.passphrase)
    }

    /// The signed-in Apple ID's certificate and key as a .p12 (core/src/share.rs), for an app that
    /// signs with one, and the six words that open it, to show and copy. The file is in a folder
    /// of its own under tmp; delete it (`discardShares`) once shared. Needs a signed-in session,
    /// and never makes a certificate.
    func exportCertificateP12() async throws -> (file: URL, password: String) {
        let folder = newShareFolder()
        let reply = await Task.detached {
            AccountModel.call(apparition_export_certificate_p12(folder.path))
        }.value
        struct Exported: Decodable { let path: String; let password: String }
        let exported = try Self.decode(Exported.self, reply)
        log.notice("exported the Apple ID certificate as a .p12")
        return (URL(fileURLWithPath: exported.path), exported.password)
    }

    /// Deletes every file made to share. Called when the share screen closes, not from its rows:
    /// a Form's rows disappear while it stays open (a section swapped for another, a scroll).
    func discardShares() {
        for folder in shareFolders { try? FileManager.default.removeItem(at: folder) }
        shareFolders = []
    }

    /// Skips a waiting certificate. One in the inbox stays there until imported or deleted in Files.
    func skipPending(_ incoming: IncomingCertificate) {
        pendingCertificates.removeAll { $0.id == incoming.id }
    }

    func clearResults() {
        incomingResults = []
    }

    /// The sheet was dismissed: skip what still waits for a password (an inbox file comes back
    /// at the next scan) and forget the results.
    func dismissIncoming() {
        pendingCertificates = []
        pendingKeys = []
        incomingResults = []
    }

    private func report(_ url: URL, _ text: String, ok: Bool, identityId: String? = nil, profileUUID: String? = nil) {
        incomingResults.append(IncomingResult(file: url.lastPathComponent, text: text, ok: ok,
                                              identityId: identityId, profileUUID: profileUUID))
        if ok { log.info("incoming signing file imported") } else { log.error("incoming signing file failed: \(text, privacy: .private)") }
    }

    private static func isInbox(_ url: URL) -> Bool {
        url.standardizedFileURL.path.hasPrefix(inboxDir.standardizedFileURL.path)
    }

    /// Removes a file once imported, if it's a copy in Apparition's own Documents (the inbox,
    /// or Documents/Inbox, where a share lands). A file opened in place elsewhere is left alone.
    private func removeIfOurs(_ url: URL) {
        let documents = AppFolders.documents.standardizedFileURL.path
        guard url.standardizedFileURL.path.hasPrefix(documents + "/") else { return }
        try? FileManager.default.removeItem(at: url)
    }

    /// What an imported half still lacks, for the import sheet: a certificate without a
    /// profile for this headset, or a profile none of the certificates can sign with. Either
    /// half may come first; nil once the set is complete (or the item was removed).
    func missingHalf(of result: IncomingResult) -> String? {
        if let id = result.identityId, let identity = identity(id) {
            return usableProfiles(for: identity).isEmpty
                ? String(localized: "Waiting for a provisioning profile for this certificate that lists this \(ThisDevice.noun). Share or open the .mobileprovision next.",
                         comment: "Import sheet: a certificate arrived without its profile; the argument is the device (iPhone, iPad, Apple TV, headset)")
                : nil
        }
        if let uuid = result.profileUUID, let profile = profiles.first(where: { $0.uuid == uuid }) {
            if profile.forPlatform == false || profile.includesDevice == false || profile.expired { return nil }  // already reported
            return profile.identityIds.contains(where: { identity($0) != nil })
                ? nil
                : String(localized: "Waiting for the certificate this profile was made for. Share or open its .p12 next.",
                         comment: "Import sheet: a profile arrived without its certificate")
        }
        return nil
    }

    /// Removes an imported half that's no longer wanted (an incomplete set, a wrong file).
    func removeImported(_ result: IncomingResult) {
        if let id = result.identityId, let identity = identity(id) { try? deleteIdentity(identity) }
        if let uuid = result.profileUUID, let profile = profiles.first(where: { $0.uuid == uuid }) { try? deleteProfile(profile) }
        incomingResults.removeAll { $0.id == result.id }
    }

    // MARK: Signing

    /// Signs the IPA at `path` with an imported certificate; `{ok, signedPath, bundleId, ...}`.
    /// `previousApp`: a signed .app whose keychain groups to keep, when `path` is an unsigned
    /// update of it (Apparition updating itself).
    /// `profile`: the profile to sign the main app with (the build's, or the one chosen at review);
    /// without it the core picks the best match.
    nonisolated static func signFile(_ path: String, identityId: String, udid: String,
                                     stripExtensions: Bool, previousApp: String? = nil,
                                     profile: LibraryModel.ProfileHint? = nil) async -> [String: Any] {
        let dataDir = Self.dataDir
        let hint = profile?.json
        return await Task.detached {
            AccountModel.call(apparition_sign_offline_hinted(dataDir, path, identityId, hint, udid, stripExtensions, previousApp))
        }.value
    }

    // MARK: Helpers

    /// Certificate and profile dates arrive as ISO 8601 text ("2026-10-18T12:00:00Z"); also what
    /// Apple's own screens show, so the Apple ID's screen uses this too.
    nonisolated static func date(_ text: String?) -> Date? {
        guard let text else { return nil }
        return (try? Date(text, strategy: .iso8601)) ?? Date.iso(text)
    }

    private struct Empty: Decodable {}

    private static func decode<T: Decodable>(_ type: T.Type, _ reply: [String: Any]) throws -> T {
        guard reply["ok"] as? Bool == true else {
            throw Failure(description: reply["error"] as? String ?? "failed")
        }
        return try JSONDecoder().decode(T.self, from: JSONSerialization.data(withJSONObject: reply))
    }

    /// A picked file (Files, iCloud Drive) is only readable inside its security scope.
    private static func copyIn(_ url: URL) throws -> String {
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        let copy = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString + "-" + url.lastPathComponent)
        try FileManager.default.copyItem(at: url, to: copy)
        return copy.path
    }
}

@MainActor
enum SigningEndpoints {
    static func register(_ store: SigningStore, on surface: DebugSurface? = nil) {
        (surface ?? .shared).register([
            .query("signing", "Imported certificates and profiles (no keys), and the default signer") { _ in
                store.load()
                return SigningSummary(defaultSigner: store.defaultSigner, identities: store.identities, profiles: store.profiles)
            },
            .command("setDefaultSigner", "Sign apps with \"appleID\" or an imported certificate's id by default",
                     parameters: [.string("signer", "appleID or an identity id from signing", required: true)]) { args in
                let signer = try args.requireString("signer")
                guard signer == SigningStore.appleID || store.identity(signer) != nil else {
                    throw SigningStore.Failure(description: "no imported certificate \(signer)")
                }
                store.defaultSigner = signer
                return SigningSummary(defaultSigner: store.defaultSigner, identities: store.identities, profiles: store.profiles)
            },
.command("scanSigningInbox", "Import what's in Documents/Signing now (a .p12 then asks for its password on the headset)") { _ in
                await store.scanInbox()
                return SigningSummary(defaultSigner: store.defaultSigner, identities: store.identities, profiles: store.profiles)
            },
                        .command("importProfile", "Import a .mobileprovision already in Apparition's Documents folder",
                     parameters: [.string("file", "File name inside Documents", required: true)]) { args in
                let name = try args.requireString("file")
                guard !name.contains("/") else { throw SigningStore.Failure(description: "a file name, not a path") }
                let documents = AppFolders.documents
                return try await store.importProfile(from: documents.appendingPathComponent(name))
            },
        ])
    }

    struct SigningSummary: Encodable {
        let defaultSigner: String
        let identities: [SigningStore.Identity]
        let profiles: [SigningStore.Profile]
    }
}
