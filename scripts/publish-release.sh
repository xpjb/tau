#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

version=$(python3 -c 'import tomllib; print(tomllib.load(open("crates/frontend/Cargo.toml", "rb"))["package"]["version"])')
data_dir=${CHAD_OPS_DATA:-/var/lib/chad-ops}
ops_bin=${CHAD_OPS_BIN:-/usr/local/bin/chad-ops}

test -x "$ops_bin" || { echo "Missing chad-ops binary at $ops_bin" >&2; exit 1; }

echo "Building Tau Beta v$version for Linux, Windows, and Android..."
cargo build --release --locked -p tau-frontend --bin tau --config net.git-fetch-with-cli=true
cargo xwin build --release --locked --target x86_64-pc-windows-msvc -p tau-frontend --bin tau --config net.git-fetch-with-cli=true
"$root/scripts/build-android.sh"

apk="$root/dist/Tau-Beta-$version-android-arm64-v8a.apk"
"$ops_bin" publish --data "$data_dir" --app tau --version "$version" \
    --target linux-x86_64 --entrypoint tau "$root/target/release/tau"
"$ops_bin" publish --data "$data_dir" --app tau --version "$version" \
    --target windows-x86_64 --entrypoint "Tau Beta.exe" "$root/target/x86_64-pc-windows-msvc/release/tau.exe"
"$ops_bin" publish --data "$data_dir" --app tau --version "$version" \
    --target android-arm64 --entrypoint "Tau-Beta-$version-android-arm64-v8a.apk" "$apk"

cat "$data_dir/releases/tau/latest.json"
