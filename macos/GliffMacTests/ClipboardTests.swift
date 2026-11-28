import AppKit
import Foundation
import GliffCore
import Testing
@testable import GliffMac

/// A session clipboard that records its commands. Fetches are answered by
/// `answer`, from another thread after a delay, as the clipboard thread would.
final class FakeClipboard: ClipboardEndpoint, @unchecked Sendable {
    enum Call: Equatable {
        case sharing(Bool)
        case offer(LocalClipboardOffer)
        case revoke
        case withdraw
        case provide(UInt64, Data)
        case allowFile(UInt64)
        case refuse(UInt64)
        case fetch(UInt32, String)
        case fetchFiles(UInt32)
        case cancel(UInt64)
    }

    let fetches = FetchBoard()
    private let lock = NSLock()
    private var log: [Call] = []
    private var nextID: UInt64 = 0
    /// The result and delay for a fetch; nil leaves it pending.
    var answer: @Sendable (Call) -> (ClipboardFetchResult, TimeInterval)? = { _ in nil }

    var calls: [Call] { lock.withLock { log } }
    func clear() { lock.withLock { log = [] } }

    private func record(_ call: Call) { lock.withLock { log.append(call) } }

    func setSharing(_ enabled: Bool) { record(.sharing(enabled)) }
    func offer(_ offer: LocalClipboardOffer) { record(.offer(offer)) }
    func revoke() { record(.revoke) }
    func withdraw() { record(.withdraw) }
    func provide(readID: UInt64, data: Data) { record(.provide(readID, data)) }
    func allowFile(readID: UInt64) { record(.allowFile(readID)) }
    func refuse(readID: UInt64) { record(.refuse(readID)) }
    func cancelFetch(_ id: UInt64) { record(.cancel(id)) }

    func fetch(serial: UInt32, mimeType: String) -> UInt64? { start(.fetch(serial, mimeType)) }
    func fetchFiles(serial: UInt32) -> UInt64? { start(.fetchFiles(serial)) }

    private func start(_ call: Call) -> UInt64 {
        let id = lock.withLock {
            nextID += 1
            log.append(call)
            return nextID
        }
        if let (result, delay) = answer(call) {
            let board = fetches
            DispatchQueue.global().asyncAfter(deadline: .now() + delay) { board.complete(id, result) }
        }
        return id
    }

    var offers: [LocalClipboardOffer] {
        calls.compactMap { if case .offer(let o) = $0 { o } else { nil } }
    }
}

/// Two windows over one privately named pasteboard (never the user's).
@MainActor
@Suite(.serialized) struct SessionClipboardTests {
    let factory = FakeSessionFactory()
    let registry = SessionRegistry()
    let defaults = TestDefaults()
    let store: UserDefaults
    let scheduler = ManualScheduler()
    let board: NSPasteboard
    let coordinator: ClipboardCoordinator
    let a: SessionController
    let b: SessionController

    init() {
        store = defaults.store
        board = NSPasteboard(name: .init("com.remi-b.gliff-mac.tests.\(UUID().uuidString)"))
        coordinator = ClipboardCoordinator(pasteboard: SystemPasteboard(board), defaults: store, polls: false)
        factory.configure = { $0.clipboardEndpoint = FakeClipboard() }
        let make = { [factory, registry, store, scheduler, coordinator] in
            SessionController(
                factory: factory, registry: registry, recents: RecentConnections(defaults: store),
                request: ConnectionRequest(host: "desk"), scheduler: scheduler, clipboard: coordinator)
        }
        a = make()
        b = make()
    }

    /// Connects both windows; A owns the pasteboard.
    func connectBoth() -> (FakeClipboard, FakeClipboard) {
        a.connect()
        factory.last.becomeStreaming()
        let ca = factory.last.clipboardEndpoint!
        b.connect()
        factory.last.becomeStreaming()
        let cb = factory.last.clipboardEndpoint!
        a.windowBecameKey()
        ca.clear()
        cb.clear()
        return (ca, cb)
    }

