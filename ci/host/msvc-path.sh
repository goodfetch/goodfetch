# shellcheck shell=bash
# Shared by ci/release/cell.sh and ci/egress/under-deny.sh on Windows. Sourced,
# never run.
#
# Under Git for Windows, `Git\bin\bash.exe` (`git-wrapper.c`) prepends
# `<Git>\usr\bin` (and MSYS2 may expose `/bin`) ahead of `GITHUB_PATH` on every
# `shell: bash` step, so GNU coreutils `link.exe` can shadow MSVC's `link.exe`.
# Re-prepend MSVC `Hostx64/x64` inside bash and fail fast if `link.exe` is
# missing or still resolves to `/usr/bin` or `/bin`.
ensure_windows_msvc_path() {
  local msvc_bin="${GOODFETCH_MSVC_BIN_DIR:-}"
  if [[ -z "$msvc_bin" && -n "${VCToolsInstallDir:-}" ]]; then
    local vc_tools="${VCToolsInstallDir%\\}"
    vc_tools="${vc_tools%/}"
    msvc_bin="${vc_tools}\\bin\\Hostx64\\x64"
  fi
  [[ -n "$msvc_bin" ]] || return 0
  if command -v cygpath >/dev/null 2>&1; then
    msvc_bin=$(cygpath -u "$msvc_bin")
  fi
  msvc_bin="${msvc_bin%/}"
  if [[ -x "$msvc_bin/link.exe" ]]; then
    case "$PATH:" in
      "$msvc_bin:"*) ;;
      *) export PATH="$msvc_bin:$PATH" ;;
    esac
  fi
  local resolved_link
  resolved_link=$(command -v link.exe 2>/dev/null || true)
  case "$resolved_link" in
    "" | /usr/bin/* | */usr/bin/link.exe | /bin/* | */bin/link.exe)
      echo "error: Windows MSVC link.exe is missing or shadowed on PATH (resolved: ${resolved_link:-<missing>})" >&2
      return 1
      ;;
  esac
}
