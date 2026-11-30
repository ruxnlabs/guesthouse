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

    /// The text to show here: only a problem that came from this window's own requests.
    private var problem: String? {
        library.requestProblemScreen == screen ? library.requestProblem : nil
    }

    func body(content: Content) -> some View {
        content.alert("Could Not Do That", isPresented: .constant(problem != nil)) {
            Button("OK") { library.requestProblem = nil }
        } message: {
            Text(problem ?? "")
        }
    }
}
