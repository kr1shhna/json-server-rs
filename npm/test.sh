#!/usr/bin/env bash
# Packs the npm package around a locally built binary, installs it, and uses it.
# Usage: cargo build && npm/test.sh
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
pid=
cleanup() {
  if [ -n "$pid" ]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  cd / # Windows can't delete the current folder
  rm -rf "$tmp"
}
trap cleanup EXIT

target=$(rustc -vV | sed -n 's/^host: //p' | tr -d '\r')
exe=json-server-rs
case "$target" in *windows*) exe=json-server-rs.exe ;; esac

mkdir -p "$tmp/pkg/bin/$target" "$tmp/app"
cp "$root/npm/package.json" "$root/npm/launcher.js" "$tmp/pkg/"
cp "$root/target/debug/$exe" "$tmp/pkg/bin/$target/"
cd "$tmp/app"
tarball=$(cd "$tmp/pkg" && npm pack --silent)
npm init -y >/dev/null
npm install --silent --no-audit --no-fund "../pkg/$tarball"

echo '{"posts":[{"id":1,"title":"hello"}]}' > db.json
# The wrapper must forward the flag and preserve the native CLI's stdout.
expected=$("$root/target/debug/$exe" --version)
actual=$(npx --no-install json-server-rs --version)
if [[ -z "$expected" || "$actual" != "$expected" ]]; then
  printf 'Expected version output "%s", got "%s"\n' "$expected" "$actual" >&2
  exit 1
fi
if npx --no-install json-server-rs missing.json 2>/dev/null; then echo "a missing file must fail"; exit 1; fi

port=39471
node node_modules/json-server-rs/launcher.js --watch db.json --port $port &
pid=$!
for _ in $(seq 1 40); do curl -sf "localhost:$port/posts/1" >/dev/null && break; sleep 0.25; done
curl -sf "localhost:$port/posts/1" | grep -q hello
curl -sf -X POST "localhost:$port/posts" -H 'content-type: application/json' -d '{"title":"new"}' >/dev/null
case "$target" in
  *windows*) curl -sf "localhost:$port/posts/2" | grep -q new ;; # no SIGTERM to test with here
  *)
    kill -TERM "$pid" # straight away, before the 250 ms save: shutdown must still write the file
    wait "$pid" || true
    pid=
    grep -q new db.json
    ;;
esac
echo "npm package works"
