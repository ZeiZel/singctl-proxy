#!/usr/bin/env bash
#
# release-macos.sh — one command that produces a complete, self-consistent macOS
# release: the CLI/daemon binary, the SwiftUI app with its embedded system
# extension, and the signed .pkg/.dmg installers in dist/.
#
# It exists because the pieces are built by three different toolchains that each
# carry their own version number, and nothing used to check they agree — a
# release shipped as "1.5.0" once contained a 1.4.1 app bundle. Every step here
# ends in a verification pass that fails loudly on that class of mistake.
#
#   scripts/release-macos.sh 1.5.0
#   scripts/release-macos.sh 1.5.0 --skip-app   # reuse the app built last time
#   scripts/release-macos.sh 1.5.0 --unsigned-installer
#
# --unsigned-installer leaves the .pkg unsigned. Signing it needs Apple's
# timestamp authority (timestamp.apple.com), which the corporate network here
# blocks — productsign then dies with "The timestamp service is not available
# (-67885)" after the rest of the release has already built fine.
#
# Signing identities are auto-detected from the login keychain; override with
# CODESIGN_IDENTITY / INSTALLER_IDENTITY. Notarization runs only when
# NOTARY_PROFILE (an `xcrun notarytool store-credentials` profile) is set —
# without it the artifacts are signed but not notarized, which Gatekeeper warns
# about on machines other than the build host.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

[ "$(uname -s)" = "Darwin" ] || { echo "error: macOS only" >&2; exit 1; }

VERSION="${1:-}"
[ -n "$VERSION" ] || {
	echo "usage: $0 <version> [--skip-app]   (e.g. $0 1.5.0)" >&2; exit 2; }
shift

SKIP_APP=0
SIGN_INSTALLER=1
for arg in "$@"; do
	case "$arg" in
		--skip-app) SKIP_APP=1 ;;
		--unsigned-installer) SIGN_INSTALLER=0 ;;
		*) echo "error: unknown argument '$arg'" >&2; exit 2 ;;
	esac
done

die() { echo "error: $*" >&2; exit 1; }
step() { echo; echo "════ $* ════"; }
is_universal() {
	if [ -f "$1" ] && lipo -archs "$1" 2>/dev/null | python3 -c 'import sys; a=set(sys.stdin.read().split()); raise SystemExit(0 if {"arm64","x86_64"} <= a else 1)'; then
		echo yes
	else
		echo no
	fi
}

# --- 0. Prerequisites -------------------------------------------------------
step "prerequisites"
command -v go >/dev/null || die "go not found"
command -v lipo >/dev/null || die "lipo not found (install Xcode command line tools)"
if [ "$SKIP_APP" = "0" ]; then
	command -v xcodegen >/dev/null || die "xcodegen not found (brew install xcodegen)"
	command -v xcodebuild >/dev/null || die "xcodebuild not found (install Xcode)"
fi

# Auto-detect the Developer ID identities. `find-identity -p codesigning` hides
# the Installer certificate (it is not a codesigning cert), so query unfiltered.
find_identity() {
	security find-identity -v 2>/dev/null \
		| sed -n "s/.*\"\($1: [^\"]*\)\".*/\1/p" | head -1
}
: "${CODESIGN_IDENTITY:=$(find_identity 'Developer ID Application')}"
if [ "$SIGN_INSTALLER" = "1" ]; then
	: "${INSTALLER_IDENTITY:=$(find_identity 'Developer ID Installer')}"
else
	INSTALLER_IDENTITY=""
fi
[ -n "$CODESIGN_IDENTITY" ] || echo "warning: no Developer ID Application identity — CLI will be unsigned" >&2
[ -n "$INSTALLER_IDENTITY" ] || echo "warning: .pkg will be UNSIGNED (Gatekeeper will object on other machines)" >&2
echo "app/CLI signing : ${CODESIGN_IDENTITY:-<none>}"
echo "installer signing: ${INSTALLER_IDENTITY:-<none>}"
echo "notarization     : ${NOTARY_PROFILE:-<skipped, NOTARY_PROFILE unset>}"

# --- 1. Version -------------------------------------------------------------
step "version -> $VERSION"
"$REPO_ROOT/scripts/set-version.sh" "$VERSION"

