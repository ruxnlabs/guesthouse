// SPDX-License-Identifier: GPL-2.0-or-later
import AppKit
import SwiftUI

/// The tabs of a machine's pane.
enum MachineTab: String, CaseIterable, Identifiable {
    case overview, sharing, hardware, snapshots, details

    var id: String { rawValue }

    var title: LocalizedStringKey {
        switch self {
        case .overview: "Overview"
        case .sharing: "Sharing"
        case .hardware: "Hardware"
        case .snapshots: "Snapshots"
        case .details: "Details"
        }
    }

    var systemImage: String {
        switch self {
        case .overview: "rectangle.on.rectangle"
        case .sharing: "person.2"
        case .hardware: "cpu"
        case .snapshots: "clock.arrow.circlepath"
        case .details: "info.circle"
        }
    }
}

/// A machine's pane: the toolbar that runs it, tabs, and the tab chosen.
struct MachineView: View {
    let machine: Machine
    @State private var tab = LaunchOptions.tab.flatMap(MachineTab.init(rawValue:)) ?? MachineTab.overview
    @State private var dialogs = MachineDialogs()
    /// The pane's width, which a scroller coming or going does not change (see `paneWidth`).
    @State private var paneWidth: CGFloat = 0
    @Environment(Library.self) private var library

    var body: some View {
        if library.showsInstall(machine), let install = library.install(of: machine) {
            InstallView(machine: machine, install: install)
                .navigationTitle(machine.name)
                .toolbar { MachineToolbar(machine: machine, dialogs: $dialogs) }
                .machineDialogs(machine: machine, dialogs: $dialogs)
        } else {
            tabs
        }
    }

    /// The sections sit in a horizontally scrollable strip above the pane so narrow windows or
    /// added tabs never overflow the toolbar.
    private var tabs: some View {
        VStack(spacing: 0) {
            tabBar
            Divider()
            ScrollView {
                content
                    .padding(20)
                    .environment(\.paneWidth, max(0, paneWidth - 40))
            }
        }
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { paneWidth = $0 }
        .navigationTitle(machine.name)
        .navigationSubtitle(MachineFormat.kindDescription(machine.kind))
        .toolbar {
            MachineToolbar(machine: machine, dialogs: $dialogs)
        }
        .machineDialogs(machine: machine, dialogs: $dialogs)
        .onChange(of: library.tabRequest) { _, request in
            if let request {
                tab = request
                library.tabRequest = nil
            }
        }
    }

    private var tabBar: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                ForEach(MachineTab.allCases) { item in
                    let selected = tab == item
                    Button {
                        tab = item
                    } label: {
                        Label(item.title, systemImage: item.systemImage)
                            .font(.subheadline.weight(selected ? .semibold : .regular))
                            .padding(.horizontal, 12)
                            .padding(.vertical, 6)
                            .foregroundStyle(selected ? AnyShapeStyle(.white) : AnyShapeStyle(.primary))
                            .background(selected ? AnyShapeStyle(.tint) : AnyShapeStyle(Color.primary.opacity(0.06)),
                                        in: Capsule())
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 10)
        }
    }

    @ViewBuilder
    private var content: some View {
        switch tab {
        case .overview: OverviewTab(machine: machine)
        case .sharing: SharingTab(machine: machine)
        case .hardware: HardwareTab(machine: machine)
        case .snapshots: SnapshotsTab(machine: machine)
        case .details: DetailsTab(machine: machine, dialogs: $dialogs)
        }
    }
}

extension EnvironmentValues {
    /// The width a tab's content has inside the pane, taken from the scroll view's own frame rather
    /// than from the content, so that it stays the same whether a scroller shows or not. A height
    /// made from the content's width would go round in a loop at the edge: a scroller takes 15 or
    /// so points, the picture gets shorter, everything fits, the scroller goes, the picture grows,
    /// and so on at every display refresh. Zero before the pane has a size.
    @Entry var paneWidth: CGFloat = 0
}
