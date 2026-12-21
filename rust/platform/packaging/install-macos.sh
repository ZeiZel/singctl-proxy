#!/usr/bin/env bash
# Portable packaging helper for a per-user macOS layout. The canonical
# transactional installer (checksum state, exclusive lock, crash journal,
# atomic rollback and verified uninstall) is singctl_platform::installer; this
# script mirrors the same layout for release/packaging steps and requires no
# root. It never enables startup automatically; use StartupManager or
# launchctl with the generated LaunchAgent template.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
. "$SCRIPT_DIR/lib.sh"

ROOT="${HOME:-}"
SOURCE=""
CONFIG_DIR=""
VERSION="1.18.0-dev.0"
ACTION="install"

while [ "$#" -gt 0 ]; do
	case "$1" in
		--root) ROOT="${2:-}"; shift 2 ;;
		--source) SOURCE="${2:-}"; shift 2 ;;
		--config-dir) CONFIG_DIR="${2:-}"; shift 2 ;;
		--version) VERSION="${2:-}"; shift 2 ;;
		--uninstall) ACTION="uninstall"; shift ;;
		-h|--help)
			echo "usage: $0 [--root DIR] [--source BINARY] [--config-dir DIR] [--version VER] [--uninstall]"
			exit 0 ;;
		*) die "unknown argument: $1" ;;
	esac
done