    func copy(_ text: String, extra: [NSPasteboard.PasteboardType] = []) {
        board.clearContents()
        let item = NSPasteboardItem()
        item.setString(text, forType: .string)
        for type in extra { item.setData(Data(), forType: type) }
        board.writeObjects([item])
        coordinator.poll()
    }

    func emit(_ event: ClipboardEvent, to index: Int) {
        factory.sessions[index].emit(.clipboard(event))
    }

    func remoteOffer(serial: UInt32, mimes: [String], files: [String] = []) -> RemoteClipboardOffer {
        RemoteClipboardOffer(
            serial: serial, mimeTypes: mimes,
            files: files.isEmpty ? nil : RemoteClipboardFiles(topLevel: files, entries: UInt32(files.count), totalBytes: 10),
            filesRefused: nil)
    }

    // MARK: Ownership and offers

    @Test func onlyTheOwnersSessionIsOfferedACopyAndOthersAreRevoked() {
        let (ca, cb) = connectBoth()
        copy("héllo ✓")
        #expect(ca.offers.map(\.mimeTypes) == [[ClipboardFormats.textMime]])
        #expect(ca.offers.first?.generation == UInt64(board.changeCount))
        #expect(cb.calls == [.revoke])

        // Switching windows withdraws from A and offers the selection to B.
        ca.clear()
        cb.clear()
        b.windowBecameKey()
        #expect(ca.calls == [.withdraw])
        #expect(cb.offers.count == 1)
        a.close()
        b.close()
    }

    @Test func aConnectedSessionGetsTheCurrentSelectionAndItsSetting() {
        copy("before connecting")
        a.windowBecameKey()
        a.connect()
        factory.last.becomeStreaming()
        let ca = factory.last.clipboardEndpoint!
        #expect(ca.calls.first == .sharing(true))
        #expect(ca.offers.count == 1)
        // A reconnected session starts fresh: a new endpoint, a new offer.
        a.reconnect()
        factory.last.becomeStreaming()
        let fresh = factory.last.clipboardEndpoint!
        #expect(fresh !== ca)
        #expect(fresh.calls.first == .sharing(true) && fresh.offers.count == 1)
        a.close()
        b.close()
    }

