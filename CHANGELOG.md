# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project
uses [Semantic Versioning](https://semver.org/).

## [2.0.0] - unreleased

The repository grows from a threading library into **pt-os**, a tiny
multicore OS: isolated user programs at EL0, system calls, a RAM file
system, pipes, an interactive console and a shell, on all three QEMU
machines in CI. The core crate gains the mechanisms pt-os is built on. It
is now a Cargo workspace: the core crate stays at the root, `os/` is the
kernel and `user/` holds the programs.

### Added
- Core crate: EL0 support. `arch::user::run_user` enters user code with
  `eret` and comes back on any exception or a kill. There are lower-EL
  sync and IRQ vectors, fault decoding (`classify`, `FaultKind`), and
  SP_EL0, TPIDR_EL0 and TTBR0 per thread.
- Core crate: user address spaces. 4 KiB page tables in a 1 GiB user
  window, AP/nG/UXN/PXN bits, an 8-bit ASID allocator, broadcast TLB
  invalidation, and a physical frame allocator over the RAM the kernel
  does not use.
- Core crate: interruptible waits (`Thread::interrupt`,
  `wait_until_interruptible`, `sleep_interruptible`) and per-thread CPU
  time.
- Core crate: the PL011 receive interrupt on QEMU `virt` (GIC SPI 33) and
  the Pi (BCM2835 IRQ 57), with a console receive hook.
- pt-os (`os/`): a process table, `spawn`/`wait`/`kill`, process groups,
  a static ELF64 loader with W^X, VMAs, `sbrk`, and checked
  `copy_from_user`/`copy_to_user`. A user fault kills only the process,
  with one line giving the fault, address and pc. Every frame and the ASID
  are returned on exit.
- pt-os: 27 system calls (`svc #0`, number in x8): processes, files,
  directories, pipes, `dup2`, `procinfo`/`sysinfo`/`hwinfo`, the
  foreground group and console `ioctl`s.
- pt-os: a writable ramfs unpacked from a cpio initrd generated at build
  time, per-process fd tables, pipes with EOF and `EPIPE`, `/dev/console`
  and `/dev/null`.
- pt-os: a console line discipline (echo, backspace, Ctrl-U, Ctrl-D, raw
  mode, Ctrl-C kills the foreground group), and `/bin/sh` started at
  boot and restarted if it exits.
- `user/ulib`: `_start` with argv, system call wrappers,
  `println!`/`eprintln!`, a global allocator over `sbrk`, `File`,
  `LineReader`, `SpawnAttr`.
- Userland:
  - `sh`: pipelines, `<` `>` `>>`, `&` jobs, `;` and `&&` lists, `jobs`,
    `wait`, `kill`, `cd`, `pwd`, `exit`, `help`. Ctrl-C interrupts the
    foreground job, or the job a `wait` is waiting for.
  - `ls`, `cat`, `echo`, `wc`, `grep`, `ps` and `top` (per-core load).
  - `primes`, `mandel` (4 worker processes over pipes), `stress`,
    `crash`, `spin`, `sleep`, `rm`, `mkdir` and `hello`.
- Tests:
  - `os/examples/os_test.rs`, 34 OS tests: faults, isolation, ASIDs,
    32 processes over 4 cores, process and file-system limits, VFS, pipes,
    `EINTR`, the line discipline, Ctrl-C, job control, a shell session,
    three fuzzers, and resources back at their baseline.
  - `scripts/shell-session.py`, 22 checks typed into the real serial
    port.
  - `make test` runs the thread tests, the OS tests and the shell session
    on `virt`, `virt-el2` and `raspi3b`, locally and in CI.
- `make run-os-virt` / `make run-os-raspi3b` (interactive shell), `make
  build/pt-os-kernel8.img` (Pi image).
- `scripts/shell-session.py --record` and `scripts/cast2gif.py`, which
  produced `docs/demo.gif`.
- `docs/ARCHITECTURE.md` section 6: address spaces, EL0/EL1
  transitions, the path of a system call, the file system, pipes, the
  console, jobs and Ctrl-C, and the process lifecycle.
- `make sdkit`: the Pi SD card kit in `build/sdkit/` (all five images, the
  firmware, device tree and `disable-bt` overlay of one pinned firmware
  release, `config.txt`, `README.txt`, `SHA256SUMS`), each image checked
  for semihosting calls and Crypto-extension instructions; `make
  sdkit-sync` copies it into a folder. The images are also checked for
  Cortex-A53 erratum 835769 pairs (`scripts/a53-835769-check.py`).
- `uart0.img` (`tools/uart0`): a few hundred bytes of assembly that set
  up GPIO14/15 and the PL011, print a line every second, report received
  bytes and toggle the ACT LED, to check wiring and `config.txt` first.
- Boot breadcrumbs: exception level, MIDR, CNTFRQ, SCTLR, the RAM range,
  board and firmware revision, `cpuN online`.
- `hwinfo` (system call 26, `ulib::hwinfo`, `/bin/hwinfo`): the boot
  facts of the `[boot]` lines (exception level at entry, MIDR, CNTFRQ, RAM
  range, the firmware's ARM memory, board and firmware revision, cores
  online, platform and machine name, the Pi model decoded from the board
  revision); `preemptive_threads::boot_info()` in the core crate. The
  first command to type on a real Pi (`sdkit/README.txt`); checked by the
  shell session on every machine and by `/test/syscalls` (`EFAULT` on bad
  buffers).
- ACT LED on the Pi (GPIO29, active low on the Zero 2 W): a 1 Hz
  heartbeat from core 0's timer tick, and a 5 Hz blink after a panic or
  fatal exception (no locks, exceptions masked, busy-wait on the counter).
  Nothing on QEMU `virt`. `platform::set_act_led` and `set_heartbeat` let
  an application drive it (the demo blinks it at 2 Hz from a thread).
  Thread test `act_led_heartbeat` reads GPFSEL2 and GPLEV0 back on
  `raspi3b`.
- On the Pi the RAM range comes from the firmware (property mailbox,
  `GET_ARM_MEMORY`), capped at 448 MiB; the GPU's memory is unmapped.
- `slow-uart` feature (`make test FEATURES=slow-uart`): a PL011 as slow as
  a real one at 115200 baud, for the emulator.
- Thread tests `console_write_keeps_irqs_on` and `memory_map`, and a check
  that no stray interrupt fired (`stray_irqs`).
- `hvf` feature (`gicv3` + `timer-virt`) and `make test-hvf`: every suite
  on the Mac's own cores under Apple's Hypervisor.framework (GICv3 driver,
  EL1 virtual timer, `[exit] <status>` plus PSCI `SYSTEM_OFF` instead of
  semihosting). `HVF_MACHINE=virt-gicv3` runs the same images under TCG.
- Hostile test modes: `FEATURES=garbage-reset` (garbage in the EL1/EL2
  registers and a pattern in all RAM before `_start`), `poison-heap`
  (0xA5 on allocation, 0x5A on free), `stack-paint` (high-water marks of
  every stack), `CHECKS=1` (overflow checks and debug assertions),
  `QEMU_EXTRA` (e.g. `-icount shift=N`), and `scripts/campaign.sh` to boot
  one suite many times.
- Fuzzers in the OS tests, with fixed seeds in CI: `/test/fuzz` (random
  and adversarial system calls from worker processes, resources checked
  against the baseline), console input (random bytes typed into a live
  shell with jobs running) and ELF images (mutated programs given to
  `spawn`). `PT_TESTS`/`PT_TEST_REPEAT` select and repeat tests in both
  test kernels.
- `procinfo` reports the system call each process is in (`ProcInfo::syscall`).
- CI also runs every suite on `virt-gicv3`: the `hvf` images under TCG.

### Changed
- pt-os limits, so user programs cannot take the kernel down: file
  contents may use 24 MiB of heap, at most 2048 inodes and 256 pipes
  (`ENOSPC`/`ENFILE` beyond); a process may have 64 children and map a
  quarter of RAM; 4 process-table slots and 4 MiB of frames are kept for
  the kernel, so it can always restart the shell.
- pt-os: `/bin`, `/dev` and `/etc` are read-only for processes (`EROFS`;
  devices can still be written). A trailing `/` on a non-directory is
  `ENOTDIR`.
- pt-os job control: the shell the kernel starts leads the console's
  session. Only the foreground group may read the console or switch raw
  mode; other processes wait until they are the foreground. `setfg` is
  limited to the session leader, the foreground group and whoever set the
  current foreground, and returns the previous group; a `spawn` group must
  be new, the caller's own or one of its session.
- pt-os: exit codes keep their low 8 bits (POSIX); pids wrap around below
  `i32::MAX`, skipping pids still in use.
- Threads run with SErrors unmasked; a kernel SError is reported at EL1
  with its syndrome decoded and the thread it hit.
- `Builder::cpu` with a core that is not online fails with `InvalidCpu`.
- The README leads with pt-os. The library documentation is shorter,
  and the real-Pi guide includes `kernel_address=0x80000`.
- The workspace crates are versioned 2.0.0.
- Thread tests that count timer ticks compare with the core's own tick
  rate just before (TCG on a busy host drops ticks); `sleep_accuracy`
  checks wake-ups against each sleeper's real deadline and only calls a
  sleep late if the cores kept ticking (`-icount` can jump the clock).

### Fixed
- EL1 executes only the kernel's code. All RAM used to be mapped
  writable and executable at EL1 (no PXN, `SCTLR_EL1.WXN` clear), so a
  user process's frames could be run by the kernel through the identity
  map (a ret2dir-style surface). Now every RAM block is PXN except the
  2 MiB block holding the code, which a level-3 table maps page by page:
  the code read-only and executable, the rest PXN; WXN is set, and no
  frame shares that block. `make test-pxn` checks that a kernel call
  into a user frame takes an instruction abort.
- `free_frame` detects a double free, or a frame the allocator never
  handed out, with a bitmap of allocated frames and panics
  (`try_free_frame` returns the error).
- A fatal exception stops the other cores (`stop_other_cpus`, as the panic
  handler does), so they no longer keep running threads, user code
  included. `TPIDR_EL1` is zeroed before the vectors are installed, so a
  fatal exception at boot does not read it as a per-core pointer.
  `sync_icache` saturates instead of overflowing for a range that ends near
  the top of the address space. All three were found by Basalt's proofs.
- The thread test kernel's watchdog is disarmed before the verdict, so
  it cannot fire after a non-semihosting exit.
- Console output no longer keeps IRQs masked while it waits for the UART:
  at 115200 baud a 4 KiB write used to mask them for a third of a second.
- `kill` published the killed flag before the kill status, so a process
  could exit as `killed` instead of `interrupted` after Ctrl-C.
- Boot writes CNTHCTL_EL2, MDCR_EL2, SCTLR_EL2, MDSCR_EL1, PMUSERENR_EL0
  and the timer controls in full (their reset values are UNKNOWN on
  hardware), and every BCM2835 interrupt source the firmware may have left
  enabled is disabled; one that fires anyway is disabled and counted.
- GPIO15 (RXD) gets a pull-up, GPIO32/33 are taken off the UART, and the
  pull-up/down sequence waits on the counter.
- No AES/SHA instructions: `cortex-a53` implies the Crypto extension, which
  the BCM2837 lacks.
- Scheduler: a core's current priority is published under its run-queue
  lock and wake-ups decide on preemption under it, and `finish_switch`
  clears `on_cpu` before looking at the state, so a woken thread can no
  longer be stranded behind a lower-priority thread (under FIFO,
  forever). Priority-inheritance boosts are serialised with queueing, so
  a boost cannot land in the old band.
- Scheduler: a thread's core and switch-in time are stored before it is
  marked running; the idle loop looks for work again before `wfi`;
  `Thread::cpu_time` never goes backwards; an early or spurious timer
  interrupt no longer counts as a tick; `sleep(Duration::MAX)` sleeps
  instead of panicking.
- pt-os: a console read no longer returns a false end of file when two
  readers are woken for one line; `readdir` no longer skips an entry it
  could not copy out; a child spawned while its group is being killed
  (Ctrl-C) is refused or killed too.
- Boot: VTTBR_EL2 is written (VMID 0 on every core, so broadcast TLB
  invalidations reach all of them), TPIDRRO_EL0 is zeroed and TCR_EL1.TG1
  no longer uses a reserved encoding. The firmware's x0 (the device tree)
  is kept (`arch::boot::firmware_dtb`).
- PL011 init (kernel and `uart0.img`) lets the firmware's last bytes go
  out before disabling the UART (it used to wait for BUSY with the UART
  disabled, which can hang), flushes the FIFOs and masks every interrupt.
  The BCM2836 AXI-outstanding interrupt is disabled at 0x30 (0x2C is the
  counters).
- Cortex-A53 erratum 835769 (the Pi Zero 2 W is r0p4): built with the
  `fix-cortex-a53-835769` target feature.
- pt-os console: a line typed ahead while a job runs is no longer dropped
  when the foreground changes (the shell then read an empty line; found
  under HVF). When the console's session ends, its unread input is
  dropped, so the next shell does not read the old one's typeahead or its
  next Ctrl-D (found by the console input fuzz).
- pt-os: killing one process of a group no longer makes `spawn` into that
  group fail with `EINTR` until it has exited; only a kill of the whole
  group (Ctrl-C) does (found by the system call fuzzer).

### Not yet verified
- Real Raspberry Pi Zero 2 W hardware. Everything is verified on QEMU
  `raspi3b`, which boots the image the way the firmware does.

## [1.0.0] - 2026-11-25

A rewrite of the kernel. 1.0 is the first release that is verified end to end:
a self-checking test kernel runs on three QEMU configurations in CI.

### Added
- SMP: all four cores run threads. Secondaries are started with PSCI
  `CPU_ON` on QEMU `virt` and through the firmware spin table on the
  Raspberry Pi. There are per-core run queues, idle threads, IRQ stacks and
  timers, plus work stealing and reschedule IPIs (GIC SGI / ARM-local
  mailbox).
- BCM2836/7 ARM-local interrupt controller driver for the Pi Zero 2 W and
  QEMU `raspi3b`.
- Identity-mapped MMU with caches on every core, required for atomics on
  real Cortex-A53 hardware.
- Complete EL3/EL2 to EL1 drop (CNTHCTL_EL2, CNTVOFF_EL2, CPTR_EL2,
  VPIDR/VMPIDR_EL2, SCTLR_EL1).
- Blocking primitives: wait queues, `Mutex` with priority inheritance and
  hand-off, `Semaphore`, `Condvar`, bounded MPMC `channel`, `sleep` on a
  deadline queue, and `JoinHandle::join` returning the thread's value.
- Kernel heap (`linked_list_allocator`), stack pool with overflow canaries,
  and reaping of finished threads.
- Round-robin (time-sliced) and FIFO policies, four priority bands, CPU
  affinity, runtime statistics (`stats()`), scheduler state dump.
- Fatal exception reports (ESR/ELR/FAR/SPSR, decoded class, registers).
- `examples/test_kernel.rs` with 16 tests and semihosting exit codes;
  `make test-virt`, `make test-virt-el2` and `make test-raspi3b`; GitHub
  Actions runs all three, plus clippy, docs and an MSRV build.
- `docs/ARCHITECTURE.md`, and a real-hardware guide in the README.

### Changed
- Yield, block, exit and IRQ preemption share one context-switch path. IRQs
  save the full register file including all SIMD registers.
- A single concrete global kernel replaces the type-punned
  `get_global_kernel::<A, S>()`. The scheduling policy is a run-time enum.
- PL011 divisor set for the Pi's 48 MHz UART clock (IBRD 26, FBRD 3).
- Builds on stable Rust 1.88 or newer, without `build-std`.
- The license field now matches the shipped license file (MIT).

### Fixed
- The crate did not compile (`kernel.rs`).
- New threads started with IRQs masked and a null return address.
- Cooperative switches left the IRQ save context stale and restored NZCV
  as SPSR.
- The lock-free run queue leaked one allocation per push and could use
  freed nodes.
- `join()` always failed, `current_thread_id()` always returned 1, and
  `ThreadBuilder::spawn` ignored its closure.
- Exception handlers returned into the faulting instruction.

### Removed
- x86-era leftovers: the signal-based timer, the `std-shim` stub
  architecture, unused error types and the stale `fuzz/` targets.
- Debug JSON and `[DEBUG]` output on hot paths.

## [0.6.0] and earlier

Single-core prototypes. Up to 0.1.x they were x86_64 user-space experiments
(signals for preemption). 0.2-0.6 moved to bare-metal AArch64 with
timer-driven switching on one core of the Pi Zero 2 W. These versions are
superseded by 1.0.0.
