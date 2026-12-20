//! System call fuzzer.
//!
//! ```text
//! fuzz <seed> <rounds> <calls>          master: run <rounds> workers, one at a time
//! fuzz worker <seed> <calls> <depth>    one worker (started by the master)
//! ```
//!
//! A worker makes `<calls>` system calls chosen by a seeded xorshift:
//! random numbers in and out of range with random or adversarial
//! arguments (NULL, kernel addresses, unaligned pointers, huge lengths,
//! ranges that cross into unmapped pages, random fds), and structured
//! sequences: file churn in `/tmp/fz`, pipe storms, `cat` pipe chains,
//! spawn/kill/wait storms (including nested workers), `sbrk` extremes,
//! fd juggling, tiny `readdir`/`getcwd` buffers. It only ever writes to
//! its own scratch memory, so whatever the kernel does with a bad
//! argument, the worker survives unless the kernel is wrong.
//!
//! The master gives each worker no fds, a time budget (a worker blocked
//! in a pipe it holds both ends of is killed: that is a kill-path test
//! too), reaps it, and removes everything it created. Per worker it
//! collects which result (success or errno) each system call returned.
//! The kernel's test checks that nothing panicked and that frames, ASIDs,
//! processes, file bytes, inodes and pipes are back to where they were.
//!
//! Prints `fuzz ok: ...` and exits 0, or exits 1 when a worker died of a
//! fault (which means the kernel corrupted its memory or registers).
#![no_std]
#![no_main]

use ulib::prelude::*;
use ulib::{errno, nr, SpawnAttr};

ulib::entry!(main);

const PAGE: u64 = 4096;
const USER_BASE: u64 = 0x40_0000_0000;
const USER_END: u64 = 0x40_4000_0000;
const STACK_BOTTOM: u64 = USER_END - 64 * 1024;
const MAX_FDS: u64 = 32;
const NSYS: usize = 29; // syscall numbers 0..=26, plus 2 out of range
const SCRATCH: usize = 5 * PAGE as usize;
/// After the scratch area: what a valid call may write past a pointer we
/// handed out (a 4 KiB read chunk, `procinfo` of 255 processes) lands
/// here, not in our other data.
const MARGIN: usize = 16 * 1024;
const STATS: &str = "/tmp/fz.stats";
/// What a worker found wrong (it has no fds to print to).
const FAIL: &str = "/tmp/fz.fail";

/// Record a broken invariant for the master and exit with `code`.
fn fail(code: i32, msg: String) -> ! {
    if let Ok(f) = ulib::File::open(FAIL, ulib::O_WRITE | ulib::O_CREATE | ulib::O_APPEND) {
        let _ = f.write_all(msg.as_bytes());
        let _ = f.write_all(b"\n");
    }
    ulib::exit(code)
}
/// Per worker (and nested worker), in milliseconds.
const BUDGET_MS: u64 = 3000;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
}

fn main(args: Args) -> i32 {
    let num = |i| args.get(i).and_then(ulib::parse_u64);
    if args.str(1) == Some("chain") {
        // fuzz chain <depth> <reps>: only pipe chains, verbose (debugging).
        let (Some(depth), Some(reps)) = (num(2), num(3)) else {
            return 2;
        };
        let mut w = Worker::new(1, 2);
        for _ in 0..reps {
            w.chain(depth as usize, true);
        }
        return 0;
    }
    if args.str(1) == Some("worker") {
        let (Some(seed), Some(calls), Some(depth)) = (num(2), num(3), num(4)) else {
            return 2;
        };
        return Worker::new(seed, depth).run(calls);
    }
    let (Some(seed), Some(rounds), Some(calls)) = (num(1), num(2), num(3)) else {
        eprintln!("usage: fuzz <seed> <rounds> <calls>");
        return 2;
    };
    master(seed, rounds, calls)
}

// ---------------------------------------------------------------------------
// Master
// ---------------------------------------------------------------------------

fn names(dir: &str) -> Vec<String> {
    ulib::read_dir(dir).map(|v| v.into_iter().map(|e| e.name).collect()).unwrap_or_default()
}

/// Remove `path` and everything below it.
fn remove_tree(path: &str) {
    if let Ok(entries) = ulib::read_dir(path) {
        for e in entries {
            remove_tree(&format!("{}/{}", path, e.name));
        }
    }
    ulib::unlink(path);
}

