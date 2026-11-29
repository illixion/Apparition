import DebugTrace
import Foundation
import Observation
import UIKit

private let log = DebugLogger(subsystem: Bundle.main.bundleIdentifier ?? "Apparition", category: "Account")

/// Spike 2: Apple ID sign-in, device registration and on-device signing through apparition-core.
/// The password goes from the text field straight into apparition_login and is not kept.
@MainActor @Observable
final class AccountModel {
    struct Team: Codable, Sendable {
        let id: String
        let name: String?
        let kind: String?
    }

    struct SignResult: Codable, Sendable {
        let file: String
        let startedAt: String
        var finishedAt: String?
        var outcome: String?
        var signedPath: String?
        var registeredDevices: [[String: String]]?
        var bundles: [SignedBundle]?
        var strippedExtensions: [String]?
    }

    /// What ended up in a signed bundle, read back from disk.
    struct SignedBundle: Codable, Sendable {
        let path: String
        let bundleId: String?
        let hasSignature: Bool
        let profileName: String?
        let profileTeam: String?
        let profileExpires: String?
        let profilePlatforms: [String]?
        let profileIncludesDevice: Bool?
        let applicationIdentifier: String?
        let getTaskAllow: Bool?
        let entitlementKeys: [String]?
    }

    struct TwoFactorRequest: Sendable {
        /// A trusted phone number Apple can text the code to.
        struct PhoneNumber: Sendable, Identifiable {
            let id: Int
            /// As Apple shows it, mostly masked ("+1 (•••) •••-••12").
            let number: String
        }

        let sms: Bool
        let unknown: Bool
        let lastError: String?
        var numbers: [PhoneNumber] = []
        var selectedNumberId: Int?
    }

    /// Keep the password in this device's Keychain so refreshes can sign in without anyone
    /// present. Off by default; turning it off deletes the stored password.
    var rememberPassword: Bool = UserDefaults.standard.bool(forKey: "rememberPassword") {
        didSet {
            UserDefaults.standard.set(rememberPassword, forKey: "rememberPassword")
            if !rememberPassword { Keychain.delete() }
        }
    }

    /// Paired companion address, without its credential (which stays in Keychain).
    var anisetteURL: String = UserDefaults.standard.string(forKey: "anisetteURL") ?? "" {
        didSet {
            UserDefaults.standard.set(anisetteURL, forKey: "anisetteURL")
            if anisetteURL != oldValue {
                anisetteProblem = nil
                anisetteChanged?()
            }
        }
    }
    var hasSecureCompanion: Bool {
        guard let address = URLComponents(string: anisetteURL) else { return false }
        return address.scheme == "apparition-anisette"
            && address.queryItems?.contains(URLQueryItem(name: "relay", value: "1")) == true
    }

    /// Told when the address changes, so the Library can drop failures that blamed the old one.
    @ObservationIgnored var anisetteChanged: (() -> Void)?
    /// The anisette server the last sign-in couldn't get its data from, so the Library can say
    /// so; nil after a sign-in gets through, or once the address changes.
    private(set) var anisetteProblem: AnisetteProblem?
    private(set) var busy = false
    private(set) var developerSessionPending = false
    private(set) var email: String?
    private(set) var team: Team?
    private(set) var teams: [Team] = []
    private(set) var lastError: String?
    private(set) var twoFactor: TwoFactorRequest?
    private(set) var downloads: [String] = []
    private(set) var signs: [SignResult] = []
    private(set) var downloadProgress: String?
    /// Sign-ins with the remembered password wait for the person: one reached Apple's 2FA step
    /// and the code went unentered. Kept across launches, so each launch's first refresh doesn't
    /// make Apple push another code. Cleared by any sign-in that succeeds.
    private(set) var autoSignInPaused = UserDefaults.standard.bool(forKey: AccountModel.autoSignInPausedKey) {
        didSet { UserDefaults.standard.set(autoSignInPaused, forKey: Self.autoSignInPausedKey) }
    }
    /// Views on screen that show a 2FA request themselves (`hostsTwoFactorPrompt`); while there
    /// are none, RootView shows it in a sheet.
    var twoFactorHosts = 0

