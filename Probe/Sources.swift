import Foundation
import RAVEGitHub

/// App sources Apparition can install from:
/// - AltStore/SideStore source JSON (`apps[].versions[]`, or the older app-level `version`/`downloadURL`);
/// - `github:owner/repo`, the newest release with a matching `.ipa` asset, or `.deb` (see fetchGitHub).
///   Many visionOS builds (UTM's `UTM-visionOS.ipa`) are only published that way.
enum Sources {
    struct App: Codable, Sendable, Identifiable {
        /// The source's bundle identifier, or `github:owner/repo` until the IPA is downloaded.
        let id: String
        let name: String
        let developer: String?
        let version: String
        let date: String?
        let downloadURL: String
        let size: Int?
        let minOSVersion: String?
        let iconURL: String?
        /// An AltStore PAL listing: the download is an EU App Marketplace package, not an IPA,
        /// so it can't be sideloaded. Missing in sources saved before this was recorded.
        var marketplace: Bool? = nil
    }

    struct Source: Codable, Sendable, Identifiable {
        /// The URL as entered: an https URL or `github:owner/repo`.
        let id: String
        var assetPattern: String?
        var prereleases: Bool
        var name: String?
        var apps: [App] = []
        var fetchedAt: String?
        var error: String?
    }

    static func fetch(_ source: Source) async throws -> (name: String, apps: [App]) {
        if source.id.hasPrefix("github:") {
            return try await fetchGitHub(repo: String(source.id.dropFirst("github:".count)),
                                         pattern: source.assetPattern ?? "", prereleases: source.prereleases)
        }
        guard let url = URL(string: source.id), url.scheme == "https" || url.scheme == "http" else {
            throw IDevice.ProbeError(String(localized: "\(source.id) isn't a source address.", comment: "Error adding an app source; the argument is what was entered"))
        }
        // A source lists code to install: over plain HTTP anyone on the way could change it.
        guard url.scheme == "https" else {
            throw IDevice.ProbeError(String(localized: "\(url.host() ?? source.id) is an http:// source. Apparition takes sources only over https://.", comment: "Error adding an app source; the argument is the source's host"))
        }
        return try parseAltStore(try await get(url))
    }

    static func parseAltStore(_ data: Data) throws -> (name: String, apps: [App]) {
        guard let root = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let apps = root["apps"] as? [[String: Any]] else {
            throw IDevice.ProbeError(String(localized: "This isn't an AltStore source: it lists no apps.", comment: "Error loading an app source"))
        }
        let parsed = apps.compactMap { app -> App? in
            guard let bundle = app["bundleIdentifier"] as? String, let name = app["name"] as? String else { return nil }
            // Sources list versions newest first; older sources put one version on the app itself.
            let latest = (app["versions"] as? [[String: Any]])?.first ?? app
            guard let version = latest["version"] as? String,
                  let download = latest["downloadURL"] as? String else { return nil }
            // PAL apps carry a marketplaceID (the odd one that also ships an IPA stays installable),
            // or link a marketplace package (`…/adp`) or its manifest without one.
            let path = URL(string: download)?.path.lowercased() ?? ""
            let marketplace = (app["marketplaceID"] != nil && !path.hasSuffix(".ipa"))
                || path.hasSuffix("/adp") || path.hasSuffix("/manifest.json")
            return App(id: bundle, name: name, developer: app["developerName"] as? String, version: version,
                       date: (latest["date"] ?? latest["versionDate"]) as? String, downloadURL: download,
                       size: latest["size"] as? Int, minOSVersion: latest["minOSVersion"] as? String,
                       iconURL: app["iconURL"] as? String, marketplace: marketplace)
        }
        return (root["name"] as? String ?? String(localized: "Source", comment: "Name of an app source that gives none of its own"), parsed)
    }

    static func fetchGitHub(repo: String, pattern: String, prereleases: Bool) async throws -> (name: String, apps: [App]) {
        let parts = repo.split(separator: "/")
        guard parts.count == 2, let url = URL(string: "https://api.github.com/repos/\(repo)/releases?per_page=20") else {
            throw IDevice.ProbeError(String(localized: "Use github:owner/repo, not github:\(repo).", comment: "Error adding a GitHub source; the argument is what was entered after github:"))
        }
        // Signed in, the listing is authenticated: that is what lets a private repository answer at all.
        // (GitHub answers a private repository with 404, as it does one that doesn't exist.)
        let signedIn = GitHubAccount.token() != nil
        let data: Data
        do {
            data = try await get(url, github: true)
        } catch let error as HTTPStatusError {
            if error.code == 404 {
                throw IDevice.ProbeError(signedIn
                    ? String(localized: "GitHub has no repository \(repo) that the account you signed in with can read. Check the name.", comment: "Error loading a GitHub source that answered 404 while signed in; the argument is owner/repo")
                    : String(localized: "GitHub has no repository \(repo) that it will show without an account. If it is private, sign in to GitHub in Add Source, then try again.", comment: "Error loading a GitHub source that answered 404 while signed out; the argument is owner/repo"))
            }
            if error.code == 401 {
                // The saved token was revoked or has expired: say so rather than leave it to fail the same way.
                throw IDevice.ProbeError(String(localized: "GitHub no longer accepts the saved sign-in. Sign in again in Add Source.", comment: "Error loading a GitHub source that answered 401"))
            }
            throw IDevice.ProbeError(String(localized: "\(error.host) answered HTTP \(error.code).", comment: "Error loading an app source; the arguments are a host and an HTTP status code"))
        }
        guard let releases = try JSONSerialization.jsonObject(with: data) as? [[String: Any]] else {
            throw IDevice.ProbeError(String(localized: "GitHub gave an unexpected reply for \(repo).", comment: "Error loading a GitHub source; the argument is owner/repo"))
        }
        guard let app = githubApp(releases: releases, repo: repo, pattern: pattern, prereleases: prereleases, signedIn: signedIn) else {
            throw IDevice.ProbeError(String(localized: "No release of \(repo) has an .ipa or .deb matching “\(pattern)”.", comment: "Error loading a GitHub source; the arguments are owner/repo and the asset name pattern"))
        }
        return (repo, [app])
    }