case "$ROOT" in /*) ;; *) die "--root must be an absolute path" ;; esac
[ ! -L "$ROOT" ] || die "refusing symlinked root: $ROOT"
mkdir -p "$ROOT"
ROOT="$(cd "$ROOT" && pwd -P)"
[ -n "$CONFIG_DIR" ] || CONFIG_DIR="$ROOT/.config/singctl"
mkdir -p "$CONFIG_DIR"
CONFIG_DIR="$(cd "$CONFIG_DIR" && pwd -P)"
chmod 700 "$CONFIG_DIR"
MANIFEST="$CONFIG_DIR/install-shell-manifest.tsv"
APP_REL="Applications/Singctl.app"
LINK_REL=".local/bin/singctl"
APP="$ROOT/$APP_REL"
LINK="$ROOT/$LINK_REL"

uninstall() {
	[ -f "$MANIFEST" ] || die "no shell install manifest at $MANIFEST; refusing to remove unverified files"
	[ ! -L "$MANIFEST" ] || die "refusing symlinked manifest"
	local lines=()
	local line kind rel hash_or_target path
	while IFS= read -r line || [ -n "$line" ]; do
		[ -n "$line" ] || continue
		IFS=$'\t' read -r kind rel hash_or_target <<<"$line"
		case "$rel" in /*|*..*) die "unsafe manifest path: $rel" ;; esac
		path="$ROOT/$rel"
		case "$kind" in
			app)
				[ -d "$path" ] && [ ! -L "$path" ] || die "refusing uninstall: missing app bundle $path"
				grep -q "SingctlManaged" "$path/Contents/Info.plist" 2>/dev/null || die "refusing uninstall: $path is not singctl-managed"
				grep -q "com.singctl.proxy" "$path/Contents/Info.plist" 2>/dev/null || die "refusing uninstall: wrong bundle id in $path"
				[ "$(hash_file "$path/Contents/MacOS/singctl")" = "$hash_or_target" ] || die "refusing uninstall: $path executable was modified"
				;;
			link)
				[ -L "$path" ] || die "refusing uninstall: $path is not a symlink"
				[ "$(readlink "$path")" = "$hash_or_target" ] || die "refusing uninstall: $path points to another target"
				;;
			file)
				[ -f "$path" ] && [ ! -L "$path" ] || die "refusing uninstall: missing file $path"
				[ "$(hash_file "$path")" = "$hash_or_target" ] || die "refusing uninstall: $path was modified"
				;;
			*) die "unknown manifest kind: $kind" ;;
		esac
		lines+=("$line")
	done <"$MANIFEST"
	for ((i=${#lines[@]}-1; i>=0; i--)); do
		IFS=$'\t' read -r kind rel _ <<<"${lines[$i]}"
		path="$ROOT/$rel"
		if [ "$kind" = "app" ]; then rm -rf "$path"; else rm -f "$path"; fi
	done
	rm -f "$MANIFEST"
	echo "singctl: removed shell-installed files; user profiles in $CONFIG_DIR preserved"
}

if [ "$ACTION" = "uninstall" ]; then
	uninstall
	exit 0
fi

[ -n "$SOURCE" ] || die "--source BINARY is required"
[ -f "$SOURCE" ] && [ ! -L "$SOURCE" ] && [ -x "$SOURCE" ] || die "source binary must be a regular executable, non-symlink file: $SOURCE"
case "$VERSION" in ""|*[!0-9A-Za-z._-]*) die "invalid version: $VERSION" ;; esac

SOURCE="$(cd "$(dirname "$SOURCE")" && pwd -P)/$(basename "$SOURCE")"
STAGE="$ROOT/.singctl-shell-stage.$$"
BACKUP="$ROOT/.singctl-shell-backup.$$"
COMMITTED=0
HAD_APP=0
HAD_LINK=0
HAD_MANIFEST=0
mkdir -m 700 "$STAGE" "$BACKUP"
[ -e "$APP" ] || [ -L "$APP" ] && HAD_APP=1 || true
[ -e "$LINK" ] || [ -L "$LINK" ] && HAD_LINK=1 || true
[ -f "$MANIFEST" ] && HAD_MANIFEST=1 || true
if [ "$HAD_MANIFEST" = 1 ]; then cp -p "$MANIFEST" "$BACKUP/_manifest"; fi

rollback() {
	set +e
	if [ "$HAD_APP" = 1 ] && [ -e "$BACKUP/app" ]; then
		rm -rf "$APP"
		mkdir -p "$(dirname "$APP")"
		mv "$BACKUP/app" "$APP"
	else
		rm -rf "$APP"
	fi
	if [ "$HAD_LINK" = 1 ] && { [ -L "$BACKUP/link" ] || [ -e "$BACKUP/link" ]; }; then
		rm -f "$LINK"
		mkdir -p "$(dirname "$LINK")"
		mv "$BACKUP/link" "$LINK"
	else
		rm -f "$LINK"
	fi
	if [ "$HAD_MANIFEST" = 1 ] && [ -f "$BACKUP/_manifest" ]; then
		cp -p "$BACKUP/_manifest" "$MANIFEST"
	else
		rm -f "$MANIFEST"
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
	rm -rf "$STAGE" "$BACKUP"
	exit "$rc"
}
trap cleanup EXIT

mkdir -p "$STAGE/Contents/MacOS"
cp "$SOURCE" "$STAGE/Contents/MacOS/singctl"
chmod 755 "$STAGE/Contents/MacOS/singctl"
sed "s/__VERSION__/$VERSION/g" "$SCRIPT_DIR/macos/Info.plist.template" >"$STAGE/Contents/Info.plist"
chmod 644 "$STAGE/Contents/Info.plist"
printf 'APPL????' >"$STAGE/Contents/PkgInfo"
cmp -s "$SOURCE" "$STAGE/Contents/MacOS/singctl" || die "staged binary checksum/content mismatch"

if [ "$HAD_APP" = 1 ]; then
	mkdir -p "$BACKUP"
	# Move existing app (directory or symlink) to backup.
	mv "$APP" "$BACKUP/app"
fi
mkdir -p "$(dirname "$APP")"
mv "$STAGE" "$APP"
if [ "$HAD_LINK" = 1 ]; then mv "$LINK" "$BACKUP/link"; fi
mkdir -p "$(dirname "$LINK")"
ln -s "$APP/Contents/MacOS/singctl" "$LINK"

cmp -s "$SOURCE" "$APP/Contents/MacOS/singctl" || die "installed binary checksum/content mismatch"
grep -q "SingctlManaged" "$APP/Contents/Info.plist" || die "installed Info.plist failed verification"
[ "$(readlink "$LINK")" = "$APP/Contents/MacOS/singctl" ] || die "CLI link verification failed"

TMP_MANIFEST="$CONFIG_DIR/.install-shell-manifest.$$"
{
	printf 'app\t%s\t%s\n' "$APP_REL" "$(hash_file "$APP/Contents/MacOS/singctl")"
	printf 'link\t%s\t%s\n' "$LINK_REL" "$APP/Contents/MacOS/singctl"
} >"$TMP_MANIFEST"
chmod 600 "$TMP_MANIFEST"
mv "$TMP_MANIFEST" "$MANIFEST"
COMMITTED=1
rm -rf "$STAGE" "$BACKUP"
echo "singctl: installed $APP and CLI link $LINK"
echo "singctl: startup is opt-in; enable via singctl_platform::startup or the LaunchAgent template"
