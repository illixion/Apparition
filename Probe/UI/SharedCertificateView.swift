import SwiftUI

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

    private var working: Bool { library.busy }
    private var email: String? { account.email ?? account.lastAppleID }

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
            HStack(spacing: 12) {
                Button("Get It from Another Device…") { receiving = true }
                    .buttonStyle(.borderedProminent)
                    .disabled(working)
                Button("Make a New Certificate") { confirmingNew = true }
                    .buttonStyle(.bordered)
                    .disabled(working)
                    .confirmationDialog("Make a new certificate here?", isPresented: $confirmingNew, titleVisibility: .visible) {
                        Button("Make a New Certificate") { Task { await library.makeNewCertificate() } }
                    } message: {
                        Text("It takes the account's other certificate slot, and the other device keeps its own. Choose this only if no device has Apparition's key any more (Apparition was deleted there, say). If both slots are taken, you'll be asked to revoke one.")
                    }
                Button(String(localized: "Dismiss", comment: "Button: hide the shared-certificate notice")) { library.dismissCertificateChoice() }
                    .buttonStyle(.borderless)
            }
            .focusRow()
            Text("On the other device: Settings > Share Signing with Another Device, then choose this \(ThisDevice.noun) under Nearby.")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .focusableText()
            ManageSlotsButton(account: account, library: library, onSignIn: {})
        }
        .padding(.vertical, 6)
        .task { certificates = try? await DeveloperSlots.certificates() }
        .panel(isPresented: $receiving) {
            ReceiveSigningSheet(signing: library.signing, email: email) { imported in
                receiving = false
                if imported { Task { await library.retryAfterCertificateChoice() } }
            }
        }
    }
}

extension SharedCertificateView {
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