    /// The app a GitHub release list offers: the newest release with a matching asset. Split from
    /// the network call so the choice can be tested without GitHub.
    ///
    /// `signedIn` picks the download address. A public asset downloads from its
    /// `browser_download_url`. A private one answers that URL with 404 whatever the token, and is
    /// fetched from the asset's API address (`…/releases/assets/<id>`, with `Accept:
    /// application/octet-stream`), which `downloadRequest(for:)` builds. The API address also
    /// serves public assets, but counts against the rate limit, so it is used only when signed in.
    static func githubApp(releases: [[String: Any]], repo: String, pattern: String, prereleases: Bool,
                          signedIn: Bool) -> App? {
        let parts = repo.split(separator: "/")
        guard parts.count == 2 else { return nil }
        for release in releases {
            if release["draft"] as? Bool == true { continue }
            if release["prerelease"] as? Bool == true && !prereleases { continue }
            let assets = release["assets"] as? [[String: Any]] ?? []
            // A pattern ending in .ipa names the asset exactly; otherwise the shortest matching
            // name wins, so "visionOS" picks UTM-visionOS.ipa over UTM-Remote-visionOS.ipa.
            // A release with no matching .ipa may hold a .deb instead (Kodi publishes that way).
            let wanted = pattern.lowercased()
            func matching(_ ext: String) -> [[String: Any]] {
                assets.filter { asset in
                    let name = (asset["name"] as? String ?? "").lowercased()
                    guard name.hasSuffix(ext) else { return false }
                    return wanted.hasSuffix(ext) ? name == wanted : (wanted.isEmpty || name.contains(wanted))
                }
            }
            let ipas = matching(".ipa")
            let matches = ipas.isEmpty ? matching(".deb") : ipas
            guard let asset = matches.min(by: { ($0["name"] as? String ?? "").count < ($1["name"] as? String ?? "").count }),
                  let download = (signedIn ? asset["url"] as? String : nil) ?? asset["browser_download_url"] as? String
            else { continue }
            let tag = release["tag_name"] as? String ?? "?"
            let version = tag.hasPrefix("v") ? String(tag.dropFirst()) : tag
            return App(id: "github:\(repo)", name: String(parts[1]), developer: String(parts[0]), version: version,
                       date: release["published_at"] as? String, downloadURL: download,
                       size: asset["size"] as? Int, minOSVersion: nil, iconURL: nil)
        }
        return nil
    }

    /// The request that fetches `url`: with the signed-in token, and `Accept:
    /// application/octet-stream` for a release asset's API address (which otherwise answers with
    /// the asset's JSON description, not its bytes). Any other address gets neither: a source's
    /// own server is not told who is signed in to GitHub.
    static func downloadRequest(for url: URL, token: String?) -> URLRequest {
        var request = URLRequest(url: url)
        request.setValue("Apparition", forHTTPHeaderField: "User-Agent")
        if GitHubRedirectPolicy.mayReceiveToken(url), url.host()?.lowercased() == "api.github.com",
           url.path.contains("/releases/assets/") {
            request.setValue("application/octet-stream", forHTTPHeaderField: "Accept")
            if let token { request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization") }
        }
        return request
    }

    struct HTTPStatusError: Error {
        let code: Int
        let host: String
    }

    /// `github: true` sends the signed-in token, to GitHub's own hosts only.
    private static func get(_ url: URL, github: Bool = false) async throws -> Data {
        var request = URLRequest(url: url)
        request.setValue("Apparition", forHTTPHeaderField: "User-Agent")
        if github, GitHubRedirectPolicy.mayReceiveToken(url) {
            request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
            if let token = GitHubAccount.token() { request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization") }
        }
        let (data, response) = try await SafeSession.data(for: request)
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard status == 200 else {
            if github { throw HTTPStatusError(code: status, host: url.host() ?? "?") }
            throw IDevice.ProbeError(String(localized: "\(url.host() ?? "?") answered HTTP \(status).", comment: "Error loading an app source; the arguments are a host and an HTTP status code"))
        }
        return data
    }
}
