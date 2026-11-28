#!/usr/bin/env bash
# Run one test suite many times in a row, one QEMU at a time, and count.
#
# usage: scripts/campaign.sh <threads|os|shell> <machine> <kernel> <runs> <dir> [timeout_s]
#
# <machine> is any machine scripts/qemu-run.sh knows (virt, virt-el2,
# raspi3b, virt-gicv3, hvf). $QEMU_EXTRA is passed through (e.g.
# QEMU_EXTRA="-icount shift=4"). Every failing run's log is kept in <dir>
# as fail-<n>.log; the summary line goes to stdout and <dir>/summary.txt:
#
#   threads hvf runs=100 pass=100 fail=0 (timeouts=0) 312s
set -u
suite=$1 machine=$2 kernel=$3 runs=$4 dir=$5 timeout_s=${6:-180}
mkdir -p "$dir"
here=$(cd "$(dirname "$0")" && pwd)
case "$suite" in
  threads) marker='ALL [0-9]+ TESTS PASSED on 4 cores' ;;
  os)      marker='ALL [0-9]+ OS TESTS PASSED on 4 cores' ;;
  shell)   marker='SHELL SESSION PASSED' ;;
  *) echo "unknown suite: $suite" >&2; exit 2 ;;
esac
pass=0 fail=0 timeouts=0 start=$(date +%s)
for n in $(seq 1 "$runs"); do
  log="$dir/run.log"
  if [ "$suite" = shell ]; then
    "$here/shell-session.py" "$machine" "$kernel" "$timeout_s" "$log" >/dev/null 2>&1
  else
    "$here/qemu-run.sh" "$machine" "$kernel" "$timeout_s" "$log" >/dev/null 2>&1
  fi
  status=$?
  if [ "$status" = 0 ] && grep -aEq "$marker" "$log"; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    [ "$status" = 124 ] && timeouts=$((timeouts + 1))
    cp "$log" "$dir/fail-$n.log"
  fi
done
line="$suite $machine ${QEMU_EXTRA:+[$QEMU_EXTRA] }runs=$runs pass=$pass fail=$fail (timeouts=$timeouts) $(( $(date +%s) - start ))s"
echo "$line" | tee -a "$dir/summary.txt"
[ "$fail" = 0 ]
