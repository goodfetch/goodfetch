#!/usr/bin/env bash
# `cargo fuzz check` of every fuzz target (ADR 0067; TESTING.md, Fuzzing), in
# the Pre-merge suite on Linux x64: each target still builds, with the
# sanitizer flags fuzzing uses, on the pinned nightly of
# ci/sanitizer-toolchain.toml. No fuzzing runs here, nor in any pull
# request; the targets' seeds and crashers replay in the Quick suite on every
# OS (`fuzz_replay!`).
#
#   ci/fuzz-check.sh fetch   fetches each fuzz crate's locked dependencies,
#                            before the egress deny (`just fetch`);
#   ci/fuzz-check.sh locked  fails when a fuzz crate's Cargo.lock is stale,
#                            offline, in `just lint` beside the workspace's;
#   ci/fuzz-check.sh check   checks every target of every fuzz crate.
#
# A fuzz crate is a `fuzz/Cargo.toml` the repository tracks whose package
# carries `cargo-fuzz = true`. Under the unified `fuzz/` workspace
# (`fuzz/Cargo.toml` with `[workspace]`), all fuzz crates share `fuzz/Cargo.lock`
# with no per-crate `Cargo.lock`s, and every package in `fuzz/Cargo.lock` whose
# name also appears in root `Cargo.lock` must match one of root's
# `(version, source)` tuples. With no fuzz crate, all subcommands pass and say
# so. Each lockfile must be current: a stale one fails rather than being
# rewritten.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

pinned() { sed -n "s/^$1 = \"\(.*\)\"\$/\1/p" ci/sanitizer-toolchain.toml; }

has_fuzz_workspace=false
if [[ -f fuzz/Cargo.toml ]] && grep -q '^\[workspace\]' fuzz/Cargo.toml; then
  has_fuzz_workspace=true
fi

crates=()
while IFS= read -r manifest; do
  if grep -q '^cargo-fuzz = true' "$manifest"; then
    crates+=("$(dirname "$manifest")")
  fi
done < <(git ls-files -- 'fuzz/Cargo.toml' '*/fuzz/Cargo.toml')

if [[ ${#crates[@]} -eq 0 ]]; then
  echo "No fuzz target yet: nothing to check."
  exit 0
fi

check_fuzz_lock_drift() {
  [[ -f Cargo.lock && -f fuzz/Cargo.lock ]] || return 0
  perl -e '
    use strict;
    use warnings;
    sub parse_lock {
      my ($path) = @_;
      open my $fh, "<", $path or die "error: cannot open $path: $!\n";
      my %pkgs;
      my ($in_pkg, $name, $ver, $src) = (0, "", "", "");
      my $flush = sub {
        return unless $in_pkg && $name ne "";
        $pkgs{$name}{"$ver\0$src"} = 1;
      };
      while (my $line = <$fh>) {
        $line =~ s/\r?\n$//;
        if ($line eq "[[package]]") {
          $flush->();
          ($in_pkg, $name, $ver, $src) = (1, "", "", "");
        } elsif ($line =~ /^\[/) {
          $flush->();
          $in_pkg = 0;
        } elsif ($in_pkg) {
          if ($line =~ /^name\s*=\s*"([^"]*)"/) { $name = $1; }
          elsif ($line =~ /^version\s*=\s*"([^"]*)"/) { $ver = $1; }
          elsif ($line =~ /^source\s*=\s*"([^"]*)"/) { $src = $1; }
        }
      }
      $flush->();
      close $fh;
      return \%pkgs;
    }
    my $root = parse_lock($ARGV[0]);
    my $fuzz = parse_lock($ARGV[1]);
    my @drifted;
    for my $name (sort keys %$fuzz) {
      next unless exists $root->{$name};
      for my $tuple (sort keys %{$fuzz->{$name}}) {
        next if exists $root->{$name}{$tuple};
        my ($fv, $fs) = split /\0/, $tuple, 2;
        $fs = "<path>" if $fs eq "";
        my @expected = map {
          my ($rv, $rs) = split /\0/, $_, 2;
          $rs = "<path>" if $rs eq "";
          "$rv ($rs)";
        } sort keys %{$root->{$name}};
        push @drifted, sprintf("  %s: fuzz has %s (%s), root has %s",
          $name, $fv, $fs, join(", ", @expected));
      }
    }
    if (@drifted) {
      print STDERR "error: fuzz/Cargo.lock drifted from root Cargo.lock:\n",
        join("\n", @drifted), "\n";
      exit 1;
    }
  ' Cargo.lock fuzz/Cargo.lock
}

case "${1:-}" in
  locked)
    if $has_fuzz_workspace; then
      if [[ ! -f fuzz/Cargo.lock ]]; then
        echo "error: unified fuzz/ workspace is missing fuzz/Cargo.lock" >&2
        exit 1
      fi
      stray_locks=()
      while IFS= read -r lock; do
        [[ -n $lock ]] && stray_locks+=("$lock")
      done < <(
        {
          git ls-files -- '*/fuzz/Cargo.lock'
          if [[ -d crates ]]; then
            find crates -path '*/fuzz/Cargo.lock' -type f
          fi
        } | sort -u
      )
      if ((${#stray_locks[@]} > 0)); then
        printf 'error: stray per-crate fuzz Cargo.lock under unified fuzz/ workspace: %s\n' "${stray_locks[@]}" >&2
        exit 1
      fi
      cargo metadata --locked --offline --format-version 1 --manifest-path fuzz/Cargo.toml >/dev/null
    fi
    for crate in "${crates[@]}"; do
      cargo metadata --locked --offline --format-version 1 --manifest-path "$crate/Cargo.toml" >/dev/null
    done
    check_fuzz_lock_drift
    ;;
  fetch)
    if $has_fuzz_workspace; then
      cargo fetch --locked --manifest-path fuzz/Cargo.toml
    else
      for crate in "${crates[@]}"; do
        cargo fetch --locked --manifest-path "$crate/Cargo.toml"
      done
    fi
    ;;
  check)
    toolchain=$(pinned toolchain)
    # As ci/tool.sh does for a tool: a local host without the pinned
    # toolchain lists the check as skipped; in CI it fails.
    if ! rustup toolchain list | grep -q "^$toolchain"; then
      if [[ -n "${CI:-}" ]]; then
        echo "error: the pinned toolchain $toolchain is not installed, and CI runs every part" >&2
        exit 1
      fi
      mkdir -p target
      echo "ci/fuzz-check.sh check: skipped, the pinned toolchain $toolchain is not installed on this host" >>target/skipped.txt
      echo "skipped: ci/fuzz-check.sh check ($toolchain is not installed on this host)" >&2
      exit 0
    fi
    if $has_fuzz_workspace; then
      cargo "+$toolchain" metadata --locked --offline --format-version 1 \
        --manifest-path fuzz/Cargo.toml >/dev/null
    fi
    for crate in "${crates[@]}"; do
      echo "cargo fuzz check: $crate"
      cargo "+$toolchain" metadata --locked --offline --format-version 1 \
        --manifest-path "$crate/Cargo.toml" >/dev/null
      (cd "$(dirname "$crate")" && cargo "+$toolchain" fuzz check --fuzz-dir "$(basename "$crate")" --target-dir "$root/target/fuzz-check")
    done
    ;;
  *)
    echo "usage: ci/fuzz-check.sh locked|fetch|check" >&2
    exit 2
    ;;
esac
