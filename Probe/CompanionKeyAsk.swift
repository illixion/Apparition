import DebugTrace
import Foundation
import Network
import RAVECompanion

private let log = DebugLogger(subsystem: Bundle.main.bundleIdentifier ?? "Apparition", category: "Companion")

/// Asks the Macs this device is paired with whether one of them holds the Apple ID's certificate key (core's
/// key_requests.rs answers). The question carries the Apple ID and the public keys of the account's certificates, so a
/// Mac that holds the key of one of them says so, whichever Apple ID is asked about; the key itself comes only after the
/// person allows it on that Mac's screen, and travels inside the paired channel.
enum CompanionKeyAsk {
    /// A paired Mac, at an address this device has for it.
    struct Mac: Identifiable, Sendable, Equatable {
        var name: String
        let host: String
        let port: UInt16
        let token: String
        let deviceID: String
        var id: String { "\(host):\(port)" }
    }

    /// What asking one address found.
    enum Outcome: Sendable, Equatable {
        /// The Mac answered that it holds a key for one of the certificates.
        case has
        case hasNot
        /// Nothing answered there (the Mac is off or elsewhere, or the credential isn't that Mac's).
        case unreachable
    }

    struct Answer: Sendable, Equatable, Identifiable {
        let mac: Mac
        let outcome: Outcome
        var id: String { mac.id }
    }

    struct Failure: Error, CustomStringConvertible {
        let description: String
    }

    /// The addresses to ask: every companion this device is paired with, where it was paired, and the companions found
    /// on the network now with each credential for their channel port (a Mac whose address changed since pairing is found
    /// at its new one; a credential that isn't that Mac's fails its handshake, which costs nothing).
    static func candidates(in found: [CompanionFinder.Companion]) -> [Mac] {
        let deviceID = RAVECompanionLocator.persistentDeviceID(key: "companionDeviceID")
        let credentials = CompanionCredentialStore.all().filter { $0.deviceID == deviceID }
        var seen = Set<String>()
        var macs: [Mac] = []
        func add(_ host: String, _ credential: (host: String, port: UInt16, deviceID: String, token: String), name: String) {
            let mac = Mac(name: name, host: host, port: credential.port, token: credential.token, deviceID: credential.deviceID)
            if seen.insert(mac.id).inserted { macs.append(mac) }
        }
        for credential in credentials { add(credential.host, credential, name: credential.host) }
        for companion in found {
            guard let port = companion.anisetteChannelPort, let host = companion.anisetteURL.flatMap(URL.init(string:))?.host else { continue }
            for credential in credentials where credential.port == port { add(host, credential, name: companion.name) }
        }
        return macs
    }

    /// Asks `mac` whether it holds a key for one of the certificates, and what it calls itself. Reveals nothing else and
    /// asks nobody anything.
    static func ask(_ mac: Mac, appleID: String, certificateKeys: [String]) async -> Answer {
        do {
            let reply = try await post(mac, path: "/signing/lookup", appleID: appleID, certificateKeys: certificateKeys, timeout: 8)
            guard reply.status == 200 else { return Answer(mac: mac, outcome: .unreachable) }
            var named = mac
            if let name = reply.json["computer"] as? String, !name.isEmpty { named.name = name }
            return Answer(mac: named, outcome: reply.json["has"] as? Bool == true ? .has : .hasNot)
        } catch {
            return Answer(mac: mac, outcome: .unreachable)
        }
    }

    /// The signing file from `mac`, once the person allows it there (up to two minutes).
    static func fetchKey(_ mac: Mac, appleID: String, certificateKeys: [String]) async throws -> Data {
        let reply = try await post(mac, path: "/signing/key", appleID: appleID, certificateKeys: certificateKeys, timeout: 135)
        guard reply.status == 200, let file = (reply.json["file"] as? String).flatMap({ Data(base64Encoded: $0) }) else {
            throw Failure(description: reply.message)
        }
        return file
    }

    private struct Reply {
        let status: Int
        let json: [String: Any]
        var message: String {
            json["error"] as? String ?? String(localized: "That Mac didn't answer the key request.", comment: "Error when a paired Mac gave no usable answer to a request for the Apple ID's certificate key")
        }
    }

    private final class Once: @unchecked Sendable {
        private let lock = NSLock()
        private var done = false
        func claim() -> Bool {
            lock.lock(); defer { lock.unlock() }
            guard !done else { return false }
            done = true
            return true
        }
    }

