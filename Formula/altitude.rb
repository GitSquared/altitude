class Altitude < Formula
  desc "Terminal control plane for delegated coding agents"
  homepage "https://github.com/GitSquared/altitude"
  url "https://github.com/GitSquared/altitude/releases/download/v0.10.2/altitude-0.10.2-aarch64-apple-darwin.tar.gz"
  sha256 "4b1647a8cfc6308bb8232a34c459d679c824d7b654c51f22d8eaab53f6d34fa2"
  license "BUSL-1.1"
  version "0.10.2"

  depends_on :macos
  depends_on arch: :arm64

  def install
    # Homebrew stages a single-root archive inside that root, so the binary is either
    # here or one directory down; an archive that renames its root still installs.
    bin.install Dir["altitude", "*/altitude"].first
  end

  test do
    assert_match "altitude v#{version}", shell_output("#{bin}/altitude --version")
  end
end
