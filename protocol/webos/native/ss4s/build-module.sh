#!/usr/bin/env bash
# Build the webOS 4 variant of SS4S against the same ARM ABI as Moonlight TV.
set -euo pipefail
build=$1
here="$(cd "$(dirname "$0")" && pwd)"
sdk=arm-webos-linux-gnueabi_sdk-buildroot
target=arm-webos-linux-gnueabi
usr="$sdk/$target/sysroot/usr"
cxx="$sdk/$target/include/c++/14.2.0"
rev=9cbad6a97b951aaf8d957b84f14b652ddb3dd5d2
cd "$build"
# Only SDK headers and target import libraries enter the build. The firmware supplies the DSOs.
if [[ ! -f ndk-a38c582.ready ]]; then
    tar --no-same-owner -xzf ndk-a38c582.tar.gz --wildcards "$cxx" "$usr/include/pbnjson*" "$usr/include/glib-2.0" \
        "$usr/lib/glib-2.0" "$usr/include/appswitching-control-block" "$usr/include/starfish-media-pipeline" \
        "$usr/include/boost" "$usr/lib/libstdc++.so*" "$usr/lib/libAcbAPI.so*" "$usr/lib/libglib-2.0.so*" \
        "$usr/lib/libpbnjson_c.so*" "$usr/lib/libplayerAPIs.so*"
    touch ndk-a38c582.ready
fi
tar --no-same-owner -xzf ss4s-9cbad6a.tar.gz
src="ss4s-$rev"
patch --batch -d "$src" -p1 < "$here/video-only.patch"
smp="$src/modules/webos/smp"
utils="$src/modules/webos/utils"
obj="$build/smp-objects"
mkdir -p "$obj"
cc=(zig cc -target arm-linux-gnueabi.2.24 -mcpu=cortex_a9 -fPIC -Os -fvisibility=hidden)
inc=(-I"$src/include" -I"$src/modules/interface/include" -I"$utils" -I"$smp/wrapper" -I"$usr/include" -I"$usr/include/glib-2.0"
     -I"$usr/lib/glib-2.0/include" -I"$usr/include/appswitching-control-block")
defs=(-D_GNU_SOURCE -DSS4S_JAIL_CHECK=1 '-DSS4S_MODULE_NAME="smp-webos4"'
      -DSS4S_MODULE_ENTRY=SS4S_ModuleOpen_SMP_WEBOS4 -DSS4S_MODULE_CHECK=SS4S_ModuleCheck_SMP_WEBOS4)
for file in "$smp"/src/{smp_module,smp_player,smp_video,smp_audio,smp_resource_acb,pbnjson_compat}.c "$utils/jail_check.c"; do
    "${cc[@]}" "${inc[@]}" "${defs[@]}" -c "$file" -o "$obj/$(basename "${file%.c}").o"
done
# Zig exposes newer glibc headers even when targeting 2.24. Use libstdc++'s
# own gthread fallback, as it would with a 2.24-only sysroot.
mkdir -p "$obj/include/ext"
sed 's@__has_include(<sys/single_threaded.h>)@0@g' "$cxx/ext/atomicity.h" > "$obj/include/ext/atomicity.h"
"${cc[@]}" -I"$obj/include" -x c++ -std=c++11 -nostdinc++ -I"$cxx" -I"$cxx/$target" \
    -I"$usr/include" -I"$usr/include/starfish-media-pipeline" -c "$smp/wrapper/StarfishMediaAPIs_C.cpp" -o "$obj/wrapper.o"
"${cc[@]}" -shared -Wl,-z,defs -Wl,-soname,ss4s-smp-webos4.so "$obj"/*.o \
    -L"$usr/lib" -lplayerAPIs -lAcbAPI -lpbnjson_c -lglib-2.0 "$usr/lib/libstdc++.so.6" -ldl -lpthread -lrt -o ss4s-smp-webos4.so
