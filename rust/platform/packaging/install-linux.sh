#!/usr/bin/env bash
# Portable packaging helper for a per-user Linux layout: binary, .desktop entry
# and a disabled systemd --user unit. Canonical installer with lock/journal/
# rollback is singctl_platform::installer. No root, no OS setting changes.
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

uninstall() {
	[ -f "$MANIFEST" ] || die "no shell install manifest at $MANIFEST; refusing to remove unverified files"
	[ ! -L "$MANIFEST" ] || die "refusing symlinked manifest"
	local lines=()
	local line kind rel hash path
	while IFS= read -r line || [ -n "$line" ]; do
		[ -n "$line" ] || continue
		IFS=$'\t' read -r kind rel hash <<<"$line"
		case "$rel" in /*|*..*) die "unsafe manifest path: $rel" ;; esac
		[ "$kind" = "file" ] || die "unknown manifest kind: $kind"
		path="$ROOT/$rel"
		[ -f "$path" ] && [ ! -L "$path" ] || die "refusing uninstall: missing file $path"
		case "$rel" in
			*.desktop) grep -q "X-Singctl-Managed=true" "$path" || die "refusing uninstall: $path is not singctl-managed" ;;
			*.service) grep -q "# singctl user unit (managed); do not edit" "$path" || die "refusing uninstall: $path is not singctl-managed" ;;
		esac
		[ "$(hash_file "$path")" = "$hash" ] || die "refusing uninstall: $path was modified"
		lines+=("$line")
	done <"$MANIFEST"
	for ((i=${#lines[@]}-1; i>=0; i--)); do
		IFS=$'\t' read -r _ rel _ <<<"${lines[$i]}"
		rm -f "$ROOT/$rel"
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
BIN_REL=".local/bin/singctl"
DESKTOP_REL=".local/share/applications/singctl.desktop"
UNIT_REL=".config/systemd/user/com.singctl.proxy.service"
STAGE="$ROOT/.singctl-shell-stage.$$"
BACKUP="$ROOT/.singctl-shell-backup.$$"
COMMITTED=0
mkdir -m 700 "$STAGE" "$BACKUP"
UNITS=("$BIN_REL" "$DESKTOP_REL" "$UNIT_REL")
for rel in "${UNITS[@]}"; do
	key="${rel//\//_}"
	if [ -e "$ROOT/$rel" ] || [ -L "$ROOT/$rel" ]; then
		[ -f "$ROOT/$rel" ] && [ ! -L "$ROOT/$rel" ] || die "refusing to replace non-file target: $ROOT/$rel"
		mkdir -p "$(dirname "$BACKUP/$key")"
		cp -p "$ROOT/$rel" "$BACKUP/$key"
	fi
done
HAD_MANIFEST=0
[ -f "$MANIFEST" ] && HAD_MANIFEST=1 && cp -p "$MANIFEST" "$BACKUP/_manifest" || true

rollback() {
	set +e
	for rel in "${UNITS[@]}"; do
		key="${rel//\//_}"
		if [ -f "$BACKUP/$key" ]; then
			mkdir -p "$(dirname "$ROOT/$rel")"
			cp -p "$BACKUP/$key" "$ROOT/$rel"
		else
			rm -f "$ROOT/$rel"
		fi
	done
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

mkdir -p "$STAGE/bin" "$STAGE/applications" "$STAGE/systemd"
cp "$SOURCE" "$STAGE/bin/singctl"
chmod 755 "$STAGE/bin/singctl"
BIN="$ROOT/$BIN_REL"
escaped_exec="\"$BIN\""
if [[ "$BIN" =~ ^[A-Za-z0-9_./:@%+=-]+$ ]]; then escaped_exec="$BIN"; fi
sed -e "s|__BIN__|$escaped_exec|g" "$SCRIPT_DIR/linux/singctl.desktop.template" >"$STAGE/applications/singctl.desktop"
chmod 644 "$STAGE/applications/singctl.desktop"
# Systemd quoting for paths with spaces: wrap in double quotes, escape backslash/quote.
unit_bin="$BIN"
unit_config="$CONFIG_DIR"
if [[ "$unit_bin" =~ [[:space:]\"\\\;\'\$] ]]; then
	unit_bin="\"$(printf '%s' "$unit_bin" | sed 's/\\/\\\\/g; s/"/\\"/g')\""
fi
if [[ "$unit_config" =~ [[:space:]\"\\\;\'\$] ]]; then
	unit_config="\"$(printf '%s' "$unit_config" | sed 's/\\/\\\\/g; s/"/\\"/g')\""
fi
sed -e "s|__BIN__|$unit_bin|g" -e "s|__CONFIG_DIR__|$unit_config|g" \
	"$SCRIPT_DIR/linux/com.singctl.proxy.service.template" >"$STAGE/systemd/com.singctl.proxy.service"
chmod 644 "$STAGE/systemd/com.singctl.proxy.service"
cmp -s "$SOURCE" "$STAGE/bin/singctl" || die "staged binary content mismatch"

mkdir -p "$(dirname "$BIN")" "$(dirname "$ROOT/$DESKTOP_REL")" "$(dirname "$ROOT/$UNIT_REL")"
mv "$STAGE/bin/singctl" "$BIN"
mv "$STAGE/applications/singctl.desktop" "$ROOT/$DESKTOP_REL"
mv "$STAGE/systemd/com.singctl.proxy.service" "$ROOT/$UNIT_REL"

cmp -s "$SOURCE" "$BIN" || die "installed binary content mismatch"
grep -q "X-Singctl-Managed=true" "$ROOT/$DESKTOP_REL" || die "desktop entry verification failed"
grep -q "# singctl user unit (managed); do not edit" "$ROOT/$UNIT_REL" || die "unit verification failed"
grep -q " --daemon" "$ROOT/$UNIT_REL" || die "unit ExecStart verification failed"

TMP_MANIFEST="$CONFIG_DIR/.install-shell-manifest.$$"
{
	printf 'file\t%s\t%s\n' "$BIN_REL" "$(hash_file "$BIN")"
	printf 'file\t%s\t%s\n' "$DESKTOP_REL" "$(hash_file "$ROOT/$DESKTOP_REL")"
	printf 'file\t%s\t%s\n' "$UNIT_REL" "$(hash_file "$ROOT/$UNIT_REL")"
} >"$TMP_MANIFEST"
chmod 600 "$TMP_MANIFEST"
mv "$TMP_MANIFEST" "$MANIFEST"
COMMITTED=1
rm -rf "$STAGE" "$BACKUP"
echo "singctl: installed $BIN, desktop entry and disabled user unit (startup opt-in)"
