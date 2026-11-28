import AppKit
import GliffCore
import os

/// One window's shared clipboard: its session's offers, the server's
/// selection on the local pasteboard, and its transfers. Owned by the
/// window's `SessionController`, never global; `ClipboardCoordinator` only
/// reports pasteboard changes and which window owns the pasteboard.
///
/// Mac to server: while this window owns the pasteboard and sharing is on,
/// each local selection is offered to the session (types and file paths, no
/// data). The server can then read any offered item without a local paste,
/// as upstream's trust model allows; a read is answered only while the
/// selection is still the one offered, this window still owns the
/// pasteboard, and it is neither sensitive nor Gliff's own.
///
/// Server to Mac: the owner's session puts the server's selection on the
/// pasteboard as lazy items. When an application pastes, macOS asks for the
/// data synchronously on the main thread; the fetch runs on the session's
/// clipboard thread while the main thread waits at most `pasteWait`. A
/// longer transfer continues in the background with progress and Cancel;
/// when it completes, its data replaces the lazy item, so the next paste is
/// immediate. The items of an ended, replaced or disabled selection are
/// removed and never answered.
@MainActor
final class SessionClipboard: ObservableObject {
    struct Transfer: Identifiable, Equatable {
        let id: UInt64
        var label: String
        var detail: String
        var fraction: Double?
    }

    /// Long transfers in progress (after upstream's one-second quiet period).
    @Published private(set) var transfers: [Transfer] = []
    /// A short status for the session's status bar.
    @Published private(set) var notice: String?

    /// How long a paste blocks the main thread before continuing in the
    /// background.
    var pasteWait: TimeInterval = 2
    static let noticeDuration: Duration = .seconds(8)

    private let coordinator: ClipboardCoordinator
    private let scheduler: any Scheduler
    private var endpoint: (any ClipboardEndpoint)?
    private(set) var isOwner = false
    private var remote: Remote?
    private var noticeTimer: (any ScheduledAction)?
    private let log = Logger(subsystem: "com.remi-b.gliff-mac", category: "clipboard")

    /// The server's selection on the local pasteboard.
    @MainActor
    final class Remote {
        /// Unique per selection in this process, so a provider never answers
        /// for another selection, even one with the same serial after a
        /// reconnect.
        let token: UInt64
        private static var nextToken: UInt64 = 0
        let serial: UInt32
        let formats: [ClipboardFormats.LocalFormat]
        let fileNames: [String]
        /// The pasteboard's change count once written; another change means
        /// something else was copied since.
        var changeCount = 0
        var cache: [String: Data] = [:]
        var fetching: [String: UInt64] = [:]
        var files: [URL]?
        var filesFetch: UInt64?
        /// Fetches a paste stopped waiting for: their result replaces the
        /// lazy items when it arrives.
        var background: Set<UInt64> = []
        var providers: [RemoteItemProvider] = []

        init(serial: UInt32, formats: [ClipboardFormats.LocalFormat], fileNames: [String]) {
            Self.nextToken += 1
            token = Self.nextToken
            self.serial = serial
            self.formats = formats
            self.fileNames = fileNames
        }

        var fetchIDs: [UInt64] { Array(fetching.values) + (filesFetch.map { [$0] } ?? []) }
    }

    init(coordinator: ClipboardCoordinator, scheduler: any Scheduler) {
        self.coordinator = coordinator
        self.scheduler = scheduler
        coordinator.register(self)
    }

    private var pasteboard: any ClipboardPasteboard { coordinator.pasteboard }
    private var isSharing: Bool { coordinator.isSharing }

    /// The current remote selection's provider token, for tests.
    var remoteToken: UInt64? { remote?.token }

    /// Whether the pasteboard holds this session's remote selection now.
    var holdsPasteboard: Bool { remote.map { $0.changeCount == pasteboard.changeCount } ?? false }

    // MARK: Session and window lifecycle

    /// A session started: it may offer and take the clipboard from now on
    /// (its commands queue until the handshake is done).
    func sessionStarted(_ endpoint: (any ClipboardEndpoint)?) {
        self.endpoint = endpoint
        guard let endpoint else { return }
        endpoint.setSharing(isSharing)
        if isOwner, isSharing { offerLocal(coordinator.snapshot()) }
    }

    /// The session ended or was replaced: its selection leaves the
    /// pasteboard and its transfers end with it.
    func sessionEnded() {
        dropRemote(clearPasteboard: true)
        endpoint = nil
        transfers = []
    }

