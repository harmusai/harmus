#!/usr/bin/env sh
# Fetch the OpenTUI native library for this platform and print the
# OPENTUI_LIB_DIR to export before building harmus-tui.
#
# Usage: eval "$(scripts/fetch-opentui-native.sh)"   (exports OPENTUI_LIB_DIR)
#        scripts/fetch-opentui-native.sh --print     (prints the path only)

set -eu

OPENTUI_VERSION="0.9.18"

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS-$ARCH" in
	Darwin-arm64) PLATFORM="darwin-arm64" ;;
	Darwin-x86_64 | Darwin-amd64) PLATFORM="darwin-x64" ;;
	Linux-x86_64 | Linux-amd64) PLATFORM="linux-x64" ;;
	Linux-aarch64 | Linux-arm64) PLATFORM="linux-arm64" ;;
	MINGW*-x86_64 | MSYS*-x86_64 | CYGWIN*-x86_64) PLATFORM="windows-x64" ;;
	MINGW*-aarch64 | MINGW*-arm64 | MSYS*-aarch64 | MSYS*-arm64 | CYGWIN*-aarch64 | CYGWIN*-arm64)
		PLATFORM="windows-arm64"
		;;
	*) echo "opentui-native: unsupported platform $OS-$ARCH" >&2; exit 1 ;;
esac

HERE="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$HERE/crates/opentui-native"
LIB="$DEST/lib"

extract_with_powershell() {
	src="$1"
	out="$2"
	case "$OS" in
		MINGW* | MSYS* | CYGWIN*)
			src="$(cygpath -m "$src")"
			out="$(cygpath -m "$out")"
			;;
	esac
	ps="$(command -v powershell.exe || command -v powershell)"
	"$ps" -NoProfile -NonInteractive -Command \
		"Expand-Archive -LiteralPath '$src' -DestinationPath '$out' -Force"
}

extract_zip() {
	zip="$1"
	dest="$2"
	case "$OS" in
		MINGW* | MSYS* | CYGWIN*)
			if command -v powershell.exe >/dev/null 2>&1 || command -v powershell >/dev/null 2>&1; then
				extract_with_powershell "$zip" "$dest"
				return
			fi
			;;
	esac
	if command -v unzip >/dev/null 2>&1; then
		unzip -oq "$zip" -d "$dest"
	elif command -v python3 >/dev/null 2>&1; then
		python3 -c 'import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' "$zip" "$dest"
	elif command -v python >/dev/null 2>&1; then
		python -c 'import sys, zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' "$zip" "$dest"
	elif command -v powershell.exe >/dev/null 2>&1 || command -v powershell >/dev/null 2>&1; then
		extract_with_powershell "$zip" "$dest"
	else
		echo "opentui-native: need unzip, PowerShell, or Python to extract $zip" >&2
		exit 1
	fi
}

if [ ! -f "$LIB/opentui.h" ]; then
	URL="https://github.com/anomalyco/opentui/releases/download/v${OPENTUI_VERSION}/opentui-native-v${OPENTUI_VERSION}-${PLATFORM}.zip"
	echo "fetch-opentui-native: downloading $URL" >&2
	mkdir -p "$LIB"
	TMP="$DEST/opentui-native.zip"
	curl -fsSL -o "$TMP" "$URL"
	extract_zip "$TMP" "$LIB"
	rm -f "$TMP"
fi

# Native cargo on Windows cannot read an MSYS path such as /d/a/..., so hand it a mixed path.
OUTPUT_DIR="$LIB"
case "$OS" in
	MINGW* | MSYS* | CYGWIN*)
		if command -v cygpath >/dev/null 2>&1; then
			OUTPUT_DIR="$(cygpath -m "$LIB")"
		fi
		;;
esac

case "${1:-}" in
	--print) echo "$OUTPUT_DIR" ;;
	*) echo "export OPENTUI_LIB_DIR=\"$OUTPUT_DIR\"" ;;
esac
