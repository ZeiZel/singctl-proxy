#!/usr/bin/env bash
# Portable packaging helper for a per-user macOS layout. The canonical
# transactional installer (lock, crash journal, rollback, state verification)
# is singctl_platform::installer; this script mirrors the same safe layout for
# release/packaging steps, requires no root, refuses symlinked parents and
# wrong owners, preserves modified/unmanaged files, and can optionally embed a
# prebuilt com.singctl.proxy.netext.systemextension bundle. It never signs the
# extension and never enables startup automatically.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "$SCRIPT_DIR/lib.sh"

ROOT="${HOME:-}"
SOURCE=""
CONFIG_DIR=""
VERSION="1.18.0-dev.0"
EXTENSION_BUNDLE=""
ACTION="install"

while [ "$#" -gt 0 ]; do
	case "$1" in
		--root) ROOT="${2:-}"; shift 2 ;;
		--source) SOURCE="${2:-}"; shift 2 ;;
		--config-dir) CONFIG_DIR="${2:-}"; shift 2 ;;
		--version) VERSION="${2:-}"; shift 2 ;;
		--extension-bundle) EXTENSION_BUNDLE="${2:-}"; shift 2 ;;
		--uninstall) ACTION="uninstall"; shift ;;
		-h|--help)
			echo "usage: $0 [--root DIR] [--source BINARY] [--config-dir DIR] [--version VER] [--extension-bundle DIR] [--uninstall]"
			exit 0 ;;
		*) die "unknown argument: $1" ;;
	esac
done

