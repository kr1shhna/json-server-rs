class JsonServerRs < Formula
  desc "Full fake REST API from a JSON file, in one small fast binary"
  homepage "https://github.com/kr1shhna/json-server-rs"
  version "0.1.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.1.0/json-server-rs-v0.1.0-aarch64-apple-darwin.tar.gz"
      sha256 "ba8f960591b71ad9ee2cf4161db599d4d7a1e0d45d7f27fa94c4c77a9de38f49"
    end
    on_intel do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.1.0/json-server-rs-v0.1.0-x86_64-apple-darwin.tar.gz"
      sha256 "0f257fe999ac494c2c577b749b34a0255db35488f1922fc0cffb9cfdcb2d9a57"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.1.0/json-server-rs-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "0169d1da249431bf60c25b007317ccd1401ab2328d430c7daec4c2174055f38d"
    end
  end

  def install
    bin.install "json-server-rs"
  end

  test do
    assert_match "fake REST API", shell_output("#{bin}/json-server-rs --help")
  end
end
