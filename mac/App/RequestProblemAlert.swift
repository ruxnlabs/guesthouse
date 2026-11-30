// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

extension View {
    /// Shows what the agent refused in this window when the request came from it: `screen` is a
    /// machine's screen window, nil is the library window.
    func requestProblemAlert(from screen: Machine.ID?) -> some View {
        modifier(RequestProblemAlert(screen: screen))
    }
}

private struct RequestProblemAlert: ViewModifier {
    let screen: Machine.ID?
    @Environment(Library.self) private var library

    /// The text to show here: a problem that came from this window's own requests. The library
    /// window also shows one whose screen window has been closed since, so it is not lost.
    private var problem: String? {
        guard let from = library.requestProblemScreen else { return screen == nil ? library.requestProblem : nil }
        if from == screen { return library.requestProblem }
        let screenIsOpen = (library.screens[from]?.windowCount ?? 0) > 0
        return screen == nil && !screenIsOpen ? library.requestProblem : nil
    }

    func body(content: Content) -> some View {
        content.alert("Could Not Do That", isPresented: .constant(problem != nil)) {
            Button("OK") { library.requestProblem = nil }
        } message: {
            Text(problem ?? "")
        }
    }
}
