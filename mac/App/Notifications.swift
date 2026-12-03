// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import Foundation
import UserNotifications

/// Sends local desktop notifications when Guesthouse is in the background.
enum Notifications {
    static var enabled: Bool {
        UserDefaults.standard.object(forKey: SettingsKey.notifications) as? Bool ?? true
    }

    private static var hasAppBundle: Bool {
        Bundle.main.bundleURL.pathExtension == "app" && Bundle.main.bundleIdentifier != nil
    }

    private static var requestedAuth = false

    static func requestAuthorizationIfNeeded() {
        guard hasAppBundle, !requestedAuth else { return }
        requestedAuth = true
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { _, _ in }
    }

    static func post(_ notice: NotificationRules.Notice) {
        guard hasAppBundle else { return }
        requestAuthorizationIfNeeded()
        let content = UNMutableNotificationContent()
        content.title = notice.title
        content.body = notice.body
        content.sound = .default
        let request = UNNotificationRequest(identifier: notice.identifier, content: content, trigger: nil)
        UNUserNotificationCenter.current().add(request)
    }
}
