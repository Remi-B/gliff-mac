import AppKit
import ImageIO
import UniformTypeIdentifiers

/// How pasteboard types (UTIs) and upstream's MIME types map onto each other.
///
/// Mac to server, a local selection is offered as:
///
/// | Pasteboard type | MIME offered | Served as |
/// | --- | --- | --- |
/// | `public.utf8-plain-text` | `text/plain;charset=utf-8` (upstream adds the other text flavours) | UTF-8 |
/// | `public.html` | `text/html` | as is |
/// | `public.rtf` | `text/rtf` | as is |
/// | `public.png`, else `public.tiff` | `image/png` | PNG, converted from TIFF when needed |
/// | `public.jpeg` | `image/jpeg` | as is |
/// | `com.compuserve.gif` | `image/gif` | as is |
/// | `public.file-url` | the files themselves (upstream's file list) | from disk |
///
/// Server to Mac, an offer is put on the pasteboard lazily as the reverse,
/// plus `public.tiff` derived from a PNG or JPEG (many Mac apps only read
/// TIFF), other `image/*` types through `UTType(mimeType:)`, and one
/// `public.file-url` item per copied top-level file or directory. Anything
/// else is not forwarded.
enum ClipboardFormats {
    /// Marks every item Gliff writes for a remote selection. A selection
    /// carrying it is never offered back to a server (no echo), even after a
    /// clipboard manager republished it.
    static let gliffMarker = NSPasteboard.PasteboardType("com.remi-b.gliff-mac.remote-clipboard")

    /// The nspasteboard.org markers for passwords and transient content, and
    /// the legacy markers password managers still write. A selection with
    /// any of them is never offered or served.
    static let sensitiveMarkers: Set<NSPasteboard.PasteboardType> = [
        .init("org.nspasteboard.ConcealedType"),
        .init("org.nspasteboard.TransientType"),
        .init("com.agilebits.onepassword"),
        .init("de.petermaurer.TransientPasteboardType"),
        .init("com.typeit4me.clipping"),
        .init("Pasteboard generator type"),
    ]

    static let textMime = "text/plain;charset=utf-8"
    /// Upstream's cap on one in-memory item.
    static let maxItemBytes = 32 * 1024 * 1024

    static let jpeg = NSPasteboard.PasteboardType(UTType.jpeg.identifier)
    static let gif = NSPasteboard.PasteboardType(UTType.gif.identifier)

    static func isSensitive(_ types: [NSPasteboard.PasteboardType]) -> Bool {
        types.contains { sensitiveMarkers.contains($0) }
    }

    static func isGliff(_ types: [NSPasteboard.PasteboardType]) -> Bool {
        types.contains(gliffMarker)
    }

    // MARK: Mac to server

    /// The MIME types to offer for a local selection with `types`.
    static func remoteMimes(for types: [NSPasteboard.PasteboardType]) -> [String] {
        var mimes: [String] = []
        if types.contains(.string) { mimes.append(textMime) }
        if types.contains(.html) { mimes.append("text/html") }
        if types.contains(.rtf) { mimes.append("text/rtf") }
        if types.contains(.png) || types.contains(.tiff) { mimes.append("image/png") }
        if types.contains(jpeg) { mimes.append("image/jpeg") }
        if types.contains(gif) { mimes.append("image/gif") }
        return mimes
    }

    /// Bytes to serve for an offered `mime`, read from `pasteboard`; a PNG
    /// may still need converting from TIFF (`convertTIFF`), off the main actor.
    struct LocalItem {
        var data: Data
        var convertTIFF = false
    }

    @MainActor
    static func localItem(_ mime: String, from pasteboard: any ClipboardPasteboard) -> LocalItem? {
        switch mime {
        case textMime: return pasteboard.string(forType: .string).map { LocalItem(data: Data($0.utf8)) }
        case "text/html": return pasteboard.data(forType: .html).map { LocalItem(data: $0) }
        case "text/rtf": return pasteboard.data(forType: .rtf).map { LocalItem(data: $0) }
        case "image/png":
            if let png = pasteboard.data(forType: .png) { return LocalItem(data: png) }
            return pasteboard.data(forType: .tiff).map { LocalItem(data: $0, convertTIFF: true) }
        case "image/jpeg": return pasteboard.data(forType: jpeg).map { LocalItem(data: $0) }
        case "image/gif": return pasteboard.data(forType: gif).map { LocalItem(data: $0) }
        default: return nil
        }
    }

    static func png(fromTIFF tiff: Data) -> Data? {
        guard fitsDecodeBudget(tiff) else { return nil }
        return NSBitmapImageRep(data: tiff)?.representation(using: .png, properties: [:])
    }

    /// Largest image Gliff decodes to convert it: 64 megapixels (256 MiB
    /// decoded), whatever its compressed size.
    static let maxImagePixels = 64 * 1024 * 1024

