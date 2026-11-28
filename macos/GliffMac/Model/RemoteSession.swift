import GliffCore
import os

/// One remote session as the view model sees it. `LiveSession` wraps the
/// bridge's `GliffSession`; tests substitute a fake.
@MainActor
protocol RemoteSession: AnyObject {
    /// Starts once. `events` runs on the main actor in wire order and ends with
    /// exactly one `.ended`, after which the session holds no callbacks.
    func start(events: @escaping @MainActor @Sendable (SessionEvent) -> Void) throws
    /// Idempotent and non-blocking; `.ended` follows once teardown completes.
    func cancel()
    /// Where the session's decoded pictures appear; `nil` without a decoder.
    var videoDisplay: VideoDisplay? { get }
    /// The keyboard layout whose keymap went into `Hello`; `nil` for the
    /// server's default.
    var keyboardLayout: KeyboardLayout? { get }
    /// Queues input for the server without blocking; false when it was not
    /// accepted (the session is not running or its input queue is full).
    func send(_ input: InputEvent) -> Bool
    /// The session's shared clipboard; `nil` when it has none.
    var clipboard: (any ClipboardEndpoint)? { get }
}

extension RemoteSession {
    var videoDisplay: VideoDisplay? { nil }
    var keyboardLayout: KeyboardLayout? { nil }
    func send(_ input: InputEvent) -> Bool { false }
    var clipboard: (any ClipboardEndpoint)? { nil }
}

/// Builds sessions for the view model.
@MainActor
protocol SessionFactory {
    func makeSession(for request: ConnectionRequest) throws -> any RemoteSession
}

/// The real session: system OpenSSH and the bridge's protocol driver, with
/// the shared clipboard (its setting is applied again once connected).
struct LiveSessionFactory: SessionFactory {
    var clipboardEnabled: @MainActor () -> Bool = { true }

    func makeSession(for request: ConnectionRequest) throws -> any RemoteSession {
        let layout = KeyboardLayout.current()
        return try LiveSession(
            target: request.target(), options: SessionOptions(chroma: LiveSession.chroma, keymap: layout.keymap),
            keyboardLayout: layout,
            clipboard: ClipboardOptions(
                enabled: clipboardEnabled(), cacheDirectory: ClipboardCoordinator.cacheDirectory.path))
    }
}

/// Adapts `GliffSession` and `SessionRelay` to `RemoteSession`, with the
/// VideoToolbox decoder on the video side.
///
/// Configurations and frames go from the bridge's delivery thread straight
/// to the decoder, which reports each frame to the session from VideoToolbox's
/// output callback: acknowledgements never wait for the main thread or the
/// window. The decoder is invalidated on cancel and when the session ends.
final class LiveSession: RemoteSession {
    /// What `H264Decoder` and `VideoRenderer` implement, preferred first:
    /// full chroma, and Single420 for the server's low-bandwidth rungs.
    /// Native 4:4:4, H.265 and AV1 are not implemented and never advertised.
    nonisolated static let chroma: [ChromaMode] = [.dual420, .single420]

    private let session: GliffSession
    private let decoder: H264Decoder
    let keyboardLayout: KeyboardLayout?
    private let clipboardOptions: ClipboardOptions?
    private let liveClipboard: LiveClipboard?

    var videoDisplay: VideoDisplay? { decoder.display }
    var clipboard: (any ClipboardEndpoint)? { liveClipboard }

    init(
        target: ConnectionTarget, options: SessionOptions, keyboardLayout: KeyboardLayout? = nil,
        clipboard: ClipboardOptions? = nil
    ) throws {
        let session = try GliffSession(target: target, options: options)
        self.session = session
        self.keyboardLayout = keyboardLayout
        clipboardOptions = clipboard
        liveClipboard = clipboard.map { _ in LiveClipboard(session: session) }
        decoder = H264Decoder(display: VideoDisplay()) { [weak session] frameID, outcome in
            // `NotRunning` once the session ended: nothing left to acknowledge.
            try? session?.reportDecode(frameId: frameID, outcome: outcome)
        }
    }

    func start(events: @escaping @MainActor @Sendable (SessionEvent) -> Void) throws {
        let decoder = self.decoder
        let board = liveClipboard?.fetches
        let relay = SessionRelay(
            video: { item in decoder.handle(item) },
            events: { [weak self] event in
                if case .ended = event {
                    decoder.invalidate()
                    self?.logSummary()
                }
                events(event)
            },
            fetched: { id, result in board?.complete(id, result) })
        if let clipboardOptions {
            try session.attachClipboard(delegate: relay, options: clipboardOptions)
        }
        try session.start(delegate: relay)
    }

    func cancel() {
        session.cancel()
        decoder.invalidate()
    }

    func send(_ input: InputEvent) -> Bool {
        do {
            try session.sendInput(event: input)
            return true
        } catch {
            return false
        }
    }

    /// The bridge's counters: frames delivered, acknowledgements, keyframe requests.
    var stats: SessionStats { session.stats() }

    /// Counters only: no host, user or picture content.
    private func logSummary() {
        let s = stats
        let v = decoder.display.diagnostics
        Logger(subsystem: "com.remi-b.gliff-mac", category: "video").info(
            "session video: delivered \(s.framesDelivered) dropped \(s.framesDropped) acks \(s.acksSent) keyframe requests \(s.keyframeRequests) pings \(s.pingsSent) peak in flight \(s.peakInFlightFrames) decode delay max \(s.decodeDelayMaxUs) us; decoded \(v.decoded) pairs \(v.pairsDecoded) failed \(v.failed) half failures \(v.halfFailures) expired \(v.expired) discarded \(v.discarded) presented \(v.presented) replaced \(v.droppedBeforeDisplay) out of order \(v.outOfOrder) decoders \(v.decoderSessions) hardware \(v.hardwareAccelerated.map { $0 ? "yes" : "no" } ?? "unknown", privacy: .public) max pending \(v.maxPending) completion max \(v.completionMicrosMax) us picture bytes \(v.pictureBytes)")
    }
}
