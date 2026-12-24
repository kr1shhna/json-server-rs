class JsonServerRs < Formula
  desc "Fake REST API from a JSON file, in one small fast binary"
  homepage "https://github.com/kr1shhna/json-server-rs"
  version "0.3.0"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.3.0/json-server-rs-v0.3.0-aarch64-apple-darwin.tar.gz"
      sha256 "63747b15e9a8989097b9a376fe53ab2706c088a6443a9e1b7e5f225130e876b8"
    end
    on_intel do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.3.0/json-server-rs-v0.3.0-x86_64-apple-darwin.tar.gz"
      sha256 "f3219bf77ffa8816830de896c4b4a654b246e5e615e9d6514b8b5928f6a9ba10"
    end
  end

  on_linux do
    on_intel do
      url "https://github.com/kr1shhna/json-server-rs/releases/download/v0.3.0/json-server-rs-v0.3.0-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "39ea9937ebe60e0782fe165d0831a05dc61074ff1c44d79653b4a23fcb4119a1"
    end
  end

  def install
    bin.install "json-server-rs"
  end

  test do
    assert_match "fake REST API", shell_output("#{bin}/json-server-rs --help")
  end
end
