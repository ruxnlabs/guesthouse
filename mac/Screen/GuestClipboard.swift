// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import GuesthouseCore

/// A Linux or Windows machine's clipboard port, through the core. The core never waits on QEMU or on the
/// guest, and knows which text both ends have already. Whoever opens one closes it.
final class GuestClipboard {
    private var handle: OpaquePointer?
    /// The Mac's clipboard as it was when it was last read or set here.
    private var seen: Int?

    /// The core passes nothing while the machine's `clipboard` setting is off, whatever is asked.
    init?(socket: String, machine: String) {
        guard let handle = guesthouse_clipboard_open(socket, machine) else { return nil }
        self.handle = handle
    }

    /// Passes text both ways. What the guest copied goes onto the Mac's clipboard whenever it
    /// comes; what the Mac's holds goes to the guest only while `atTheWindow`, so that what is
    /// copied for another app stays on the Mac until the person comes to the machine.
    func exchange(atTheWindow: Bool, pasteboard: NSPasteboard = .general) {
        guard let handle else { return }
        if let taken = guesthouse_clipboard_take(handle) {
            defer { guesthouse_string_free(taken) }
            pasteboard.clearContents()
            pasteboard.setString(String(cString: taken), forType: .string)
            seen = pasteboard.changeCount
        }
        guard atTheWindow, pasteboard.changeCount != seen else { return }
        seen = pasteboard.changeCount
        if let text = pasteboard.string(forType: .string) {
            guesthouse_clipboard_offer(handle, text)
        }
    }

    func close() {
        guesthouse_clipboard_close(handle)
        handle = nil
    }
}
