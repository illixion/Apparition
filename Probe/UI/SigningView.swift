import RAVEUI
import SwiftUI
import UniformTypeIdentifiers

/// The user's own certificates (.p12) and provisioning profiles, and which signs by default:
/// importing, checking what fits this device, and removing them. Entirely offline: nothing on
/// this screen signs in or contacts Apple, so a certificate here signs with no network. The
/// Apple ID's own side (its certificates and App IDs on Apple's servers) is a separate screen,
/// DeveloperSlotsView, reached from Settings > Apple ID.
struct SigningView: View {
    let library: LibraryModel

    @AppStorage("pairedUDID") private var pairedUDID: String?
    @State private var importing: ImportKind?
    @State private var working = false
    @State private var message: (text: String, kind: Note.Kind)?
    @State private var pendingIdentity: SigningStore.Identity?
    @State private var pendingProfile: SigningStore.Profile?

    private var signing: SigningStore { library.signing }

    enum ImportKind: Identifiable {
        case certificate, profiles
        var id: Self { self }

        var types: [UTType] {
            switch self {
            case .certificate: [.pkcs12]
            case .profiles: [UTType(filenameExtension: "mobileprovision") ?? .data]
            }
        }
    }

    var body: some View {
        Form {
            RAVEScreenHeading(String(localized: "Signing", comment: "Screen title: your own certificates and provisioning profiles"))
            if let message {
                Section { Note(text: message.text, kind: message.kind) }
            }
            signerSection
            certificatesSection
            profilesSection
            howToSection
        }
        .raveScreenTitle(String(localized: "Signing", comment: "Screen title: your own certificates and provisioning profiles"))
        .onAppear { signing.load() }
        #if !os(tvOS)
        // tvOS has no Files app: certificates and profiles arrive from a computer instead
        // (Apparition Installer puts them in the Signing inbox).
        .fileImporter(isPresented: Binding(get: { importing != nil }, set: { if !$0 { importing = nil } }),
                      allowedContentTypes: importing?.types ?? [.data],
                      allowsMultipleSelection: importing == .profiles) { result in
            let kind = importing
            importing = nil
            handlePicked(result, kind: kind)
        }
        #endif
    }

    // MARK: Signer

    private var signerSection: some View {
        Section {
            Picker("Sign apps with", selection: Binding(get: { signing.defaultSigner }, set: { signing.defaultSigner = $0 })) {
                Text("Apple ID (signs in, needs the network)").tag(SigningStore.appleID)
                ForEach(signing.identities) { identity in
                    Text(identity.name).tag(identity.id)
                }
            }
            .pickerStyle(.inline)
            .labelsHidden()
            Toggle("Move data when an app changes signer", isOn: Binding(get: { signing.movesData }, set: { signing.movesData = $0 }))
        } header: {
            Text("Sign Apps With")
        } footer: {
            VStack(alignment: .leading, spacing: 6) {
                if signing.defaultSigner == SigningStore.appleID {
                    Text("Your Apple ID signs for 7 days at a time and needs the anisette server. A free account has two certificates and ten App IDs a week. Each app can choose otherwise in its menu in the Library.")
                } else {
                    Text("Your own certificate signs offline, without signing in or contacting Apple, for as long as its profile lasts (usually a year). Each app can choose otherwise in its menu in the Library; the change applies at its next refresh.")
                }
                Text("Apparition asks what signs an app when you install it, if there is more than one way. Switching an installed app changes its bundle ID (the Apple ID adds your team ID to it), so it comes back as a new copy; with the switch on, Apparition copies the old copy's data to it and removes the old copy once everything arrived. Keychain items and app group data can't move, and neither can the data of an app that isn't development-signed.")
            }
        }
    }

    // MARK: Certificates

    private var certificatesSection: some View {
        Section {
            if signing.identities.isEmpty {
                Text("No certificates imported.").foregroundStyle(.secondary)
            }
            ForEach(signing.identities) { identity in
                identityRow(identity)
            }
            Button {
                importing = .certificate
            } label: {
                Label("Import Certificate (.p12)…", systemImage: "square.and.arrow.down")
            }
            .disabled(working)
        } header: {
            Text("Your Certificates")
        } footer: {
            Text("An Apple Development or Distribution certificate exported with its private key. Its password opens the file once and isn't kept. The key stays in Apparition's storage on this \(ThisDevice.noun), and importing or signing with it never contacts Apple.")
        }
    }

