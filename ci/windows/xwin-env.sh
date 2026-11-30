# Pinned Microsoft CRT and Windows SDK versions shared by `ci/windows.sh`
# (`just windows`) and `ci/cross-compile.sh` (`just cross-compile`) inside the
# `goodfetch-windows` container (issue 2767; spec #4185).
#
# The Visual Studio 17 manifest's CRT 14.44 (14.44.35220) and the Windows 11
# SDK 10.0.26100 (10.0.26100.18), as read on 2026-11-18.
# shellcheck shell=bash
export XWIN_VERSION=17 XWIN_CRT_VERSION=14.44.17.14 XWIN_SDK_VERSION=10.0.26100
