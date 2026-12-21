class JsonServerRs < Formula
  desc "Full fake REST API from a JSON file, in one small fast binary"
  homepage "https://github.com/kr1shhna/json-server-rs"
  version "0.2.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.2.0/json-server-rs-v0.2.0-aarch64-apple-darwin.tar.gz"
      sha256 "23a711c99b8da7305bebe28a242fd22b1a37c6a6a14f6b4722544cc868d8203f"
    end
    on_intel do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.2.0/json-server-rs-v0.2.0-x86_64-apple-darwin.tar.gz"
      sha256 "f73478a9535539d640732659bc8a80cebe11ba8d419d50fcb4329f7727e529d2"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.2.0/json-server-rs-v0.2.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "dfab45a048d31015c4f239a5fd60ac3cd58a08dbfc192c1df108119dbeab9f82"
    end
  end

  def install
    bin.install "json-server-rs"
  end

  test do
    assert_match "fake REST API", shell_output("#{bin}/json-server-rs --help")
  end
end
