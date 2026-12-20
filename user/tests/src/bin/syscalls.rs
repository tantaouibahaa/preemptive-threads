//! Exercises the simple system calls and the kernel's pointer checks.
//! Exits 0 on success or the number of the failed check.
#![no_std]
#![no_main]

use ulib::{errno, nr, println, Args};

ulib::entry!(main);

fn main(_args: Args) -> i32 {
    let pid = ulib::getpid();
    if pid <= 0 {
        return 1;
    }
    let cpu = ulib::cpu();
    if !(0..4).contains(&cpu) {
        return 2;
    }
    let t0 = ulib::uptime_ns();
    if ulib::sleep_ns(20_000_000) != 0 {
        return 3;
    }
    let slept = ulib::uptime_ns() - t0;
    if slept < 20_000_000 {
        return 4;
    }
    if ulib::yield_now() != 0 {
        return 5;
    }
    // SAFETY (all calls below): bad pointers on purpose; the kernel must
    // reject them with EFAULT instead of touching them.
    // A kernel address (the boot area / RAM of both boards).
    if unsafe { ulib::syscall(nr::WRITE, 1, 0x8_0000, 8) } != -errno::EFAULT {
        return 6;
    }
    if unsafe { ulib::syscall(nr::WRITE, 1, 0x4008_0000, 8) } != -errno::EFAULT {
        return 7;
    }
    // The unmapped start of the user window.
    if unsafe { ulib::syscall(nr::WRITE, 1, 0x40_0000_0000, 8) } != -errno::EFAULT {
        return 8;
    }
    // A range that wraps around the address space.
    if unsafe { ulib::syscall(nr::WRITE, 1, u64::MAX - 4, 16) } != -errno::EFAULT {
        return 9;
    }
    if ulib::write(7, b"x") != -errno::EBADF {
        return 10;
    }
    if unsafe { ulib::syscall(999, 0, 0, 0) } != -errno::ENOSYS {
        return 11;
    }
    // wait() with a status pointer into kernel memory, then with no child.
    if unsafe { ulib::syscall(nr::WAIT, u64::MAX, 0x8_0000, 0) } != -errno::EFAULT {
        return 12;
    }
    if ulib::wait(-1).0 != -errno::ECHILD {
        return 13;
    }
    // hwinfo: into kernel memory, across the end of the stack, then for real.
    if unsafe { ulib::syscall(nr::HWINFO, 0x8_0000, 0, 0) } != -errno::EFAULT {
        return 14;
    }
    if unsafe { ulib::syscall(nr::HWINFO, 0x40_4000_0000 - 64, 0, 0) } != -errno::EFAULT {
        return 15;
    }
    let Ok(hw) = ulib::hwinfo() else { return 16 };
    if !(1..=3).contains(&hw.boot_el) || hw.cpus_online != 4 || hw.cntfrq == 0 || hw.midr == 0 {
        return 17;
    }
    if hw.ram_end <= hw.ram_start || hw.machine.is_empty() || hw.platform.is_empty() {
        return 18;
    }
    println!("syscalls ok: pid={} cpu={} slept {} us, {} at EL{}", pid, cpu, slept / 1000, hw.machine, hw.boot_el);
    0
}
