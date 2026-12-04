#!/usr/bin/env bash
# Build the webOS 4 native package with a 32-bit ARM soft-float GNU ABI and glibc 2.24.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
root="$here/.."
build="$here/target/webos-build"
out="${NIGHTJAR_WEBOS_OUT:-$here/target/webos}"
target=armv7-unknown-linux-gnueabi

for tool in rustup cargo zig cmake curl python3 ar readelf sha256sum patch; do
    command -v "$tool" >/dev/null || { echo "Build dependency missing: $tool" >&2; exit 1; }
done
rustup target list --installed | grep -qx "$target" || rustup target add "$target"
mkdir -p "$build"
cat > "$build/zig-cc" <<'WRAPPER'
#!/usr/bin/env bash
args=()
for arg in "$@"; do
    case "$arg" in
        --target=*|-march=*|-mfloat-abi=*|-mcpu=*) ;;
        *) args+=("$arg") ;;
    esac
done
exec zig cc -target arm-linux-gnueabi.2.24 -mcpu=cortex_a9 "${args[@]}"
WRAPPER
cat > "$build/zig-ar" <<'WRAPPER'
#!/usr/bin/env bash
exec zig ar "$@"
WRAPPER
chmod +x "$build/zig-cc" "$build/zig-ar"
export CC_armv7_unknown_linux_gnueabi="$build/zig-cc"
export AR_armv7_unknown_linux_gnueabi="$build/zig-ar"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABI_LINKER="$build/zig-cc"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABI_RUSTFLAGS="-C target-cpu=cortex-a9 -C target-feature=-neon,-soft-float"

fetch() {
    local url="$1" archive="$2" sha="$3"
    if [[ ! -f "$archive" ]]; then
        curl --retry 3 -fsSL "$url" -o "$archive.part"
        echo "$sha  $archive.part" | sha256sum -c -
        mv "$archive.part" "$archive"
    fi
    echo "$sha  $archive" | sha256sum -c -
}

sdl_path=./lib/libSDL2-2.0.so.0.3000.12
sdl_url=https://github.com/webosbrew/SDL-webOS/releases/download/release-2.30.12-webos.8/SDL2-2.30.12-webos.tar.gz
fetch "$sdl_url" "$build/sdl.tar.gz" 451e636e88d52bdec15f1702a6903f4024748eff2727edf425f5aabbf2508960
tar --no-same-owner -xzf "$build/sdl.tar.gz" -C "$build" "$sdl_path"

# The video-only Starfish build targets the same SDK as Moonlight TV.
ndk_url=https://github.com/openlgtv/buildroot-nc4/releases/download/webos-a38c582/arm-webos-linux-gnueabi_sdk-buildroot-x86_64.tar.gz
fetch "$ndk_url" "$build/ndk-a38c582.tar.gz" 04ad3311b48b4557a7002aef56ae2e167478e8e129f37daac04649bddf813616
ss4s_url=https://codeload.github.com/mariotaku/ss4s/tar.gz/9cbad6a97b951aaf8d957b84f14b652ddb3dd5d2
fetch "$ss4s_url" "$build/ss4s-9cbad6a.tar.gz" f549f74250689405321415c7415f70a22c69cab292b1ef58efcee308b02561b3
bash "$here/webos/native/ss4s/build-module.sh" "$build"
smp="$build/ss4s-smp-webos4.so"

mapping=https://raw.githubusercontent.com/mdqinc/SDL_GameControllerDB/e0e7f132d331019eea12ca1a9c4172f15de2fc22
fetch "$mapping/gamecontrollerdb.txt" "$build/controllers.txt" 0ed3f6b0d4eee170fb63e6ad6901bc6587418fbd5ba99a691284a7daeec7effb
fetch "$mapping/LICENSE" "$build/SDL_GameControllerDB-LICENSE.txt" 97f35b302b361680ec1e891e95d2d52097bb95abff361434916d99dc1305f127
{
    printf '# SDL_GameControllerDB: Linux mappings adapted for webOS
'
    sed -n 's/platform:Linux,/platform:webOS,/p' "$build/controllers.txt"
} > "$build/gamecontrollerdb.txt"

fetch https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz "$build/opus.tar.gz" 65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1
tar --no-same-owner -xzf "$build/opus.tar.gz" -C "$build"
cmake -S "$build/opus-1.5.2" -B "$build/opus" -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_SYSTEM_NAME=Linux -DCMAKE_SYSTEM_PROCESSOR=arm -DCMAKE_C_COMPILER="$build/zig-cc" \
    -DCMAKE_TRY_COMPILE_TARGET_TYPE=STATIC_LIBRARY -DBUILD_SHARED_LIBS=ON -DOPUS_FIXED_POINT=ON \
    -DOPUS_DISABLE_INTRINSICS=ON -DOPUS_BUILD_PROGRAMS=OFF -DOPUS_BUILD_TESTING=OFF
cmake --build "$build/opus" --parallel "${CARGO_BUILD_JOBS:-4}"

cargo build --locked --manifest-path "$here/Cargo.toml" -p nightjar-webos --release --target "$target" \
    --config 'profile.release.strip="symbols"'
binary="${CARGO_TARGET_DIR:-$here/target}/$target/release/webos-view"
sdl="$build/${sdl_path#./}"
opus="$build/opus/libopus.so.0"

for elf in "$binary" "$sdl" "$opus" "$smp"; do
    if ! readelf -h "$elf" | grep 'Machine:.*ARM' >/dev/null; then
        echo "Expected ARM ELF: $elf" >&2
        exit 1
    fi
    versions="$(readelf -V "$elf" | sed -n 's/.*Name: GLIBC_\([0-9.]*\) .*/\1/p' | sort -uV)"
    highest="$(printf '%s\n' "$versions" | tail -n 1)"
    if [[ -n "$highest" && "$(printf '%s\n' "$highest" 2.24 | sort -V | tail -n 1)" != 2.24 ]]; then
        echo "$elf requires glibc $highest; this TV has 2.24" >&2
        exit 1
    fi
done
if ! readelf -l "$binary" | grep 'Requesting program interpreter: /lib/ld-linux.so.3' >/dev/null; then
    echo "Unexpected ARM ELF interpreter" >&2
    exit 1
fi

version="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["version"])' "$here/webos/package/appinfo.json")"
python3 "$root/scripts/package-webos.py" --binary "$binary" --package-dir "$here/webos/package" \
    --version "$version" --out "$out" --sdl "$sdl" --lib "$opus" --lib "$smp" \
    --mapping "$build/gamecontrollerdb.txt" --notice "$build/SDL_GameControllerDB-LICENSE.txt" \
    --notice "$build/opus-1.5.2/COPYING" \
    --notice "$here/webos/native/ss4s/NOTICE" --notice "$here/webos/native/ss4s/LICENSE" \
    --notice "$here/webos/native/ss4s/GPL-3.0.txt"
