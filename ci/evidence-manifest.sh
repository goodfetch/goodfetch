#!/usr/bin/env bash
# Writes an atomic structured `manifest.json` into an immutable per-invocation
# evidence directory (`E1`, #4320). Keeps to bash 3.2, which stock macOS runs.
#
# Usage:
#   ci/evidence-manifest.sh --dir <dir> --invocation-id <id> --step <step> \
#     [--chunk <chunk>] --exit-status <rc> \
#     [--runner <name>:<rc>:<comma-separated-rel-junits>]... \
#     [--non-test-failure <marker>]...
set -euo pipefail

dir=""
invocation_id=""
step=""
chunk=""
exit_status="0"
runners=()
non_test_failures=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dir)
      dir=${2:?--dir requires a path}
      shift 2
      ;;
    --invocation-id)
      invocation_id=${2:?--invocation-id requires a value}
      shift 2
      ;;
    --step)
      step=${2:?--step requires a value}
      shift 2
      ;;
    --chunk)
      chunk=${2:-}
      shift 2
      ;;
    --exit-status)
      exit_status=${2:?--exit-status requires an integer}
      shift 2
      ;;
    --runner)
      runners+=("${2:?--runner requires name:rc:junits}")
      shift 2
      ;;
    --non-test-failure)
      non_test_failures+=("${2:?--non-test-failure requires a marker}")
      shift 2
      ;;
    *)
      echo "error: unknown argument for evidence-manifest.sh: $1" >&2
      exit 2
      ;;
  esac
done

if [[ -z $dir || -z $invocation_id || -z $step ]]; then
  echo "error: --dir, --invocation-id, and --step are required" >&2
  exit 2
fi

mkdir -p "$dir"
if [[ -e "$dir/manifest.json" ]]; then
  echo "error: evidence manifest already exists at $dir/manifest.json" >&2
  exit 1
fi
tmp="$dir/manifest.json.tmp.$$"
trap 'rm -f "$tmp"' EXIT

perl -e '
  use strict;
  use warnings;
  my ($out, $inv, $step, $chunk, $rc, $n_runners, @rest) = @ARGV;
  my @runners = splice(@rest, 0, $n_runners);
  my @ntf = @rest;
  sub jstr {
    my ($s) = @_;
    $s =~ s/\\/\\\\/g;
    $s =~ s/"/\\"/g;
    $s =~ s/\n/\\n/g;
    $s =~ s/\r/\\r/g;
    $s =~ s/\t/\\t/g;
    return qq{"$s"};
  }
  my @rjson;
  for my $spec (@runners) {
    my ($rname, $rrc, $jlist) = split /:/, $spec, 3;
    next unless defined $rname && $rname ne "";
    $rrc = 0 unless defined $rrc && $rrc =~ /^-?\d+$/;
    my @jpaths = (defined $jlist && $jlist ne "")
      ? map { jstr($_) } grep { $_ ne "" } split /,/, $jlist
      : ();
    push @rjson, sprintf(
      qq{{"runner":%s,"exit_status":%d,"junit_paths":[%s]}},
      jstr($rname), $rrc + 0, join(",", @jpaths)
    );
  }
  my @njson = map { jstr($_) } grep { $_ ne "" } @ntf;
  my $chunk_part = (defined $chunk && $chunk ne "")
    ? sprintf(qq{,"chunk":%s}, jstr($chunk))
    : "";
  open my $fh, ">", $out or die "open $out: $!\n";
  printf $fh
    qq{{"schema_version":1,"invocation_id":%s,"step":%s%s,"exit_status":%d,"runners":[%s],"non_test_failures":[%s]}\n},
    jstr($inv), jstr($step), $chunk_part, $rc + 0, join(",", @rjson), join(",", @njson);
  close $fh or die "close $out: $!\n";
' "$tmp" "$invocation_id" "$step" "$chunk" "$exit_status" "${#runners[@]}" \
  ${runners[@]+"${runners[@]}"} ${non_test_failures[@]+"${non_test_failures[@]}"}

if ! ln "$tmp" "$dir/manifest.json" 2>/dev/null; then
  echo "error: evidence manifest already exists at $dir/manifest.json" >&2
  exit 1
fi
rm -f "$tmp"
