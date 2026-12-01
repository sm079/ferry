import Foundation

/// Reports progress at most every `interval`, plus the final value.
final class Throttle: @unchecked Sendable {
    private let lock = NSLock()
    private var last = Date.distantPast
    private let interval: TimeInterval

    init(_ interval: TimeInterval = 0.15) { self.interval = interval }

    func ready() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        let now = Date()
        guard now.timeIntervalSince(last) >= interval else { return false }
        last = now
        return true
    }
}

/// Upload progress for one chunk.
final class UploadProgress: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    private let onSent: @Sendable (Int64) -> Void
    private let throttle = Throttle()

    init(_ onSent: @escaping @Sendable (Int64) -> Void) { self.onSent = onSent }

    func urlSession(_ session: URLSession, task: URLSessionTask, didSendBodyData bytesSent: Int64,
                    totalBytesSent: Int64, totalBytesExpectedToSend: Int64) {
        if throttle.ready() || totalBytesSent == totalBytesExpectedToSend { onSent(totalBytesSent) }
    }
}

/// Downloads into a partial file, appending to what's already there, so a paused download carries on.
final class FileDownloader: NSObject, URLSessionDataDelegate, @unchecked Sendable {
    private let request: URLRequest
    private let partial: URL
    private let progress: @Sendable (Int64) -> Void
    private let throttle = Throttle()
    private let lock = NSLock()

    private var written: Int64
    private var handle: FileHandle?
    private var task: URLSessionDataTask?
    private var cancelled = false
    private var continuation: CheckedContinuation<Int64?, Error>?
    private var mtime: Int64?
    private var failure: Error?
    private var alreadyComplete = false

    /// `request` must already ask for the bytes from `offset` on (PCClient.downloadRequest).
    init(request: URLRequest, partial: URL, offset: Int64, progress: @escaping @Sendable (Int64) -> Void) {
        self.request = request
        self.partial = partial
        self.written = offset
        self.progress = progress
    }

    /// Runs the download; returns the PC's modification time if it sent one.
    func run() async throws -> Int64? {
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Int64?, Error>) in
                lock.lock()
                if cancelled {
                    lock.unlock()
                    cont.resume(throwing: CancellationError())
                    return
                }
                continuation = cont
                let queue = OperationQueue()
                queue.maxConcurrentOperationCount = 1
                let session = URLSession(configuration: PCClient.session.configuration, delegate: self, delegateQueue: queue)
                let task = session.dataTask(with: request)
                self.task = task
                lock.unlock()
                task.resume()
                session.finishTasksAndInvalidate()
            }
        } onCancel: {
            lock.lock()
            cancelled = true
            let task = self.task
            lock.unlock()
            task?.cancel()
        }
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive response: URLResponse,
                    completionHandler: @escaping (URLSession.ResponseDisposition) -> Void) {
        guard let http = response as? HTTPURLResponse else {
            failure = PCError(kind: .server, message: "The PC sent an unexpected reply.")
            return completionHandler(.cancel)
        }
        mtime = http.value(forHTTPHeaderField: "X-Mtime-Ns").flatMap { Int64($0) }
        do {
            switch http.statusCode {
            case 206:
                if !FileManager.default.fileExists(atPath: partial.path) {
                    FileManager.default.createFile(atPath: partial.path, contents: nil)
                }
                let h = try FileHandle(forWritingTo: partial)
                try h.truncate(atOffset: UInt64(written))
                try h.seekToEnd()
                handle = h
            case 200:
                written = 0
                FileManager.default.createFile(atPath: partial.path, contents: nil)
                handle = try FileHandle(forWritingTo: partial)
            case 416:
                alreadyComplete = true
                return completionHandler(.cancel)
            case 401:
                failure = PCError.notPaired
                return completionHandler(.cancel)
            default:
                failure = PCError(kind: .server, message: "The PC answered with error \(http.statusCode).")
                return completionHandler(.cancel)
            }
        } catch {
            failure = error
            return completionHandler(.cancel)
        }
        completionHandler(.allow)
    }

    func urlSession(_ session: URLSession, dataTask: URLSessionDataTask, didReceive data: Data) {
        do {
            try handle?.write(contentsOf: data)
            written += Int64(data.count)
            if throttle.ready() { progress(written) }
        } catch {
            failure = error
            dataTask.cancel()
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        try? handle?.close()
        handle = nil
        progress(written)
        lock.lock()
        let cont = continuation
        continuation = nil
        let wasCancelled = cancelled
        lock.unlock()
        if alreadyComplete {
            cont?.resume(returning: mtime)
        } else if let failure {
            cont?.resume(throwing: failure)
        } else if wasCancelled {
            cont?.resume(throwing: CancellationError())
        } else if let error {
            cont?.resume(throwing: error)
        } else {
            cont?.resume(returning: mtime)
        }
    }
}

func isCancellation(_ error: Error) -> Bool {
    error is CancellationError || (error as? URLError)?.code == .cancelled
}

/// Errors that mean the PC can't be reached any more, so the rest of the sync should stop.
func isConnectionLoss(_ error: Error) -> Bool {
    guard let code = (error as? URLError)?.code else { return false }
    return [.timedOut, .cannotConnectToHost, .cannotFindHost, .networkConnectionLost,
            .notConnectedToInternet, .dnsLookupFailed].contains(code)
}
