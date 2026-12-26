class JsonServerRs < Formula
  desc "Fake REST API from a JSON file, in one small fast binary"
  homepage "https://github.com/kr1shhna/json-server-rs"
  version "0.4.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.4.0/json-server-rs-v0.4.0-aarch64-apple-darwin.tar.gz"
      sha256 "c64c322873a907b81981f3a2de39f87548ef80f284561918bc63d307024dee57"
    end
    on_intel do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.4.0/json-server-rs-v0.4.0-x86_64-apple-darwin.tar.gz"
      sha256 "b10436b1563ccc6fff472cf1c1b3751b049472d1af1c903fd318af52c93511e1"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.4.0/json-server-rs-v0.4.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "5eea5302a28b43133ffe3374430e522b949e1d7eed7bb2a716da14fe73313397"
    end
  end

  def install
    bin.install "json-server-rs"
  end

  test do
    assert_match "fake REST API", shell_output("#{bin}/json-server-rs --help")
  end
end
