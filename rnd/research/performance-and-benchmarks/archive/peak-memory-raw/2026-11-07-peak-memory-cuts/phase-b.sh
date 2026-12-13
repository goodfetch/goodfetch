#!/usr/bin/env bash
# peak-cuts: fh-x re-linked with its symbol table (same layout), then phase B.
set -uo pipefail
cd <target-dir>/peak-cuts
scripts/relink.sh link/x-syms bin/fh-x-syms
scripts/measure-b.sh <target-dir>/peak-cuts/bin/fh-x x 30 10