    private static let autoSignInPausedKey = "autoSignInPaused"
    private let twoFactorBox = PinBox()
    private var rememberedSignIn: Task<Bool, Never>?
    private let companionAnisetteProxy = CompanionAnisetteProxy()

    nonisolated static var dataDir: URL {
        AppFolders.support
            .appendingPathComponent("Apparition", isDirectory: true)
    }

    nonisolated static var appsDir: URL {
        AppFolders.documents
            .appendingPathComponent("apps", isDirectory: true)
    }

    init() {
        try? FileManager.default.createDirectory(at: Self.dataDir, withIntermediateDirectories: true)
        try? FileManager.default.createDirectory(at: Self.appsDir, withIntermediateDirectories: true)
        refreshDownloads()
    }

    // MARK: Sign-in

    /// The person signs in with what they typed. Apple's 2FA step shows as a prompt (`twoFactor`).
    func signIn(email: String, password: String) async {
        guard !busy else { return }
        guard !anisetteURL.isEmpty else {
            lastError = String(localized: "Use Find Companion and pair with your computer before signing in.", comment: "Sign-in error: no companion computer is paired yet")
            return
        }
        _ = await login(email: email, password: password, attended: true)
    }

    /// Opens a session with the remembered password, for work that needs one (signing, the
    /// certificates screen). With someone at the app, Apple's 2FA step shows as a prompt. With
    /// nobody there it can't be answered, so the attempt stops at it and automatic sign-ins pause
    /// (`autoSignInPaused`): each sign-in that reaches 2FA makes Apple push a code to the trusted
    /// devices, which nobody would be asked for. `byPerson`: the person asked just now (a Sign In
    /// button), which also resumes paused sign-ins. Callers arriving while one runs share it.
    func signInWithRememberedPassword(byPerson: Bool = false) async -> Bool {
        if team != nil { return true }
        if let running = rememberedSignIn { return await running.value }
        guard !busy, byPerson || !autoSignInPaused, rememberPassword, !anisetteURL.isEmpty,
              let email = lastAppleID, let password = Keychain.load(account: email) else { return false }
        let attended = byPerson || Self.personIsHere
        let attempt = Task { await login(email: email, password: password, attended: attended) }
        rememberedSignIn = attempt
        defer { rememberedSignIn = nil }
        return await attempt.value
    }

    /// Why work that needs a session couldn't open one, for a refresh's or install's result.
    var notSignedInReason: String {
        if autoSignInPaused {
            return String(localized: "not signed in: Apple asked for a two-factor code, so sign in again to continue", comment: "Why a refresh or install couldn't sign; shown on the app's card and in Shortcuts results")
        }
        if rememberPassword, Keychain.hasPassword, let lastError {
            return String(localized: "sign-in failed: \(lastError)", comment: "Why a refresh or install couldn't sign; the argument is the sign-in error")
        }
        return String(localized: "not signed in (sign in, or turn on Remember password for unattended refreshes)", comment: "Why a refresh or install couldn't sign; Remember password is a toggle on the sign-in screen")
    }

