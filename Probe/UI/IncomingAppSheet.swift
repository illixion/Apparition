import RAVEUI
import SwiftUI

/// Shown over any tab when an .ipa or .deb arrives (shared from Safari or Files, opened in
/// Apparition, or picked in the Library): names the app inside and asks before signing and
/// installing it.
struct IncomingAppSheet: View {
    let library: LibraryModel
    /// Where the install's progress shows, once the person has said go.
    let onInstall: () -> Void

    @State private var signer = ""
    @State private var takeOver: String?

    var body: some View {
        NavigationStack {
            if let review = library.installReview {
                InstallReviewView(library: library, review: review, embedded: true)
                    .raveScreenTitle(String(localized: "Review Install", comment: "Title of the screen shown before an app is signed and installed"))
            } else {
                incomingForm
                    .raveScreenTitle(title)
            }
        }
        .sheetFrame(minWidth: 600, minHeight: 520)
        .task {
            // An app already in the library starts from its own signer, a new one from the best default.
            if case .ready(let app) = library.incoming, let record = library.installed.first(where: { $0.id == app.bundleId }) {
                signer = library.signing.signer(for: record)
            } else {
                signer = library.signing.preferredSigner(in: library.signerOptions)
            }
            await library.refreshDeviceApps()
        }
    }

    private var incomingForm: some View {
        Form {
            RAVEScreenHeading(title)
            switch library.incoming {
            case .reading(let file):
                Section {
                    HStack(spacing: 12) {
                        ProgressView()
                        Text("Reading \(file)").foregroundStyle(.secondary)
                    }
                } footer: {
                    Text("A large app or a .deb package takes a moment: Apparition keeps a copy and unpacks the app from a package.")
                }
            case .ready(let app):
                if library.busy {
                    Section {
                        HStack(spacing: 12) {
                            ProgressView()
                            Text("Installing \(app.name)…").foregroundStyle(.secondary)
                        }
                    }
                } else {
                    Section {
                        LabeledContent("App", value: app.name)
                        if !app.version.isEmpty { LabeledContent("Version", value: app.version) }
                        LabeledContent("Bundle ID", value: app.bundleId)
                        LabeledContent("File", value: app.fileName)
                    } footer: {
                        Text(choosing
                             ? "Apparition installs it on this \(ThisDevice.noun) and keeps it refreshed like the apps from your sources. Only install apps you trust."
                             : "Apparition signs it with \(library.signing.signerName(library.signing.defaultSigner)), installs it on this \(ThisDevice.noun) and keeps it refreshed like the apps from your sources. Only install apps you trust.")
                    }
                    if choosing {
                        SignerChoiceSection(library: library, appName: app.name, bundleId: app.bundleId,
                                            signer: $signer, takeOver: $takeOver)
                    }
                    Section {
                        Button("Install \(app.name)") {
                            onInstall()
                            let signer = choosing ? signer : nil, takeOver = takeOver
                            Task { await library.installIncoming(signer: signer, takeOver: takeOver) }
                        }
                        .disabled(library.busy || (choosing && signer.isEmpty))
                        Button("Cancel", role: .cancel) { library.discardIncoming() }
                    }
                }
            case .failed(let file, let message):
                Section {
                    Note(text: message, kind: .error)
                } header: {
                    Text(file)
                }
                Section {
                    Button("Close", role: .cancel) { library.discardIncoming() }
                }
            case nil:
                EmptyView()
            }
        }
    }

    /// More than one way to sign it: the person picks.
    private var choosing: Bool {
        library.signerOptions.filter { $0.unusable == nil }.count > 1
    }

    private var title: String {
        switch library.incoming {
        case .ready: String(localized: "Install App", comment: "Title of the sheet for an .ipa or .deb file that was opened in Apparition")
        case .failed: String(localized: "Couldn't Read the File", comment: "Title of the sheet when an opened .ipa or .deb file can't be read")
        default: String(localized: "App File", comment: "Title of the sheet while an opened .ipa or .deb file is read")
        }
    }
}
