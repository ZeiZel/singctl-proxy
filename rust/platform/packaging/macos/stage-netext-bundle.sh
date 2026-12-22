#!/usr/bin/env bash
# Stage the optional native Rust Network Extension executable into
# com.singctl.proxy.netext.systemextension. This script NEVER signs anything;
# release tooling must codesign the bundle with ProxyExtension.entitlements,
# the Network Extension capability and the Apple Team ID before embedding via
# install-macos.sh --extension-bundle or singctl_platform::installer.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=../lib.sh
. "$SCRIPT_DIR/../lib.sh"

BINARY=""
DEST=""
VERSION="1.18.0-dev.0"
TEAM_ID=""

while [ "$#" -gt 0 ]; do
	case "$1" in
		--binary) BINARY="${2:-}"; shift 2 ;;
		--dest) DEST="${2:-}"; shift 2 ;;
		--version) VERSION="${2:-}"; shift 2 ;;
		--team-id) TEAM_ID="${2:-}"; shift 2 ;;
		-h|--help)
			echo "usage: $0 --binary PATH --dest DIR [--version VER] [--team-id TEAMID]"
			exit 0 ;;
		*) die "unknown argument: $1" ;;
	esac
done

[ -n "$BINARY" ] || die "--binary is required"
[ -n "$DEST" ] || die "--dest is required"
case "$VERSION" in ""|*[!0-9A-Za-z._-]*) die "invalid version: $VERSION" ;; esac
if [ -n "$TEAM_ID" ]; then
	case "$TEAM_ID" in *[!0-9A-Za-z]*) die "invalid team id: $TEAM_ID" ;; esac
	[ "${#TEAM_ID}" -le 64 ] || die "team id too long"
	MACH_SERVICE="${TEAM_ID}.com.singctl.proxy.netext"
else
	MACH_SERVICE="com.singctl.proxy.netext"
fi

case "$BINARY" in /*) ;; *) BINARY="$PWD/$BINARY" ;; esac
reject_symlink_components "$BINARY"
[ -f "$BINARY" ] && [ ! -L "$BINARY" ] && [ -x "$BINARY" ] || die "extension binary must be a regular executable file: $BINARY"
BINARY="$(cd "$(dirname "$BINARY")" && pwd -P)/$(basename "$BINARY")"
require_owner "$BINARY" "$(id -u)"

case "$DEST" in /*) ;; *) DEST="$PWD/$DEST" ;; esac
reject_symlink_components "$DEST"
if [ ! -d "$DEST" ]; then
	mkdir -p "$DEST" || die "cannot create destination: $DEST"
fi
[ -d "$DEST" ] && [ ! -L "$DEST" ] || die "destination must be a regular directory: $DEST"
require_owner "$DEST" "$(id -u)"
DEST="$(cd "$DEST" && pwd -P)"
OUT="$DEST/com.singctl.proxy.netext.systemextension"
if [ -e "$OUT" ] || [ -L "$OUT" ]; then
	die "refusing to overwrite existing extension bundle: $OUT"
fi
mkdir -p "$OUT/Contents/MacOS"
cp "$BINARY" "$OUT/Contents/MacOS/singctl-netext"
chmod 755 "$OUT/Contents/MacOS/singctl-netext"
sed -e "s|__VERSION__|$VERSION|g" -e "s|__MACH_SERVICE__|$MACH_SERVICE|g" \
	"$SCRIPT_DIR/netext-Info.plist.template" >"$OUT/Contents/Info.plist"
chmod 644 "$OUT/Contents/Info.plist"
cp "$SCRIPT_DIR/ProxyExtension.entitlements" "$DEST/ProxyExtension.entitlements"
chmod 644 "$DEST/ProxyExtension.entitlements"
grep -q "com.apple.networkextension.app-proxy" "$OUT/Contents/Info.plist" || die "staged Info.plist verification failed"
grep -q "SingctlTransparentProxyProvider" "$OUT/Contents/Info.plist" || die "staged provider class verification failed"
cmp -s "$BINARY" "$OUT/Contents/MacOS/singctl-netext" || die "staged binary verification failed"
echo "singctl: staged $OUT (UNSIGNED; sign with $DEST/ProxyExtension.entitlements before activation)"
