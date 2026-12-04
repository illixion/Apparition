import Foundation
import Observation
import RAVEGitHub

/// The GitHub account a `github:owner/repo` source reads private releases with.
///
/// The token is minted by GitHub's device flow (`RAVEGitHub`): Apparition shows a short code, the
/// person approves it at github.com/login/device on any device, and the token lands in the
/// Keychain of this one. It is read with `repo` scope, which GitHub offers no narrower form of for
/// private content, and sent only to `api.github.com` and `github.com` (`GitHubRedirectPolicy`).
///
/// The client id is the GitHub Copilot CLI's, shared with Longwave (see
/// `GitHubDeviceFlow.Client.copilotCLIID`), so GitHub's approval screen names that app. Registering
/// an Apparition OAuth app with device flow enabled and passing its id as `clientID` removes that.
@MainActor @Observable
final class GitHubAccount {
    static let shared = GitHubAccount()

    /// Which OAuth app the approval screen names. Replace with Apparition's own once registered.
    static let clientID = GitHubDeviceFlow.Client.copilotCLIID

    nonisolated static let store = GitHubTokenStore(service: "com.illixion.apparition.github")

    /// The saved token, readable from any thread (a source refresh runs off the main actor).
    nonisolated static func token() -> String? { store.token() }

    enum Phase: Equatable {
        case signedOut
        /// Waiting for the person: show `userCode`, send them to `verificationURI`.
        case waiting(userCode: String, verificationURI: String)
        case failed(String)
        case signedIn
    }

    private(set) var phase: Phase
    private var flow: Task<Void, Never>?

    init() {
        phase = Self.store.hasToken ? .signedIn : .signedOut
    }

    var isSignedIn: Bool { phase == .signedIn }

    func signIn() {
        guard flow == nil else { return }
        flow = Task {
            defer { flow = nil }
            do {
                let client = GitHubDeviceFlow.Client.readPrivateRepositories(id: Self.clientID)
                let code = try await GitHubDeviceFlow.requestCode(client: client)
                phase = .waiting(userCode: code.userCode, verificationURI: code.verificationURI)
                let token = try await GitHubDeviceFlow.pollForToken(code)
                try Self.store.save(token)
                phase = .signedIn
            } catch is CancellationError {
                phase = Self.store.hasToken ? .signedIn : .signedOut
            } catch {
                phase = .failed(error.localizedDescription)
            }
        }
    }

    /// Stops waiting for an approval that is not coming.
    func cancel() {
        flow?.cancel()
    }

    /// Forgets the token here. It stays valid on GitHub until revoked in the account's
    /// Settings > Applications, which is where the person can also see what holds it.
    func signOut() {
        flow?.cancel()
        Self.store.delete()
        phase = .signedOut
    }
}
