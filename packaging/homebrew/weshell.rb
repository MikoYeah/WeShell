cask "weshell" do
  arch arm: "arm64", intel: "x64"

  version "0.1.2"
  sha256 arm:   "REPLACE_WITH_ARM64_DMG_SHA256",
         intel: "REPLACE_WITH_X64_DMG_SHA256"

  url "https://github.com/MikoYeah/WeShell/releases/download/v#{version}/WeShell-macos-#{arch}.dmg"
  name "WeShell"
  desc "High-performance GPU-accelerated SSH, SFTP & Terminal client built with Rust + GPUI"
  homepage "https://github.com/MikoYeah/WeShell"

  depends_on macos: ">= :ventura"

  app "WeShell.app"

  zap trash: [
    "~/Library/Application Support/weshell",
    "~/Library/Preferences/com.mikoyeah.weshell.plist",
  ]
end