/// Remove what a worker left behind: /tmp/fz, and anything new in / or
/// /tmp (a random path made of random bytes can land there).
fn clean(root: &[String], tmp: &[String]) {
    remove_tree("/tmp/fz");
    for n in names("/") {
        if !root.contains(&n) {
            remove_tree(&format!("/{}", n));
        }
    }
    for n in names("/tmp") {
        if !tmp.contains(&n) && n != "fz.stats" && n != "fz.fail" {
            remove_tree(&format!("/tmp/{}", n));
        }
    }
}

fn master(seed: u64, rounds: u64, calls: u64) -> i32 {
    let root = names("/");
    let tmp = names("/tmp");
    let mut seen = [0u64; NSYS];
    let (mut ok, mut timeouts, mut died, mut faults, mut total, mut broken) = (0, 0, 0, 0, 0u64, 0);
    let t0 = ulib::uptime_ns();
    for r in 0..rounds {
        let s = seed.wrapping_mul(1_000_003).wrapping_add(r);
        let argv = ["fuzz", "worker", &format!("{}", s), &format!("{}", calls), "0"];
        let attr = SpawnAttr::new().only_mapped_fds().group(0);
        let pid = match ulib::spawn_path("/test/fuzz", &argv, Some(&attr)) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("fuzz: spawn worker: {:?}", e);
                return 1;
            }
        };
        let start = ulib::uptime_ns();
        let status = loop {
            if let Ok(Some((_, st))) = wait_nohang(pid) {
                break st;
            }
            if ulib::uptime_ns() - start > BUDGET_MS * 1_000_000 {
                let stuck: Vec<String> = ulib::procinfo()
                    .iter()
                    .filter(|q| q.state == 'S' && q.name == "fuzz" && q.pid as i64 != ulib::getpid())
                    .map(|q| format!("pid {} in syscall {}", q.pid, q.syscall))
                    .collect();
                eprintln!("fuzz: worker seed {} over its budget ({}), killed", s, stuck.join(", "));
                ulib::kill(pid);
                ulib::wait(pid);
                timeouts += 1;
                break i32::MIN;
            }
            ulib::sleep_ms(1);
        };
        match status {
            0 => ok += 1,
            i32::MIN => {}
            st if ulib::is_fault_status(st) => {
                faults += 1;
                eprintln!("fuzz: worker seed {} died: {}", s, ulib::status_text(st));
            }
            st => {
                died += 1;
                eprintln!("fuzz: worker seed {} ended early: {}", s, ulib::status_text(st));
            }
        }
        // The worker's result masks, if it got to write them.
        if let Ok(data) = ulib::File::read_only(STATS).and_then(|f| f.read_to_end()) {
            for (i, w) in data.as_chunks::<8>().0.iter().take(NSYS + 1).enumerate() {
                let v = u64::from_le_bytes(*w);
                if i < NSYS {
                    seen[i] |= v;
                } else {
                    total += v;
                }
            }
        }
        ulib::unlink(STATS);
        if let Ok(msg) = ulib::File::read_only(FAIL).and_then(|f| f.read_to_string()) {
            eprint!("fuzz: worker seed {}: {}", s, msg);
            broken += 1;
        }
        ulib::unlink(FAIL);
        clean(&root, &tmp);
    }
    let ms = (ulib::uptime_ns() - t0) / 1_000_000;
    let mut cover = String::new();
    let mut paths = 0;
    for (n, m) in seen.iter().enumerate().filter(|(_, m)| **m != 0) {
        cover.push_str(&format!(" {}:", n));
        if m & (1 << 63) != 0 {
            cover.push_str("ok");
        }
        for e in 1..63 {
            if m & (1 << e) != 0 {
                cover.push_str(&format!(",{}", e));
            }
        }
        paths += m.count_ones();
    }
    println!(
        "fuzz {}: seed {}, {} workers ({} finished, {} timed out, {} ended early, {} faulted, {} broke an invariant), {} calls, {} ms",
        if faults + broken == 0 { "ok" } else { "FAILED" },
        seed, rounds, ok, timeouts, died, faults, broken, total, ms
    );
    println!("fuzz results (syscall:ok,errno...): {} distinct;{}", paths, cover);
    if faults != 0 || broken != 0 {
        1
    } else {
        0
    }
}