    @Test func sensitiveSelectionsAreOfferedAsNothing() {
        let (ca, _) = connectBoth()
        for marker in ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType", "com.agilebits.onepassword"] {
            ca.clear()
            copy("hunter2", extra: [.init(marker)])
            #expect(ca.offers.map(\.mimeTypes) == [[]], "\(marker)")
            #expect(ca.offers.map(\.filePaths) == [[]])
        }
        a.close()
        b.close()
    }

    @Test func copiedFilesAreOfferedByPath() throws {
        let (ca, _) = connectBoth()
        let dir = FileManager.default.temporaryDirectory.appending(path: "gliff-clip-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appending(path: "naïve ✓.txt")
        try Data("x".utf8).write(to: file)
        board.clearContents()
        board.writeObjects([file as NSURL, dir as NSURL])
        coordinator.poll()
        #expect(ca.offers.last?.filePaths == [file.path, dir.path])
        a.close()
        b.close()
    }

    @Test func optOutOffersNothingAndIgnoresTheServer() {
        store.set(false, forKey: Preferences.shareClipboardKey)
        a.connect()
        factory.last.becomeStreaming()
        let ca = factory.last.clipboardEndpoint!
        a.windowBecameKey()
        #expect(ca.calls == [.sharing(false)])
        copy("not shared")
        #expect(ca.offers.isEmpty)
        let count = board.changeCount
        emit(.remoteOffer(remoteOffer(serial: 1, mimes: ["text/plain"])), to: 0)
        #expect(board.changeCount == count, "a disabled session took the pasteboard")
        emit(.localRead(LocalClipboardRead(readId: 3, mimeType: ClipboardFormats.textMime, generation: UInt64(count))), to: 0)
        #expect(ca.calls.last == .refuse(3))

        // Switched on: the current selection is offered at once.
        ca.clear()
        store.set(true, forKey: Preferences.shareClipboardKey)
        coordinator.poll()
        #expect(ca.calls.first == .sharing(true))
        #expect(ca.offers.count == 1)
        // Switched off: the server's selection leaves the pasteboard.
        emit(.remoteOffer(remoteOffer(serial: 2, mimes: ["text/plain"])), to: 0)
        #expect(ClipboardFormats.isGliff(board.types ?? []))
        store.set(false, forKey: Preferences.shareClipboardKey)
        coordinator.poll()
        #expect(ca.calls.contains(.sharing(false)))
        #expect(!ClipboardFormats.isGliff(board.types ?? []))
        a.close()
        b.close()
    }

    // MARK: Server reads

    @Test func readsAreServedOnlyForTheCurrentOwnedSelection() {
        let (ca, _) = connectBoth()
        copy("héllo ✓ 日本")
        let generation = UInt64(board.changeCount)
        emit(.localRead(LocalClipboardRead(readId: 1, mimeType: ClipboardFormats.textMime, generation: generation)), to: 0)
        #expect(ca.calls.last == .provide(1, Data("héllo ✓ 日本".utf8)))
        // A type that was not offered, an older selection, and a window that
        // no longer owns the pasteboard are all refused.
        emit(.localRead(LocalClipboardRead(readId: 2, mimeType: "image/png", generation: generation)), to: 0)
        #expect(ca.calls.last == .refuse(2))
        copy("newer")
        emit(.localRead(LocalClipboardRead(readId: 3, mimeType: ClipboardFormats.textMime, generation: generation)), to: 0)
        #expect(ca.calls.last == .refuse(3))
        b.windowBecameKey()
        emit(.localRead(LocalClipboardRead(readId: 4, mimeType: ClipboardFormats.textMime, generation: UInt64(board.changeCount))), to: 0)
        #expect(ca.calls.last == .refuse(4))
        a.close()
        b.close()
    }

    @Test func aTIFFIsServedAsPNG() async throws {
        let (ca, _) = connectBoth()
        let rep = try #require(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: 4, pixelsHigh: 3, bitsPerSample: 8, samplesPerPixel: 4,
            hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0))
        let tiff = try #require(rep.tiffRepresentation)
        board.clearContents()
        board.setData(tiff, forType: .tiff)
        coordinator.poll()
        #expect(ca.offers.last?.mimeTypes == ["image/png"])
        emit(.localRead(LocalClipboardRead(readId: 9, mimeType: "image/png", generation: UInt64(board.changeCount))), to: 0)
        for _ in 0..<200 where !ca.calls.contains(where: { if case .provide = $0 { true } else { false } }) {
            try await Task.sleep(for: .milliseconds(5))
        }
        guard case .provide(9, let png)? = ca.calls.last else {
            Issue.record("not served: \(ca.calls)")
            return
        }
        #expect(png.starts(with: [0x89, 0x50, 0x4E, 0x47]))
        #expect(NSBitmapImageRep(data: png)?.pixelsWide == 4)
        a.close()
        b.close()
    }

    // MARK: Server selections on the pasteboard

    @Test func aRemoteSelectionIsLazyAndNeverEchoed() {
        let (ca, cb) = connectBoth()
        ca.answer = { call in
            call == .fetch(7, "text/plain") ? (.data(data: Data("από τον server ✓".utf8)), 0.05) : nil
        }
        emit(.remoteOffer(remoteOffer(serial: 7, mimes: ["text/plain", "image/x-unknown-thing"])), to: 0)
        let types = board.types ?? []
        #expect(types.contains(.string) && types.contains(ClipboardFormats.gliffMarker))
        // Writing it revoked every local offer and offered nothing back.
        #expect(ca.calls == [.revoke] && cb.calls == [.revoke])
        #expect(board.string(forType: .string) == "από τον server ✓")
        #expect(board.string(forType: .string) == "από τον server ✓")
        #expect(ca.calls.filter { if case .fetch = $0 { true } else { false } }.count == 1, "fetched twice")
        // Focusing B offers nothing either: the pasteboard holds A's selection.
        b.windowBecameKey()
        #expect(!cb.calls.contains { if case .offer = $0 { true } else { false } })
        a.close()
        b.close()
    }

    /// Clipboard events come from another thread than `.connected` and may
    /// reach the main actor first: they still belong to the session.
    @Test func aRemoteOfferBeforeConnectedIsKept() {
        a.windowBecameKey()
        a.connect()
        emit(.remoteOffer(remoteOffer(serial: 1, mimes: ["text/plain"])), to: 0)
        #expect(ClipboardFormats.isGliff(board.types ?? []))
        factory.last.becomeStreaming()
        #expect(a.clipboard!.holdsPasteboard)
        a.close()
        b.close()
    }

    @Test func aBackgroundWindowCannotTakeThePasteboard() {
        let (_, _) = connectBoth()
        copy("mine")
        let count = board.changeCount
        emit(.remoteOffer(remoteOffer(serial: 1, mimes: ["text/plain"])), to: 1)
        #expect(board.changeCount == count)
        #expect(board.string(forType: .string) == "mine")
        a.close()
        b.close()
    }

    @Test func aSlowPasteContinuesInTheBackgroundThenBecomesConcrete() {
        let (ca, _) = connectBoth()
        a.clipboard!.pasteWait = 0.05
        let png = Data([0x89, 0x50, 0x4E, 0x47, 1, 2, 3])
        emit(.remoteOffer(remoteOffer(serial: 3, mimes: ["image/png"])), to: 0)
        #expect(board.data(forType: .png) == nil)
        #expect(a.clipboard!.notice?.contains("Paste again") == true)
        guard case .fetch(3, "image/png")? = ca.calls.last else {
            Issue.record("no fetch: \(ca.calls)")
            return
        }
        // The result arrives later, on the clipboard thread then the main actor.
        ca.fetches.complete(1, .data(data: png))
        emit(.fetchFinished(fetchID: 1, result: .data(data: png)), to: 0)
        #expect(a.clipboard!.notice == "The remote clipboard is ready: paste again.")
        let fetchCount = ca.calls.count
        #expect(board.data(forType: .png) == png)
        #expect(ca.calls.count == fetchCount, "concrete data fetched again")
        #expect(ClipboardFormats.isGliff(board.types ?? []))
        #expect(ca.fetches.pending == 0)
        a.close()
        b.close()
    }

    @Test func remoteFilesArePastedAsOneURLPerTopLevelItem() {
        let (ca, _) = connectBoth()
        let paths = ["/tmp/gliff-spool/1-0/Photos été", "/tmp/gliff-spool/1-0/日本.md"]
        ca.answer = { call in call == .fetchFiles(4) ? (.files(paths: paths), 0.02) : nil }
        emit(.remoteOffer(remoteOffer(serial: 4, mimes: ["text/plain"], files: ["Photos été", "日本.md"])), to: 0)
        #expect(board.pasteboardItems?.count == 2)
        let urls = board.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]
        #expect(urls?.map(\.path) == paths)
        #expect(ca.calls.filter { $0 == .fetchFiles(4) }.count == 1)
        a.close()
        b.close()
    }

    @Test func aFailedPasteSaysWhy() {
        let (ca, _) = connectBoth()
        ca.answer = { _ in (.failed(error: .noSpace(needed: 3 << 30, available: 1 << 20)), 0) }
        emit(.remoteOffer(remoteOffer(serial: 5, mimes: [], files: ["big.iso"])), to: 0)
        let urls = board.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]
        #expect(urls?.isEmpty ?? true)
        #expect(a.clipboard!.notice?.contains("not enough disk space") == true)
        a.close()
        b.close()
    }

    @Test func endedReplacedAndRevokedSelectionsAreNeverServed() {
        let (ca, _) = connectBoth()
        emit(.remoteOffer(remoteOffer(serial: 1, mimes: ["text/plain"])), to: 0)
        let first = board.pasteboardItems!.first!
        let firstToken = a.clipboard!.remoteToken!
        // A pending fetch from the first selection is cancelled when it is replaced.
        a.clipboard!.pasteWait = 0.01
        _ = board.string(forType: .string)
        emit(.remoteOffer(remoteOffer(serial: 2, mimes: ["text/plain"])), to: 0)
        #expect(ca.calls.contains(.cancel(1)))
        #expect(a.clipboard!.provide(.string, index: 0, token: firstToken) == nil, "served a replaced selection")
        let secondToken = a.clipboard!.remoteToken!
        _ = first

        // The session ends: its items leave the pasteboard and nothing is answered.
        ca.clear()
        _ = board.string(forType: .string)
        #expect(a.clipboard!.holdsPasteboard)
        factory.sessions[0].emit(.ended(.closed))
        #expect(ca.calls.contains(.cancel(2)))
        #expect(!ClipboardFormats.isGliff(board.types ?? []))
        #expect(a.clipboard!.provide(.string, index: 0, token: secondToken) == nil)
        #expect(a.clipboard!.transfers.isEmpty)

        // Copying something else drops a selection without clearing the copy.
        a.reconnect()
        factory.last.becomeStreaming()
        emit(.remoteOffer(remoteOffer(serial: 9, mimes: ["text/plain"])), to: factory.sessions.count - 1)
        let ninth = a.clipboard!.remoteToken!
        copy("local again")
        #expect(!a.clipboard!.holdsPasteboard)
        #expect(a.clipboard!.provide(.string, index: 0, token: ninth) == nil)
        #expect(board.string(forType: .string) == "local again")
        a.close()
        b.close()
    }

    /// A reconnected session's server restarts its serials: a provider of
    /// the previous session's selection never answers for the new one.
    @Test func aProviderAnswersOnlyForItsOwnSelection() {
        let (ca, _) = connectBoth()
        emit(.remoteOffer(remoteOffer(serial: 1, mimes: ["text/plain"])), to: 0)
        let old = a.clipboard!.remoteToken!
        a.reconnect()
        factory.last.becomeStreaming()
        let fresh = factory.last.clipboardEndpoint!
        fresh.answer = { _ in (.data(data: Data("new".utf8)), 0) }
        emit(.remoteOffer(remoteOffer(serial: 1, mimes: ["text/plain"])), to: factory.sessions.count - 1)
        #expect(a.clipboard!.provide(.string, index: 0, token: old) == nil)
        #expect(!fresh.calls.contains { if case .fetch = $0 { true } else { false } })
        #expect(board.string(forType: .string) == "new")
        _ = ca
        a.close()
        b.close()
    }

    @Test func fileReadsAreAllowedOnlyForTheCurrentSelection() throws {
        let (ca, _) = connectBoth()
        let dir = FileManager.default.temporaryDirectory.appending(path: "gliff-clip-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appending(path: "a.txt")
        try Data("x".utf8).write(to: file)
        board.clearContents()
        board.writeObjects([file as NSURL])
        coordinator.poll()
        let generation = UInt64(board.changeCount)
        let read = { (id: UInt64, generation: UInt64) in
            LocalClipboardRead(readId: id, mimeType: "", generation: generation, fileIndex: 0)
        }
        emit(.localRead(read(1, generation)), to: 0)
        #expect(ca.calls.last == .allowFile(1))
        // Copying anything else first: refused, even before the next poll.
        board.clearContents()
        board.setString("password", forType: .string)
        emit(.localRead(read(2, generation)), to: 0)
        #expect(ca.calls.last == .refuse(2))
        a.close()
        b.close()
    }

    /// The pasteboard changes between reading the types and reading the
    /// data: nothing is served, since the data may be another selection's.
    @Test func dataReadAcrossAChangeIsRefused() {
        let shifting = ShiftingPasteboard(SystemPasteboard(board))
        let coordinator = ClipboardCoordinator(pasteboard: shifting, defaults: store, polls: false)
        let controller = SessionController(
            factory: factory, registry: registry, recents: RecentConnections(defaults: store),
            request: ConnectionRequest(host: "desk"), scheduler: scheduler, clipboard: coordinator)
        controller.windowBecameKey()
        controller.connect()
        factory.last.becomeStreaming()
        let endpoint = factory.last.clipboardEndpoint!
        board.clearContents()
        board.setString("first", forType: .string)
        let generation = UInt64(board.changeCount)
        shifting.changeOnDataRead = true
        factory.last.emit(.clipboard(.localRead(
            LocalClipboardRead(readId: 5, mimeType: ClipboardFormats.textMime, generation: generation))))
        #expect(endpoint.calls.last == .refuse(5))
        // A snapshot that never holds still offers nothing.
        shifting.changeOnTypesRead = true
        #expect(!coordinator.snapshot().isStable)
        #expect(coordinator.snapshot().offer.mimeTypes.isEmpty)
        controller.close()
        a.close()
        b.close()
    }

    @Test func transfersShowProgressAndCancel() {
        let (ca, _) = connectBoth()
        let transfer = { (state: ClipboardTransferState) in
            ClipboardTransfer(
                fetchId: 4, label: "PNG image", done: 12 << 20, total: 40 << 20, percent: 30,
                detail: "12.0 MiB of 40.0 MiB, 3.1 MiB/s", state: state)
        }
        emit(.transfer(transfer(.running)), to: 0)
        #expect(a.clipboard!.transfers == [.init(id: 4, label: "PNG image", detail: "12.0 MiB of 40.0 MiB, 3.1 MiB/s", fraction: 0.3)])
        a.clipboard!.cancel(4)
        #expect(ca.calls.last == .cancel(4))
        #expect(a.clipboard!.transfers.isEmpty)
        emit(.transfer(transfer(.running)), to: 0)
        emit(.transfer(transfer(.done)), to: 0)
        #expect(a.clipboard!.transfers.isEmpty)
        a.close()
        b.close()
    }

    @Test func callbacksFromAReplacedSessionAreIgnored() {
        let (ca, _) = connectBoth()
        let old = factory.sessions[0]
        a.reconnect()
        let count = board.changeCount
        old.emit(.clipboard(.remoteOffer(remoteOffer(serial: 1, mimes: ["text/plain"]))))
        old.emit(.clipboard(.localRead(LocalClipboardRead(readId: 1, mimeType: ClipboardFormats.textMime, generation: 0))))
        #expect(board.changeCount == count)
        #expect(!ca.calls.contains(.refuse(1)) && !ca.calls.contains { if case .provide = $0 { true } else { false } })
        a.close()
        b.close()
    }
}

