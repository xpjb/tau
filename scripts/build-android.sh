#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
app="$root/crates/frontend"
cd "$root"
[[ $# == 0 ]] || { echo "Usage: $0" >&2; exit 2; }
cargo=/usr/local/bin/cargo
unset CARGO_TARGET_DIR
read -r version _ code < <(python3 scripts/beta-release.py meta)
start=$SECONDS
export CARGO_BUILD_JOBS=1 RAYON_NUM_THREADS=1
export JAVA_TOOL_OPTIONS="${JAVA_TOOL_OPTIONS:+$JAVA_TOOL_OPTIONS }-XX:ActiveProcessorCount=1"
sdk=${ANDROID_SDK_ROOT:-${ANDROID_HOME:-$HOME/android-sdk}}
ndk=${ANDROID_NDK_HOME:-$sdk/ndk/27.2.12479018}
tools=$sdk/build-tools/${ANDROID_BUILD_TOOLS_VERSION:-35.0.0}
llvm=$ndk/toolchains/llvm/prebuilt/linux-x86_64/bin
abi=${ANDROID_ABI:-arm64-v8a}
case "$abi" in
    arm64-v8a) triple=aarch64-linux-android; clang=aarch64-linux-android29-clang ;;
    x86_64) triple=x86_64-linux-android; clang=x86_64-linux-android29-clang ;;
    *) echo "Unsupported ABI: $abi (use arm64-v8a or x86_64)" >&2; exit 1 ;;
esac
target="$root/target"
out=$target/android/$abi
keystore=${ANDROID_KEYSTORE:-$HOME/.android/debug.keystore}
jar=$sdk/platforms/android-35/android.jar
output="$root/dist/Tau-Beta-$version-android-$abi.apk"
for tool in "$llvm/llvm-strip" "$llvm/$clang" "$tools/aapt2" "$tools/d8" "$tools/zipalign" "$tools/apksigner"; do
    test -x "$tool" || { echo "Missing Android build tool: $tool" >&2; exit 1; }
done
test -f "$jar" || { echo 'Install Android SDK platform 35' >&2; exit 1; }
test -f "$keystore" || { echo "Existing beta signing key required: $keystore" >&2; exit 1; }
python3 scripts/beta-release.py check-key
variable=${triple//-/_}
export "CC_$variable=$llvm/$clang" "AR_$variable=$llvm/llvm-ar"
printf '[android] build Tau Beta %s for %s\n' "$version" "$abi"

"$cargo" build --release --locked --target "$triple" -p tau-frontend --lib --target-dir "$target" \
    --config net.git-fetch-with-cli=true \
    --config "target.$triple.linker=\"$llvm/$clang\"" \
    --config "target.$triple.rustflags=[\"-C\", \"link-arg=-Wl,-z,max-page-size=16384\", \"-C\", \"link-arg=-Wl,-z,common-page-size=16384\"]"
mkdir -p "$out/classes" "$out/dex" "$root/dist"
cp "$target/$triple/release/libtau_frontend.so" "$out/libtau_frontend.so"
"$llvm/llvm-strip" --strip-unneeded "$out/libtau_frontend.so"
winit_android=$("$cargo" metadata --locked --format-version 1 --filter-platform "$triple" --config net.git-fetch-with-cli=true | python3 -c '
import json,sys
print(next(p["manifest_path"] for p in json.load(sys.stdin)["packages"] if p["name"] == "winit-android").rsplit("/",1)[0])
')
chad_java_dir=$winit_android/java
test -d "$chad_java_dir" || { echo "winit-android Java sources not found: $chad_java_dir" >&2; exit 1; }
mapfile -t chad_java_sources < <(find "$chad_java_dir" -name '*.java' | sort)
((${#chad_java_sources[@]} > 0)) || { echo "No winit-android Java sources found" >&2; exit 1; }
mapfile -t app_java_sources < <(find "$app/android/java" -name '*.java' | sort)
find "$out/classes" "$out/dex" -type f -delete
javac -encoding UTF-8 -source 8 -target 8 -Xlint:-options -classpath "$jar" \
    -d "$out/classes" "${chad_java_sources[@]}" "${app_java_sources[@]}"
mapfile -t classes < <(find "$out/classes" -name '*.class' | sort)
"$tools/d8" --release --min-api 29 --lib "$jar" --output "$out/dex" "${classes[@]}"
rm -f "$out/resources.zip" "$out/unsigned.apk" "$out/aligned.apk" \
    "$out/tau-frontend-$abi.apk" "$out/tau-frontend-$abi.apk.idsig"
"$tools/aapt2" compile --dir "$app/android/res" -o "$out/resources.zip"
"$tools/aapt2" link -I "$jar" --manifest "$app/android/AndroidManifest.xml" \
    -o "$out/unsigned.apk" "$out/resources.zip"
python3 - "$out/unsigned.apk" "$out/libtau_frontend.so" "$abi" "$out/dex/classes.dex" <<'PY'
import sys
import zipfile
with zipfile.ZipFile(sys.argv[1], 'a', compression=zipfile.ZIP_DEFLATED, compresslevel=9) as apk:
    apk.write(sys.argv[2], 'lib/' + sys.argv[3] + '/libtau_frontend.so')
    apk.write(sys.argv[4], 'classes.dex', compress_type=zipfile.ZIP_DEFLATED)
PY
"$tools/zipalign" -f -P 16 4 "$out/unsigned.apk" "$out/aligned.apk"
"$tools/apksigner" sign --ks "$keystore" --ks-key-alias androiddebugkey \
    --ks-pass pass:android --key-pass pass:android \
    --out "$out/tau-frontend-$abi.apk" "$out/aligned.apk"
"$tools/apksigner" verify --verbose "$out/tau-frontend-$abi.apk"
"$tools/zipalign" -c -P 16 4 "$out/tau-frontend-$abi.apk"
python3 scripts/beta-release.py android "$version" "$code" "$abi" >/dev/null
install -m 0600 "$out/tau-frontend-$abi.apk" "$output"
sha256sum "$output" > "$output.sha256"
printf '[android] complete in %dm%02ds\n' "$(((SECONDS-start)/60))" "$(((SECONDS-start)%60))"
ls -lh "$output" "$output.sha256"
