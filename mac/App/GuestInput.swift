// SPDX-License-Identifier: GPL-2.0-or-later
import Foundation
import GuesthouseCore

/// A machine's input, through the core to its QMP socket. The core keeps track of what is
/// held and never waits on QEMU. Whoever opens one closes it.
final class GuestInput {
    private var handle: OpaquePointer?

    init?(socket: String) {
        guard let handle = guesthouse_input_open(socket) else { return nil }
        self.handle = handle
    }

    /// `x` and `y` from the view's top left, in the same unit as the view's size.
    func pointer(x: Double, y: Double, viewSize: CGSize, pictureWidth: Int, pictureHeight: Int) {
        guesthouse_input_pointer(
            handle, x, y, viewSize.width, viewSize.height, Double(pictureWidth), Double(pictureHeight))
    }

    func button(_ number: Int, down: Bool) {
        guard number >= 0 else { return }
        guesthouse_input_button(handle, UInt32(number), down)
    }

    /// `gesture` is 1 when a gesture begins, 2 when it or its momentum ends, 0 otherwise.
    func scroll(dx: Double, dy: Double, precise: Bool, gesture: UInt32) {
        guesthouse_input_scroll(handle, dx, dy, precise, gesture)
    }

    func key(_ code: UInt16, down: Bool) {
        guesthouse_input_key(handle, code, down)
    }

    func modifier(_ code: UInt16, flagOn: Bool) {
        guesthouse_input_modifier(handle, code, flagOn)
    }

    /// Whether the machine has the mouse the pointer is taken with. False until QEMU has said
    /// which pointers it has, and for a machine started without one.
    var hasMouse: Bool {
        guesthouse_input_has_mouse(handle)
    }

    /// Takes the pointer for the guest, or gives it back. Says whether it is taken afterwards.
    func takePointer(_ taken: Bool) -> Bool {
        guesthouse_input_take_pointer(handle, taken)
    }

    /// How far the pointer moved while taken, in points, right and down being positive.
    func motion(dx: Double, dy: Double) {
        guesthouse_input_motion(handle, dx, dy)
    }

    func releaseAll() {
        guesthouse_input_release_all(handle)
    }

    /// Lets go of everything held and closes the socket.
    func close() {
        guesthouse_input_close(handle)
        handle = nil
    }
}