    /// Signs in and opens the developer session. `attended`: someone is at the app, so Apple's 2FA
    /// step shows as a prompt; otherwise the sign-in stops there. A 2FA step left unanswered either
    /// way pauses automatic sign-ins until one succeeds.
    private func login(email: String, password: String, attended: Bool) async -> Bool {
        busy = true
        developerSessionPending = false
        lastError = nil
        defer { busy = false; twoFactor = nil }
        log.info("sign-in start (\(attended ? "attended" : "unattended", privacy: .public))")

        let configuredAnisette = anisetteURL
        let anisette: String
        let appleProxy: String
        if configuredAnisette.hasPrefix("apparition-anisette://") {
            do {
                anisette = try await companionAnisetteProxy.start(for: await followAnisetteCompanion())
                appleProxy = anisette
            } catch {
                companionAnisetteProxy.stop()
                lastError = String(localized: "Couldn't connect to the paired computer: \(error.localizedDescription)", comment: "Sign-in error; the argument is the connection error")
                return false
            }
        } else {
            lastError = String(localized: "Choose Find Companion and pair with an updated Apparition computer to sign in over the encrypted channel.", comment: "Sign-in error: the saved companion address is an old, unencrypted kind")
            return false
        }
        // DeveloperSession retains this transport for later signing requests.
        var signedIn = false
        defer { if !signedIn && !developerSessionPending { companionAnisetteProxy.stop() } }
        let dataDir = Self.dataDir.path
        let asked = TwoFactorAsked()
        let reply: [String: Any]
        if attended {
            let callbackContext = TwoFactorCallbackContext(box: twoFactorBox, progress: asked)
            let box = Unmanaged.passRetained(callbackContext).toOpaque()
            defer { Unmanaged<TwoFactorCallbackContext>.fromOpaque(box).release() }
            twoFactorBox.onRequestJSON = { [weak self] json in
                asked.set()
                let request = (try? JSONSerialization.jsonObject(with: Data(json.utf8))) as? [String: Any]
                let challenge: String
                if request?["unknown"] as? Bool == true { challenge = "unknown" }
                else if request?["sms"] as? Bool == true { challenge = "SMS" }
                else { challenge = "trusted-device" }
                let hasPreviousError = (request?["lastError"] as? String)?.isEmpty == false
                log.info("2FA prompt: \(challenge, privacy: .public); previous error present: \(hasPreviousError, privacy: .public)")
                Task { @MainActor in
                    let numbers = (request?["numbers"] as? [[String: Any]] ?? []).compactMap { entry in
                        (entry["id"] as? Int).map { TwoFactorRequest.PhoneNumber(id: $0, number: entry["number"] as? String ?? "") }
                    }
                    self?.twoFactor = TwoFactorRequest(sms: request?["sms"] as? Bool ?? false,
                                                       unknown: request?["unknown"] as? Bool ?? false,
                                                       lastError: request?["lastError"] as? String,
                                                       numbers: numbers,
                                                       selectedNumberId: request?["selectedNumberId"] as? Int)
                }
            }
            reply = await Task.detached {
                Self.call(apparition_login(email, password, anisette, appleProxy, dataDir, AccountModel.twoFactorCallback, box))
            }.value
        } else {
            let context = Unmanaged.passUnretained(asked).toOpaque()
            reply = await Task.detached {
                Self.call(apparition_login(email, password, anisette, appleProxy, dataDir, AccountModel.unattendedTwoFactorCallback, context))
            }.value
        }

        developerSessionPending = apparition_developer_pending()
        if developerSessionPending {
            UserDefaults.standard.set(email, forKey: "appleID")
            if rememberPassword { Keychain.save(password, account: email) }
        }
        if reply["ok"] as? Bool == true {
            UserDefaults.standard.set(email, forKey: "appleID")
            if rememberPassword { Keychain.save(password, account: email) }
            self.email = reply["email"] as? String
            team = Self.team(reply["team"])
            teams = (reply["teams"] as? [Any] ?? []).compactMap(Self.team)
            LogScrub.remember(teams.map(\.name))
            autoSignInPaused = false
            anisetteProblem = nil
            signedIn = true
            log.info("sign-in ok, \(self.teams.count, privacy: .public) teams")
            return true
        }
        let error = reply["error"] as? String ?? "unknown error"
        if reply["code"] as? String == "stopped" {
            // Stop was pressed: nothing went wrong, so there's no error to show.
            log.notice("sign-in stopped")
            return false
        }
        log.error("sign-in failed: \(error, privacy: .private)")
        if asked.value { autoSignInPaused = true }
        if asked.unanswered {
            lastError = attended
                ? String(localized: "The two-factor code wasn't entered. Sign in again when you're ready; refreshes wait until then.",
                         comment: "Sign-in error: the person left the two-factor prompt unanswered")
                : String(localized: "Apple asked for a two-factor code, which nobody was here to enter. Sign in again to continue; refreshes wait until then.",
                         comment: "Sign-in error: an automatic sign-in reached the two-factor step with nobody at the app")
            log.notice("automatic sign-ins paused: a 2FA step went unanswered")
        } else if let problem = Self.anisetteProblem(in: error, url: configuredAnisette) {
            anisetteProblem = problem
            lastError = problem.message
        } else {
            lastError = error
        }
        return false
    }

