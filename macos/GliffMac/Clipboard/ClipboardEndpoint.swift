import Foundation
import GliffCore

/// One session's clipboard commands. Thread-safe and non-blocking: results
/// come back as `ClipboardEvent`s, and fetch results also on `fetches`.
protocol ClipboardEndpoint: AnyObject, Sendable {
    var fetches: FetchBoard { get }
    func setSharing(_ enabled: Bool)
    /// Revokes the current offer, then offers this one; empty lists withdraw.
    func offer(_ offer: LocalClipboardOffer)
    /// The pasteboard holds something not to offer (a Gliff selection).
    func revoke()
    /// This session no longer owns the local clipboard.
    func withdraw()
    func provide(readID: UInt64, data: Data)
    /// Lets the session serve the file a read asked for.
    func allowFile(readID: UInt64)
    func refuse(readID: UInt64)
    /// A fetch id, or nil when the session no longer runs.
    func fetch(serial: UInt32, mimeType: String) -> UInt64?
    func fetchFiles(serial: UInt32) -> UInt64?
    func cancelFetch(_ id: UInt64)
}

/// Fetch results as they arrive on the clipboard thread, so a paste the
/// main thread waits for can complete without the main thread.
///
/// A result is taken once: by the waiter (`wait`) or, when nobody waited or
/// the wait gave up, by the main actor's event (`take`).
final class FetchBoard: @unchecked Sendable {
    private let lock = NSLock()
    private var results: [UInt64: ClipboardFetchResult] = [:]
    private var waiters: [UInt64: DispatchSemaphore] = [:]

    func complete(_ id: UInt64, _ result: ClipboardFetchResult) {
        lock.withLock {
            results[id] = result
            waiters[id]?.signal()
        }
    }

    /// Blocks for at most `timeout`; nil if the result has not arrived.
    func wait(_ id: UInt64, timeout: TimeInterval) -> ClipboardFetchResult? {
        let semaphore: DispatchSemaphore? = lock.withLock {
            if results[id] != nil { return nil }
            let semaphore = DispatchSemaphore(value: 0)
            waiters[id] = semaphore
            return semaphore
        }
        if let semaphore { _ = semaphore.wait(timeout: .now() + timeout) }
        return lock.withLock {
            waiters[id] = nil
            return results.removeValue(forKey: id)
        }
    }

    func take(_ id: UInt64) -> ClipboardFetchResult? {
        lock.withLock { results.removeValue(forKey: id) }
    }

    /// Results nobody took, for tests.
    var pending: Int { lock.withLock { results.count + waiters.count } }
}

/// The bridge's clipboard commands on a `GliffSession`. Errors mean the
/// session ended (`NotRunning`) or its command queue is full (`Busy`): the
/// clipboard then simply does not change.
final class LiveClipboard: ClipboardEndpoint, @unchecked Sendable {
    let fetches = FetchBoard()
    // Set once in init; `GliffSession` itself is thread-safe.
    private weak var session: GliffSession?

    init(session: GliffSession) {
        self.session = session
    }

    func setSharing(_ enabled: Bool) { try? session?.setClipboardSharing(enabled: enabled) }
    func offer(_ offer: LocalClipboardOffer) { try? session?.offerLocalClipboard(offer: offer) }
    func revoke() { try? session?.revokeLocalClipboard() }
    func withdraw() { try? session?.withdrawLocalClipboard() }
    func provide(readID: UInt64, data: Data) { try? session?.provideLocalClipboard(readId: readID, data: data) }
    func allowFile(readID: UInt64) { try? session?.allowLocalClipboardFile(readId: readID) }
    func refuse(readID: UInt64) { try? session?.refuseLocalClipboard(readId: readID) }

    func fetch(serial: UInt32, mimeType: String) -> UInt64? {
        try? session?.fetchRemoteClipboard(serial: serial, mimeType: mimeType)
    }

    func fetchFiles(serial: UInt32) -> UInt64? {
        try? session?.fetchRemoteFiles(serial: serial)
    }

    func cancelFetch(_ id: UInt64) { try? session?.cancelClipboardFetch(fetchId: id) }
}
