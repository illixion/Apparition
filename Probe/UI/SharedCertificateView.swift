import DebugTrace
import SwiftUI

private let log = DebugLogger(subsystem: Bundle.main.bundleIdentifier ?? "Apparition", category: "Companion")

/// In place of the error when signing stopped rather than make a second certificate: Apparition
/// on another device already has the Apple ID's, and its key would let this one sign with it too
/// (core's check_certificate). Offers to get the key, or to make a certificate anyway, and runs
/// the signing again after either. Bare content: a List section in Browse, a Card in the Library.
struct SharedCertificateView: View {
    let account: AccountModel
    let library: LibraryModel
    let choice: LibraryModel.CertificateChoice

    @State private var receiving = false
    @State private var confirmingNew = false
    /// What the account holds, as Apple lists it: whether each can still sign says whether another Apparition's key is worth fetching.
    @State private var certificates: [DeveloperSlots.Certificate]?
    /// Looks for this device's paired Macs on the network, to ask each whether it holds the key.
    @State private var finder = CompanionFinder()
    @State private var macs: MacLookup = .looking
    @State private var askingMac: String?
    @State private var askError: String?

    /// What asking the paired Macs came to, always shown: the person should never have to guess whether it was tried.
    private enum MacLookup: Equatable {
        case looking
        /// Nothing to ask: this device holds no credential for a Mac.
        case noneToAsk
        /// Every address tried failed (the Macs are off or on another network).
        case noAnswer
        case answered([CompanionKeyAsk.Answer])
        /// The certificates didn't carry the public keys to ask with (an older core).
        case cannotAsk
    }

    /// The choices under the notice, one under another so no button is squeezed into a pill on a narrow screen.
    @ViewBuilder private var actionButtons: some View {
            Button("Get It from Another Device…") { receiving = true }
                .buttonStyle(.borderedProminent)
                .disabled(working)
            if accountIsFull {
                // Both slots are taken: replace one, and make this device's own once it is free.
                ManageSlotsButton(account: account, library: library, onSignIn: {}, onClose: { Task { await continueAfterReplacing() } },
                                  title: "Replace a Certificate…")
                    .disabled(working)
            } else {
                Button("Make a New Certificate") { confirmingNew = true }
                    .buttonStyle(.bordered)
                    .disabled(working)
                    .confirmationDialog("Make a new certificate here?", isPresented: $confirmingNew, titleVisibility: .visible) {
                        Button("Make a New Certificate") { Task { await library.makeNewCertificate() } }
                    } message: {
                        Text("It takes the account's other certificate slot, and the other device keeps its own. Choose this only if no device has Apparition's key any more (Apparition was deleted there, say). If both slots are taken, you'll be asked to revoke one.")
                    }
            }
            Button(String(localized: "Dismiss", comment: "Button: hide the shared-certificate notice")) { library.dismissCertificateChoice() }
                .buttonStyle(.borderless)
    }