    /// Uses only the account already authenticated in this process. No password or 2FA callback.
    func retryDeveloperSession(claim: String = "current") async {
        guard !busy, developerSessionPending else { return }
        busy = true
        defer { busy = false }
        let reply = await Task.detached { Self.call(apparition_retry_developer_session(claim)) }.value
        developerSessionPending = apparition_developer_pending()
        if reply["ok"] as? Bool == true {
            email = reply["email"] as? String
            team = Self.team(reply["team"])
            teams = (reply["teams"] as? [Any] ?? []).compactMap(Self.team)
            if let email { UserDefaults.standard.set(email, forKey: "appleID") }
            LogScrub.remember(teams.map(\.name))
            autoSignInPaused = false
            lastError = nil
            anisetteProblem = nil
            log.info("developer sign-in retry succeeded")
        } else {
            lastError = reply["error"] as? String ?? String(localized: "Developer sign-in retry failed", comment: "Sign-in error when retrying the developer session gives no reason")
            if !developerSessionPending { companionAnisetteProxy.stop() }
            log.error("developer sign-in retry failed: \(lastError ?? "unknown error", privacy: .private)")
        }
    }

    struct AnisetteProblem: Equatable, Sendable {
        let url: String
        /// No answer at all (wrong address, server down, out of reach), rather than an answer
        /// Apple's sign-in couldn't use.
        let unreachable: Bool

        /// host:port, the part of the address a person recognises.
        var host: String {
            guard let parsed = URL(string: url), let host = parsed.host(percentEncoded: false) else { return url }
            return parsed.port.map { "\(host):\($0)" } ?? host
        }

        var message: String {
            unreachable
                ? String(localized: "Apparition can't reach the anisette server at \(host), which Apple's sign-in needs. Check its address in Connection settings, and that the server is running.",
                         comment: "Sign-in error; the argument is host:port. Keep the word 'anisette': Apparition looks for it in saved errors")
                : String(localized: "The anisette server at \(host) didn't give Apple's sign-in what it needs. If this is a paired-only Apparition companion, open Connection and choose Pair and Use, then approve the matching code on that computer. Otherwise, check that the server is an up-to-date anisette v3 server.",
                         comment: "Sign-in error; the argument is host:port. Keep the word 'anisette': Apparition looks for it in saved errors. Connection and Pair and Use are a screen and its button")
        }
    }

    /// The core's error chain names the anisette step when that's where the sign-in stopped.
    nonisolated static func anisetteProblem(in error: String, url: String) -> AnisetteProblem? {
        guard error.contains("anisette") else { return nil }
        let unreachable = ["error sending request", "Connection refused", "timed out", "dns error", "No route to host"]
            .contains { error.localizedCaseInsensitiveContains($0) }
        return AnisetteProblem(url: url, unreachable: unreachable)
    }

    /// `code:123456`, `devices`, `sms:<id>`, `resend` or `abort`.
    func answerTwoFactor(_ answer: String) {
        // Ignore a second auto-submit, Verify, or sheet-dismissal callback for the same prompt.
        // A late submission must not replace/free the C string while Rust is reading it.
        guard twoFactor != nil else { return }
        twoFactor = nil
        twoFactorBox.submit(answer)
    }

    nonisolated static let twoFactorCallback: apparition_two_factor_fn = { context, params in
        guard let context else { return nil }
        let callback = Unmanaged<TwoFactorCallbackContext>.fromOpaque(context).takeUnretainedValue()
        // Arm the wait before publishing the prompt, so immediate AutoFill cannot be discarded
        // as a stale submission by PinBox.
        let response = callback.box.waitForPin {
            callback.box.onRequestJSON?(params.map { String(cString: $0) } ?? "{}")
        }
        let kind = callback.progress.record(response.map { String(cString: $0) })
        log.info("2FA callback response: \(kind, privacy: .public)")
        return response
    }

