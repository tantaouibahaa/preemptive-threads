//! Job-control and process-limit checks, run by the OS test kernel. Exits 0
//! on success or the number of the failed check.
//!
//! - `jobctl leader`: run as the console's session leader. Who may call
//!   `setfg`, a background job waiting for its turn to switch raw mode,
//!   which process groups `spawn` accepts, and the per-process child limit;
//! - `jobctl bg` / `jobctl raw` / `jobctl fg`: the children it starts;
//! - `jobctl spawnone`: one `spawn` of `hello`; exits 0 if it was refused
//!   with `EAGAIN` (the kernel's reserved process-table slots);
//! - `jobctl spawnloop`: keeps spawning `sleep 100` into its own group
//!   until it is killed (Ctrl-C racing with spawn).
#![no_std]
#![no_main]

use ulib::prelude::*;
use ulib::{errno, nr, SpawnAttr};

ulib::entry!(main);

macro_rules! check {
    ($n:expr, $cond:expr) => {
        if !$cond {
            eprintln!("jobctl: check {} failed: {}", $n, stringify!($cond));
            return $n;
        }
    };
}

const MAX_CHILDREN: usize = 64;

/// `wait` without blocking: `Some(status)` once `pid` has exited.
fn try_wait(pid: i64) -> Option<i32> {
    let mut status = 0i32;
    // SAFETY: `status` is a valid i32.
    let r = unsafe { ulib::syscall(nr::WAIT, pid as u64, &mut status as *mut i32 as u64, 1) };
    (r == pid).then_some(status)
}

fn start(mode: &str, arg: &str, attr: &SpawnAttr) -> Result<i64, Errno> {
    ulib::spawn_path("/test/jobctl", &["jobctl", mode, arg], Some(attr))
}

fn run_leader() -> i32 {
    let me = ulib::getpid() as u32;
    let me_s = format!("{}", me);
    let new_group = SpawnAttr::new().fd(0, 0).fd(1, 1).fd(2, 2).group(0);
    // Only groups of our own session.
    check!(1, ulib::setfg(999_999) == -errno::EPERM);
    check!(2, ulib::spawn_path("hello", &["hello"], Some(&SpawnAttr::new().fd(1, 1).group(999_999))).err() == Some(Errno(errno::EPERM)));

    // A background job may not take the foreground (or drop it).
    let bg = start("bg", &me_s, &new_group);
    check!(3, bg.is_ok());
    check!(4, ulib::wait_pid(bg.unwrap()) == Ok(0));

    // A background job that wants raw mode waits until it is the foreground.
    let raw = start("raw", &me_s, &new_group);
    check!(5, raw.is_ok());
    let raw = raw.unwrap();
    ulib::sleep_ms(50);
    check!(6, try_wait(raw).is_none());
    check!(7, ulib::setfg(raw as u32) == 0);
    check!(8, ulib::wait_pid(raw) == Ok(0));
    check!(9, ulib::setfg(0) == raw);

    // The foreground job may not hand the console to us or to nobody.
    let fg = start("fg", &me_s, &new_group);
    check!(10, fg.is_ok());
    let fg = fg.unwrap();
    check!(11, ulib::setfg(fg as u32) == 0);
    check!(12, ulib::wait_pid(fg) == Ok(0));
    check!(13, ulib::setfg(0) == fg);

    // A group of our session is fine for spawn.
    let a = ulib::spawn_path("sleep", &["sleep", "100"], Some(&SpawnAttr::new().fd(1, 1).group(0)));
    check!(14, a.is_ok());
    let a = a.unwrap();
    let b = ulib::spawn_path("sleep", &["sleep", "100"], Some(&SpawnAttr::new().fd(1, 1).group(a as u32)));
    check!(15, b.is_ok());

    // At most MAX_CHILDREN children (running or not yet waited for).
    let mut kids = vec![a, b.unwrap()];
    let err = loop {
        match ulib::spawn_path("sleep", &["sleep", "100"], Some(&SpawnAttr::new().fd(1, 1))) {
            Ok(pid) => kids.push(pid),
            Err(e) => break e,
        }
        check!(16, kids.len() <= MAX_CHILDREN);
    };
    check!(17, err == Errno(errno::EAGAIN) && kids.len() == MAX_CHILDREN);
    for &k in &kids {
        check!(18, ulib::kill(k) == 0);
    }
    for &k in &kids {
        check!(19, ulib::wait_pid(k) == Ok(ulib::STATUS_KILLED));
    }
    println!("jobctl ok: setfg rules (leader {}), bg raw waits for its turn, spawn groups, {} children max", me, MAX_CHILDREN);
    0
}

fn main(args: Args) -> i32 {
    let me = ulib::getpid() as u32;
    // The leader passes its pid, which is also its process group.
    let leader = args.str(2).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    match args.str(1) {
        Some("leader") => run_leader(),
        Some("bg") => {
            check!(30, ulib::setfg(me) == -errno::EPERM);
            check!(31, ulib::setfg(0) == -errno::EPERM);
            check!(32, ulib::setfg(leader) == -errno::EPERM);
            0
        }
        Some("raw") => {
            check!(40, ulib::console_raw(0, true) == 0);
            check!(41, ulib::console_raw(0, false) == 0);
            0
        }
        Some("fg") => {
            // Wait until the leader has made us the foreground (asking for
            // line mode waits for that).
            check!(54, ulib::console_raw(0, false) == 0);
            check!(50, ulib::setfg(0) == -errno::EPERM);
            check!(53, ulib::setfg(leader) == -errno::EPERM);
            check!(51, ulib::setfg(999_999) == -errno::EPERM);
            check!(52, ulib::setfg(me) == me as i64);
            0
        }
        Some("spawnone") => match ulib::spawn_path("hello", &["hello"], None) {
            Err(e) if e == Errno(errno::EAGAIN) => 0,
            Err(_) => 60,
            Ok(pid) => {
                let _ = ulib::wait_pid(pid);
                61
            }
        },
        Some("spawnloop") => loop {
            let _ = ulib::spawn_path("sleep", &["sleep", "100"], Some(&SpawnAttr::new().fd(1, 1)));
            ulib::yield_now();
        },
        _ => 99,
    }
}
