#!/usr/bin/env bash
# Prints, one per line, the arguments that order a runner's tests by the
# order seed (TESTING.md, Before merge): `ci/order-arguments.sh <runner>`,
# for vitest, playwright or pytest, with the seed ci/order-seed.sh prints.
# The justfile's recipes pass them, so one seed gives one order in each
# runner; nextest runs each test in its own process and takes none.
# xtask's stress tests run each runner with them twice on one seed and once
# on another.
set -euo pipefail

runner=${1:?usage: ci/order-arguments.sh vitest|playwright|pytest}
seed=$("$(dirname "$0")/order-seed.sh")
# Vitest's shuffle increments its seed per test in IEEE-754 double precision
# (max safe integer 2^53 - 1), so passing a raw 64-bit unsigned seed collapses
# consecutive shuffle draws (`E4`, #4323). Reduce modulo 2^53 (9007199254740992)
# using exact digit-by-digit arithmetic (avoiding bash signed i64 overflow) to
# match `vitest.config.ts`.
vitest_seed() {
  perl -e '
    use strict;
    use warnings;
    my ($raw) = @ARGV;
    die "error: order seed must be a non-negative integer, not $raw\n" unless defined $raw && $raw =~ /^\d+$/;
    my $r = 0;
    for my $d (split //, $raw) {
      $r = ($r * 10 + $d) % 9007199254740992;
    }
    print "$r\n";
  ' "$1"
}
case "$runner" in
  vitest)
    vseed=$(vitest_seed "$seed")
    printf '%s\n' --sequence.shuffle.tests --sequence.shuffle.files "--sequence.seed=$vseed"
    ;;
  playwright) printf '%s\n' "--shuffle=$seed" ;;
  pytest) printf '%s\n' -p randomly "--randomly-seed=$seed" ;;
  *)
    echo "error: no runner $runner; give vitest, playwright or pytest" >&2
    exit 2
    ;;
esac