    /// With nobody to ask: notes that Apple asked for a code, and gives none, which stops the sign-in.
    nonisolated static let unattendedTwoFactorCallback: apparition_two_factor_fn = { context, _ in
        if let context { Unmanaged<TwoFactorAsked>.fromOpaque(context).takeUnretainedValue().set() }
        return nil
    }

    /// Whether someone is looking at the app, and so could answer a 2FA prompt.
    private static var personIsHere: Bool {
        UIApplication.shared.applicationState == .active
    }

    // MARK: Apps

    func refreshDownloads() {
        downloads = ((try? FileManager.default.contentsOfDirectory(atPath: Self.appsDir.path)) ?? [])
            .filter { $0.hasSuffix(".ipa") }.sorted()
    }

    func download(_ urlString: String) async {
        guard let url = URL(string: urlString), !busy else { return }
        // As the build service's rule: https, or http on this device itself.
        guard url.scheme == "https" || (url.scheme == "http" && ["localhost", "127.0.0.1", "::1"].contains(url.host() ?? "")) else {
            lastError = String(localized: "Download failed: only https:// links work (over plain HTTP anyone on the way could change the app).", comment: "Error downloading an IPA from a typed link")
            return
        }
        busy = true
        lastError = nil
        defer { busy = false; downloadProgress = nil }
        downloadProgress = String(localized: "Downloading \(url.lastPathComponent)…", comment: "Progress while downloading an IPA; the argument is its file name")
        do {
            let (temporary, response) = try await SafeSession.download(from: url)
            guard (response as? HTTPURLResponse)?.statusCode == 200 else {
                throw IDevice.ProbeError("HTTP \((response as? HTTPURLResponse)?.statusCode ?? 0)")
            }
            let destination = Self.appsDir.appendingPathComponent(url.lastPathComponent)
            try? FileManager.default.removeItem(at: destination)
            try FileManager.default.moveItem(at: temporary, to: destination)
            log.info("downloaded \(url.lastPathComponent, privacy: .public)")
        } catch {
            lastError = String(localized: "Download failed: \(String(describing: error))", comment: "Error downloading an IPA; the argument is the error")
        }
        refreshDownloads()
    }

    func sign(file: String, udid: String, deviceName: String, stripExtensions: Bool = false) async {
        guard !busy else { return }
        busy = true
        lastError = nil
        defer { busy = false }
        signs.insert(SignResult(file: file, startedAt: DebugTime.iso(Date())), at: 0)
        log.info("sign start: \(file, privacy: .public)")

        let path = Self.appsDir.appendingPathComponent(file).path
        let reply = await Self.signFile(path, udid: udid, deviceName: deviceName, stripExtensions: stripExtensions)
        signs[0].finishedAt = DebugTime.iso(Date())
        if reply["ok"] as? Bool == true, let signed = reply["signedPath"] as? String {
            signs[0].outcome = "ok"
            signs[0].signedPath = signed
            signs[0].registeredDevices = (reply["devices"] as? [[String: Any]])?.map { device in
                device.compactMapValues { $0 as? String }
            }
            signs[0].bundles = Self.inspect(URL(fileURLWithPath: signed), udid: udid)
            signs[0].strippedExtensions = reply["strippedExtensions"] as? [String]
            log.info("sign ok")
        } else {
            signs[0].outcome = "error: \(reply["error"] as? String ?? "unknown")"
            log.error("sign failed: \(LogScrub.text(self.signs[0].outcome ?? ""), privacy: .public)")
        }
    }

    /// Registers the device if needed and signs the IPA at `path`; `{ok, signedPath, ...}`.
    nonisolated static func signFile(_ path: String, udid: String, deviceName: String,
                                     stripExtensions: Bool) async -> [String: Any] {
        await Task.detached { call(apparition_sign(path, udid, deviceName, stripExtensions)) }.value
    }

