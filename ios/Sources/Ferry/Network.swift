import Foundation
import Network

struct PCError: LocalizedError {
    enum Kind { case notPaired, notFound, localNetworkDenied, server, badAddress }
    let kind: Kind
    let message: String
    var errorDescription: String? { message }

    static let notPaired = PCError(kind: .notPaired, message: "This iPhone isn't paired with the PC yet.")
    static let notFound = PCError(kind: .notFound, message: "PC not found. Is it on the same Wi-Fi?")
    static let localNetworkDenied = PCError(
        kind: .localNetworkDenied,
        message: "Local Network access is off. Turn it on in Settings › Apps › Ferry.")
}

// MARK: - Bonjour

/// Finds the PC's sync service on the local network.
enum Discovery {
    static let serviceType = "_ferry._tcp"

    struct Found { let name: String; let endpoint: NWEndpoint }

    /// The first PC that answers within `timeout`, preferring one called `preferred`.
    static func find(preferred: String?, timeout: TimeInterval = 4) async throws -> Found {
        let browser = NWBrowser(for: .bonjour(type: serviceType, domain: nil), using: .tcp)
        let once = Once<Result<Found, Error>>()
        defer { browser.cancel() }
        return try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Found, Error>) in
            once.set { cont.resume(with: $0) }
            @Sendable func pick(_ results: Set<NWBrowser.Result>, final: Bool) {
                let found: [Found] = results.compactMap {
                    if case let .service(name, _, _, _) = $0.endpoint { return Found(name: name, endpoint: $0.endpoint) }
                    return nil
                }
                if let match = found.first(where: { $0.name == preferred }) {
                    once.fire(.success(match))
                } else if let first = found.first, preferred == nil || final {
                    once.fire(.success(first))
                } else if final {
                    once.fire(.failure(PCError.notFound))
                }
            }
            browser.browseResultsChangedHandler = { results, _ in pick(results, final: false) }
            browser.stateUpdateHandler = { state in
                switch state {
                case .waiting(let error):
                    if isPolicyDenied(error) { once.fire(.failure(PCError.localNetworkDenied)) }
                case .failed(let error):
                    once.fire(.failure(isPolicyDenied(error) ? PCError.localNetworkDenied : error))
                default: break
                }
            }
            browser.start(queue: .main)
            DispatchQueue.main.asyncAfter(deadline: .now() + timeout) {
                pick(browser.browseResults, final: true)
            }
        }
    }

    /// The error iOS gives when Local Network access is turned off for the app.
    static func isPolicyDenied(_ error: NWError) -> Bool {
        if case .dns(let code) = error, code == -65570 { return true }  // kDNSServiceErr_PolicyDenied
        return false
    }

    /// Turns a Bonjour service into an IPv4 address and port.
    static func resolve(_ endpoint: NWEndpoint, timeout: TimeInterval = 5) async throws -> URL {
        let params = NWParameters.tcp
        if let ip = params.defaultProtocolStack.internetProtocol as? NWProtocolIP.Options {
            ip.version = .v4
        }
        let connection = NWConnection(to: endpoint, using: params)
        let once = Once<Result<URL, Error>>()
        defer { connection.cancel() }
        return try await withCheckedThrowingContinuation { (cont: CheckedContinuation<URL, Error>) in
            once.set { cont.resume(with: $0) }
            connection.stateUpdateHandler = { state in
                switch state {
                case .ready:
                    if case let .hostPort(host, port) = connection.currentPath?.remoteEndpoint {
                        var text = "\(host)"
                        if let pct = text.firstIndex(of: "%") { text = String(text[..<pct]) }
                        if text.contains(":") { text = "[\(text)]" }
                        if let url = URL(string: "http://\(text):\(port.rawValue)") {
                            once.fire(.success(url))
                            return
                        }
                    }
                    once.fire(.failure(PCError.notFound))
                case .failed(let error):
                    once.fire(.failure(error))
                case .waiting(let error):
                    if isPolicyDenied(error) { once.fire(.failure(PCError.localNetworkDenied)) }
                default: break
                }
            }
            connection.start(queue: .main)
            DispatchQueue.main.asyncAfter(deadline: .now() + timeout) { once.fire(.failure(PCError.notFound)) }
        }
    }
}

/// Resumes a continuation exactly once, whichever callback gets there first.
final class Once<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var handler: ((T) -> Void)?
    private var pending: T?
    private var done = false

    func set(_ handler: @escaping (T) -> Void) {
        lock.lock()
        if let pending, !done {
            done = true
            lock.unlock()
            handler(pending)
            return
        }
        self.handler = handler
        lock.unlock()
    }

    func fire(_ value: T) {
        lock.lock()
        guard !done else { lock.unlock(); return }
        guard let handler else { pending = value; lock.unlock(); return }
        done = true
        self.handler = nil
        lock.unlock()
        handler(value)
    }
}

// MARK: - HTTP client

struct PlanAction: Decodable {
    let op: String
    let path: String
    let to: String?
    let size: Int64?
    let mtime: Int64?
    let label: SyncLabel
    /// for a move: the old folder is gone on the PC, so drop it here once empty
    let prune: Bool?
}

struct Plan: Decodable {
    let actions: [PlanAction]
    let skipped: [String]
}

struct PCInfo: Decodable {
    let name: String
    let version: Int
    let paired: Bool
}

/// Talks to ferry.py on the PC.
struct ChangesReply: Decodable { let version: UInt64 }

struct PCClient {
    let base: URL
    var token: String?

    static let session: URLSession = {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 30
        config.timeoutIntervalForResource = 60 * 60
        config.waitsForConnectivity = false
        return URLSession(configuration: config)
    }()