    private func identityRow(_ identity: SigningStore.Identity) -> some View {
        let usable = signing.usableProfiles(for: identity)
        return HStack(alignment: .top, spacing: 16) {
            Image(systemName: "checkmark.seal.fill")
                .font(.title2)
                .foregroundStyle(identity.expired ? Color.secondary : Color.accentColor)
                .frame(width: 40)
            VStack(alignment: .leading, spacing: 6) {
                Text(identity.name).font(.headline)
                Text(verbatim: [identity.teamName, identity.teamId.map { String(localized: "Team \($0)", comment: "A certificate's team; the argument is the team ID") }]
                    .compactMap { $0 }.joined(separator: " · "))
                    .font(.callout)
                    .foregroundStyle(.secondary)
                HStack(spacing: 8) {
                    StatusPill(text: identity.kind == "distribution" ? Text("Distribution", comment: "Badge: a distribution certificate")
                                                                     : Text("Development", comment: "Badge: a development certificate or profile"),
                               systemImage: "person.badge.key", tint: .blue)
                    expiryText(identity.expires)
                }
                if identity.expired {
                    Note(text: "Expired. Make a new certificate in your developer account and import it.", kind: .error)
                } else if usable.isEmpty {
                    Note(text: "No imported profile lets this certificate sign for this \(ThisDevice.noun) yet. Import one that includes it and this \(ThisDevice.noun)'s UDID.", kind: .warning)
                } else {
                    Note(text: Text("Profiles for this \(ThisDevice.noun): \(usable.count)", comment: "Under a certificate: how many imported profiles let it sign for this device (iPhone, iPad, Apple TV, headset)"), kind: .success)
                }
            }
            Spacer()
            Button(String(localized: "Remove", comment: "Button: remove an imported certificate or profile"), role: .destructive) { pendingIdentity = identity }
                .confirmation("Remove \(identity.name)?", item: $pendingIdentity, for: identity.id) { identity in
                    Button("Remove Certificate", role: .destructive) { remove(identity) }
                } message: { identity in
                    Text(removeMessage(identity))
                }
                .buttonStyle(.bordered)
                .disabled(working)
        }
        .focusRow()
        .padding(.vertical, 6)
    }

    private func removeMessage(_ identity: SigningStore.Identity) -> String {
        let users = library.installed.filter { signing.signer(for: $0) == identity.id }
        switch users.count {
        case 0:
            return String(localized: "Its private key is deleted from this \(ThisDevice.noun). Installed apps keep working until their profiles expire.")
        case 1:
            return String(localized: "Its private key is deleted from this \(ThisDevice.noun). Installed apps keep working until their profiles expire. \(users[0].name) will sign with its default again at the next refresh.",
                          comment: "Arguments: device kind (iPhone, iPad, Apple TV, headset), the name of the one app that used this certificate")
        default:
            return String(localized: "Its private key is deleted from this \(ThisDevice.noun). Installed apps keep working until their profiles expire. \(users.map(\.name).formatted(.list(type: .and))) will sign with their default again at the next refresh.",
                          comment: "Arguments: device kind (iPhone, iPad, Apple TV, headset), a list of the apps that used this certificate (\"A, B and C\")")
        }
    }

    // MARK: Profiles

    private var profilesSection: some View {
        Section {
            if signing.profiles.isEmpty {
                Text("No profiles imported.").foregroundStyle(.secondary)
            }
            ForEach(signing.profiles) { profile in
                profileRow(profile)
            }
            Button {
                importing = .profiles
            } label: {
                Label("Import Profiles (.mobileprovision)…", systemImage: "square.and.arrow.down")
            }
            .disabled(working)
        } header: {
            Text("Provisioning Profiles")
        } footer: {
            Text("Apparition picks, for each app and extension, a profile for your certificate that lists this \(ThisDevice.noun): one made for the app's own ID first, then the closest wildcard. An explicit App ID renames the app to it; a wildcard (*) keeps the app's own ID. Development profiles allow Launch with JIT; ad hoc and enterprise ones don't.")
        }
    }

    private func profileRow(_ profile: SigningStore.Profile) -> some View {
        let certificates = profile.identityIds.compactMap(signing.identity)
        return HStack(alignment: .top, spacing: 16) {
            Image(systemName: "doc.badge.gearshape")
                .font(.title2)
                .frame(width: 40)
            VStack(alignment: .leading, spacing: 6) {
                Text(profile.name).font(.headline)
                Text(profile.appIdPattern)
                    .font(.callout.monospaced())
                    .foregroundStyle(.secondary)
                    .selectableText()
                HStack(spacing: 8) {
                    kindPill(profile)
                    if profile.debuggable {
                        StatusPill(text: Text(verbatim: "JIT"), systemImage: "bolt.fill", tint: .purple)
                    }
                    if profile.push != nil {
                        StatusPill(text: Text("Push", comment: "A pill on a provisioning profile: apps it signs can receive push notifications"), systemImage: "bell.badge.fill", tint: .orange)
                    }
                    expiryText(profile.expires)
                }
                if let problem = problem(profile, certificates: certificates) {
                    Note(text: problem, kind: profile.expired || profile.kind == "appStore" || profile.forPlatform == false ? .error : .warning)
                } else {
                    Note(text: Text("Signs with \(certificates.map(\.name).formatted(.list(type: .or)))", comment: "Under a profile: the certificates it signs with, as a list (\"A or B\")"), kind: .success)
                }
            }
            Spacer()
            Button(String(localized: "Remove", comment: "Button: remove an imported certificate or profile"), role: .destructive) { pendingProfile = profile }
                .confirmation("Remove \(profile.name)?", item: $pendingProfile, for: profile.id) { profile in
                    Button("Remove Profile", role: .destructive) { remove(profile) }
                } message: { _ in
                    Text("Installed apps keep working until it expires; the next refresh needs another profile that fits.")
                }
                .buttonStyle(.bordered)
                .disabled(working)
        }
        .focusRow()
        .padding(.vertical, 6)
    }

