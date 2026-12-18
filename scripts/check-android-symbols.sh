#!/bin/sh
# Checks that the symbol files kept for a release APK belong to that APK:
# - the APK's libsynk_ffi.so is stripped and has the build id of the kept, unstripped copy, and the
#   kept copy has line tables;
# - the kept mapping.txt has the R8 map id that the APK's classes.dex records.
# Usage: check-android-symbols.sh <NDK llvm bin folder> <unzipped APK folder> <symbols folder>
set -eu

bin=$1
shipped="$2/lib/arm64-v8a/libsynk_ffi.so"
dex="$2/classes.dex"
kept="$3/libsynk_ffi.so"
mapping="$3/mapping.txt"

fail() {
    echo "check-android-symbols: $1" >&2
    exit 1
}

build_id() {
    "$bin/llvm-readelf" --notes "$1" | sed -n 's/^ *Build ID: *//p'
}

sections() {
    "$bin/llvm-readelf" --section-headers "$1"
}

shipped_id=$(build_id "$shipped")
kept_id=$(build_id "$kept")
[ -n "$shipped_id" ] || fail "the APK's libsynk_ffi.so has no build id"
[ "$shipped_id" = "$kept_id" ] || fail "the build ids differ: $shipped_id in the APK, ${kept_id:-none} kept"
if sections "$shipped" | grep -q '\.debug_'; then
    fail "the APK's libsynk_ffi.so is not stripped (is the NDK that app/build.gradle.kts names as ndkVersion installed?)"
fi
sections "$kept" | grep -q '\.debug_line' || fail "the kept libsynk_ffi.so has no line tables"

dex_id=$(grep -a -o '"pg-map-id":"[0-9a-f]*"' "$dex" | head -n 1 | cut -d '"' -f 4)
map_id=$(sed -n 's/^# pg_map_id: //p' "$mapping" | head -n 1)
[ -n "$dex_id" ] || fail "classes.dex records no R8 map id"
[ "$dex_id" = "$map_id" ] || fail "the R8 map ids differ: $dex_id in the APK, ${map_id:-none} in mapping.txt"

echo "Symbols match the APK: libsynk_ffi.so build id $shipped_id, R8 map id $map_id"