/// A pasteboard whose change count moves when it is read, standing for
/// another application copying at that moment.
@MainActor
final class ShiftingPasteboard: ClipboardPasteboard {
    let base: SystemPasteboard
    var changeOnDataRead = false
    var changeOnTypesRead = false
    private var shift = 0

    init(_ base: SystemPasteboard) { self.base = base }

    var changeCount: Int { base.changeCount + shift }
    var types: [NSPasteboard.PasteboardType] {
        if changeOnTypesRead { shift += 1 }
        return base.types
    }
    func data(forType type: NSPasteboard.PasteboardType) -> Data? {
        if changeOnDataRead { shift += 1 }
        return base.data(forType: type)
    }
    func string(forType type: NSPasteboard.PasteboardType) -> String? {
        if changeOnDataRead { shift += 1 }
        return base.string(forType: type)
    }
    func fileURLs() -> [URL] { base.fileURLs() }
    func write(_ items: [NSPasteboardItem]) -> Int { base.write(items) + shift }
    func clear() -> Int { base.clear() + shift }
}

/// The UTI/MIME mapping, without a pasteboard.
@Suite struct ClipboardFormatTests {
    /// A real 4×3 PNG whose header then declares `width` × `height`: the
    /// shape of a decompression bomb, without its size.
    static func png(declaring width: UInt32? = nil, _ height: UInt32? = nil) -> Data {
        let rep = NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: 4, pixelsHigh: 3, bitsPerSample: 8, samplesPerPixel: 4,
            hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
        var bytes = [UInt8](rep.representation(using: .png, properties: [:])!)
        guard let width, let height else { return Data(bytes) }
        func be(_ v: UInt32) -> [UInt8] { [UInt8(v >> 24), UInt8(v >> 16 & 0xFF), UInt8(v >> 8 & 0xFF), UInt8(v & 0xFF)] }
        func crc32(_ bytes: ArraySlice<UInt8>) -> UInt32 {
            var crc: UInt32 = 0xFFFF_FFFF
            for byte in bytes {
                crc ^= UInt32(byte)
                for _ in 0..<8 { crc = crc & 1 == 1 ? (crc >> 1) ^ 0xEDB8_8320 : crc >> 1 }
            }
            return ~crc
        }
        // Signature (8), IHDR length (4), "IHDR" at 12, width at 16, height at 20, CRC at 29.
        bytes.replaceSubrange(16..<20, with: be(width))
        bytes.replaceSubrange(20..<24, with: be(height))
        bytes.replaceSubrange(29..<33, with: be(crc32(bytes[12..<29])))
        return Data(bytes)
    }

