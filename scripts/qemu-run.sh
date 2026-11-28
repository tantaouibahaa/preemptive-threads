#!/usr/bin/env bash
# Run a kernel under QEMU with a hard timeout and report its exit status.
#
# usage: scripts/qemu-run.sh <virt|virt-el2|raspi3b|virt-gicv3|hvf> <kernel> [timeout_s] [log]
#
# The test kernel ends with a semihosting SYS_EXIT, so QEMU's exit status is
# the kernel's verdict (0 = pass). A hang is killed by the watchdog after the
# timeout and reported as exit status 124. Serial output is shown and also
# written to the log file.
#
# hvf runs on the Mac's own cores (Hypervisor.framework, GICv3, EL1 only,
# kernels built with the `hvf` feature); it has no semihosting, so the
# kernel prints `[exit] <status>` and powers off, and that line is the
# verdict. virt-gicv3 is the same machine under TCG. $QEMU_EXTRA is added
# to the QEMU command line (e.g. QEMU_EXTRA="-icount shift=3").
set -u
machine=$1
kernel=$2
timeout_s=${3:-120}
log=${4:-/dev/null}

case "$machine" in
  virt)     args=(-M virt,gic-version=2 -cpu cortex-a53 -smp 4 -m 512M) ;;
  virt-el2) args=(-M virt,gic-version=2,virtualization=on -cpu cortex-a53 -smp 4 -m 512M) ;;
  raspi3b)  args=(-M raspi3b -cpu cortex-a53) ;;  # the BCM2837 always has A53s; -cpu only documents it
  virt-gicv3) args=(-M virt,gic-version=3 -cpu cortex-a53 -smp 4 -m 512M) ;;
  hvf)      args=(-M virt,gic-version=3 -accel hvf -cpu host -smp 4 -m 512M) ;;
  *) echo "unknown machine: $machine" >&2; exit 2 ;;
esac

out=$(mktemp)
trap 'rm -f "$out" "$out.timeout"' EXIT

# shellcheck disable=SC2086
qemu-system-aarch64 "${args[@]}" ${QEMU_EXTRA:-} -display none -monitor none -serial stdio \
  -semihosting-config enable=on,target=native -kernel "$kernel" </dev/null >"$out" 2>&1 &
qemu=$!

# Watchdog: SIGTERM after the timeout, SIGKILL if QEMU still lingers.
(
  sleep "$timeout_s"
  if kill -0 "$qemu" 2>/dev/null; then
    touch "$out.timeout"
    kill -TERM "$qemu" 2>/dev/null
    sleep 5
    kill -KILL "$qemu" 2>/dev/null
  fi
) >/dev/null 2>&1 &
watchdog=$!

wait "$qemu"
status=$?
kill "$watchdog" 2>/dev/null
wait "$watchdog" 2>/dev/null

cat "$out"
cp "$out" "$log" 2>/dev/null || true
if [ -e "$out.timeout" ]; then
  echo "TIMEOUT: QEMU killed after ${timeout_s}s" | tee -a "$log"
  exit 124
fi
# No semihosting (hvf): the kernel printed its status before powering off.
if [ "$status" = 0 ] && grep -aq '^\[exit\] ' "$out"; then
  status=$(grep -a '^\[exit\] ' "$out" | tail -1 | tr -dc '0-9')
fi
exit "$status"