    private var working: Bool { library.busy || askingMac != nil }
    private var email: String? { account.email ?? account.lastAppleID }
    private var liveCertificates: [DeveloperSlots.Certificate] { (certificates ?? []).filter(Self.isLive) }
    /// The public keys of the account's working certificates Apparition made: what a paired Mac matches its keys against.
    private var certificateKeys: [String] { liveCertificates.filter(\.madeByApparition).compactMap(\.publicKey) }
    /// Both slots are held by certificates that still work, and this device has the key of neither: it can only get a key
    /// from where it is, or replace one of them.
    private var accountIsFull: Bool { liveCertificates.count >= 2 && !liveCertificates.contains { $0.inUseHere == true } }
    /// Changes with the account or its certificates, so a switched Apple ID asks again.
    private var lookupID: String { (email ?? "") + "|" + certificateKeys.joined(separator: ",") }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Another Apparition has this Apple ID's certificate", systemImage: "person.2.badge.key")
                .font(.headline)
                .foregroundStyle(.orange)
            Group {
                if let email {
                    Text("Apparition on another device or computer already signs with \(email). Get its key so this \(ThisDevice.noun) signs with the same certificate, then \(choice.appName) installs. A free Apple ID holds only two certificates, and making one past that means revoking one, which stops the apps it signed.",
                         comment: "Arguments: the Apple ID email, this device's kind (iPhone, iPad, Apple TV, headset), the app's name")
                } else {
                    Text("Apparition on another device or computer already signs with this Apple ID. Get its key so this \(ThisDevice.noun) signs with the same certificate, then \(choice.appName) installs. A free Apple ID holds only two certificates, and making one past that means revoking one, which stops the apps it signed.",
                         comment: "Arguments: this device's kind (iPhone, iPad, Apple TV, headset), the app's name")
                }
            }
                .font(.callout)
                .foregroundStyle(.secondary)
                .focusableText()
            if let certificates, !certificates.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(certificates) { certificate in
                        Label {
                            Text(Self.summary(of: certificate))
                        } icon: {
                            Image(systemName: Self.isLive(certificate) ? "checkmark.seal" : "xmark.seal")
                        }
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                    }
                }
                .focusableText()
            }
            macsSection
            VStack(alignment: .leading, spacing: 10) { actionButtons }
                .focusRow()
            if accountIsFull {
                Text("Replacing a certificate revokes it, which stops the apps it signed until they are refreshed. Then Apparition makes this \(ThisDevice.noun)'s own certificate and carries on.",
                     comment: "Footnote under Replace a Certificate; argument: this device's kind (iPhone, iPad, Apple TV, headset)")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .focusableText()
            }
            Text("On the other device: Settings > Share Signing with Another Device, then choose this \(ThisDevice.noun) under Nearby.")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .focusableText()
            if !accountIsFull {
                ManageSlotsButton(account: account, library: library, onSignIn: {})
            }
        }
        .padding(.vertical, 6)
        .task(id: email) { certificates = try? await DeveloperSlots.certificates() }
        .task(id: lookupID) { await lookUpMacs() }
        .panel(isPresented: $receiving) {
            ReceiveSigningSheet(signing: library.signing, email: email) { imported in
                receiving = false
                if imported { Task { await library.retryAfterCertificateChoice() } }
            }
        }
    }
}

