// SPDX-License-Identifier: GPL-2.0-or-later
import XCTest

final class SharedFolderTextTests: XCTestCase {
    func testDisplayFolderAndGuestLocationWording() {
        XCTAssertEqual(SharedFolderText.displayFolder(nil), "None")
        XCTAssertEqual(SharedFolderText.displayFolder(""), "None")
        XCTAssertEqual(SharedFolderText.displayFolder("/Users/alex/Shared"), "/Users/alex/Shared")

        XCTAssertTrue(SharedFolderText.guestLocation(kind: "windows").contains("4 GiB"))
        XCTAssertTrue(SharedFolderText.guestLocation(kind: "linux").contains("/mnt/Guesthouse"))
        XCTAssertTrue(SharedFolderText.guestLocation(kind: "linux").contains("virtio-9p"))
        XCTAssertEqual(
            SharedFolderText.manualMapCommand(address: "http://10.0.2.4/abc/"),
            "net use * http://10.0.2.4/abc/ /persistent:no"
        )
    }
}
