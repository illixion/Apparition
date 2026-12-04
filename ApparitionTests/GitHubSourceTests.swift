import Foundation
import Testing

@testable import Apparition

/// A `github:owner/repo` source that is a private repository. GitHub answers a private
/// repository's release list with 404 to anyone without a token, and answers the asset's public
/// `browser_download_url` with 404 even to someone who has one: the bytes come only from the
/// asset's API address, asked for as `application/octet-stream`, and that address redirects to a
/// signed storage URL that refuses a second credential.
@Suite("github: sources")
struct GitHubSourceTests {
    private let releases: [[String: Any]] = [
        [
            "tag_name": "v0.3.0", "draft": true,
            "assets": [["name": "App-draft.ipa", "url": "https://api.github.com/repos/o/r/releases/assets/9",
                        "browser_download_url": "https://github.com/o/r/releases/download/v0.3.0/App-draft.ipa"]],
        ],
        [
            "tag_name": "v0.2.0", "published_at": "2026-12-01T00:00:00Z",
            "assets": [
                ["name": "App-unsigned.ipa", "size": 100,
                 "url": "https://api.github.com/repos/o/r/releases/assets/2",
                 "browser_download_url": "https://github.com/o/r/releases/download/v0.2.0/App-unsigned.ipa"],
                ["name": "notes.txt", "url": "https://api.github.com/repos/o/r/releases/assets/3",
                 "browser_download_url": "https://github.com/o/r/releases/download/v0.2.0/notes.txt"],
            ],
        ],
    ]

    @Test("signed out, the public download address is used and drafts are skipped")
    func signedOut() throws {
        let app = try #require(Sources.githubApp(releases: releases, repo: "o/r", pattern: "", prereleases: false, signedIn: false))
        #expect(app.version == "0.2.0")
        #expect(app.downloadURL == "https://github.com/o/r/releases/download/v0.2.0/App-unsigned.ipa")
    }

    @Test("signed in, the asset's API address is used, because a private asset has no public one")
    func signedIn() throws {
        let app = try #require(Sources.githubApp(releases: releases, repo: "o/r", pattern: "", prereleases: false, signedIn: true))
        #expect(app.downloadURL == "https://api.github.com/repos/o/r/releases/assets/2")
    }

    @Test("a release with no matching asset is passed over for the next one")
    func skipsReleasesWithoutAnIPA() throws {
        let list: [[String: Any]] = [
            ["tag_name": "v2", "assets": [["name": "notes.txt", "url": "https://api.github.com/repos/o/r/releases/assets/5"]]],
            ["tag_name": "v1", "assets": [["name": "App.ipa", "url": "https://api.github.com/repos/o/r/releases/assets/6"]]],
        ]
        #expect(Sources.githubApp(releases: list, repo: "o/r", pattern: "", prereleases: false, signedIn: true)?.version == "1")
        #expect(Sources.githubApp(releases: list, repo: "o/r", pattern: "nothing-matches.ipa", prereleases: false, signedIn: true) == nil)
    }

    @Test("an asset's API address is fetched as bytes, with the token")
    func apiAssetRequest() throws {
        let url = try #require(URL(string: "https://api.github.com/repos/o/r/releases/assets/2"))
        let request = Sources.downloadRequest(for: url, token: "tok")
        #expect(request.value(forHTTPHeaderField: "Accept") == "application/octet-stream")
        #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer tok")
    }

    @Test("any other download address is told nothing about the account")
    func otherAddressesGetNoToken() throws {
        for address in [
            "https://github.com/o/r/releases/download/v1/App.ipa",
            "https://example.com/App.ipa",
            "https://api.github.com/repos/o/r/contents/App.ipa",
            "https://api.github.com.evil.example/repos/o/r/releases/assets/2",
        ] {
            let request = Sources.downloadRequest(for: try #require(URL(string: address)), token: "tok")
            #expect(request.value(forHTTPHeaderField: "Authorization") == nil, "\(address)")
        }
    }
}