extension SharedCertificateView {
    /// What asking the paired Macs found: whether each holds the key, and the way to get it from one that does.
    @ViewBuilder private var macsSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            switch macs {
            case .looking:
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Asking your Macs…", comment: "Shown while the paired Macs on the network are asked whether they hold the Apple ID's certificate key")
                }
                .font(.footnote)
                .foregroundStyle(.secondary)
            case .noneToAsk:
                macNote("This device isn't paired with a Mac yet, so there was no Mac to ask.", comment: "Shown when no paired Mac exists to ask for the Apple ID's certificate key")
            case .noAnswer:
                macNote("Couldn't reach a paired Mac. Open Apparition on it, on the same network, and try again.", comment: "Shown when none of the paired Macs answered the request for the Apple ID's certificate key")
            case .cannotAsk:
                macNote("Couldn't tell which certificates to ask the Macs about.", comment: "Shown when the account's certificate list lacked what is needed to ask a paired Mac for the key")
            case .answered(let answers):
                let holders = answers.filter { $0.outcome == .has }
                if holders.isEmpty {
                    let asked = answers.filter { $0.outcome == .hasNot }.count
                    macNote("None of your paired Macs has it (asked \(asked)).", comment: "After asking the paired Macs for the Apple ID's certificate key and none had it; argument: how many answered")
                } else {
                    ForEach(holders) { answer in
                        Button {
                            Task { await getKey(from: answer.mac) }
                        } label: {
                            Label("Get It from \(answer.mac.name)", systemImage: "desktopcomputer")
                                .lineLimit(1)
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(working)
                    }
                }
                if let askingMac, let name = holders.first(where: { $0.mac.id == askingMac })?.mac.name {
                    macNote("Waiting for you to allow it on \(name)…", comment: "Shown while a paired Mac shows its Allow dialog for sending the certificate key; argument: the Mac's name")
                }
            }
            if let askError {
                Text(askError).font(.footnote).foregroundStyle(.red)
            }
        }
        .focusableText()
    }

    private func macNote(_ text: LocalizedStringKey, comment: StaticString) -> some View {
        Text(text, comment: comment).font(.footnote).foregroundStyle(.secondary)
    }

    /// Asks every paired Mac that answers whether it holds a key that fits one of the account's certificates.
    fileprivate func lookUpMacs() async {
        guard let email, certificates != nil else { return }
        let keys = certificateKeys
        macs = .looking
        askError = nil
        guard !keys.isEmpty else {
            macs = .cannotAsk
            log.error("no certificate public keys to ask the Macs with")
            return
        }
        let candidates = CompanionKeyAsk.candidates(in: await finder.search(seconds: 3))
        log.info("asking \(candidates.count) paired addresses about \(keys.count) certificate keys")
        guard !candidates.isEmpty else {
            macs = .noneToAsk
            return
        }
        var answers: [CompanionKeyAsk.Answer] = []
        await withTaskGroup(of: CompanionKeyAsk.Answer.self) { group in
            for mac in candidates {
                group.addTask { await CompanionKeyAsk.ask(mac, appleID: email, certificateKeys: keys) }
            }
            for await answer in group { answers.append(answer) }
        }
        // One Mac can answer at two addresses; the ones that didn't answer are the wrong address or credential for it.
        var seen = Set<String>()
        let answered = answers.filter { $0.outcome != .unreachable }.sorted { $0.mac.name < $1.mac.name }.filter { seen.insert($0.mac.name).inserted }
        log.info("paired Macs answered: \(answered.count), holding a key: \(answered.filter { $0.outcome == .has }.count)")
        macs = answered.isEmpty ? .noAnswer : .answered(answered)
    }

    /// Gets the key from `mac`, which asks its owner to allow it on its own screen, then signs again.
    fileprivate func getKey(from mac: CompanionKeyAsk.Mac) async {
        guard let email else { return }
        askingMac = mac.id
        askError = nil
        defer { askingMac = nil }
        do {
            let file = try await CompanionKeyAsk.fetchKey(mac, appleID: email, certificateKeys: certificateKeys)
            try await library.signing.importKey(received: file)
            await library.retryAfterCertificateChoice()
        } catch {
            askError = String(describing: error)
        }
    }

    /// After the person closed the revoke list: if a slot was freed, makes this device's own certificate and signs again.
    fileprivate func continueAfterReplacing() async {
        let fresh = try? await DeveloperSlots.certificates()
        if let fresh { certificates = fresh }
        if let fresh, fresh.filter(Self.isLive).count < 2 { await library.makeNewCertificate() }
    }

    /// Whether Apple's certificate can still sign: not revoked or expired.
    static func isLive(_ certificate: DeveloperSlots.Certificate) -> Bool {
        let status = certificate.status?.lowercased() ?? ""
        if status.contains("revoked") || status.contains("expired") { return false }
        guard let date = expiry(of: certificate) else { return true }
        return date > Date()
    }

    private static func expiry(of certificate: DeveloperSlots.Certificate) -> Date? {
        certificate.expires.flatMap { ISO8601DateFormatter().date(from: $0) }
    }

    /// One certificate in a line: its kind and whether it still signs, until when.
    static func summary(of certificate: DeveloperSlots.Certificate) -> String {
        let name = certificate.typeName ?? certificate.name ?? String(localized: "Certificate", comment: "Fallback name of a development certificate")
        let status = certificate.status?.lowercased() ?? ""
        let date = expiry(of: certificate).map { $0.formatted(date: .abbreviated, time: .omitted) } ?? ""
        if status.contains("revoked") {
            return String(localized: "\(name), revoked", comment: "A development certificate that was revoked; argument: its kind")
        }
        if !isLive(certificate) {
            return String(localized: "\(name), expired \(date)", comment: "A development certificate past its date; arguments: its kind, the date")
        }
        return String(localized: "\(name), valid until \(date)", comment: "A development certificate that still works; arguments: its kind, the date")
    }
}

/// What to offer next to a slot error. For certificates (7460), getting another Apparition's
/// key comes first: it needs no slot, where revoking stops the apps the certificate signed.
struct SlotErrorActions: View {
    let account: AccountModel
    let library: LibraryModel
    let error: String
    let onSetup: () -> Void
    /// Runs again what failed, once a key arrived.
    var retry: (() -> Void)? = nil

    var body: some View {
        if DeveloperSlots.isCertificateSlotError(error) {
            Note(text: "Revoking a certificate stops the apps it signed. If one of the two is Apparition's on another device, get its key instead and this \(ThisDevice.noun) signs with that one.", kind: .info)
            HStack(spacing: 12) {
                GetSigningButton(signing: library.signing, email: account.email ?? account.lastAppleID, onImported: retry)
                ManageSlotsButton(account: account, library: library, onSignIn: onSetup)
            }
            .focusRow()
        } else {
            ManageSlotsButton(account: account, library: library, onSignIn: onSetup)
        }
    }
}