case "$ROOT" in /*) ;; *) die "--root must be an absolute path" ;; esac
reject_symlink_components "$ROOT"
[ -d "$ROOT" ] || die "root must already exist and be owned by the installing user: $ROOT"
ROOT="$(cd "$ROOT" && pwd -P)"
reject_symlink_components "$ROOT"
require_owner "$ROOT" "$(id -u)"
[ -n "$CONFIG_DIR" ] || CONFIG_DIR="$ROOT/.config/singctl"
case "$CONFIG_DIR" in /*) ;; *) die "--config-dir must be absolute" ;; esac
reject_symlink_components "$CONFIG_DIR"
if [ ! -e "$CONFIG_DIR" ]; then
	mkdir -p "$CONFIG_DIR" || die "cannot create config directory: $CONFIG_DIR"
	chmod 700 "$CONFIG_DIR" 2>/dev/null || true
fi
[ -d "$CONFIG_DIR" ] && [ ! -L "$CONFIG_DIR" ] || die "config dir is not a regular directory: $CONFIG_DIR"
require_owner "$CONFIG_DIR" "$(id -u)"
CONFIG_DIR="$(cd "$CONFIG_DIR" && pwd -P)"
MANIFEST="$CONFIG_DIR/install-shell-manifest.tsv"
APP_REL="Applications/Singctl.app"
EXT_REL="$APP_REL/Contents/Library/SystemExtensions/com.singctl.proxy.netext.systemextension"
LINK_REL=".local/bin/singctl"
APP="$ROOT/$APP_REL"
LINK="$ROOT/$LINK_REL"

uninstall() {
	[ -f "$MANIFEST" ] || die "no shell install manifest at $MANIFEST; refusing to remove unverified files"
	reject_symlink_components "$ROOT/Applications"
	reject_symlink_components "$ROOT/.local/bin"
	validate_shell_manifest "$ROOT" "$MANIFEST" "uninstall"
	local lines=()
	local line kind rel _ path
	while IFS= read -r line || [ -n "$line" ]; do
		[ -n "$line" ] || continue
		lines+=("$line")
	done <"$MANIFEST"
	for ((i=${#lines[@]}-1; i>=0; i--)); do
		IFS=$'\t' read -r kind rel _ <<<"${lines[$i]}"
		case "$rel" in /*|*..*) die "unsafe manifest path: $rel" ;; esac
		path="$ROOT/$rel"
		case "$kind" in
			app) reject_symlink_components "$path"; rm -rf -- "$path" ;;
			link)
				reject_symlink_components "$(dirname "$path")"
				[ -L "$path" ] || die "refusing uninstall: $path is no longer a symlink"
				rm -f -- "$path"
				;;
			extfile) : ;;
			file)
				reject_symlink_components "$(dirname "$path")"
				[ -f "$path" ] && [ ! -L "$path" ] || die "refusing uninstall: $path is no longer a file"
				rm -f -- "$path"
				;;
			*) die "unknown manifest kind: $kind" ;;
		esac
	done
	require_owner "$MANIFEST" "$(id -u)"
	rm -f -- "$MANIFEST"
	echo "singctl: removed shell-installed files; user profiles in $CONFIG_DIR preserved"
}

if [ "$ACTION" = "uninstall" ]; then
	uninstall
	exit 0
fi

[ -n "$SOURCE" ] || die "--source BINARY is required"
case "$SOURCE" in /*) ;; *) SOURCE="$PWD/$SOURCE" ;; esac
reject_symlink_components "$SOURCE"
[ -f "$SOURCE" ] && [ ! -L "$SOURCE" ] && [ -x "$SOURCE" ] || die "source binary must be a regular executable, non-symlink file: $SOURCE"
SOURCE="$(cd "$(dirname "$SOURCE")" && pwd -P)/$(basename "$SOURCE")"
require_owner "$SOURCE" "$(id -u)"
case "$VERSION" in ""|*[!0-9A-Za-z._-]*) die "invalid version: $VERSION" ;; esac

if [ -n "$EXTENSION_BUNDLE" ]; then
	case "$EXTENSION_BUNDLE" in /*) ;; *) die "--extension-bundle must be absolute" ;; esac
	reject_symlink_components "$EXTENSION_BUNDLE"
	validate_extension_bundle_dir "$EXTENSION_BUNDLE"
	EXTENSION_BUNDLE="$(cd "$(dirname "$EXTENSION_BUNDLE")" && pwd -P)/$(basename "$EXTENSION_BUNDLE")"
fi

# Validate target parents before reading/replacing anything.
APP_PARENT="$ROOT/Applications"
LINK_PARENT="$ROOT/.local/bin"
reject_symlink_components "$APP_PARENT"
reject_symlink_components "$LINK_PARENT"

# Refuse to overwrite unmanaged or user-modified existing installs.
if [ -f "$MANIFEST" ]; then
	validate_shell_manifest "$ROOT" "$MANIFEST" "install"
else
	[ ! -e "$APP" ] && [ ! -L "$APP" ] || die "refusing to replace existing unmanaged app: $APP"
	[ ! -e "$LINK" ] && [ ! -L "$LINK" ] || die "refusing to replace existing unmanaged CLI path: $LINK"
fi

STAGE="$ROOT/.singctl-shell-stage.$$"
BACKUP="$ROOT/.singctl-shell-backup.$$"
COMMITTED=0
HAD_APP=0
HAD_LINK=0
HAD_MANIFEST=0
mkdir -m 700 "$STAGE" "$BACKUP"
ensure_owned_dir "$ROOT" "$APP_PARENT" 755
ensure_owned_dir "$ROOT" "$LINK_PARENT" 755
[ -e "$APP" ] || [ -L "$APP" ] && HAD_APP=1 || true
[ -e "$LINK" ] || [ -L "$LINK" ] && HAD_LINK=1 || true
[ -f "$MANIFEST" ] && HAD_MANIFEST=1 || true
if [ "$HAD_MANIFEST" = 1 ]; then cp -p "$MANIFEST" "$BACKUP/_manifest"; fi

rollback() {
	set +e
	if [ "$HAD_APP" = 1 ] && [ -e "$BACKUP/app" ]; then
		reject_symlink_components "$APP_PARENT"
		rm -rf -- "$APP"
		mv "$BACKUP/app" "$APP"
	else
		rm -rf -- "$APP"
	fi
	if [ "$HAD_LINK" = 1 ] && { [ -L "$BACKUP/link" ] || [ -e "$BACKUP/link" ]; }; then
		rm -f -- "$LINK"
		mv "$BACKUP/link" "$LINK"
	else
		rm -f -- "$LINK"
	fi
	if [ "$HAD_MANIFEST" = 1 ] && [ -f "$BACKUP/_manifest" ]; then
		cp -p "$BACKUP/_manifest" "$MANIFEST"
	else
		rm -f -- "$MANIFEST"
	fi
}
cleanup() {
	local rc=$?
	trap - EXIT
	set +e
	if [ "$COMMITTED" != 1 ] && [ "$rc" -ne 0 ]; then
		rollback
		rc=1
	fi
	rm -rf -- "$STAGE" "$BACKUP"
	exit "$rc"
}
trap cleanup EXIT

mkdir -p "$STAGE/Contents/MacOS"
cp "$SOURCE" "$STAGE/Contents/MacOS/singctl"
chmod 755 "$STAGE/Contents/MacOS/singctl"
sed "s/__VERSION__/$VERSION/g" "$SCRIPT_DIR/macos/Info.plist.template" >"$STAGE/Contents/Info.plist"
chmod 644 "$STAGE/Contents/Info.plist"
printf 'APPL????' >"$STAGE/Contents/PkgInfo"
if [ -n "$EXTENSION_BUNDLE" ]; then
	mkdir -p "$STAGE/Contents/Library/SystemExtensions"
	cp -R "$EXTENSION_BUNDLE" "$STAGE/Contents/Library/SystemExtensions/com.singctl.proxy.netext.systemextension"
	if find "$STAGE/Contents/Library/SystemExtensions" -type l | grep -q .; then die "staged extension contains a symlink"; fi
fi
cmp -s "$SOURCE" "$STAGE/Contents/MacOS/singctl" || die "staged binary checksum/content mismatch"

if [ "$HAD_APP" = 1 ]; then mv "$APP" "$BACKUP/app"; fi
mv "$STAGE" "$APP"
if [ "$HAD_LINK" = 1 ]; then mv "$LINK" "$BACKUP/link"; fi
ln -s "$APP/Contents/MacOS/singctl" "$LINK"

cmp -s "$SOURCE" "$APP/Contents/MacOS/singctl" || die "installed binary checksum/content mismatch"
grep -q "SingctlManaged" "$APP/Contents/Info.plist" || die "installed Info.plist failed verification"
[ "$(readlink "$LINK")" = "$APP/Contents/MacOS/singctl" ] || die "CLI link verification failed"
[ -x "$LINK" ] || die "CLI link target is not executable"

TMP_MANIFEST="$CONFIG_DIR/.install-shell-manifest.$$"
{
	printf 'app\t%s\t%s\n' "$APP_REL" "$(hash_file "$APP/Contents/MacOS/singctl")"
	if [ -n "$EXTENSION_BUNDLE" ]; then
		if find "$APP/Contents/Library/SystemExtensions" -type l | grep -q .; then die "installed extension contains a symlink"; fi
		while IFS= read -r f; do
			rel="${f#"$ROOT/"}"
			printf 'extfile\t%s\t%s\n' "$rel" "$(hash_file "$f")"
		done < <(find "$APP/Contents/Library/SystemExtensions" -type f | LC_ALL=C sort)
	fi
	printf 'link\t%s\t%s\n' "$LINK_REL" "$APP/Contents/MacOS/singctl"
} >"$TMP_MANIFEST"
chmod 600 "$TMP_MANIFEST"
mv "$TMP_MANIFEST" "$MANIFEST"
require_owner "$MANIFEST" "$(id -u)"
COMMITTED=1
rm -rf -- "$STAGE" "$BACKUP"
echo "singctl: installed $APP and CLI link $LINK"
if [ -n "$EXTENSION_BUNDLE" ]; then
	echo "singctl: embedded unsigned/verified-structure system extension bundle; signing and activation remain separate explicit steps"
fi
echo "singctl: startup is opt-in; enable via singctl_platform::startup or the LaunchAgent template"