    /// Whether an image's declared dimensions (read without decoding it)
    /// are within `maxImagePixels`; false when they cannot be read.
    static func fitsDecodeBudget(_ data: Data) -> Bool {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil),
            let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
            let width = (properties[kCGImagePropertyPixelWidth] as? NSNumber)?.intValue,
            let height = (properties[kCGImagePropertyPixelHeight] as? NSNumber)?.intValue,
            width > 0, height > 0
        else { return false }
        return withinDecodeBudget(width: width, height: height)
    }

    static func withinDecodeBudget(width: Int, height: Int) -> Bool {
        let (pixels, overflow) = width.multipliedReportingOverflow(by: height)
        return width > 0 && height > 0 && !overflow && pixels <= maxImagePixels
    }

    // MARK: Server to Mac

    enum Conversion: Equatable {
        /// The fetched bytes as they are.
        case none
        /// Text in any flavour, stored as UTF-8 (invalid bytes replaced).
        case utf8Text
        /// A TIFF rendering of the fetched image.
        case tiff
    }

    /// One pasteboard type of a remote offer: which MIME type to fetch for
    /// it, and how to convert it.
    struct LocalFormat: Equatable {
        let type: NSPasteboard.PasteboardType
        let mime: String
        let conversion: Conversion
    }

    /// The pasteboard types to promise for a remote offer's `mimes`.
    static func localFormats(forRemote mimes: [String]) -> [LocalFormat] {
        let offered = Set(mimes.map { $0.lowercased() })
        var formats: [LocalFormat] = []
        func add(_ type: NSPasteboard.PasteboardType, _ mime: String, _ conversion: Conversion = .none) {
            if !formats.contains(where: { $0.type == type }) {
                formats.append(LocalFormat(type: type, mime: mime, conversion: conversion))
            }
        }
        if let text = textFlavours.first(where: { offered.contains($0.lowercased()) }) {
            // The engine resolves any flavour; ask for the one it offered.
            add(.string, text, .utf8Text)
        }
        if offered.contains("text/html") { add(.html, "text/html") }
        if let rtf = ["text/rtf", "application/rtf"].first(where: offered.contains) { add(.rtf, rtf) }
        if offered.contains("image/png") { add(.png, "image/png") }
        if offered.contains("image/jpeg") { add(jpeg, "image/jpeg") }
        if offered.contains("image/tiff") { add(.tiff, "image/tiff") }
        if let base = ["image/png", "image/jpeg"].first(where: offered.contains) {
            add(.tiff, base, .tiff)
        }
        for mime in mimes where mime.lowercased().hasPrefix("image/") {
            guard let type = UTType(mimeType: mime), !type.isDynamic, type.conforms(to: .image) else { continue }
            add(NSPasteboard.PasteboardType(type.identifier), mime)
        }
        return formats
    }

    /// Upstream's text flavours, best first.
    static let textFlavours = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT"]

    static func convert(_ data: Data, _ conversion: Conversion) -> Data? {
        switch conversion {
        case .none: return data
        case .utf8Text: return Data(String(decoding: data, as: UTF8.self).utf8)
        case .tiff: return fitsDecodeBudget(data) ? NSBitmapImageRep(data: data)?.tiffRepresentation : nil
        }
    }
}

/// The pasteboard as the clipboard uses it; `NSPasteboard.general` in the
/// app, a privately named pasteboard in tests.
@MainActor
protocol ClipboardPasteboard: AnyObject {
    var changeCount: Int { get }
    var types: [NSPasteboard.PasteboardType] { get }
    func data(forType type: NSPasteboard.PasteboardType) -> Data?
    func string(forType type: NSPasteboard.PasteboardType) -> String?
    /// The copied files and directories (file URLs only).
    func fileURLs() -> [URL]
    /// Replaces the contents and returns the new change count.
    func write(_ items: [NSPasteboardItem]) -> Int
    /// Empties the pasteboard and returns the new change count.
    func clear() -> Int
}

final class SystemPasteboard: ClipboardPasteboard {
    let pasteboard: NSPasteboard

    init(_ pasteboard: NSPasteboard = .general) {
        self.pasteboard = pasteboard
    }

    var changeCount: Int { pasteboard.changeCount }
    var types: [NSPasteboard.PasteboardType] { pasteboard.types ?? [] }

    func data(forType type: NSPasteboard.PasteboardType) -> Data? { pasteboard.data(forType: type) }
    func string(forType type: NSPasteboard.PasteboardType) -> String? { pasteboard.string(forType: type) }

    func fileURLs() -> [URL] {
        let urls = pasteboard.readObjects(
            forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]
        return urls ?? []
    }

    func write(_ items: [NSPasteboardItem]) -> Int {
        pasteboard.clearContents()
        pasteboard.writeObjects(items)
        return pasteboard.changeCount
    }

    func clear() -> Int {
        pasteboard.clearContents()
    }
}