    /// The window closed.
    func close() {
        sessionEnded()
        coordinator.unregister(self)
    }

    /// This window was made key: it owns the local clipboard.
    func windowBecameKey() {
        coordinator.focus(self)
    }

    func ownershipChanged(isOwner: Bool) {
        self.isOwner = isOwner
        guard let endpoint else { return }
        if isOwner {
            if isSharing { offerLocal(coordinator.snapshot()) }
        } else {
            endpoint.withdraw()
        }
    }

    func sharingChanged(_ sharing: Bool) {
        endpoint?.setSharing(sharing)
        if sharing {
            if isOwner { offerLocal(coordinator.snapshot()) }
        } else {
            dropRemote(clearPasteboard: true)
            transfers = []
        }
    }

    // MARK: Mac to server

    /// The pasteboard changed to `changeCount`; `read` describes it.
    func localChanged(changeCount: Int, _ read: () -> LocalSnapshot) {
        if let remote, remote.changeCount != changeCount {
            // Something else was copied: our items are gone from the pasteboard.
            self.remote = nil
            cancelFetches(of: remote)
        }
        guard let endpoint else { return }
        // Every change revokes first, as upstream; only the owner is offered.
        guard isOwner, isSharing else {
            endpoint.revoke()
            return
        }
        offerLocal(read())
    }

    private func offerLocal(_ snapshot: LocalSnapshot) {
        guard let endpoint, isSharing else { return }
        if snapshot.isGliff {
            endpoint.revoke()
            return
        }
        let offer = snapshot.offer
        log.info("offer local: \(offer.mimeTypes.count) types, \(offer.filePaths.count) files, sensitive \(snapshot.isSensitive)")
        endpoint.offer(offer)
    }

    /// Whether the server may read the local offer of `generation` now: the
    /// live pasteboard must still hold that very selection.
    private func mayServe(_ generation: UInt64) -> LocalSnapshot? {
        guard isSharing, isOwner else { return nil }
        let snapshot = coordinator.snapshot()
        guard snapshot.isStable, UInt64(max(0, snapshot.changeCount)) == generation, !snapshot.isGliff,
            !snapshot.isSensitive
        else { return nil }
        return snapshot
    }

    private func serveLocal(_ read: LocalClipboardRead) {
        guard let endpoint else { return }
        let refuse = { [log] in
            log.info("local read refused")
            endpoint.refuse(readID: read.readId)
        }
        guard let snapshot = mayServe(read.generation) else { return refuse() }
        if read.fileIndex != nil {
            // The index is into the offer's whole file list (nested entries
            // too); Rust opens that file and checks it is the one listed.
            guard !snapshot.filePaths.isEmpty else { return refuse() }
            endpoint.allowFile(readID: read.readId)
            return
        }
        guard snapshot.mimeTypes.contains(read.mimeType),
            let item = ClipboardFormats.localItem(read.mimeType, from: pasteboard),
            // The data read must belong to the same selection as its types.
            pasteboard.changeCount == snapshot.changeCount
        else { return refuse() }
        guard item.convertTIFF else {
            provide(item.data, to: read.readId, endpoint)
            return
        }
        let tiff = item.data
        let readID = read.readId
        let generation = read.generation
        Task.detached(priority: .userInitiated) { [weak self] in
            let png = ClipboardFormats.png(fromTIFF: tiff)
            await MainActor.run {
                // The selection may have changed while converting.
                guard let self, let png, self.mayServe(generation) != nil else {
                    endpoint.refuse(readID: readID)
                    return
                }
                self.provide(png, to: readID, endpoint)
            }
        }
    }

    private func provide(_ data: Data, to readID: UInt64, _ endpoint: any ClipboardEndpoint) {
        if data.count > ClipboardFormats.maxItemBytes {
            endpoint.refuse(readID: readID)
            show("The copied item is larger than 32 MiB and was not sent.")
        } else {
            endpoint.provide(readID: readID, data: data)
        }
    }

    // MARK: Server to Mac

    func handle(_ event: ClipboardEvent) {
        switch event {
        case .remoteOffer(let offer): takeRemote(offer)
        case .localRead(let read): serveLocal(read)
        case .localOffered(let offered):
            if let reason = offered.filesRefused {
                // The reason can name a local path: kept out of the log.
                log.info("local files not offered")
                show("The copied files were not shared: \(reason).")
            }
        case .fetchFinished(let id, _): fetchFinished(id)
        case .transfer(let transfer): update(transfer)
        }
    }

