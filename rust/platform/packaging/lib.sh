#!/usr/bin/env bash
# Shared helpers for the portable packaging layout scripts. These scripts
# never call sudo, never touch the network and never modify OS settings.
set -euo pipefail

die() {
	echo "error: $*" >&2
	exit 1
}

hash_file() {
	if command -v sha256sum >/dev/null 2>&1; then
		sha256sum "$1" | awk '{print $1}'
	elif command -v shasum >/dev/null 2>&1; then
		shasum -a 256 "$1" | awk '{print $1}'
	else
		die "sha256sum or shasum is required"
	fi
}

owner_of() {
	if stat -f '%u' "$1" >/dev/null 2>&1; then
		stat -f '%u' "$1"
	else
		stat -c '%u' "$1"
	fi
}

require_owner() {
	local path="$1"
	local want="${2:-$(id -u)}"
	[ -e "$path" ] || [ -L "$path" ] || die "path does not exist: $path"
	local got
	got="$(owner_of "$path")" || die "cannot stat owner of $path"
	[ "$got" = "$want" ] || die "refusing $path owned by uid $got (expected $want)"
}

# Reject any existing symlink component in an absolute path (including final).
reject_symlink_components() {
	local path="$1"
	case "$path" in /*) ;; *) die "path must be absolute: $path" ;; esac
	local prefix=""
	local IFS='/'
	local part
	for part in $path; do
		[ -n "$part" ] || continue
		prefix="$prefix/$part"
		if [ -L "$prefix" ]; then
			local allowed=0
			if [ "$(uname -s)" = "Darwin" ] && { [ "$prefix" = "/var" ] || [ "$prefix" = "/tmp" ]; }; then
				local want target real
				if [ "$prefix" = "/var" ]; then
					want="private/var"
					real="/private/var"
				else
					want="private/tmp"
					real="/private/tmp"
				fi
				target="$(readlink "$prefix" 2>/dev/null || true)"
				if { [ "$target" = "$want" ] || [ "$target" = "$real" ]; } \
					&& [ "$(owner_of "$prefix" 2>/dev/null || true)" = "0" ] \
					&& [ -d "/private" ] && [ ! -L "/private" ] \
					&& [ "$(owner_of "/private" 2>/dev/null || true)" = "0" ] \
					&& [ -d "$real" ] && [ ! -L "$real" ] \
					&& [ "$(owner_of "$real" 2>/dev/null || true)" = "0" ]; then
					allowed=1
				fi
			fi
			[ "$allowed" = "1" ] || die "refusing symlinked path component: $prefix"
		fi
	done
}

# Ensure TARGET (inside existing owned BASE) exists, creating each component
# with the current user's ownership and rejecting symlinked components.
ensure_owned_dir() {
	local base="$1"
	local target="$2"
	local mode="${3:-755}"
	local want="$(id -u)"
	reject_symlink_components "$base"
	[ -d "$base" ] || die "base directory missing: $base"
	require_owner "$base" "$want"
	case "$target" in "$base"/*) ;; *) die "target $target escapes base $base" ;; esac
	local rel="${target#"$base"/}"
	local cur="$base"
	local IFS='/'
	local part
	for part in $rel; do
		[ -n "$part" ] || continue
		cur="$cur/$part"
		if [ -e "$cur" ] || [ -L "$cur" ]; then
			[ -L "$cur" ] && die "refusing symlinked directory component: $cur"
			[ -d "$cur" ] || die "path component is not a directory: $cur"
			require_owner "$cur" "$want"
		else
			mkdir "$cur" || die "cannot create directory: $cur"
			chmod "$mode" "$cur" 2>/dev/null || true
			require_owner "$cur" "$want"
		fi
	done
}

# Validate an existing shell manifest against the currently installed files
# without modifying anything. Used both before replacement and on uninstall.
validate_shell_manifest() {
	local root="$1" manifest="$2" mode="$3"
	[ -f "$manifest" ] || return 1
	[ ! -L "$manifest" ] || die "refusing symlinked manifest: $manifest"
	require_owner "$manifest" "$(id -u)"
	local line kind rel hash path
	while IFS= read -r line || [ -n "$line" ]; do
		[ -n "$line" ] || continue
		IFS=$'\t' read -r kind rel hash <<<"$line"
		case "$rel" in /*|*..*) die "unsafe manifest path: $rel" ;; esac
		path="$root/$rel"
		case "$kind" in
			app)
				[ -d "$path" ] && [ ! -L "$path" ] || die "refusing $mode: missing app bundle $path"
				require_owner "$path" "$(id -u)"
				grep -q "SingctlManaged" "$path/Contents/Info.plist" 2>/dev/null || die "refusing $mode: $path is not singctl-managed"
				grep -q "com.singctl.proxy" "$path/Contents/Info.plist" 2>/dev/null || die "refusing $mode: wrong bundle id in $path"
				[ "$(hash_file "$path/Contents/MacOS/singctl")" = "$hash" ] || die "refusing $mode: $path executable was modified since install"
				;;
			extfile)
				[ -f "$path" ] && [ ! -L "$path" ] || die "refusing $mode: missing extension file $path"
				require_owner "$path" "$(id -u)"
				[ "$(hash_file "$path")" = "$hash" ] || die "refusing $mode: $path was modified since install"
				;;
			link)
				[ -L "$path" ] || die "refusing $mode: $path is not a symlink"
				[ "$(readlink "$path")" = "$hash" ] || die "refusing $mode: $path points to another target"
				;;
			file)
				[ -f "$path" ] && [ ! -L "$path" ] || die "refusing $mode: missing file $path"
				require_owner "$path" "$(id -u)"
				case "$rel" in
					*.desktop) grep -q "X-Singctl-Managed=true" "$path" || die "refusing $mode: $path is not singctl-managed" ;;
					*.service) grep -q "# singctl user unit (managed); do not edit" "$path" || die "refusing $mode: $path is not singctl-managed" ;;
				esac
				[ "$(hash_file "$path")" = "$hash" ] || die "refusing $mode: $path was modified since install"
				;;
			*) die "unknown manifest kind: $kind" ;;
		esac
	done <"$manifest"
}

# Validate that an optional prebuilt .systemextension bundle is structurally
# sound for the native Rust provider. Signing is deliberately NOT performed.
validate_extension_bundle_dir() {
	local dir="$1"
	[ -d "$dir" ] && [ ! -L "$dir" ] || die "extension bundle must be a regular directory: $dir"
	reject_symlink_components "$dir"
	require_owner "$dir" "$(id -u)"
	[ "$(basename "$dir")" = "com.singctl.proxy.netext.systemextension" ] || die "extension bundle must be named com.singctl.proxy.netext.systemextension"
	if find "$dir" -type l | grep -q .; then die "refusing symlink inside extension bundle: $dir"; fi
	local plist="$dir/Contents/Info.plist"
	[ -f "$plist" ] && [ ! -L "$plist" ] || die "extension bundle missing Contents/Info.plist"
	grep -q "<string>com.singctl.proxy.netext</string>" "$plist" || die "extension bundle identifier mismatch"
	grep -q "<string>SYSX</string>" "$plist" || die "extension bundle package type is not SYSX"
	grep -q "com.apple.networkextension.app-proxy" "$plist" || die "extension bundle missing app-proxy provider class"
	grep -q "SingctlTransparentProxyProvider" "$plist" || die "extension provider principal mismatch"
	[ -x "$dir/Contents/MacOS/singctl-netext" ] || die "extension bundle missing executable Contents/MacOS/singctl-netext"
	require_owner "$dir/Contents/MacOS/singctl-netext" "$(id -u)"
}
