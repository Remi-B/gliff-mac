import AppKit
import GliffCore
import os

/// What the local pasteboard holds, read without asking any provider for data.
struct LocalSnapshot: Equatable {
    var changeCount: Int
    /// A selection Gliff wrote for a server: never offered back.
    var isGliff: Bool
    /// A password manager's or transient selection: never offered.
    var isSensitive: Bool
    var mimeTypes: [String]
    var filePaths: [String]
    /// False when the pasteboard changed while it was read: nothing is
    /// offered, and the next poll reads the new selection.
    var isStable = true

    var offer: LocalClipboardOffer {
        let empty = isGliff || isSensitive || !isStable
        return LocalClipboardOffer(
            generation: UInt64(max(0, changeCount)), mimeTypes: empty ? [] : mimeTypes,
            filePaths: empty ? [] : filePaths)
    }
}

/// Watches the one local pasteboard for every window and decides which
/// window's session owns it. Shared infrastructure only: offers, serials,
/// remote selections and transfers belong to each window's `SessionClipboard`.
///
/// macOS posts no pasteboard notification, so the change count is polled
/// twice a second. Each change revokes the local offer in every session; only
/// the owner, the session window most recently made key, is then offered the
/// new selection, as upstream offers only to the shown machine. A Gliff
/// selection (one carrying `ClipboardFormats.gliffMarker`) is never offered.
/// Moving ownership withdraws the offer from the previous owner and offers the
/// current selection to the new one.
@MainActor
final class ClipboardCoordinator {
    let pasteboard: any ClipboardPasteboard
    private let defaults: UserDefaults
    private var clipboards: [ObjectIdentifier: Weak] = [:]
    private(set) weak var owner: SessionClipboard?
    private var lastChangeCount: Int
    private var lastSharing: Bool
    private var poller: Task<Void, Never>?
    nonisolated(unsafe) private var defaultsObserver: (any NSObjectProtocol)?
    private let log = Logger(subsystem: "com.remi-b.gliff-mac", category: "clipboard")

    private struct Weak {
        weak var clipboard: SessionClipboard?
    }

    /// `polls` starts the twice-a-second watch; tests call `poll()` instead.
    init(pasteboard: any ClipboardPasteboard, defaults: UserDefaults = .standard, polls: Bool = true) {
        self.pasteboard = pasteboard
        self.defaults = defaults
        lastChangeCount = pasteboard.changeCount
        lastSharing = Self.sharing(in: defaults)
        defaultsObserver = NotificationCenter.default.addObserver(
            forName: UserDefaults.didChangeNotification, object: defaults, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.checkSharing() }
        }
        if polls {
            poller = Task { @MainActor [weak self] in
                while !Task.isCancelled {
                    try? await Task.sleep(for: .milliseconds(500))
                    self?.poll()
                }
            }
        }
    }

    deinit {
        poller?.cancel()
        if let defaultsObserver { NotificationCenter.default.removeObserver(defaultsObserver) }
    }

    /// The user's setting (Settings › Clipboard), on by default.
    var isSharing: Bool { Self.sharing(in: defaults) }

    private static func sharing(in defaults: UserDefaults) -> Bool {
        defaults.object(forKey: Preferences.shareClipboardKey) as? Bool ?? Preferences.shareClipboardDefault
    }

    /// The app's cache folder for pasted files.
    static var cacheDirectory: URL {
        let caches = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return caches.appending(path: Bundle.main.bundleIdentifier ?? "com.remi-b.gliff-mac")
            .appending(path: "Clipboard")
    }

    func register(_ clipboard: SessionClipboard) {
        clipboards[ObjectIdentifier(clipboard)] = Weak(clipboard: clipboard)
    }

    func unregister(_ clipboard: SessionClipboard) {
        clipboards[ObjectIdentifier(clipboard)] = nil
        if owner === clipboard { owner = nil }
    }

    /// A session window became key: its session owns the local clipboard.
    func focus(_ clipboard: SessionClipboard) {
        guard owner !== clipboard else { return }
        poll()
        let previous = owner
        owner = clipboard
        log.info("clipboard owner changed")
        previous?.ownershipChanged(isOwner: false)
        clipboard.ownershipChanged(isOwner: true)
    }

    /// Checks the pasteboard now; also called right after Gliff writes it.
    func poll() {
        checkSharing()
        let count = pasteboard.changeCount
        guard count != lastChangeCount else { return }
        lastChangeCount = count
        // Read once, and only if a session is to be offered the selection:
        // the others only need to know it changed.
        var cached: LocalSnapshot?
        let read = { [unowned self] () -> LocalSnapshot in
            if let cached { return cached }
            let snapshot = self.snapshot()
            cached = snapshot
            return snapshot
        }
        for clipboard in clipboards.values.compactMap(\.clipboard) {
            clipboard.localChanged(changeCount: count, read)
        }
    }

    /// The current selection. Types only for a Gliff or sensitive selection:
    /// reading a Gliff item's data would fetch it from its server.
    ///
    /// Types, markers and file URLs are separate reads: they describe one
    /// selection only if the change count is the same before and after.
    func snapshot() -> LocalSnapshot {
        var snapshot = read(changeCount: pasteboard.changeCount)
        for _ in 0..<3 {
            if pasteboard.changeCount == snapshot.changeCount { return snapshot }
            snapshot = read(changeCount: pasteboard.changeCount)
        }
        snapshot.isStable = pasteboard.changeCount == snapshot.changeCount
        return snapshot
    }

    private func read(changeCount: Int) -> LocalSnapshot {
        let types = pasteboard.types
        let isGliff = ClipboardFormats.isGliff(types)
        let isSensitive = ClipboardFormats.isSensitive(types)
        var snapshot = LocalSnapshot(
            changeCount: changeCount, isGliff: isGliff, isSensitive: isSensitive, mimeTypes: [],
            filePaths: [])
        guard !isGliff, !isSensitive else { return snapshot }
        snapshot.mimeTypes = ClipboardFormats.remoteMimes(for: types)
        if types.contains(.fileURL) {
            snapshot.filePaths = pasteboard.fileURLs().filter(\.isFileURL).map(\.path)
        }
        return snapshot
    }

    private func checkSharing() {
        let sharing = isSharing
        guard sharing != lastSharing else { return }
        lastSharing = sharing
        log.info("clipboard sharing \(sharing ? "on" : "off", privacy: .public)")
        for clipboard in clipboards.values.compactMap(\.clipboard) {
            clipboard.sharingChanged(sharing)
        }
    }
}
