class Altitude < Formula
  desc "Terminal control plane for delegated coding agents"
  homepage "https://github.com/GitSquared/altitude"
  url "https://github.com/GitSquared/altitude/releases/download/v0.10.0/altitude-0.10.0-aarch64-apple-darwin.tar.gz"
  sha256 "800cbf5c8e0406412ba5db44e94528672024863e17dca1e35d513847bee4f997"
  license "BUSL-1.1"
  version "0.10.0"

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