    private static func post(_ mac: Mac, path: String, appleID: String, certificateKeys: [String], timeout: TimeInterval) async throws -> Reply {
        let body = try JSONSerialization.data(withJSONObject: ["appleId": appleID, "certificateKeys": certificateKeys])
        let credential = RAVECompanionCredential(token: mac.token, deviceID: mac.deviceID)
        let channel = RAVECompanionChannel(identityBase: "Apparition/Anisette", salt: "Apparition-Anisette-v1")
        guard let port = NWEndpoint.Port(rawValue: mac.port) else { throw Failure(description: "bad port") }
        let connection = NWConnection(host: NWEndpoint.Host(mac.host), port: port,
                                      using: channel.tcpParameters(credentials: [credential], connectionTimeout: 8))
        defer { connection.cancel() }
        return try await withThrowingTaskGroup(of: Reply.self) { group in
            group.addTask { try await exchange(connection, credential: credential, path: path, body: body) }
            group.addTask {
                try await Task.sleep(for: .seconds(timeout))
                throw Failure(description: String(localized: "That Mac didn't answer in time.", comment: "Error when a paired Mac didn't answer a request for the Apple ID's certificate key"))
            }
            defer { group.cancelAll() }
            guard let first = try await group.next() else { throw Failure(description: "no answer") }
            return first
        }
    }

    /// One request on the paired channel: identify, send, read the answer to its end.
    private static func exchange(_ connection: NWConnection, credential: RAVECompanionCredential, path: String, body: Data) async throws -> Reply {
        try await ready(connection)
        guard let identify = RAVECompanionIdentify.make(
            .apparition, credential: credential,
            exporterLabel: "EXPORTER-Apparition-Anisette-Device-v1", connection: connection
        ) else { throw Failure(description: "identify failed") }
        let identity = identify.encoded()
        var length = UInt32(identity.count).littleEndian
        var frame = withUnsafeBytes(of: &length) { Data($0) } + identity
        frame += Data("POST \(path) HTTP/1.1\r\nHost: companion\r\nContent-Type: application/json\r\nContent-Length: \(body.count)\r\nConnection: close\r\n\r\n".utf8)
        frame += body
        try await send(frame, on: connection)
        var received = Data()
        while true {
            let (chunk, finished) = try await receive(on: connection)
            received += chunk
            if finished || received.count > 64 * 1024 { break }
        }
        return try parse(received)
    }

    private static func parse(_ data: Data) throws -> Reply {
        guard let text = String(data: data, encoding: .utf8), let split = text.range(of: "\r\n\r\n"),
              let status = text.split(separator: " ", maxSplits: 2).dropFirst().first.flatMap({ Int($0) }) else {
            throw Failure(description: String(localized: "That Mac's answer wasn't understood. Update Apparition on it.", comment: "Error when a paired Mac's answer to a certificate key request is malformed or from an older version"))
        }
        let json = (try? JSONSerialization.jsonObject(with: Data(text[split.upperBound...].utf8))) as? [String: Any] ?? [:]
        return Reply(status: status, json: json)
    }

    private static func ready(_ connection: NWConnection) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            let once = Once()
            connection.stateUpdateHandler = { state in
                switch state {
                case .ready:
                    if once.claim() { continuation.resume() }
                case .failed(let error), .waiting(let error):
                    if once.claim() { continuation.resume(throwing: error) }
                case .cancelled:
                    if once.claim() { continuation.resume(throwing: Failure(description: "cancelled")) }
                default: break
                }
            }
            connection.start(queue: DispatchQueue(label: "apparition-key-ask"))
        }
    }

    private static func send(_ data: Data, on connection: NWConnection) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            connection.send(content: data, completion: .contentProcessed { error in
                if let error { continuation.resume(throwing: error) } else { continuation.resume() }
            })
        }
    }

    private static func receive(on connection: NWConnection) async throws -> (Data, Bool) {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<(Data, Bool), Error>) in
            connection.receive(minimumIncompleteLength: 1, maximumLength: 16 * 1024) { data, _, isComplete, error in
                if let error { continuation.resume(throwing: error) }
                else { continuation.resume(returning: (data ?? Data(), isComplete || data == nil)) }
            }
        }
    }
}