    private func kindPill(_ profile: SigningStore.Profile) -> StatusPill {
        switch profile.kind {
        case "development": StatusPill(text: Text("Development", comment: "Badge: a development certificate or profile"), systemImage: "hammer", tint: .green)
        case "adHoc": StatusPill(text: Text("Ad Hoc", comment: "Badge: an ad hoc provisioning profile"), systemImage: "shippingbox", tint: .teal)
        case "enterprise": StatusPill(text: Text("Enterprise", comment: "Badge: an enterprise provisioning profile"), systemImage: "building.2", tint: .indigo)
        default: StatusPill(text: Text("App Store", comment: "Badge: an App Store provisioning profile"), systemImage: "bag", tint: .secondary)
        }
    }

    private func problem(_ profile: SigningStore.Profile, certificates: [SigningStore.Identity]) -> String? {
        if profile.expired { return String(localized: "Expired.", comment: "A provisioning profile's problem: it has expired") }
        if profile.kind == "appStore" { return String(localized: "An App Store profile can't install apps on a device. Use a development or ad hoc one.") }
        if profile.forPlatform == false {
            return String(localized: "Made for \(profile.platforms.formatted(.list(type: .and))), not \(ThisDevice.os). Make the profile for an App ID that includes \(ThisDevice.os).",
                          comment: "A provisioning profile's problem. Arguments: the platforms it was made for (a list of OS names), this device's OS twice")
        }
        if profile.includesDevice == false {
            return String(localized: "Doesn't list this \(ThisDevice.noun). Add its UDID to the profile's devices in your developer account, download the profile again and import it.")
        }
        if certificates.isEmpty { return String(localized: "None of your imported certificates can sign with it. Import the certificate it was made for.") }
        return nil
    }

    // MARK: How-to

    private var howToSection: some View {
        Section {
            if let pairedUDID {
                LabeledContent("This \(ThisDevice.noun)'s UDID") {
                    Text(pairedUDID).font(.callout.monospaced()).selectableText()
                }
            }
            Text("""
            1. On developer.apple.com, register this headset under Devices with the UDID above.
            2. Make an Apple Development certificate (or use Xcode's), then on your Mac export it from Keychain Access (My Certificates, Export…) as a .p12 with a password.
            3. Make a development profile for an App ID (a wildcard covers every app) that includes the certificate and this headset, and download it.
            4. Bring both here: share or AirDrop them to Apparition, put them in Files > On My Apple Vision Pro > Apparition > Signing, or import them above.
            """)
            .font(.callout)
            .foregroundStyle(.secondary)
        } header: {
            Text("Using Your Own Developer Account")
        }
    }

    // MARK: Import

    /// Picked files go the same way as shared ones: profiles import at once, a certificate
    /// asks for its password in IncomingSigningSheet.
    private func handlePicked(_ result: Result<[URL], Error>, kind: ImportKind?) {
        switch result {
        case .failure(let error):
            message = ("\(error.localizedDescription)", .error)
        case .success(let urls):
            message = nil
            Task {
                for url in urls { await signing.receive(url) }
            }
        }
    }

    private func remove(_ identity: SigningStore.Identity) {
        do {
            try signing.deleteIdentity(identity)
            message = nil
        } catch {
            message = ("\(error)", .error)
        }
    }

    private func remove(_ profile: SigningStore.Profile) {
        do {
            try signing.deleteProfile(profile)
            message = nil
        } catch {
            message = ("\(error)", .error)
        }
    }

    // MARK: Helpers

    @ViewBuilder
    private func expiryText(_ text: String?) -> some View {
        if let expires = SigningStore.date(text) {
            Text(expires < Date() ? "Expired \(expires.relativeToNowRoundedDays)" : "Expires \(expires.relativeToNowRoundedDays)")
                .font(.callout)
                .foregroundStyle(expires < Date() ? .red : .secondary)
        }
    }
}

