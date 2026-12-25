# Homebrew formula template for For you (`for-you` + `for-youd`).
#
# Each tagged GitHub Release (`v*`) publishes a rendered `for-you.rb` asset
# alongside `SHA256SUMS` with the exact SHA-256 digests substituted for every
# target archive (suitable for `ferdousbhai/homebrew-tap` or a local Homebrew tap).
class ForYou < Formula
  desc "Local-first decision-model triage hub (for-youd + for-you CLI)"
  homepage "https://github.com/ferdousbhai/for-you"
  version "0.3.2"
  license "Apache-2.0"

  on_macos do
    on_arm do
      url "https://github.com/ferdousbhai/for-you/releases/download/v#{version}/for-you-#{version}-aarch64-apple-darwin.tar.gz"
      sha256 "__SHA256_AARCH64_APPLE_DARWIN__"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/ferdousbhai/for-you/releases/download/v#{version}/for-you-#{version}-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "__SHA256_AARCH64_UNKNOWN_LINUX_GNU__"
    end
    on_intel do
      url "https://github.com/ferdousbhai/for-you/releases/download/v#{version}/for-you-#{version}-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "__SHA256_X86_64_UNKNOWN_LINUX_GNU__"
    end
  end

  def install
    bin.install "for-you", "for-youd"
    pkgshare.install "SKILL.md" if File.exist?("SKILL.md")
    pkgshare.install "com.ferdousbhai.for-youd.plist" if File.exist?("com.ferdousbhai.for-youd.plist")
    pkgshare.install "for-youd.service" if File.exist?("for-youd.service")
    pkgshare.install "SHA256SUMS" if File.exist?("SHA256SUMS")
  end

  service do
    run [opt_bin/"for-youd", "--port", "7719"]
    keep_alive true
    process_type :background
    environment_variables PATH: "#{HOMEBREW_PREFIX}/bin:/usr/local/bin:/usr/bin:/bin",
                          FOR_YOU_PORT: "7719"
    log_path var/"log/for-youd.out.log"
    error_log_path var/"log/for-youd.err.log"
  end

  def caveats
    <<~EOS
      Install the agent skill (~/.agents/skills/for-you/SKILL.md):
        for-you skill install

      Start for-youd in the background (loopback 127.0.0.1:7719):
        brew services start for-you

      Or install the bundled LaunchAgent plist directly on macOS:
        mkdir -p ~/Library/LaunchAgents
        cp #{opt_pkgshare}/com.ferdousbhai.for-youd.plist ~/Library/LaunchAgents/
        launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.ferdousbhai.for-youd.plist

      Then run guided or non-interactive setup:
        for-you setup
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/for-you --version")
    assert_match version.to_s, shell_output("#{bin}/for-youd --version")
  end
end