    @Test func imagesTooLargeToDecodeAreNotConverted() {
        let bomb = Self.png(declaring: 30_000, 30_000)
        #expect(!ClipboardFormats.fitsDecodeBudget(bomb))
        #expect(ClipboardFormats.convert(bomb, .tiff) == nil)
        #expect(ClipboardFormats.png(fromTIFF: bomb) == nil)
        #expect(ClipboardFormats.fitsDecodeBudget(Self.png()))
        #expect(ClipboardFormats.convert(Self.png(), .tiff) != nil)
        #expect(ClipboardFormats.withinDecodeBudget(width: 8192, height: 8192))
        #expect(!ClipboardFormats.withinDecodeBudget(width: 8193, height: 8192))
        #expect(!ClipboardFormats.withinDecodeBudget(width: Int.max, height: 2))
        #expect(!ClipboardFormats.fitsDecodeBudget(Data("not an image".utf8)))
    }

    @Test func localTypesBecomeOfferedMimeTypes() {
        #expect(ClipboardFormats.remoteMimes(for: [.string, .html, .rtf, .png, .tiff, .fileURL])
            == ["text/plain;charset=utf-8", "text/html", "text/rtf", "image/png"])
        #expect(ClipboardFormats.remoteMimes(for: [.tiff, ClipboardFormats.jpeg]) == ["image/png", "image/jpeg"])
        #expect(ClipboardFormats.remoteMimes(for: [.init("com.apple.private.thing")]).isEmpty)
    }

    @Test func remoteMimeTypesBecomeLazyPasteboardTypes() {
        let formats = ClipboardFormats.localFormats(forRemote: [
            "UTF8_STRING", "text/plain", "text/html", "image/png", "image/webp", "application/x-foo",
        ])
        #expect(formats.map(\.type) == [.string, .html, .png, .tiff, .init("org.webmproject.webp")])
        #expect(formats[0] == .init(type: .string, mime: "text/plain", conversion: .utf8Text))
        #expect(formats[3] == .init(type: .tiff, mime: "image/png", conversion: .tiff))
        #expect(ClipboardFormats.localFormats(forRemote: ["application/octet-stream"]).isEmpty)
    }

    @Test func textIsStoredAsUTF8AndInvalidBytesAreReplaced() {
        #expect(ClipboardFormats.convert(Data("日本 ✓".utf8), .utf8Text) == Data("日本 ✓".utf8))
        #expect(ClipboardFormats.convert(Data([0x61, 0xFF, 0x62]), .utf8Text) == Data("a\u{FFFD}b".utf8))
    }

    @Test func markersAreRecognized() {
        #expect(ClipboardFormats.isSensitive([.string, .init("org.nspasteboard.ConcealedType")]))
        #expect(!ClipboardFormats.isSensitive([.string, .init("org.nspasteboard.AutoGeneratedType")]))
        #expect(ClipboardFormats.isGliff([ClipboardFormats.gliffMarker]))
    }
}