    private func takeRemote(_ offer: RemoteClipboardOffer) {
        guard endpoint != nil, isSharing else { return }
        let wasOnPasteboard = holdsPasteboard
        dropRemote(clearPasteboard: false)
        if let reason = offer.filesRefused {
            show("The remote files cannot be pasted on this Mac: \(reason).")
        }
        let formats = ClipboardFormats.localFormats(forRemote: offer.mimeTypes)
        let fileNames = offer.files?.topLevel ?? []
        // Only the owner's session may take over the local clipboard.
        guard isOwner, !formats.isEmpty || !fileNames.isEmpty else {
            if wasOnPasteboard { _ = pasteboard.clear() }
            coordinator.poll()
            return
        }
        let remote = Remote(serial: offer.serial, formats: formats, fileNames: fileNames)
        self.remote = remote
        write(remote)
        log.info("remote selection: \(formats.count) types, \(fileNames.count) files")
    }

    /// Puts `remote` on the pasteboard: data already fetched as is, the rest
    /// lazily.
    private func write(_ remote: Remote) {
        let itemCount = max(1, remote.fileNames.count)
        remote.providers = []
        var items: [NSPasteboardItem] = []
        for index in 0..<itemCount {
            let item = NSPasteboardItem()
            item.setData(Data(), forType: ClipboardFormats.gliffMarker)
            var lazy: [NSPasteboard.PasteboardType] = []
            if index == 0 {
                for format in remote.formats {
                    // An image conversion stays lazy: it can be costly, and
                    // only an application that asks for it pays for it.
                    if format.conversion != .tiff,
                        let data = remote.cache[format.mime].flatMap({ ClipboardFormats.convert($0, format.conversion) })
                    {
                        item.setData(data, forType: format.type)
                    } else {
                        lazy.append(format.type)
                    }
                }
            }
            if !remote.fileNames.isEmpty {
                if let url = remote.files?[safe: index] {
                    item.setData(url.dataRepresentation, forType: .fileURL)
                } else {
                    lazy.append(.fileURL)
                }
            }
            if !lazy.isEmpty {
                let provider = RemoteItemProvider(clipboard: self, token: remote.token, index: index)
                remote.providers.append(provider)
                item.setDataProvider(provider, forTypes: lazy)
            }
            items.append(item)
        }
        remote.changeCount = pasteboard.write(items)
        // Revokes the local offers at once rather than at the next poll.
        coordinator.poll()
    }

    /// Answers a paste of `type` from item `index`; nil gives the pasting
    /// application nothing.
    func provide(_ type: NSPasteboard.PasteboardType, index: Int, token: UInt64) -> Data? {
        guard let remote, remote.token == token, let endpoint, isSharing else { return nil }
        let serial = remote.serial
        if type == .fileURL {
            if let url = remote.files?[safe: index] { return url.dataRepresentation }
            let id = remote.filesFetch ?? endpoint.fetchFiles(serial: serial)
            guard let id else { return nil }
            remote.filesFetch = id
            switch endpoint.fetches.wait(id, timeout: pasteWait) {
            case .files(let paths)?:
                remote.filesFetch = nil
                remote.background.remove(id)
                remote.files = paths.map { URL(filePath: $0) }
                return remote.files?[safe: index]?.dataRepresentation
            case let result?:
                remote.filesFetch = nil
                report(result)
                return nil
            case nil:
                continueInBackground(id, remote)
                return nil
            }
        }
        guard let format = remote.formats.first(where: { $0.type == type }) else { return nil }
        if let data = remote.cache[format.mime] { return ClipboardFormats.convert(data, format.conversion) }
        let id = remote.fetching[format.mime] ?? endpoint.fetch(serial: serial, mimeType: format.mime)
        guard let id else { return nil }
        remote.fetching[format.mime] = id
        switch endpoint.fetches.wait(id, timeout: pasteWait) {
        case .data(let data)?:
            remote.fetching[format.mime] = nil
            remote.background.remove(id)
            remote.cache[format.mime] = data
            return ClipboardFormats.convert(data, format.conversion)
        case let result?:
            remote.fetching[format.mime] = nil
            report(result)
            return nil
        case nil:
            continueInBackground(id, remote)
            return nil
        }
    }

