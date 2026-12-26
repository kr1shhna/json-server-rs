#!/usr/bin/env node
// Runs the prebuilt binary for this platform. release.yml puts the binaries in bin/.
const { spawn } = require("node:child_process");
const path = require("node:path");

const BINARIES = {
  "linux-x64": "x86_64-unknown-linux-gnu/json-server-rs",
  "darwin-arm64": "aarch64-apple-darwin/json-server-rs",
  "darwin-x64": "x86_64-apple-darwin/json-server-rs",
  "win32-x64": "x86_64-pc-windows-msvc/json-server-rs.exe",
  "win32-arm64": "x86_64-pc-windows-msvc/json-server-rs.exe", // Windows on ARM emulates x64
};

function fail(reason) {
  console.error(`json-server-rs: ${reason}\nWith Rust installed, this builds it for your system: cargo install json-server-rs`);
  process.exit(1);
}

const platform = `${process.platform}-${process.arch}`;
if (!BINARIES[platform]) fail(`no prebuilt binary for ${platform}.`);

const child = spawn(path.join(__dirname, "bin", BINARIES[platform]), process.argv.slice(2), { stdio: "inherit" });
child.on("error", (e) => fail(`could not start the ${platform} binary (${e.message}).${process.platform === "linux" ? " Alpine Linux is not supported." : ""}`));
child.on("exit", (code) => process.exit(code ?? 1));

// Stay alive until the server has saved pending writes, which it does on SIGINT.
// On Windows the console already sends Ctrl+C to the server, and kill() would end it without saving.
for (const signal of ["SIGINT", "SIGTERM"]) {
  process.on(signal, () => {
    if (process.platform !== "win32") child.kill("SIGINT");
  });
}
