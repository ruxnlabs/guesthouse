# SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
# Homebrew Cask template for Guesthouse on Apple silicon macOS.
# Populate `version`, `sha256`, and `url` from the signed release manifest
# (or `guesthouse-macos-nightly.json`) when publishing to a Homebrew tap.

cask "guesthouse" do
  version "0.1.0"
  sha256 :no_check

  url "https://files.ruxn.com/p/guesthouse/Guesthouse-#{version}.dmg",
      verified: "files.ruxn.com/p/guesthouse/"
  name "Guesthouse"
  desc "Virtual machines with GPU acceleration on Apple silicon"
  homepage "https://guesthouse.ruxn.com/"

  livecheck do
    url "https://files.ruxn.com/p/guesthouse/guesthouse-macos-latest.json"
    strategy :json do |json|
      json["version"]
    end
  end

  auto_updates true
  depends_on arch: :arm64
  depends_on macos: ">= :tahoe"

  app "Guesthouse.app"
  binary "#{appdir}/Guesthouse.app/Contents/Helpers/guesthouse-vm"

  uninstall launchctl: "com.ruxn.guesthouse.agent",
            quit:      "com.ruxn.guesthouse"

  # Machine folders and disk images live under ~/Library/Application Support/Guesthouse/Machines
  # and are intentionally not removed by zap.
  zap trash: [
    "~/Library/Application Support/Guesthouse/prefs.json",
    "~/Library/Caches/com.ruxn.guesthouse",
    "~/Library/Preferences/com.ruxn.guesthouse.plist",
  ]
end
