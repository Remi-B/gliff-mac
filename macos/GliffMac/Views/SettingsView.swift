import AppKit
import SwiftUI

/// Preference keys and the release shortcut, shared by views and commands.
enum Preferences {
    static let captureInputKey = "captureInputOnClick"
    static let captureInputDefault = true
    static let shareClipboardKey = "shareClipboard"
    /// On by default, as upstream's client; Settings explains what it allows.
    static let shareClipboardDefault = true
    /// Off by default: a server in another pid namespace looks orphaned.
    static let autoRemoveOrphanedMonitorsKey = "autoRemoveOrphanedMonitors"

    /// Releases keyboard and pointer capture (task 09's default). The menu item
    /// is enabled only while capturing, so the keys reach local controls
    /// otherwise; input forwarding must consume it and never send it.
    static let releaseShortcut = KeyboardShortcut(.escape, modifiers: .shift)
    static let releaseShortcutDescription = "⇧⎋"

    /// Whether a key-down is the release shortcut: Escape with Shift and no
    /// other modifier (Caps Lock, Fn and keypad state are ignored).
    static func isReleaseShortcut(keyCode: UInt16, modifierFlags: NSEvent.ModifierFlags) -> Bool {
        let modifiers = modifierFlags.intersection([.shift, .control, .option, .command])
        return keyCode == 0x35 && modifiers == .shift
    }
}

struct SettingsView: View {
    @ObservedObject var recents: RecentConnections
    @AppStorage(Preferences.captureInputKey) private var captureInput = Preferences.captureInputDefault
    @AppStorage(Preferences.shareClipboardKey) private var shareClipboard = Preferences.shareClipboardDefault
    @AppStorage(Preferences.autoRemoveOrphanedMonitorsKey) private var autoRemoveOrphanedMonitors = false

    var body: some View {
        Form {
            Section {
                Toggle("Capture keyboard and pointer when clicking the remote desktop", isOn: $captureInput)
                Text("""
                    Press \(Preferences.releaseShortcutDescription) to release input at any time. \
                    While input is captured, keys go to the server as physical keys, Command as Super \
                    and Option as Alt (right Option as AltGr); shortcuts macOS reserves, such as ⌘Tab, \
                    ⌘Space, Mission Control and screenshots, stay on this Mac. The remote layout follows \
                    the input source: U.S., ABC, French and French – PC are supported, others type as U.S. \
                    Input methods, dictation and the emoji picker are not sent.
                    """)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Input")
            }
            Section {
                Toggle("Share the clipboard with the server", isOn: $shareClipboard)
                Text("""
                    Text, images and copied files move both ways on demand. Whatever you copy on this \
                    Mac while a session window is the last one you used is offered to its server, and \
                    that server can read it at any time without a paste on this Mac, as Gliff's Linux \
                    client allows. Content that password managers mark as concealed or transient is \
                    never shared. Copies from the server are fetched only when you paste; pasted files \
                    are stored in Gliff's cache and removed when the session ends. Turn this off to \
                    share nothing.
                    """)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Clipboard")
            }
            Section {
                Toggle("Automatically remove orphaned virtual monitors", isOn: $autoRemoveOrphanedMonitors)
                Text("""
                    After each connection Gliff looks for virtual monitors left on the host by Gliff \
                    servers that no longer run. By default it asks before removing them; with this \
                    setting it removes them at once. A server running in a container looks orphaned: \
                    leave this off if you use one.
                    """)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Virtual monitors")
            }
            Section {
                Toggle("Remember recent hosts", isOn: Binding(
                    get: { recents.isRemembering },
                    set: { recents.isRemembering = $0 }))
                HStack {
                    Text(recents.entries.isEmpty
                        ? "No recent hosts."
                        : "\(recents.entries.count) recent host\(recents.entries.count == 1 ? "" : "s").")
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button("Forget All") { recents.forgetAll() }
                        .disabled(recents.entries.isEmpty)
                }
                Text("Only destinations, identity file paths and server options are stored, never passwords or keys.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } header: {
                Text("Recent hosts")
            }
            Section {
                LabeledContent("Build", value: GliffMacApp.coreVersion)
                    .textSelection(.enabled)
            }
        }
        .formStyle(.grouped)
        .frame(width: 480)
        .fixedSize(horizontal: false, vertical: true)
    }
}