    /// Percent-encodes everything but unreserved characters, so "+" and "&" survive the PC's parser.
    private static func encode(_ s: String) -> String {
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-._~/")
        return s.addingPercentEncoding(withAllowedCharacters: allowed) ?? s
    }

    private func request(_ path: String, method: String = "GET", query: String? = nil,
                         timeout: TimeInterval = 30) -> URLRequest {
        var string = base.absoluteString + path
        if let query { string += "?path=" + Self.encode(query) }
        var req = URLRequest(url: URL(string: string)!, timeoutInterval: timeout)
        req.httpMethod = method
        if let token { req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization") }
        return req
    }

    func check(_ response: URLResponse, _ data: Data?) throws {
        guard let http = response as? HTTPURLResponse else { return }
        if http.statusCode == 401 { throw PCError.notPaired }
        guard (200..<300).contains(http.statusCode) else {
            var message = "The PC answered with error \(http.statusCode)."
            if let data, let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let text = obj["error"] as? String {
                message = text.prefix(1).uppercased() + text.dropFirst() + "."
            }
            throw PCError(kind: .server, message: message)
        }
    }

    private func json<T: Decodable>(_ path: String, body: [String: Any]?, as: T.Type,
                                    timeout: TimeInterval = 30) async throws -> T {
        var req = request(path, method: body == nil ? "GET" : "POST", timeout: timeout)
        if let body {
            req.httpBody = try JSONSerialization.data(withJSONObject: body)
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        }
        let (data, response) = try await Self.session.data(for: req)
        try check(response, data)
        return try JSONDecoder().decode(T.self, from: data)
    }

    private struct OK: Decodable {}

    func info() async throws -> PCInfo {
        try await json("/api/info", body: nil, as: PCInfo.self, timeout: 4)
    }

    func requestPairing(phoneName: String) async throws {
        _ = try await json("/api/pair/request", body: ["name": phoneName], as: OK.self)
    }

    struct Paired: Decodable { let token: String; let name: String }

    func confirmPairing(deviceID: String, phoneName: String, code: String) async throws -> Paired {
        do {
            return try await json("/api/pair/confirm",
                                  body: ["device_id": deviceID, "name": phoneName, "code": code],
                                  as: Paired.self)
        } catch let error as PCError where error.kind == .server {
            throw PCError(kind: .server, message: "That code didn't work. Check the code on the PC, or ask for a new one.")
        }
    }

    func plan(files: [String: [Int64]], folderID: String?) async throws -> Plan {
        var body: [String: Any] = ["files": files]
        // lets the PC keep one record of this folder for Wi-Fi and cable syncs
        if let folderID { body["folder_id"] = folderID }
        return try await json("/api/sync/plan", body: body, as: Plan.self, timeout: 120)
    }

    /// A request for the file from `offset` on (the rest of a paused download).
    func downloadRequest(path: String, offset: Int64) -> URLRequest {
        var req = request("/api/file", query: path, timeout: 60)
        if offset > 0 { req.setValue("bytes=\(offset)-", forHTTPHeaderField: "Range") }
        return req
    }

    private struct UploadReply: Decodable { let offset: Int64; let complete: Bool? }

    /// How much of this upload the PC already has.
    /// The PC folder's change counter: at once without `since`, otherwise once it differs from
    /// `since` or after about `wait` seconds.
    func changes(since: UInt64?, wait: Int = 25) async throws -> UInt64 {
        var req = request("/api/changes", timeout: TimeInterval(wait + 15))
        if let since { req.url = URL(string: req.url!.absoluteString + "?since=\(since)&wait=\(wait)") }
        let (data, response) = try await Self.session.data(for: req)
        try check(response, data)
        return try JSONDecoder().decode(ChangesReply.self, from: data).version
    }

    func uploadOffset(path: String, size: Int64, mtimeNs: Int64) async throws -> Int64 {
        var req = request("/api/upload", query: path, timeout: 30)
        req.url = URL(string: req.url!.absoluteString + "&size=\(size)&mtime=\(mtimeNs)")
        let (data, response) = try await Self.session.data(for: req)
        try check(response, data)
        return try JSONDecoder().decode(UploadReply.self, from: data).offset
    }

    /// Sends one chunk; returns how much of the file the PC has afterwards.
    func uploadChunk(path: String, data chunk: Data, offset: Int64, total: Int64, mtimeNs: Int64,
                     onSent: @escaping @Sendable (Int64) -> Void) async throws -> Int64 {
        var req = request("/api/file", method: "PUT", query: path, timeout: 120)
        req.setValue(String(mtimeNs), forHTTPHeaderField: "X-Mtime-Ns")
        req.setValue(String(offset), forHTTPHeaderField: "X-Offset")
        req.setValue(String(total), forHTTPHeaderField: "X-Total-Size")
        req.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
        let (data, response) = try await Self.session.upload(for: req, from: chunk, delegate: UploadProgress(onSent))
        if (response as? HTTPURLResponse)?.statusCode == 409,
           let reply = try? JSONDecoder().decode(UploadReply.self, from: data) {
            return reply.offset  // the PC had a different amount; carry on from there
        }
        try check(response, data)
        return try JSONDecoder().decode(UploadReply.self, from: data).offset
    }

    func done(received: [(String, Int64, Int64)], summary: [String: Int]) async throws {
        let rows: [[Any]] = received.map { [$0.0, $0.1, $0.2] }
        _ = try await json("/api/sync/done", body: ["received": rows, "summary": summary], as: OK.self)
    }

    func rename(from: String, to: String) async throws {
        _ = try await json("/api/rename", body: ["from": from, "to": to], as: OK.self)
    }

    func delete(path: String) async throws {
        _ = try await json("/api/delete", body: ["path": path], as: OK.self)
    }
}