# --- 2. CLI / daemon (universal) -------------------------------------------
# VERSION is passed explicitly: the Makefile otherwise derives it from
# `git describe`, which yields something like "782b7d7-dirty" in an untagged or
# dirty tree and would stamp that into `singctl --version`. Build both CGO
# slices with the shipping tags, then lipo them BEFORE any signing/packaging so
# the staged CLI is a single universal arm64+x86_64 binary.
step "build universal CLI (arm64 + amd64 slices, lipo)"
make build-macos VERSION="$VERSION"
UNIVERSAL_CLI="$REPO_ROOT/bin/singctl-universal"
lipo -create \
	"$REPO_ROOT/bin/singctl-darwin-arm64" \
	"$REPO_ROOT/bin/singctl-darwin-amd64" \
	-output "$UNIVERSAL_CLI"
chmod 0755 "$UNIVERSAL_CLI"
if [ "$(is_universal "$UNIVERSAL_CLI")" != "yes" ]; then
	die "lipo did not produce a universal arm64+x86_64 CLI"
fi

# --- 3. App + embedded system extension ------------------------------------
if [ "$SKIP_APP" = "1" ]; then
	step "skip app build (--skip-app)"
else
	step "build Singctl.app"
	make app-macos
fi

# --- 4. Installers ----------------------------------------------------------
step "build installers (dist/)"
CODESIGN_IDENTITY="$CODESIGN_IDENTITY" \
INSTALLER_IDENTITY="$INSTALLER_IDENTITY" \
NOTARY_PROFILE="${NOTARY_PROFILE:-}" \
	make pkg-macos PKG_VERSION="$VERSION" CLI_BIN="$UNIVERSAL_CLI"

# --- 5. Verify --------------------------------------------------------------
# Everything below re-reads the artifacts on disk. It must never trust what the
# build steps printed.
step "verify"
# Everything below re-reads the artifacts on disk. It must never trust what the
# build steps printed. Both slices of every shipped Mach-O are inspected: the
# universal CLI is lipo-thinned per architecture so `go version -m` reads real
# per-slice build metadata, linker version, tags and XHTTP support.
APP="$REPO_ROOT/macos/Singctl/build/Build/Products/Release/Singctl.app"
PKG="$REPO_ROOT/dist/singctl-${VERSION}.pkg"
DMG="$REPO_ROOT/dist/singctl-${VERSION}.dmg"
WORK_TMP="$(mktemp -d)"
trap 'rm -rf "$WORK_TMP"' EXIT
fail=0
check() { # check <description> <actual> <expected>
	if [ "$2" = "$3" ]; then
		printf '  ok   %-40s %s\n' "$1" "$2"
	else
		printf '  FAIL %-40s %s (want %s)\n' "$1" "$2" "$3"
		fail=1
	fi
}
verify_go_binary_slices() { # verify_go_binary_slices <label> <binary>
	label="$1"
	bin="$2"
	check "$label universal (arm64+x86_64)" "$(is_universal "$bin")" "yes"
	for arch in arm64 x86_64; do
		thin="$WORK_TMP/$(printf '%s-%s' "$label" "$arch" | tr ' /' '__')"
		if ! lipo -thin "$arch" "$bin" -output "$thin" >/dev/null 2>&1; then
			check "$label [$arch] lipo thin" "no" "yes"
			continue
		fi
		check "$label [$arch] Go metadata" "$(go version -m "$thin" 2>/dev/null | python3 -c 'import sys; print("yes" if ": go1" in sys.stdin.readline() else "no")')" "yes"
		check "$label [$arch] linker version" "$(go version -m "$thin" 2>/dev/null | python3 "$REPO_ROOT/scripts/read-linker-version.py")" "$VERSION"
		# Protocol support is gated by sing-box build tags, and getting one wrong is
		# invisible until a user's key fails: read them back from each thin slice.
		shipped_tags="$(go version -m "$thin" 2>/dev/null | sed -n 's/.*build[[:space:]]*-tags=//p' | head -1)"
		for tag in singbox with_utls with_clash_api with_quic with_wireguard with_gvisor; do
			case ",$shipped_tags," in
				*",$tag,"*) present=yes ;;
				*) present=no ;;
			esac
			check "$label [$arch] build tag $tag" "$present" "yes"
		done
		# Substring, not an anchored match: the outbound type name is embedded in a
		# larger string constant. Counted rather than `grep -q`, because grep -q
		# closes the pipe early, `strings` dies of SIGPIPE and `set -o pipefail`
		# then reports the whole pipeline as failed even on a match.
		xhttp_hits="$(strings "$thin" 2>/dev/null | grep -c 'vless-xhttp' || true)"
		check "$label [$arch] XHTTP support" \
			"$([ "${xhttp_hits:-0}" -gt 0 ] && echo yes || echo no)" "yes"
	done
}

