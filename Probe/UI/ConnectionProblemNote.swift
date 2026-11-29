import SwiftUI

/// Shown in the Library when the chosen connection last failed: its tunnel didn't reach this
/// device, or its anisette server didn't serve Apple's sign-in. Says what to check, with a retry,
/// the other mode when it can be used here (for the companion, only once an address is
/// remembered), and Connection Settings.
struct ConnectionProblemNote: View {
    enum Problem: Equatable {
        case unreachable(ProbeModel.ConnectionMode)
        case anisette(AccountModel.AnisetteProblem)
    }

    let model: ProbeModel
    let account: AccountModel
    let problem: Problem
    let onSettings: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Note(text: text, kind: .warning)
            HStack(spacing: 12) {
                Button {
                    retry()
                } label: {
                    Label("Try Again", systemImage: "arrow.clockwise")
                }
                if let other {
                    Button(otherLabel(other)) { use(other) }
                }
                Button("Connection Settings", action: onSettings)
            }
            .buttonStyle(.bordered)
            .disabled(model.busy || account.busy)
            .focusRow()
        }
    }

    private var mode: ProbeModel.ConnectionMode? {
        switch problem {
        case .unreachable(let mode): mode
        case .anisette: model.connectionMode
        }
    }

    private var text: String {
        switch problem {
        case .unreachable(.localVPN):
            String(localized: "Apparition can't reach this \(ThisDevice.noun) through LocalDevVPN. Open LocalDevVPN and check it's connected: only one VPN runs at a time, so turning on another (Tailscale, say) turns it off.")
        case .unreachable(.companion):
            if let name = model.companionName {
                String(localized: "Apparition can't reach the companion \(name). Check that Apparition is open on that computer and that this \(ThisDevice.noun) can reach it: on the same network, or both on Tailscale.",
                       comment: "The first argument is the companion computer's name, the second iPhone, iPad, Apple TV or headset")
            } else {
                String(localized: "Apparition can't reach the companion at \(model.companionAddress). Check that Apparition is open on that computer and that this \(ThisDevice.noun) can reach it: on the same network, or both on Tailscale.",
                       comment: "The first argument is the companion's address (host:port), the second iPhone, iPad, Apple TV or headset")
            }
        case .anisette(let problem):
            String(localized: "\(problem.message) Until then, apps can't be refreshed.",
                   comment: "The argument is a sentence or two saying what's wrong with the Apple sign-in companion")
        }
    }

    /// The other mode, when this device offers it and it has what it needs: a companion
    /// address. Changing the install route cannot repair an Apple companion connection.
    private var other: ProbeModel.ConnectionMode? {
        guard let mode else { return nil }
        let other: ProbeModel.ConnectionMode = mode == .localVPN ? .companion : .localVPN
        guard ProbeModel.ConnectionMode.offered.contains(other) else { return nil }
        if other == .companion && model.companionAddress.isEmpty { return nil }
        if case .anisette = problem { return nil }
        return other
    }

    private func otherLabel(_ other: ProbeModel.ConnectionMode) -> String {
        switch other {
        case .localVPN: String(localized: "Use LocalDevVPN", comment: "Button: switch the connection to LocalDevVPN")
        case .companion:
            if let name = model.companionName {
                String(localized: "Use \(name)", comment: "Button: switch the connection to the companion computer named in the argument")
            } else {
                String(localized: "Use Companion", comment: "Button: switch the connection to the companion")
            }
        }
    }

    private func use(_ other: ProbeModel.ConnectionMode) {
        model.switchMode(to: other)
        retry()
    }

    private func retry() {
        Task {
            if case .anisette = problem {
                _ = await account.signInWithRememberedPassword(byPerson: true)
            } else {
                await model.listApps(host: model.defaultTunnelHost, port: model.defaultTunnelPort)
            }
        }
    }
}
