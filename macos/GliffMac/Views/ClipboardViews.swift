import SwiftUI

/// Long clipboard transfers of the window's session, with Cancel.
struct ClipboardTransfers: View {
    @ObservedObject var clipboard: SessionClipboard

    var body: some View {
        if !clipboard.transfers.isEmpty {
            VStack(alignment: .leading, spacing: 8) {
                ForEach(clipboard.transfers) { transfer in
                    HStack(spacing: 10) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("Pasting \(transfer.label)")
                                .font(.callout)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            if let fraction = transfer.fraction {
                                ProgressView(value: fraction)
                            } else {
                                ProgressView()
                                    .progressViewStyle(.linear)
                            }
                            Text(transfer.detail)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .monospacedDigit()
                        }
                        Button("Cancel") { clipboard.cancel(transfer.id) }
                            .help("Stop this transfer; the server is told to stop sending")
                    }
                    .accessibilityElement(children: .combine)
                    .accessibilityLabel("Pasting \(transfer.label), \(transfer.detail)")
                }
            }
            .frame(width: 280)
            .padding(12)
            .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 10))
            .padding(12)
        }
    }
}

/// The clipboard's last short status, in the status bar.
struct ClipboardNotice: View {
    @ObservedObject var clipboard: SessionClipboard

    var body: some View {
        if let notice = clipboard.notice {
            Label(notice, systemImage: "doc.on.clipboard")
                .lineLimit(1)
                .help(notice)
        }
    }
}