fn wait_nohang(pid: i64) -> Result<Option<(i64, i32)>, Errno> {
    let mut status = 0i32;
    // SAFETY: `status` is a valid i32.
    let r = unsafe { ulib::syscall(nr::WAIT, pid as u64, &mut status as *mut i32 as u64, 1) };
    Errno::check(r).map(|r| if r == 0 { None } else { Some((r, status)) })
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

struct Worker {
    rng: Rng,
    depth: u64,
    seed: u64,
    /// Our only writable memory for the kernel to write into: scratch on
    /// the heap, and two pages at the very end of the heap (`edge`).
    scratch: Vec<u8>,
    edge: u64,
    brk: u64,
    children: [i64; 64],
    nchildren: usize,
    seen: [u64; NSYS],
    calls: u64,
    no_fds: SpawnAttr,
}

const KERNEL_ADDRS: [u64; 10] = [
    0,
    8,
    0x8_0000,       // Pi kernel image
    0x4008_0000,    // virt kernel image
    0x0900_0000,    // virt PL011
    0x3f20_1000,    // Pi PL011
    0x4000_0000,    // virt RAM / Pi local block
    0x0800_0000,    // virt GIC
    0xffff_0000_0000_0000,
    0x8000_0000_0000_0000,
];

const PATHS: [&str; 22] = [
    "/tmp/fz/a",
    "/tmp/fz/b",
    "/tmp/fz/d",
    "/tmp/fz/d/e",
    "/tmp/fz/d/",
    "/tmp/fz/a/",
    "/tmp/fz/../fz/a",
    "/tmp/fz/./d/../b",
    "/tmp/fz/d/e/f/g",
    "/tmp/fz",
    "a",
    "d/e",
    "/bin/sh",
    "/bin",
    "/etc/motd",
    "/dev",
    "/nonexistent/x",
    "/",
    "",
    "..",
    "/tmp/fz/0123456789012345678901234567890123456789012345678901234567890123456789",
    "/tmp/fz//a",
];

const DIRS: [&str; 5] = ["/tmp/fz", "/tmp/fz/d", "/bin", "/etc", "/tmp/fz/nope"];

impl Worker {
    fn new(seed: u64, depth: u64) -> Self {
        let scratch = vec![0u8; SCRATCH + MARGIN];
        // Two pages of our own at the end of the heap: anything past them
        // is unmapped up to the guard page.
        let edge = ulib::sbrk(0) as u64;
        let edge = (edge + PAGE - 1) & !(PAGE - 1);
        let cur = ulib::sbrk(0) as u64;
        ulib::sbrk((edge + 2 * PAGE - cur) as i64);
        let brk = ulib::sbrk(0) as u64;
        Self { rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1), depth, seed, scratch, edge, brk, children: [0; 64], nchildren: 0, seen: [0; NSYS], calls: 0, no_fds: SpawnAttr::new().only_mapped_fds() }
    }

    /// One system call, recording what it returned.
    fn sys(&mut self, n: u64, a: u64, b: u64, c: u64) -> i64 {
        // SAFETY: every pointer we pass either points into memory that is
        // ours to clobber (scratch, the edge pages, the unused bottom of
        // the stack) or must be rejected by the kernel; nothing else of
        // ours is ever handed out.
        let r = unsafe { ulib::syscall(n, a, b, c) };
        let slot = (n as usize).min(NSYS - 1);
        let bit = if r >= 0 { 63 } else { (-r).min(62) as u32 };
        self.seen[slot] |= 1 << bit;
        self.calls += 1;
        r
    }

    fn scratch_ptr(&mut self, room: u64) -> u64 {
        let base = self.scratch.as_ptr() as u64;
        base + self.rng.below(SCRATCH as u64 - room.min(SCRATCH as u64 - 1))
    }

    /// A pointer argument: ours (unaligned, crossing pages or the end of
    /// the heap), the stack, our code, kernel addresses, junk.
    fn ptr(&mut self) -> u64 {
        match self.rng.below(16) {
            0..=4 => self.scratch_ptr(512),
            5 => {
                // Crossing a page boundary inside scratch.
                let base = self.scratch.as_ptr() as u64;
                let p = (base + PAGE) & !(PAGE - 1);
                p - 1 - self.rng.below(16)
            }
            6 => self.edge + 2 * PAGE - 1 - self.rng.below(64), // runs off the heap
            7 => self.edge + self.rng.below(2 * PAGE),
            8 => STACK_BOTTOM + self.rng.below(PAGE), // the stack's unused bottom
            9 => main as *const () as usize as u64 + self.rng.below(64), // read-only text
            10 => *self.rng.pick(&KERNEL_ADDRS) + self.rng.below(8),
            11 => USER_BASE + self.rng.below(0x10_0000), // unmapped start of the window
            12 => USER_END - self.rng.below(16),
            13 => u64::MAX - self.rng.below(64),
            14 => STACK_BOTTOM - PAGE + self.rng.below(PAGE), // the guard page
            _ => self.rng.next(),
        }
    }

    fn len(&mut self) -> u64 {
        match self.rng.below(12) {
            0 => 0,
            1 => 1,
            2..=5 => self.rng.below(300),
            6 => PAGE + self.rng.below(3) - 1,
            7 => self.rng.below(3 * PAGE),
            8 => 1 << 32,
            9 => u64::MAX - self.rng.below(4),
            10 => i64::MAX as u64,
            _ => self.rng.next() >> self.rng.below(64),
        }
    }

    fn fd(&mut self) -> u64 {
        match self.rng.below(10) {
            0..=7 => self.rng.below(MAX_FDS + 2),
            8 => u64::MAX - self.rng.below(2),
            _ => self.rng.next(),
        }
    }

    /// A NUL-terminated path in scratch (or a bad pointer).
    fn path(&mut self) -> u64 {
        if self.rng.chance(10) {
            return self.ptr();
        }
        let p = self.scratch_ptr(600);
        let off = (p - self.scratch.as_ptr() as u64) as usize;
        let mut s: Vec<u8> = Vec::new();
        match self.rng.below(8) {
            0 => {
                // Random bytes, under /tmp/fz.
                s.extend_from_slice(b"/tmp/fz/");
                for _ in 0..self.rng.below(80) {
                    s.push((self.rng.next() as u8).max(1));
                }
            }
            1 => {
                // Too long.
                s.extend_from_slice(b"/tmp/fz/");
                s.resize(200 + self.rng.below(400) as usize, b'x');
            }
            _ => s.extend_from_slice(self.rng.pick(&PATHS).as_bytes()),
        }
        let room = SCRATCH - off;
        let n = s.len().min(room - 1);
        self.scratch[off..off + n].copy_from_slice(&s[..n]);
        if !self.rng.chance(40) {
            self.scratch[off + n] = 0; // otherwise: unterminated, runs on
        }
        p
    }

    fn run(mut self, calls: u64) -> i32 {
        for b in self.scratch.iter_mut() {
            *b = self.rng.next() as u8;
        }
        if self.depth == 0 {
            ulib::mkdir("/tmp/fz");
            ulib::mkdir("/tmp/fz/d");
        }
        ulib::chdir("/tmp/fz");
        while self.calls < calls {
            match self.rng.below(100) {
                0..=39 => self.raw(),
                40..=49 => self.files(),
                50..=57 => self.pipes(),
                58..=65 => self.procs(),
                66..=70 => self.sbrk_extremes(),
                71..=78 => self.edges(),
                79..=84 => self.fd_juggling(),
                85..=88 => self.pipe_chain(),
                _ => self.misc(),
            }
        }
        self.reap_all();
        for fd in 0..MAX_FDS {
            ulib::close(fd);
        }
        if self.depth == 0 {
            // Results for the master: a mask per system call, then the count.
            if let Ok(f) = ulib::File::create(STATS) {
                let mut out = Vec::new();
                for m in self.seen {
                    out.extend_from_slice(&m.to_le_bytes());
                }
                out.extend_from_slice(&self.calls.to_le_bytes());
                let _ = f.write_all(&out);
            }
        }
        let _ = self.seed;
        0
    }

    /// Is a read on `fd` going to block (it is ours, so we would wait for
    /// ourselves)? Anything else is fine to try.
    fn would_block(&mut self, fd: u64) -> bool {
        // SAFETY: no pointers.
        let avail = unsafe { ulib::syscall(nr::IOCTL, fd, 2, 0) };
        avail == 0
    }

    /// A random system call with random arguments.
    fn raw(&mut self) {
        let n = match self.rng.below(20) {
            0 => 27 + self.rng.below(10),
            1 => self.rng.next(),
            _ => 1 + self.rng.below(26),
        };
        let (mut a, mut b, mut c) = (self.rng.next(), self.rng.next(), self.rng.next());
        if !self.rng.chance(5) {
            // Mostly shaped like the real call, with bad values mixed in.
            match n {
                nr::WRITE | nr::READ | nr::READDIR => {
                    a = self.fd();
                    b = self.ptr();
                    c = self.len();
                }
                nr::OPEN => {
                    a = self.path();
                    b = self.rng.below(64);
                }
                nr::CLOSE | nr::KILL => a = self.fd(),
                nr::SPAWN => {
                    a = self.path();
                    b = if self.rng.chance(2) { 0 } else { self.ptr() };
                    c = if self.rng.chance(2) { 0 } else { self.ptr() };
                }
                nr::WAIT => {
                    a = if self.rng.chance(2) { u64::MAX } else { self.rng.below(5000) };
                    b = if self.rng.chance(2) { 0 } else { self.ptr() };
                    c = self.rng.below(3);
                }
                nr::SLEEP => a = if self.rng.chance(500) { self.rng.next() } else { self.rng.below(2_000_000) },
                nr::SBRK => a = self.rng.below(1 << 20).wrapping_sub(1 << 19),
                nr::PIPE | nr::SYSINFO | nr::HWINFO => a = self.ptr(),
                nr::DUP2 => {
                    a = self.fd();
                    b = self.fd();
                }
                nr::PROCINFO | nr::GETCWD => {
                    a = self.ptr();
                    b = self.len();
                }
                nr::SETFG => a = self.rng.below(1000),
                nr::UNLINK | nr::MKDIR | nr::CHDIR => a = self.path(),
                nr::STAT => {
                    a = self.path();
                    b = self.ptr();
                }
                nr::IOCTL => {
                    a = self.fd();
                    b = self.rng.below(5);
                    c = self.rng.below(3);
                }
                _ => {}
            }
        }
        match n {
            nr::EXIT => return,
            // Mostly short sleeps: a long one only ends with the budget.
            nr::SLEEP if a > 5_000_000 && !self.rng.chance(500) => a %= 2_000_000,
            // A read of our own empty pipe would wait for ourselves (the
            // master's time budget would end it, but that wastes a worker).
            nr::READ if self.would_block(a) => return,
            // Same for a big write to what may be our own pipe.
            nr::WRITE if c > 4096 && c < 1 << 20 && self.would_block(a) && !self.rng.chance(20) => return,
            nr::KILL if a == ulib::getpid() as u64 && !self.rng.chance(500) => return,
            // Changing directory to who knows where would let relative
            // paths create files anywhere.
            nr::CHDIR => {
                let d = *self.rng.pick(&DIRS);
                ulib::chdir(d);
                self.calls += 1;
                return;
            }
            nr::SBRK => {
                // Never shrink what the allocator uses: only by more than
                // the whole heap (ENOMEM).
                if (a as i64) < 0 {
                    a = (i64::MIN + self.rng.below(1 << 20) as i64) as u64;
                }
            }
            nr::SPAWN => {
                if self.nchildren >= self.children.len() {
                    return;
                }
                // Inheriting every fd (attr 0) would let a child hold our
                // pipe ends, and then we wait for each other.
                if c == 0 {
                    c = &self.no_fds as *const SpawnAttr as u64;
                }
            }
            // Waiting for a child that waits for us (or for a nested
            // worker that blocked itself) never ends.
            nr::WAIT if self.nchildren > 0 && !self.rng.chance(20) => c |= 1,
            _ => {}
        }
        let before = ulib::sbrk(0) as u64;
        let r = self.sys(n, a, b, c);
        match n {
            nr::SPAWN if r > 0 => self.adopt(r),
            nr::SBRK => restore_brk(before),
            nr::WAIT if r > 0 => self.forget(r),
            _ => {}
        }
    }


    fn adopt(&mut self, pid: i64) {
        if self.nchildren < self.children.len() {
            self.children[self.nchildren] = pid;
            self.nchildren += 1;
        }
    }

    fn forget(&mut self, pid: i64) {
        if let Some(i) = self.children[..self.nchildren].iter().position(|&c| c == pid) {
            self.nchildren -= 1;
            self.children[i] = self.children[self.nchildren];
        }
    }

    fn files(&mut self) {
        let path = self.path();
        let flags = *self.rng.pick(&[1, 2, 3, 6, 7, 14, 18, 22, 31, 0, 64]);
        let fd = self.sys(nr::OPEN, path, flags, 0);
        if fd < 0 {
            let p = self.path();
            match self.rng.below(3) {
                0 => self.sys(nr::MKDIR, p, 0, 0),
                1 => self.sys(nr::UNLINK, p, 0, 0),
                _ => {
                    let buf = self.ptr();
                    self.sys(nr::STAT, p, buf, 0)
                }
            };
            return;
        }
        let fd = fd as u64;
        for _ in 0..self.rng.below(6) {
            match self.rng.below(5) {
                0 | 1 => {
                    // Big writes now and then: the ramfs budget, ENOSPC, EFBIG.
                    let len = if self.rng.chance(20) { 64 * 1024 + self.rng.below(512 * 1024) } else { self.rng.below(2000) };
                    let p = self.scratch_ptr(0);
                    let len = len.min(self.scratch.as_ptr() as u64 + SCRATCH as u64 - p);
                    for _ in 0..if len > 4096 { 1 + self.rng.below(40) } else { 1 } {
                        self.sys(nr::WRITE, fd, p, len);
                    }
                }
                2 => {
                    let p = self.scratch_ptr(300);
                    let n = self.rng.below(300);
                    self.sys(nr::READ, fd, p, n);
                }
                3 => {
                    // readdir with a buffer too small, just right, or bad.
                    let p = if self.rng.chance(4) { self.ptr() } else { self.scratch_ptr(80) };
                    let n = self.rng.below(80);
                    self.sys(nr::READDIR, fd, p, n);
                }
                _ => {
                    let p = self.path();
                    self.sys(nr::UNLINK, p, 0, 0);
                }
            }
        }
        self.sys(nr::CLOSE, fd, 0, 0);
    }

    fn pipes(&mut self) {
        let p = self.scratch_ptr(8);
        let mut fds = [0i32; 2];
        let storm = if self.rng.chance(8) { 40 } else { 3 };
        for _ in 0..1 + self.rng.below(storm) {
            if self.sys(nr::PIPE, p, 0, 0) == 0 {
                let off = (p - self.scratch.as_ptr() as u64) as usize;
                fds[0] = i32::from_le_bytes(self.scratch[off..off + 4].try_into().unwrap());
                fds[1] = i32::from_le_bytes(self.scratch[off + 4..off + 8].try_into().unwrap());
                // Write what fits (a full pipe would block us), read some back.
                let n = self.rng.below(5000).min(4096);
                let src = self.scratch_ptr(4096);
                // SAFETY: no pointers.
                let queued = unsafe { ulib::syscall(nr::IOCTL, fds[0] as u64, 2, 0) }.max(0) as u64;
                if queued + n <= 4096 {
                    self.sys(nr::WRITE, fds[1] as u64, src, n);
                }
                if !self.would_block(fds[0] as u64) {
                    let dst = self.scratch_ptr(4096);
                    let m = self.rng.below(5000);
                    self.sys(nr::READ, fds[0] as u64, dst, m);
                }
                if self.rng.chance(2) {
                    // Close the read end first: the next write gets EPIPE.
                    self.sys(nr::CLOSE, fds[0] as u64, 0, 0);
                    self.sys(nr::WRITE, fds[1] as u64, src, 1);
                    self.sys(nr::CLOSE, fds[1] as u64, 0, 0);
                } else if self.rng.chance(2) {
                    self.sys(nr::CLOSE, fds[1] as u64, 0, 0);
                    let dst = self.scratch_ptr(4096);
                    self.sys(nr::READ, fds[0] as u64, dst, 4096); // data, then EOF
                    self.sys(nr::CLOSE, fds[0] as u64, 0, 0);
                }
                // else: leave both open (fd exhaustion, leaks on exit)
            }
        }
    }

    fn spawn(&mut self, path: &str, argv: &[&str], attr: Option<&SpawnAttr>) -> i64 {
        if self.nchildren >= self.children.len() {
            return -errno::EAGAIN;
        }
        // As the kernel returns it: the pid, or -errno.
        let r = ulib::spawn_path(path, argv, attr).unwrap_or_else(|e| -e.0);
        let slot = (nr::SPAWN as usize).min(NSYS - 1);
        self.seen[slot] |= 1 << if r >= 0 { 63 } else { (-r).min(62) as u32 };
        self.calls += 1;
        if r > 0 {
            self.adopt(r);
        }
        r
    }

    fn procs(&mut self) {
        let storm = if self.rng.chance(6) { 20 } else { 4 };
        let k = 1 + self.rng.below(storm);
        for _ in 0..k {
            let attr = match self.rng.below(4) {
                0 => SpawnAttr::new().only_mapped_fds(),
                1 => SpawnAttr::new().only_mapped_fds().group(0),
                2 => SpawnAttr::new().only_mapped_fds().group(self.rng.below(600) as u32),
                _ => SpawnAttr::new().fd(self.rng.below(40) as i32, self.rng.below(40) as i32),
            };
            let ms = format!("{}", self.rng.below(30));
            match self.rng.below(8) {
                0 | 1 => self.spawn("/bin/hello", &["hello"], Some(&attr)),
                2 | 3 => self.spawn("/bin/spin", &["spin", &ms], Some(&attr)),
                4 => self.spawn("/bin/sleep", &["sleep", &format!("{}ms", ms)], Some(&attr)),
                5 if self.depth < 2 => {
                    let s = format!("{}", self.rng.next() | 1);
                    let d = format!("{}", self.depth + 1);
                    self.spawn("/test/fuzz", &["fuzz", "worker", &s, "40", &d], Some(&attr))
                }
                6 => {
                    // Too many arguments, or one too long.
                    let long = "y".repeat(300 + self.rng.below(300) as usize);
                    let many = ["x"; 40];
                    if self.rng.chance(2) {
                        self.spawn("/bin/hello", &many, None)
                    } else {
                        self.spawn("/bin/hello", &["hello", &long], None)
                    }
                }
                _ => self.spawn("/tmp/fz/a", &["a"], None), // not an ELF, or missing
            };
        }
        // Kill some, reap some, without waiting for the rest.
        for _ in 0..self.rng.below(4) {
            let target = if self.nchildren > 0 && !self.rng.chance(4) {
                self.children[self.rng.below(self.nchildren as u64) as usize] as u64
            } else {
                self.rng.below(800)
            };
            if target == ulib::getpid() as u64 && !self.rng.chance(50) {
                continue; // killing ourselves ends the worker
            }
            self.sys(nr::KILL, target, 0, 0);
        }
        for _ in 0..self.rng.below(6) {
            let st = self.scratch_ptr(4);
            let r = self.sys(nr::WAIT, u64::MAX, st, 1);
            if r > 0 {
                self.forget(r);
            }
        }
        if self.rng.chance(4) {
            self.reap_all();
        }
    }

    /// Kill and wait for every child.
    fn reap_all(&mut self) {
        for &c in &self.children[..self.nchildren] {
            ulib::kill(c);
        }
        while self.nchildren > 0 {
            let (pid, _) = ulib::wait(-1);
            if pid <= 0 {
                self.nchildren = 0;
            } else {
                self.forget(pid);
            }
        }
    }

    fn sbrk_extremes(&mut self) {
        let v = *self.rng.pick(&[
            i64::MAX,
            i64::MIN,
            i64::MIN + 1,
            1 << 40,
            -(1 << 40),
            (HEAP_ROOM as i64) + 1,
            1,
            -1,
            4096,
            64 * 4096,
            1 << 26,
        ]);
        let before = ulib::sbrk(0) as u64;
        // Shrink only into our own edge pages, and only while nothing was
        // allocated above them; or by more than the heap (ENOMEM).
        if v < 0 && v.unsigned_abs() <= before - USER_BASE && (before != self.brk || v.unsigned_abs() > 2 * PAGE) {
            return;
        }
        let r = self.sys(nr::SBRK, v as u64, 0, 0);
        if r > 0 && v > 0 && v <= 1 << 26 {
            // Touch the new pages: they must be mapped and zeroed.
            let mut a = (r as u64 + PAGE - 1) & !(PAGE - 1);
            while a < r as u64 + v as u64 {
                // SAFETY: just mapped for us by sbrk.
                let z = unsafe { core::ptr::read_volatile(a as *const u8) };
                if z != 0 {
                    fail(3, format!("sbrk page {:#x} not zeroed: {:#x}", a, z));
                }
                // SAFETY: as above.
                unsafe { core::ptr::write_volatile(a as *mut u8, 1) };
                a += PAGE * (1 + self.rng.below(16));
            }
        }
        restore_brk(before);
    }

    /// Buffers that end exactly at, or run past, the end of mapped memory.
    fn edges(&mut self) {
        let end = self.edge + 2 * PAGE;
        let k = self.rng.below(64);
        let p = end - k;
        let len = k + self.rng.below(3); // fits, or one or two bytes too many
        let fd = self.fd();
        let st_path = self.path();
        let j = self.rng.below(4);
        match self.rng.below(7) {
            0 if self.would_block(fd) => 0,
            0 => self.sys(nr::READ, fd, p, len),
            1 => self.sys(nr::WRITE, fd, p, len),
            2 => self.sys(nr::GETCWD, p, len, 0),
            3 => self.sys(nr::STAT, st_path, end - 16 + j, 0),
            4 => self.sys(nr::PIPE, end - 8 + j, 0, 0),
            5 => self.sys(nr::SYSINFO, end - 160 + j, 0, 0),
            _ => self.sys(nr::PROCINFO, end - 48 * 4 + j, 4, 0),
        };
        if self.rng.chance(3) {
            // The stack's top, and our own read-only code as a write target.
            let top = USER_END - self.rng.below(8);
            self.sys(nr::GETCWD, top, 16, 0);
            let fd = self.rng.below(MAX_FDS);
            self.sys(nr::READ, fd, main as *const () as usize as u64, 16);
            let fds = main as *const () as usize as u64;
            self.sys(nr::PIPE, fds, 0, 0);
        }
    }

    fn fd_juggling(&mut self) {
        for _ in 0..1 + self.rng.below(8) {
            let (a, b) = (self.fd(), self.fd());
            match self.rng.below(3) {
                0 => self.sys(nr::DUP2, a, b, 0),
                1 => self.sys(nr::CLOSE, a, 0, 0),
                _ => {
                    let (req, arg) = (self.rng.below(5), self.rng.below(2));
                    self.sys(nr::IOCTL, a, req, arg)
                }
            };
        }
    }

    /// `cat` processes connected by pipes: data in at one end, out at the
    /// other.
    fn pipe_chain(&mut self) {
        let depth = 1 + self.rng.below(6) as usize;
        self.chain(depth, false);
    }

    fn chain(&mut self, depth: usize, verbose: bool) {
        let mut ends: Vec<(i32, i32)> = Vec::new();
        for _ in 0..=depth {
            let mut f = [0i32; 2];
            if ulib::pipe(&mut f) != 0 {
                break;
            }
            ends.push((f[0], f[1]));
        }
        let mut ok = ends.len() == depth + 1;
        let mut pids: Vec<i64> = Vec::new();
        if ok {
            for i in 0..depth {
                let attr = SpawnAttr::new().fd(0, ends[i].0).fd(1, ends[i + 1].1).fd(2, ends[i + 1].1);
                let pid = self.spawn("/bin/cat", &["cat"], Some(&attr));
                if verbose {
                    println!("chain: cat {} spawned: {}", i, pid);
                }
                if pid <= 0 {
                    ok = false;
                    break;
                }
                pids.push(pid);
            }
        }
        // Keep only our two ends, or nobody ever sees end of file.
        for (i, &(r, w)) in ends.iter().enumerate() {
            if i != ends.len() - 1 {
                ulib::close(r as u64);
            }
            if i != 0 {
                ulib::close(w as u64);
            }
        }
        if let (Some(&(_, w)), Some(&(r, _))) = (ends.first(), ends.last()) {
            let mut wrote = 0;
            if ok {
                let msg = b"through the chain\n";
                wrote = ulib::write(w as u64, msg);
            }
            ulib::close(w as u64);
            if ok {
                let mut got = [0u8; 64];
                let mut n = 0;
                let last = loop {
                    let k = ulib::read(r as u64, &mut got[n..]);
                    if k <= 0 {
                        break k;
                    }
                    n += k as usize;
                };
                if &got[..n] != b"through the chain\n" {
                    let st: Vec<String> = pids.iter().map(|&p| format!("{}:{}", p, ulib::status_text(ulib::wait(p).1))).collect();
                    fail(
                        4,
                        format!(
                            "pipe chain of {} cats (fds {:?}) returned {:?} (last read {}, write {}); cats {}",
                            pids.len(),
                            ends,
                            String::from_utf8_lossy(&got[..n]),
                            last,
                            wrote,
                            st.join(" ")
                        ),
                    );
                }
            }
            ulib::close(r as u64);
        }
        self.calls += 2 * depth as u64;
    }

    fn misc(&mut self) {
        match self.rng.below(9) {
            0 => {
                let n = self.rng.below(200_000);
                self.sys(nr::SLEEP, n, 0, 0)
            }
            1 => self.sys(nr::YIELD, 0, 0, 0),
            2 => self.sys(nr::UPTIME, 0, 0, 0),
            3 => self.sys(nr::CPU, 0, 0, 0),
            4 => {
                let p = self.scratch_ptr(48 * 64);
                let max = *self.rng.pick(&[0, 1, 64, 1 << 20, u64::MAX]);
                self.sys(nr::PROCINFO, p, max, 0)
            }
            5 => {
                let p = self.scratch_ptr(64);
                let n = self.rng.below(24);
                self.sys(nr::GETCWD, p, n, 0)
            }
            6 => {
                let d = *self.rng.pick(&DIRS);
                self.calls += 1;
                ulib::chdir(d)
            }
            7 => {
                let fd = self.sys(nr::OPEN, c"/tmp/fz".as_ptr() as u64, 1, 0);
                if fd >= 0 {
                    // Entries one at a time with a buffer that is often too small.
                    for _ in 0..8 {
                        let p = self.scratch_ptr(70);
                        let n = self.rng.below(70);
                        if self.sys(nr::READDIR, fd as u64, p, n) == 0 {
                            break;
                        }
                    }
                    self.sys(nr::CLOSE, fd as u64, 0, 0);
                }
                0
            }
            _ => {
                let p = self.scratch_ptr(160);
                self.sys(nr::SYSINFO, p, 0, 0)
            }
        };
    }
}

/// Put the break back where it was.
fn restore_brk(before: u64) {
    let cur = ulib::sbrk(0) as u64;
    if cur != before {
        ulib::sbrk(before.wrapping_sub(cur) as i64);
    }
}

/// Room between the heap start and its limit (an sbrk past it fails).
const HEAP_ROOM: u64 = STACK_BOTTOM - PAGE - (USER_BASE + 0x10_0000);
