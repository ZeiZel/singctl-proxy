#!/usr/bin/env bash
# Portable packaging helper for a per-user Linux layout: binary, .desktop entry
# and a disabled systemd --user unit. Canonical installer with lock/journal/
# rollback is singctl_platform::installer. No root, no OS setting changes;
# refuses symlinked parents and wrong owners, preserves edited/unmanaged files.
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

uninstall() {
	[ -f "$MANIFEST" ] || die "no shell install manifest at $MANIFEST; refusing to remove unverified files"
	reject_symlink_components "$ROOT/.local/bin"
	reject_symlink_components "$ROOT/.local/share/applications"
	reject_symlink_components "$ROOT/.config/systemd/user"
	validate_shell_manifest "$ROOT" "$MANIFEST" "uninstall"
	local lines=()
	local line kind rel _ path
	while IFS= read -r line || [ -n "$line" ]; do
		[ -n "$line" ] || continue
		lines+=("$line")
	done <"$MANIFEST"
	for ((i=${#lines[@]}-1; i>=0; i--)); do
		IFS=$'\t' read -r kind rel _ <<<"${lines[$i]}"
		[ "$kind" = "file" ] || die "unexpected manifest kind: $kind"
		case "$rel" in /*|*..*) die "unsafe manifest path: $rel" ;; esac
		path="$ROOT/$rel"
		reject_symlink_components "$(dirname "$path")"
		[ -f "$path" ] && [ ! -L "$path" ] || die "refusing uninstall: $path is no longer a verified file"
		rm -f -- "$path"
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

BIN_REL=".local/bin/singctl"
DESKTOP_REL=".local/share/applications/singctl.desktop"
UNIT_REL=".config/systemd/user/com.singctl.proxy.service"
UNITS=("$BIN_REL" "$DESKTOP_REL" "$UNIT_REL")

for rel in "${UNITS[@]}"; do
	reject_symlink_components "$ROOT/$(dirname "$rel")"
done
if [ -f "$MANIFEST" ]; then
	validate_shell_manifest "$ROOT" "$MANIFEST" "install"
else
	for rel in "${UNITS[@]}"; do
		[ ! -e "$ROOT/$rel" ] && [ ! -L "$ROOT/$rel" ] || die "refusing to replace existing unmanaged path: $ROOT/$rel"
	done
fi
ensure_owned_dir "$ROOT" "$ROOT/.local/bin" 755
ensure_owned_dir "$ROOT" "$ROOT/.local/share/applications" 755
ensure_owned_dir "$ROOT" "$ROOT/.config/systemd/user" 755

STAGE="$ROOT/.singctl-shell-stage.$$"
BACKUP="$ROOT/.singctl-shell-backup.$$"
COMMITTED=0
mkdir -m 700 "$STAGE" "$BACKUP"
for rel in "${UNITS[@]}"; do
	key="${rel//\//_}"
	if [ -e "$ROOT/$rel" ] || [ -L "$ROOT/$rel" ]; then
		[ -f "$ROOT/$rel" ] && [ ! -L "$ROOT/$rel" ] || die "refusing to replace non-file target: $ROOT/$rel"
		require_owner "$ROOT/$rel" "$(id -u)"
		mkdir -p "$(dirname "$BACKUP/$key")"
		cp -p "$ROOT/$rel" "$BACKUP/$key"
	fi
done
HAD_MANIFEST=0
if [ -f "$MANIFEST" ]; then HAD_MANIFEST=1; cp -p "$MANIFEST" "$BACKUP/_manifest"; fi

rollback() {
	set +e
	for rel in "${UNITS[@]}"; do
		key="${rel//\//_}"
		if [ -f "$BACKUP/$key" ]; then
			cp -p "$BACKUP/$key" "$ROOT/$rel"
		else
			rm -f -- "$ROOT/$rel"
		fi
	done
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

mkdir -p "$STAGE/bin" "$STAGE/applications" "$STAGE/systemd"
cp "$SOURCE" "$STAGE/bin/singctl"
chmod 755 "$STAGE/bin/singctl"
BIN="$ROOT/$BIN_REL"
escaped_exec="\"$BIN\""
if [[ "$BIN" =~ ^[A-Za-z0-9_./:@%+=-]+$ ]]; then escaped_exec="$BIN"; fi
sed -e "s|__BIN__|$escaped_exec|g" "$SCRIPT_DIR/linux/singctl.desktop.template" >"$STAGE/applications/singctl.desktop"
chmod 644 "$STAGE/applications/singctl.desktop"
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
grep -q "X-Singctl-Managed=true" "$STAGE/applications/singctl.desktop" || die "staged desktop entry verification failed"
grep -q "# singctl user unit (managed); do not edit" "$STAGE/systemd/com.singctl.proxy.service" || die "staged unit verification failed"
grep -q -- "--daemon" "$STAGE/systemd/com.singctl.proxy.service" || die "staged unit ExecStart verification failed"

mv "$STAGE/bin/singctl" "$ROOT/$BIN_REL"
mv "$STAGE/applications/singctl.desktop" "$ROOT/$DESKTOP_REL"
mv "$STAGE/systemd/com.singctl.proxy.service" "$ROOT/$UNIT_REL"

cmp -s "$SOURCE" "$ROOT/$BIN_REL" || die "installed binary content mismatch"
grep -q "X-Singctl-Managed=true" "$ROOT/$DESKTOP_REL" || die "desktop entry verification failed"
grep -q "# singctl user unit (managed); do not edit" "$ROOT/$UNIT_REL" || die "unit verification failed"
grep -q -- " --daemon" "$ROOT/$UNIT_REL" || die "unit ExecStart verification failed"

TMP_MANIFEST="$CONFIG_DIR/.install-shell-manifest.$$"
{
	printf 'file\t%s\t%s\n' "$BIN_REL" "$(hash_file "$ROOT/$BIN_REL")"
	printf 'file\t%s\t%s\n' "$DESKTOP_REL" "$(hash_file "$ROOT/$DESKTOP_REL")"
	printf 'file\t%s\t%s\n' "$UNIT_REL" "$(hash_file "$ROOT/$UNIT_REL")"
} >"$TMP_MANIFEST"
chmod 600 "$TMP_MANIFEST"
mv "$TMP_MANIFEST" "$MANIFEST"
require_owner "$MANIFEST" "$(id -u)"
COMMITTED=1
rm -rf -- "$STAGE" "$BACKUP"
echo "singctl: installed $ROOT/$BIN_REL, desktop entry and disabled user unit (startup opt-in)"