verify_go_binary_slices "CLI" "$UNIVERSAL_CLI"
check "Singctl.app version" \
	"$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP/Contents/Info.plist" 2>/dev/null)" \
	"$VERSION"
check "ProxyExtension version" \
	"$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' \
		"$APP/Contents/Library/SystemExtensions/ProxyExtension.systemextension/Contents/Info.plist" 2>/dev/null)" \
	"$VERSION"
# The icon keys have been lost before to a PlistBuddy rewrite of Info.plist;
# an app that installs without an icon is easy to miss and hard to explain.
check "Singctl.app has an icon" \
	"$([ -f "$APP/Contents/Resources/AppIcon.icns" ] && echo yes || echo no)" "yes"
check "Singctl.app executable universal" \
	"$(is_universal "$APP/Contents/MacOS/Singctl")" "yes"
check "ProxyExtension executable universal" \
	"$(is_universal "$APP/Contents/Library/SystemExtensions/ProxyExtension.systemextension/Contents/MacOS/ProxyExtension")" "yes"

# The installer is what the user actually runs, so verify what is INSIDE it
# rather than the build outputs it was assembled from — that is exactly how a
# 1.5.0 .pkg containing a 1.4.1 app got shipped.
EXPAND_DIR="$WORK_TMP/pkg"
if pkgutil --expand-full "$PKG" "$EXPAND_DIR" >/dev/null 2>&1; then
	SHIPPED_CLI="$(find "$EXPAND_DIR" -path '*usr/local/bin/singctl' -type f 2>/dev/null | head -1)"
	SHIPPED_APP_PLIST="$(find "$EXPAND_DIR" -path '*Singctl.app/Contents/Info.plist' -type f 2>/dev/null | head -1)"
	SHIPPED_APP_EXEC="$(find "$EXPAND_DIR" -path '*Singctl.app/Contents/MacOS/Singctl' -type f 2>/dev/null | head -1)"
	SHIPPED_EXT_EXEC="$(find "$EXPAND_DIR" -path '*ProxyExtension.systemextension/Contents/MacOS/ProxyExtension' -type f 2>/dev/null | head -1)"
	verify_go_binary_slices "CLI inside .pkg" "$SHIPPED_CLI"
	check "app inside the .pkg" \
		"$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$SHIPPED_APP_PLIST" 2>/dev/null)" \
		"$VERSION"
	check "app executable inside .pkg universal" "$(is_universal "$SHIPPED_APP_EXEC")" "yes"
	check "extension executable inside .pkg universal" "$(is_universal "$SHIPPED_EXT_EXEC")" "yes"

	# Only the generic rules template ships (personal rules are user-owned and
	# must never land in a package): the template must be present, and a
	# personal singctl-proxy-rules.ini must not.
	shipped_template="$(find "$EXPAND_DIR" -path '*usr/local/share/singctl/singctl-proxy-rules.example.ini' -type f 2>/dev/null | head -1)"
	check "rules template shipped" "$([ -n "$shipped_template" ] && echo yes || echo no)" "yes"
	shipped_personal="$(find "$EXPAND_DIR" -name 'singctl-proxy-rules.ini' -type f 2>/dev/null | head -1)"
	check "personal rules not shipped" "$([ -z "$shipped_personal" ] && echo yes || echo no)" "yes"
else
	printf '  FAIL %-40s could not expand the package\n' "inspect .pkg contents"
	fail=1
fi

for artifact in "$PKG" "$DMG"; do
	check "$(basename "$artifact") exists" "$([ -f "$artifact" ] && echo yes || echo no)" "yes"
done
if [ -n "$INSTALLER_IDENTITY" ]; then
	check ".pkg signature" \
		"$(pkgutil --check-signature "$PKG" 2>/dev/null | sed -n 's/^   Status: //p')" \
		"signed by a developer certificate issued by Apple for distribution"
fi

[ "$fail" = "0" ] || die "verification failed — do NOT ship these artifacts"

step "done"
echo "  $PKG"
echo "  $DMG"
echo
echo "The .pkg installs the app + CLI and STARTS the daemon (postinstall runs"
echo "launchctl bootstrap). To install without starting it:"
echo "  sudo installer -pkg \"$PKG\" -target /"
echo "  sudo launchctl bootout system /Library/LaunchDaemons/com.singctl.proxy.plist"
