//! `hwinfo`: what the kernel learned about the machine at boot: the
//! machine, the exception level it was entered at, MIDR, the counter
//! frequency, the RAM range, the Pi firmware's answers and the cores
//! online.
#![no_std]
#![no_main]

use ulib::prelude::*;

ulib::entry!(main);

fn cpu_name(midr: u64) -> String {
    let (implementer, variant, part, rev) = ((midr >> 24) & 0xff, (midr >> 20) & 0xf, (midr >> 4) & 0xfff, midr & 0xf);
    match (implementer, part) {
        (0x41, 0xd03) => format!("Cortex-A53 r{}p{}", variant, rev),
        _ => format!("implementer {:#x}, part {:#x}, r{}p{}", implementer, part, variant, rev),
    }
}

fn main(_args: Args) -> i32 {
    let h = match ulib::hwinfo() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("hwinfo: {}", e);
            return 1;
        }
    };
    println!("machine:  {} (platform: {})", h.machine, h.platform);
    println!("cpu:      MIDR {:#x} ({}), entered at EL{}, {} cores online", h.midr, cpu_name(h.midr), h.boot_el, h.cpus_online);
    println!("timer:    CNTFRQ {} Hz", h.cntfrq);
    println!("ram:      {:#x}-{:#x} ({} MiB)", h.ram_start, h.ram_end, (h.ram_end - h.ram_start) >> 20);
    match h.firmware {
        Some(f) => println!(
            "firmware: ARM memory {:#x}+{:#x} ({} MiB), board rev {:#x}, firmware rev {:#x}",
            f.arm_base,
            f.arm_size,
            f.arm_size >> 20,
            f.board_revision,
            f.firmware_revision
        ),
        None => println!("firmware: none (no Pi firmware on this machine)"),
    }
    0
}