    struct AppleRelayCheck: Encodable {
        let ok: Bool
        let anisette: Bool
        let appleTLS: Bool
        let urlBag: Bool
        let signInInit: Bool?
        let provider: String?
        let error: String?
    }

    /// The paired anisette address, moved first to where its Mac is best reached now
    /// (CompanionRoutes): a LAN address at home, knocking to wake it, or its Tailscale address.
    func followAnisetteCompanion() async -> String {
        guard let components = URLComponents(string: anisetteURL), components.scheme == "apparition-anisette",
              let host = components.host, let port = components.port.flatMap(UInt16.init(exactly:)),
              let best = await CompanionRoutes.best(host: host, port: port), best != host else { return anisetteURL }
        anisetteCompanionMoved(from: host, to: best)
        return anisetteURL
    }

    /// The anisette companion is reached at `newHost` now: its address follows, and its
    /// credential moves in Keychain (it never enters the saved URL).
    func anisetteCompanionMoved(from oldHost: String, to newHost: String) {
        guard var components = URLComponents(string: anisetteURL), components.host == oldHost else { return }
        if components.scheme == "apparition-anisette", let port = components.port,
           let channelPort = UInt16(exactly: port),
           let deviceID = components.path.split(separator: "/").first.map(String.init) {
            CompanionCredentialStore.move(host: oldHost, to: newHost, port: channelPort, deviceID: deviceID)
        }
        components.host = newHost
        if let moved = components.string { anisetteURL = moved }
    }

    /// Exercises the same anisette and Apple TLS path as login, without account credentials.
    func checkAppleRelay(signIn: Bool = false) async -> AppleRelayCheck {
        let adapter = CompanionAnisetteProxy()
        defer { adapter.stop() }
        do {
            let url = try await adapter.start(for: await followAnisetteCompanion())
            let reply = await Task.detached { Self.call(signIn ? apparition_check_apple_sign_in(url) : apparition_check_apple_relay(url)) }.value
            return AppleRelayCheck(ok: reply["ok"] as? Bool == true,
                                   anisette: reply["anisette"] as? Bool == true,
                                   appleTLS: reply["appleTLS"] as? Bool == true,
                                   urlBag: reply["urlBag"] as? Bool == true,
                                   signInInit: reply["signInInit"] as? Bool,
                                   provider: reply["provider"] as? String,
                                   error: reply["error"] as? String)
        } catch {
            return AppleRelayCheck(ok: false, anisette: false, appleTLS: false, urlBag: false, signInInit: nil, provider: nil, error: error.localizedDescription)
        }
    }

    /// Forgets the session and remembered password until the person signs in again.
    func signOut() {
        guard !busy else { return }
        _ = Self.call(apparition_logout())
        developerSessionPending = false
        companionAnisetteProxy.stop()
        email = nil
        team = nil
        teams = []
        lastError = nil
        autoSignInPaused = false
        Keychain.delete()
        UserDefaults.standard.removeObject(forKey: "appleID")
        log.info("signed out")
    }

    /// The Apple ID last signed in with (not a secret; the field starts from it).
    var lastAppleID: String? { UserDefaults.standard.string(forKey: "appleID") }

    /// Reads the core's session again. An imported certificate key leaves it open (the next
    /// signing uses the key), so this only catches up with a session ended elsewhere.
    func refreshSession() {
        developerSessionPending = apparition_developer_pending()
        let reply = Self.call(apparition_session())
        if reply["signedIn"] as? Bool == true {
            email = reply["email"] as? String
            team = Self.team(reply["team"])
        } else {
            team = nil
        }
    }

    // MARK: Helpers

    nonisolated static func call(_ pointer: UnsafeMutablePointer<CChar>?) -> [String: Any] {
        guard let pointer else { return ["ok": false, "error": "no reply"] }
        defer { apparition_string_free(pointer) }
        let data = Data(String(cString: pointer).utf8)
        return (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] ?? ["ok": false, "error": "bad reply"]
    }

