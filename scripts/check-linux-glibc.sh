#!/usr/bin/env sh
# Check that Linux release binaries run on the documented glibc baseline and
# that they do not pick up unexpected shared-library dependencies.
#
# Usage: scripts/check-linux-glibc.sh <binary>...
# Override the baseline with HARMUS_GLIBC_BASELINE (default: 2.31).

set -eu

BASELINE="${HARMUS_GLIBC_BASELINE:-2.31}"
STATUS=0

if [ "$#" -eq 0 ]; then
        echo "usage: $0 <binary>..." >&2
        exit 2
fi

if ! command -v readelf >/dev/null 2>&1; then
        echo "check-linux-glibc: readelf not found (install binutils)" >&2
        exit 2
fi

for BINARY in "$@"; do
        if [ ! -f "$BINARY" ]; then
                echo "check-linux-glibc: missing $BINARY" >&2
                STATUS=1
                continue
        fi

        MAX="$(readelf -V "$BINARY" 2>/dev/null \
                | sed -n 's/.*Name: GLIBC_\([0-9][0-9.]*\).*/\1/p' \
                | sort -Vu \
                | tail -n 1)"
        if [ -z "$MAX" ]; then
                echo "check-linux-glibc: $BINARY has no GLIBC symbol versions" >&2
                STATUS=1
                continue
        fi
        NEWEST="$(printf '%s\n%s\n' "$BASELINE" "$MAX" | sort -Vu | tail -n 1)"
        if [ "$NEWEST" != "$BASELINE" ]; then
                echo "check-linux-glibc: $BINARY needs GLIBC_$MAX (baseline $BASELINE)" >&2
                STATUS=1
        else
                echo "check-linux-glibc: $BINARY max GLIBC_$MAX (baseline $BASELINE)"
        fi

        DEPENDENCIES="$(readelf -d "$BINARY" | sed -n 's/.*Shared library: \[\(.*\)\]/\1/p')"
        UNEXPECTED=0
        for LIB in $DEPENDENCIES; do
                case "$LIB" in
                        libc.so.6 | libm.so.6 | libdl.so.2 | libpthread.so.0 | \
                        librt.so.1 | libgcc_s.so.1 | ld-linux-*.so.*) ;;
                        *)
                                echo "check-linux-glibc: $BINARY links unexpected library $LIB" >&2
                                UNEXPECTED=1
                                STATUS=1
                                ;;
                esac
        done
        if [ "$UNEXPECTED" -eq 0 ]; then
                echo "check-linux-glibc: $BINARY depends on $(echo $DEPENDENCIES)"
        fi
done

exit "$STATUS"
