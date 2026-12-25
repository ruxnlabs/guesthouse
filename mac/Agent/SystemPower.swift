// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
import Foundation
import GuesthouseCore
import IOKit.ps
import IOKit.pwr_mgt

/// Snapshot of macOS AC/battery and Low Power Mode status pushed to the Rust agent.
private struct PowerSourceState: Equatable {
    let onBattery: Bool
    let lowPowerMode: Bool
    let batteryPercent: Int32
    let charging: Bool

    static func current() -> PowerSourceState {
        let lowPower = ProcessInfo.processInfo.isLowPowerModeEnabled
        guard let blob = IOPSCopyPowerSourcesInfo()?.takeRetainedValue() else {
            return PowerSourceState(onBattery: false, lowPowerMode: lowPower, batteryPercent: 100, charging: false)
        }
        let sourceType = IOPSGetProvidingPowerSourceType(blob)?.takeRetainedValue() as String?
        let onBattery = sourceType == kIOPMBatteryPowerKey

        var percent: Int32 = 100
        var charging = false
        if let list = IOPSCopyPowerSourcesList(blob)?.takeRetainedValue() as? [CFTypeRef] {
            for item in list {
                guard let desc = IOPSGetPowerSourceDescription(blob, item)?.takeUnretainedValue() as? [String: Any] else {
                    continue
                }
                if (desc[kIOPSTypeKey] as? String) != kIOPSInternalBatteryType {
                    continue
                }
                let currentCap = desc[kIOPSCurrentCapacityKey] as? Int ?? 100
                let maxCap = max(desc[kIOPSMaxCapacityKey] as? Int ?? 100, 1)
                percent = Int32(min(max((currentCap * 100) / maxCap, 0), 100))
                charging = (desc[kIOPSIsChargingKey] as? Bool) ?? false
                break
            }
        }
        return PowerSourceState(
            onBattery: onBattery,
            lowPowerMode: lowPower,
            batteryPercent: percent,
            charging: charging
        )
    }
}

/// The socket server blocks in Rust. Deliver notifications on a serial queue of our own,
/// in the same order for both servers, even when nobody runs the main run loop.
final class SystemPower: @unchecked Sendable {
    private let agent: OpaquePointer
    private var root: io_connect_t = 0
    private var port: IONotificationPortRef?
    private var notifier: io_object_t = 0
    private let queue = DispatchQueue(label: "com.ruxn.guesthouse.agent.power")
    private var lastSourceState: PowerSourceState?
    private var lowPowerObserver: NSObjectProtocol?

    private init(_ agent: OpaquePointer) {
        self.agent = agent
    }

    static func listen(_ agent: OpaquePointer) {
        // Like the agent itself, the callback context and registration live until process exit.
        let listener = SystemPower(agent)
        let context = Unmanaged.passRetained(listener)
        listener.root = IORegisterForSystemPower(context.toOpaque(), &listener.port, { raw, _, message, argument in
            guard let raw else { return }
            let listener = Unmanaged<SystemPower>.fromOpaque(raw).takeUnretainedValue()
            guesthouse_agent_power(listener.agent, message, listener.root, Int(bitPattern: argument))
        }, &listener.notifier)
        if listener.root != 0, let port = listener.port {
            IONotificationPortSetDispatchQueue(port, listener.queue)
        } else {
            fputs("guesthouse-agent: no system power notifications, checking the clocks only\n", stderr)
        }

        listener.startPowerSourceObservers()
    }

    private func startPowerSourceObservers() {
        queue.async { [self] in
            publishPowerSourceLocked()
        }

        lowPowerObserver = NotificationCenter.default.addObserver(
            forName: .NSProcessInfoPowerStateDidChange,
            object: nil,
            queue: nil
        ) { [self] _ in
            queue.async { [self] in
                publishPowerSourceLocked()
            }
        }

        // Socket mode does not run RunLoop.main, so run the IOPS notification source on a
        // dedicated lightweight thread so both --xpc and --socket receive battery changes live.
        Thread.detachNewThread { [self] in
            let context = Unmanaged.passUnretained(self).toOpaque()
            guard let source = IOPSNotificationCreateRunLoopSource({ raw in
                guard let raw else { return }
                let listener = Unmanaged<SystemPower>.fromOpaque(raw).takeUnretainedValue()
                listener.queue.async {
                    listener.publishPowerSourceLocked()
                }
            }, context)?.takeRetainedValue() else {
                return
            }
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, .defaultMode)
            CFRunLoopRun()
        }
    }

    private func publishPowerSourceLocked() {
        let state = PowerSourceState.current()
        if lastSourceState == state {
            return
        }
        lastSourceState = state
        guesthouse_agent_power_source(
            agent,
            state.onBattery,
            state.lowPowerMode,
            state.batteryPercent,
            state.charging
        )
    }
}