    private func continueInBackground(_ id: UInt64, _ remote: Remote) {
        remote.background.insert(id)
        show("Still copying from the remote clipboard. Paste again when it is done.")
    }

    /// A fetch's result, on the main actor. Taken here only if no paste
    /// took it while waiting.
    private func fetchFinished(_ id: UInt64) {
        transfers.removeAll { $0.id == id }
        guard let endpoint, let result = endpoint.fetches.take(id) else { return }
        guard let remote, remote.fetchIDs.contains(id) || remote.background.contains(id) else { return }
        let background = remote.background.remove(id) != nil
        switch result {
        case .data(let data):
            if let mime = remote.fetching.first(where: { $0.value == id })?.key {
                remote.fetching[mime] = nil
                remote.cache[mime] = data
            }
        case .files(let paths):
            remote.filesFetch = nil
            remote.files = paths.map { URL(filePath: $0) }
        case .failed, .cancelled:
            remote.fetching = remote.fetching.filter { $0.value != id }
            if remote.filesFetch == id { remote.filesFetch = nil }
            report(result)
            return
        }
        // Replace the lazy items only if nothing else was copied meanwhile.
        if background, holdsPasteboard {
            write(remote)
            show("The remote clipboard is ready: paste again.")
        }
    }

    private func report(_ result: ClipboardFetchResult) {
        switch result {
        case .failed(let error):
            if case .replaced = error { return }
            show("Paste from the remote clipboard failed: \(clipboardFetchErrorMessage(error: error)).")
        case .cancelled, .data, .files: break
        }
    }

    private func update(_ transfer: ClipboardTransfer) {
        switch transfer.state {
        case .running:
            let row = Transfer(
                id: transfer.fetchId, label: transfer.label, detail: transfer.detail,
                fraction: transfer.percent.map { Double($0) / 100 })
            if let index = transfers.firstIndex(where: { $0.id == row.id }) {
                transfers[index] = row
            } else {
                transfers.append(row)
            }
        case .done, .cancelled, .failed:
            transfers.removeAll { $0.id == transfer.fetchId }
        }
    }

    /// The user cancelled a transfer.
    func cancel(_ id: UInt64) {
        endpoint?.cancelFetch(id)
        transfers.removeAll { $0.id == id }
    }

    private func dropRemote(clearPasteboard: Bool) {
        guard let remote else { return }
        if clearPasteboard, holdsPasteboard {
            _ = pasteboard.clear()
            coordinator.poll()
        }
        self.remote = nil
        cancelFetches(of: remote)
    }

    private func cancelFetches(of remote: Remote) {
        for id in remote.fetchIDs { endpoint?.cancelFetch(id) }
        transfers.removeAll { remote.fetchIDs.contains($0.id) }
        remote.providers = []
    }

    private func show(_ text: String) {
        notice = text
        noticeTimer?.cancel()
        noticeTimer = scheduler.after(Self.noticeDuration) { [weak self] in
            self?.notice = nil
            self?.noticeTimer = nil
        }
    }
}

/// The lazy data of one pasteboard item of a remote selection. AppKit calls
/// it when an application pastes; it answers only for the selection it was
/// made for, through its window's `SessionClipboard`.
final class RemoteItemProvider: NSObject, NSPasteboardItemDataProvider, @unchecked Sendable {
    // Set once at creation; read on the main thread.
    private weak var clipboard: SessionClipboard?
    private let token: UInt64
    private let index: Int

    @MainActor
    init(clipboard: SessionClipboard, token: UInt64, index: Int) {
        self.clipboard = clipboard
        self.token = token
        self.index = index
    }

    func pasteboard(
        _ pasteboard: NSPasteboard?, item: NSPasteboardItem, provideDataForType type: NSPasteboard.PasteboardType
    ) {
        let answer: @MainActor () -> Data? = { [weak self] in
            guard let self else { return nil }
            return self.clipboard?.provide(type, index: self.index, token: self.token)
        }
        let data = Thread.isMainThread
            ? MainActor.assumeIsolated { answer() }
            : DispatchQueue.main.sync { MainActor.assumeIsolated { answer() } }
        if let data { item.setData(data, forType: type) }
    }

    func pasteboardFinishedWithDataProvider(_ pasteboard: NSPasteboard) {}
}

extension Array {
    fileprivate subscript(safe index: Int) -> Element? {
        indices.contains(index) ? self[index] : nil
    }
}
