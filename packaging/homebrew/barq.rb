cask "barq" do
  arch arm: "aarch64-apple-darwin", intel: "x86_64-apple-darwin"

  version "0.1.0"
  sha256 arm:   "REPLACE_WITH_ARM64_DMG_SHA256",
         intel: "REPLACE_WITH_X86_64_DMG_SHA256"

  url "https://github.com/CodeWithJuber/barq/releases/download/v#{version}/Barq-#{arch}.dmg"
  name "Barq"
  desc "Deterministic, kernel-sandboxed, native Rust agentic AI coding IDE"
  homepage "https://github.com/CodeWithJuber/barq"

  app "Barq.app"
  binary "#{appdir}/Barq.app/Contents/MacOS/barq"
  binary "#{appdir}/Barq.app/Contents/MacOS/barq-daemon"
end
