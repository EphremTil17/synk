#!/bin/sh
# Runs the pinned ktlint CLI (rules in .editorconfig) on the Android app's Kotlin.
#
#   sh scripts/ktlint.sh             check every .kt and .kts file under crates/synk-android
#   sh scripts/ktlint.sh --format    rewrite them in place (the one-time reformat, or after a merge)
#   sh scripts/ktlint.sh <args>      any other ktlint arguments, run from the current folder
#
# ktlint is downloaded once into $SYNK_TOOLS_DIR (default: .toolchain/ in the repo) and checked
# against its SHA-256. It needs Java 11 or later: $JAVA_HOME, the repo's .toolchain/jdk21, or
# `java` on the PATH.
set -eu

KTLINT_VERSION=1.8.0
KTLINT_SHA256=a3fd620207d5c40da6ca789b95e7f823c54e854b7fade7f613e91096a3706d75
KTLINT_URL="https://github.com/ktlint/ktlint/releases/download/$KTLINT_VERSION/ktlint"

repo=$(CDPATH="" cd -- "$(dirname -- "$0")/.." && pwd)
tools=${SYNK_TOOLS_DIR:-$repo/.toolchain}
jar="$tools/ktlint-$KTLINT_VERSION/ktlint"

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d ' ' -f 1
    else
        shasum -a 256 "$1" | cut -d ' ' -f 1
    fi
}

if [ ! -f "$jar" ]; then
    echo "ktlint: downloading ktlint $KTLINT_VERSION into $tools (once)" >&2
    mkdir -p "$(dirname "$jar")"
    curl -fsSL --retry 3 -o "$jar.part" "$KTLINT_URL"
    if [ "$(sha256 "$jar.part")" != "$KTLINT_SHA256" ]; then
        rm -f "$jar.part"
        echo "ktlint: the download does not match its pinned SHA-256; not using it" >&2
        exit 1
    fi
    mv "$jar.part" "$jar"
fi

java=
if [ -n "${JAVA_HOME:-}" ] && [ -x "$JAVA_HOME/bin/java" ]; then
    java="$JAVA_HOME/bin/java"
else
    for candidate in "$repo"/.toolchain/jdk21/*/bin/java "$repo"/.toolchain/jdk21/*/bin/java.exe; do
        if [ -x "$candidate" ]; then
            java=$candidate
            break
        fi
    done
fi
if [ -z "$java" ]; then
    java=$(command -v java || true)
fi
if [ -z "$java" ]; then
    echo "ktlint: needs Java 11 or later; set JAVA_HOME or put java on the PATH" >&2
    exit 1
fi

case "${1:-}" in
    "" | --format)
        cd "$repo/crates/synk-android"
        if [ "${1:-}" = --format ]; then
            exec "$java" -jar "$jar" --relative --format "**/*.kt" "**/*.kts" "!**/build/**"
        fi
        exec "$java" -jar "$jar" --relative "**/*.kt" "**/*.kts" "!**/build/**"
        ;;
    *)
        exec "$java" -jar "$jar" "$@"
        ;;
esac
