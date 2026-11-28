//! Board support.
//!
//! Exactly one board is compiled in:
//!
//! | feature     | board                                   | IRQ controller            | SMP bring-up     |
//! |-------------|-----------------------------------------|---------------------------|------------------|
//! | (default)   | Raspberry Pi Zero 2 W / Pi 3 / QEMU `raspi3b` | BCM2836 ARM-local controller | spin table     |
//! | `qemu-virt` | QEMU `virt`                             | GICv2 (GICv3 with `gicv3`) | PSCI `CPU_ON`   |
//!
//! Both boards use a PL011 UART for the console.

pub mod pl011;

#[cfg(not(feature = "qemu-virt"))]
pub mod bcm2836;
#[cfg(not(feature = "qemu-virt"))]
pub mod mailbox;
#[cfg(not(feature = "qemu-virt"))]
mod rpi;
#[cfg(not(feature = "qemu-virt"))]
pub use rpi::*;

#[cfg(all(feature = "qemu-virt", not(feature = "gicv3")))]
pub mod gic;
#[cfg(all(feature = "qemu-virt", feature = "gicv3"))]
pub mod gicv3;
#[cfg(all(feature = "qemu-virt", feature = "gicv3"))]
pub use gicv3 as gic;
#[cfg(all(any(feature = "gicv3", feature = "timer-virt"), not(feature = "qemu-virt")))]
compile_error!("the gicv3 and timer-virt features are for QEMU virt (feature qemu-virt)");
#[cfg(feature = "qemu-virt")]
pub mod psci;
#[cfg(feature = "qemu-virt")]
mod virt;
#[cfg(feature = "qemu-virt")]
pub use virt::*;

/// Maximum number of cores supported.
pub const MAX_CPUS: usize = 4;

/// What the Pi firmware reported at boot (VideoCore property mailbox). Only
/// the Pi has one: on QEMU `virt`, `firmware_info()` is always `None`.
#[derive(Debug, Clone, Copy)]
pub struct FirmwareInfo {
    /// Base of the ARM's memory (physical address).
    pub arm_base: u32,
    /// Size of the ARM's memory in bytes (the rest belongs to the GPU).
    pub arm_size: u32,
    /// Board revision code (e.g. 0x902120 for a Pi Zero 2 W).
    pub board_revision: u32,
    /// Firmware revision (a build timestamp).
    pub firmware_revision: u32,
}

/// An interrupt source decoded by the board's interrupt controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Irq {
    /// This core's generic timer fired.
    Timer,
    /// Another core asked this one to reschedule.
    Reschedule,
    /// The console UART received data (enabled with `enable_uart_irq`,
    /// delivered to core 0).
    Uart,
    /// Some other interrupt (id is controller specific).
    Other(u32),
}