    private static func team(_ value: Any?) -> Team? {
        guard let value = value as? [String: Any], let id = value["id"] as? String else { return nil }
        return Team(id: id, name: value["name"] as? String, kind: value["kind"] as? String)
    }

    /// Reads back the main app and every nested bundle: identifier, signature, embedded profile.
    nonisolated static func inspect(_ app: URL, udid: String) -> [SignedBundle] {
        var bundles = [app]
        for folder in ["PlugIns", "Extensions", "Frameworks"] {
            let directory = app.appendingPathComponent(folder)
            let entries = (try? FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)) ?? []
            bundles += entries.filter { ["appex", "framework", "app"].contains($0.pathExtension) }
        }
        return bundles.map { bundle in
            let info = NSDictionary(contentsOf: bundle.appendingPathComponent("Info.plist")) as? [String: Any]
            let profile = embeddedProfile(bundle.appendingPathComponent("embedded.mobileprovision"))
            let entitlements = profile?["Entitlements"] as? [String: Any]
            let devices = profile?["ProvisionedDevices"] as? [String]
            return SignedBundle(
                path: bundle.path.replacingOccurrences(of: app.deletingLastPathComponent().path + "/", with: ""),
                bundleId: info?["CFBundleIdentifier"] as? String,
                hasSignature: FileManager.default.fileExists(atPath: bundle.appendingPathComponent("_CodeSignature").path),
                profileName: profile?["Name"] as? String,
                profileTeam: (profile?["TeamIdentifier"] as? [String])?.first,
                profileExpires: (profile?["ExpirationDate"] as? Date).map(DebugTime.iso),
                profilePlatforms: profile?["Platform"] as? [String],
                profileIncludesDevice: devices.map { $0.contains(udid) },
                applicationIdentifier: entitlements?["application-identifier"] as? String,
                getTaskAllow: entitlements?["get-task-allow"] as? Bool,
                entitlementKeys: entitlements.map { $0.keys.sorted() })
        }
    }

    /// The plist inside a CMS-signed .mobileprovision, without verifying the signature.
    nonisolated static func embeddedProfile(_ url: URL) -> [String: Any]? {
        guard let data = try? Data(contentsOf: url),
              let start = data.range(of: Data("<?xml".utf8)),
              let end = data.range(of: Data("</plist>".utf8), in: start.lowerBound..<data.endIndex)
        else { return nil }
        let plist = data.subdata(in: start.lowerBound..<end.upperBound)
        return (try? PropertyListSerialization.propertyList(from: plist, format: nil)) as? [String: Any]
    }
}

/// The Apple ID password, stored only on this device and only when the user opts in.
enum Keychain {
    private static let service = "com.illixion.apparition.appleid"

    static func save(_ password: String, account: String) {
        delete()
        let item: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
            kSecValueData as String: Data(password.utf8),
        ]
        let status = SecItemAdd(item as CFDictionary, nil)
        if status != errSecSuccess { log.error("keychain save failed: \(status, privacy: .public)") }
    }

    static func load(account: String) -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
        ]
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func delete() {
        SecItemDelete([kSecClass as String: kSecClassGenericPassword,
                       kSecAttrService as String: service] as CFDictionary)
    }

    static var hasPassword: Bool {
        guard let account = UserDefaults.standard.string(forKey: "appleID") else { return false }
        return load(account: account) != nil
    }
}

#if DEBUG
extension AccountModel {
    /// For ApparitionTests: the state a sign-in leaves, without signing in. Debug builds only.
    func seedForTests(email: String, team: Team, lastError: String?) {
        self.email = email
        self.team = team
        teams = [team]
        self.lastError = lastError
        LogScrub.remember([team.name])
    }
}
#endif

/// Retained across the C callback; both objects synchronize their own mutable state.
private final class TwoFactorCallbackContext: @unchecked Sendable {
    let box: PinBox
    let progress: TwoFactorAsked
    init(box: PinBox, progress: TwoFactorAsked) { self.box = box; self.progress = progress }
}
