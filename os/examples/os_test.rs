//! Self-checking test kernel for pt-os: user processes (M1/M2), the file
//! system, pipes, the console line discipline and the shell (M3/M4).
//!
//! Same protocol as the thread test kernel: one `[TEST] <name> ... ok` or
//! `... FAILED: <reason>` line per test, then `ALL <n> OS TESTS PASSED on 4
//! cores` and a semihosting exit status (0 = pass).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use preemptive_threads::arch::user::FaultKind;
use preemptive_threads::{self as pt, println, thread, Builder, Config, Duration, Instant};
use pt_os::console::{self, STATUS_INTERRUPTED};
use pt_os::process::{self, STATUS_KILLED};
use pt_os::vfs::{self, FdTable, File};
use pt_os::{initrd, Errno, Image, Output, Pid, SpawnOptions};

type TestResult = Result<String, String>;
type Test = (&'static str, fn() -> TestResult);

macro_rules! ensure {
    ($cond:expr, $($fmt:tt)*) => {
        if !$cond {
            return Err(format!($($fmt)*));
        }
    };
}

#[no_mangle]
fn kernel_main() -> ! {
    println!();
    println!("pt-os test kernel ({}, entered at EL{})", pt::platform::NAME, pt::boot_el());
    pt::start(Config::default(), main)
}

static CURRENT_TEST: AtomicUsize = AtomicUsize::new(0);
static TEST_STARTED: AtomicU64 = AtomicU64::new(0);
/// Per test; `PT_TEST_DEADLINE_S` at build time for long fuzz campaigns.
const TEST_DEADLINE: Duration = Duration::from_secs(match option_env!("PT_TEST_DEADLINE_S") {
    Some(s) => parse_secs(s),
    None => 30,
});

const fn parse_secs(s: &str) -> u64 {
    let b = s.as_bytes();
    let mut v = 0;
    let mut i = 0;
    while i < b.len() {
        v = v * 10 + (b[i] - b'0') as u64;
        i += 1;
    }
    v
}

fn watchdog(names: Vec<&'static str>) {
    loop {
        thread::sleep(Duration::from_millis(500));
        let started = TEST_STARTED.load(Ordering::Acquire);
        let running = Duration::from_nanos(pt::arch::timer::ticks_to_ns(Instant::now().ticks().saturating_sub(started)));
        if started != 0 && running > TEST_DEADLINE {
            let name = names.get(CURRENT_TEST.load(Ordering::Acquire)).copied().unwrap_or("?");
            println!("[TEST] {} ... FAILED: no progress after {:?}", name, TEST_DEADLINE);
            pt::sched::dump_state();
            // Every process, with what it is doing (255: user code).
            for q in process::list() {
                println!(
                    "[proc] pid {} {:?} parent {} pgid {} state {} syscall {} cpu {} cpu_time {:?}",
                    q.pid(),
                    q.name(),
                    q.parent(),
                    q.pgid(),
                    q.state() as char,
                    q.syscall(),
                    q.cpu(),
                    q.cpu_time()
                );
            }
            // Twice, 100 ms apart: a core whose counters stand still is stuck.
            for _ in 0..2 {
                let s = pt::stats();
                for (i, c) in s.cpus.iter().enumerate() {
                    println!(
                        "[sched] cpu{}: ticks={} idle_ticks={} switches={} preemptions={} steals={} ipis={}",
                        i, c.ticks, c.idle_ticks, c.context_switches, c.preemptions, c.steals, c.ipis
                    );
                }
                for q in process::list() {
                    println!("[proc] pid {} cpu_time {:?}", q.pid(), q.cpu_time());
                }
                thread::sleep(Duration::from_millis(100));
            }
            pt::sched::dump_state();
            pt::arch::semihosting::exit(2);
        }
    }
}

static BASELINE: pt::sync::IrqSpinLock<Option<pt_os::OsStats>> = pt::sync::IrqSpinLock::new(None);

fn main() {
    let files = initrd::mount().expect("initrd") + initrd::unpack(initrd::TEST_ARCHIVE).expect("test initrd");
    println!("[pt-os] initrd: {} files", files);
    console::init();
    let tests: &[Test] = &[
        ("el0_hello_exit_code", el0_hello_exit_code),
        ("syscalls_basic", syscalls_basic),
        ("user_spawn_wait_kill", user_spawn_wait_kill),
        ("kernel_write_killed", kernel_write_killed),
        ("exec_and_undef_killed", exec_and_undef_killed),
        ("isolation", isolation),
        ("sbrk_growth", sbrk_growth),
        ("busy_loop_preempted", busy_loop_preempted),
        ("user_registers_preserved", user_registers_preserved),
        ("procs_32_across_cores", procs_32_across_cores),
        ("elf_rejected", elf_rejected),
        ("asid_exhaustion", asid_exhaustion),
        ("process_limits", process_limits),
        ("pid_wraparound", pid_wraparound),
        ("vfs_files_and_dirs", vfs_files_and_dirs),
        ("fs_limits", fs_limits),
        ("fd_inheritance", fd_inheritance),
        ("pipe_eof_and_epipe", pipe_eof_and_epipe),
        ("pipe_limit", pipe_limit),
        ("read_interrupted_by_kill", read_interrupted_by_kill),
        ("procinfo", procinfo),
        ("console_line_discipline", console_line_discipline),
        ("console_two_readers", console_two_readers),
        ("typeahead_survives_job_switch", typeahead_survives_job_switch),
        ("session_end_drops_input", session_end_drops_input),
        ("ctrl_c_kills_foreground", ctrl_c_kills_foreground),
        ("ctrl_c_races_spawn", ctrl_c_races_spawn),
        ("spawn_after_killing_a_group_member", spawn_after_killing_a_group_member),
        ("job_control", job_control),
        ("shell_session", shell_session),
        ("fuzz_syscalls", fuzz_syscalls),
        ("console_input_fuzz", console_input_fuzz),
        ("elf_fuzz", elf_fuzz),
        ("resources_back_to_baseline", resources_back_to_baseline),
    ];
    let tests = selected(tests);
    *BASELINE.lock() = Some(pt_os::stats());
    let names: Vec<&'static str> = tests.iter().map(|t| t.0).collect();
    Builder::new().name("watchdog").priority(255).cpu(0).spawn(move || watchdog(names)).unwrap();
    let mut failed = 0;
    for (i, (name, test)) in tests.iter().enumerate() {
        let t0 = Instant::now();
        CURRENT_TEST.store(i, Ordering::Release);
        TEST_STARTED.store(t0.ticks(), Ordering::Release);
        match test() {
            Ok(detail) => println!("[TEST] {} ... ok ({}; {} ms)", name, detail, t0.elapsed().as_millis()),
            Err(why) => {
                failed += 1;
                println!("[TEST] {} ... FAILED: {}", name, why);
            }
        }
    }
    let s = pt::stats();
    let o = pt_os::stats();
    println!(
        "[STATS] cpus={} switches={} preemptions={} frames free {}/{} asids free {}",
        s.cpus_online(),
        s.context_switches(),
        s.preemptions(),
        o.frames_free,
        o.frames_total,
        o.asids_free
    );
    #[cfg(feature = "stack-paint")]
    pt::sched::print_stack_report();
    // Disarm the progress watchdog: without semihosting (real hardware) the
    // exit below only halts this core and the watchdog would keep running.
    TEST_STARTED.store(0, Ordering::Release);
    if failed == 0 {
        println!("ALL {} OS TESTS PASSED on {} cores", tests.len(), s.cpus_online());
        pt::arch::semihosting::exit(0);
    } else {
        println!("{} OF {} OS TESTS FAILED", failed, tests.len());
        pt::arch::semihosting::exit(1);
    }
}

// --- helpers ---------------------------------------------------------------

/// The tests to run: all of them, or those named in `PT_TESTS` at build
/// time (comma separated), each repeated `PT_TEST_REPEAT` times.
fn selected(all: &[Test]) -> Vec<Test> {
    let repeat = option_env!("PT_TEST_REPEAT").and_then(|r| r.parse::<usize>().ok()).unwrap_or(1).max(1);
    let only = option_env!("PT_TESTS").filter(|s| !s.is_empty());
    let mut v = Vec::new();
    for t in all.iter().filter(|t| only.is_none_or(|o| o.split(',').any(|n| n == t.0))) {
        for _ in 0..repeat {
            v.push(*t);
        }
    }
    v
}

/// Where a test program lives: `/test/<name>` for the kernel-test
/// programs, `/bin/<name>` for the userland.
fn path_of(name: &str) -> String {
    let t = format!("/test/{}", name);
    if name.contains('/') || vfs::lookup(&t).is_err() {
        String::from(name)
    } else {
        t
    }
}

fn spawn_with(name: &str, args: &[&str], opts: SpawnOptions) -> Result<Pid, String> {
    let mut argv: Vec<&[u8]> = Vec::new();
    argv.push(name.as_bytes());
    argv.extend(args.iter().map(|a| a.as_bytes()));
    pt_os::spawn(Image::Named(&path_of(name)), &argv, opts).map_err(|e| format!("spawn {} {:?}: {:?}", name, args, e))
}

fn spawn(name: &str, args: &[&str]) -> Result<Pid, String> {
    spawn_with(name, args, SpawnOptions::default())
}

fn wait(pid: Pid) -> Result<i32, String> {
    pt_os::wait(Some(pid)).map(|(_, s)| s).map_err(|e| format!("wait {}: {:?}", pid, e))
}

/// Spawn with captured output, wait. Returns (pid, status, output).
fn run(name: &str, args: &[&str]) -> Result<(Pid, i32, String), String> {
    let out = Output::capture();
    let pid = spawn_with(name, args, SpawnOptions { output: out.clone(), ..Default::default() })?;
    let status = wait(pid)?;
    Ok((pid, status, String::from_utf8_lossy(&out.captured()).into_owned()))
}

/// Spawn `poke` and check it is killed with the given fault.
fn expect_fault(args: &[&str], kind: FaultKind, addr: Option<u64>) -> Result<String, String> {
    let pid = spawn("poke", args)?;
    let p = process::find(pid).ok_or("process vanished")?;
    let status = wait(pid)?;
    let f = p.fault().ok_or_else(|| format!("poke {:?}: exit status {} without a fault", args, status))?;
    ensure!(status == -kind.signal(), "poke {:?}: status {} (expected {})", args, status, -kind.signal());
    ensure!(f.kind == kind, "poke {:?}: fault {:?} (expected {:?})", args, f.kind, kind);
    if let Some(a) = addr {
        ensure!(f.addr == a, "poke {:?}: fault address {:#x} (expected {:#x})", args, f.addr, a);
    }
    Ok(format!("[pid {}] {} at {:#x}", pid, f.kind, f.addr))
}

// --- tests -----------------------------------------------------------------

fn el0_hello_exit_code() -> TestResult {
    let (pid, status, out) = run("hello", &[])?;
    ensure!(status == 0, "hello exited with {}", status);
    ensure!(out.starts_with("hello from EL0"), "output {:?}", out);
    let (_, status42, _) = run("hello", &["42"])?;
    ensure!(status42 == 42, "hello 42 exited with {}", status42);
    // Only the low 8 bits of an exit code count (a negative status means
    // a signal, which only the kernel reports).
    for (code, want) in [("300", 44), ("4294967285", 245)] {
        let (_, st, _) = run("hello", &[code])?;
        ensure!(st == want, "exit({}) -> wait() = {} (expected {})", code, st, want);
    }
    Ok(format!("pid {} said {:?}, exit 0; exit(42) -> wait() = {}", pid, out.trim_end(), status42))
}

fn syscalls_basic() -> TestResult {
    let (pid, status, out) = run("syscalls", &[])?;
    ensure!(status == 0, "syscalls failed check {} (output {:?})", status, out);
    ensure!(out.contains(&format!("pid={} ", pid)), "getpid mismatch: pid {} output {:?}", pid, out);
    Ok(String::from(out.trim_end()))
}

fn user_spawn_wait_kill() -> TestResult {
    let (_, status, out) = run("parent", &[])?;
    ensure!(status == 0, "parent failed check {} (output {:?})", status, out);
    Ok(String::from(out.lines().last().unwrap_or("").trim_end()))
}

static KERNEL_CANARY: AtomicU64 = AtomicU64::new(0x1234_5678_9abc_def0);

fn kernel_write_killed() -> TestResult {
    let addr = &KERNEL_CANARY as *const AtomicU64 as u64;
    let r = expect_fault(&["w", &format!("{:#x}", addr)], FaultKind::Write, Some(addr))?;
    ensure!(KERNEL_CANARY.load(Ordering::SeqCst) == 0x1234_5678_9abc_def0, "kernel memory was modified");
    let r2 = expect_fault(&["r", &format!("{:#x}", addr)], FaultKind::Read, Some(addr))?;
    // The kernel keeps working: run another process afterwards.
    let (_, status, _) = run("hello", &[])?;
    ensure!(status == 0, "hello after the fault exited with {}", status);
    Ok(format!("{}; {}; canary intact", r, r2))
}

fn exec_and_undef_killed() -> TestResult {
    let kfn = kernel_main as *const () as u64;
    let r1 = expect_fault(&["x", &format!("{:#x}", kfn)], FaultKind::Exec, Some(kfn))?;
    let r2 = expect_fault(&["u"], FaultKind::IllegalInstruction, None)?;
    Ok(format!("{}; {}", r1, r2))
}

fn wait_for_output(out: &Output, needle: &str) -> Result<String, String> {
    let t = Instant::now();
    loop {
        let s = String::from_utf8_lossy(&out.captured()).into_owned();
        if s.contains(needle) {
            return Ok(s);
        }
        ensure!(t.elapsed() < Duration::from_secs(5), "no {:?} in output {:?}", needle, s);
        thread::sleep(Duration::from_millis(2));
    }
}

fn isolation() -> TestResult {
    const SECRET: u64 = 0x5ec2_e75e_c2e7_5ec2;
    let out_a = Output::capture();
    let a = spawn_with("secret", &[], SpawnOptions { output: out_a.clone(), ..Default::default() })?;
    wait_for_output(&out_a, "stored at")?;
    let pa = process::find(a).ok_or("secret vanished")?;
    let (heap, _) = pa.with_mm(|m| m.heap()).ok_or("secret has no memory")?;
    let mut buf = [0u8; 8];
    pa.with_mm(|m| m.copy_from_user(heap, &mut buf)).ok_or("no mm")?.map_err(|e| format!("{:?}", e))?;
    ensure!(u64::from_le_bytes(buf) == SECRET, "secret not where expected");
    // B is a different program: it never maps A's heap page.
    let r = expect_fault(&["r", &format!("{:#x}", heap)], FaultKind::Read, Some(heap))?;
    // A second `secret` maps the same virtual address, backed by another frame.
    let out_b = Output::capture();
    let b = spawn_with("secret", &[], SpawnOptions { output: out_b.clone(), ..Default::default() })?;
    wait_for_output(&out_b, "stored at")?;
    let pb = process::find(b).ok_or("secret B vanished")?;
    let fa = pa.with_mm(|m| m.translate(heap)).flatten().ok_or("A heap unmapped")?;
    let fb = pb.with_mm(|m| m.translate(heap)).flatten().ok_or("B heap not at the same address")?;
    ensure!(fa != fb, "A and B share frame {:#x}", fa);
    let (asid_a, asid_b) = (pa.with_mm(|m| m.asid()).unwrap_or(0), pb.with_mm(|m| m.asid()).unwrap_or(0));
    ensure!(asid_a != asid_b, "A and B share ASID {}", asid_a);
    pt_os::kill(a).map_err(|e| format!("{:?}", e))?;
    pt_os::kill(b).map_err(|e| format!("{:?}", e))?;
    ensure!(wait(a)? == STATUS_KILLED && wait(b)? == STATUS_KILLED, "secret not killed");
    Ok(format!("{}; same VA {:#x} -> frames {:#x}/{:#x}, ASIDs {}/{}", r, heap, fa, fb, asid_a, asid_b))
}

fn sbrk_growth() -> TestResult {
    let (_, status, out) = run("sbrk", &[])?;
    ensure!(status == 0, "sbrk failed step {} (output {:?})", status, out);
    let (pid, status, _) = run("sbrk", &["fault"])?;
    ensure!(status == -11, "touching freed heap: status {}", status);
    let _ = pid;
    Ok(format!("{}; freed heap page faults", out.trim_end()))
}

fn busy_loop_preempted() -> TestResult {
    const CPU: usize = 1;
    let before = pt::stats().cpus[CPU].preemptions;
    let busy = spawn_with("busy", &[], SpawnOptions { cpu: Some(CPU), ..Default::default() })?;
    thread::sleep(Duration::from_millis(20));
    let t = Instant::now();
    let spin = spawn_with("spin", &["30"], SpawnOptions { cpu: Some(CPU), ..Default::default() })?;
    let mask = wait(spin)?;
    let took = t.elapsed();
    let bp = process::find(busy).ok_or("busy vanished")?;
    ensure!(bp.status().is_none(), "busy exited early with {:?}", bp.status());
    ensure!(mask == 1 << CPU, "spin ran on cores {:#06b}", mask);
    let after = pt::stats().cpus[CPU].preemptions;
    ensure!(after > before, "no preemption recorded on cpu{}", CPU);
    let tk = Instant::now();
    pt_os::kill(busy).map_err(|e| format!("{:?}", e))?;
    let st = wait(busy)?;
    ensure!(st == STATUS_KILLED, "busy status {}", st);
    Ok(format!(
        "spin finished next to a syscall-free busy loop on cpu{} in {} ms, cpu{} preemptions +{}, kill took {} us",
        CPU,
        took.as_millis(),
        CPU,
        after - before,
        tk.elapsed().as_micros()
    ))
}

/// Three processes share one core; each keeps its own TPIDR_EL0 and FP state.
fn user_registers_preserved() -> TestResult {
    const CPU: usize = 2;
    let before = pt::stats().cpus[CPU].preemptions;
    let tags = ["0x1111", "0x2222", "0x3333"];
    let pids: Vec<Pid> = tags
        .iter()
        .map(|t| spawn_with("regs", &[t], SpawnOptions { cpu: Some(CPU), ..Default::default() }))
        .collect::<Result<_, _>>()?;
    for (pid, tag) in pids.iter().zip(tags) {
        let s = wait(*pid)?;
        ensure!(s == 0, "regs {} failed with {} (1 = TPIDR_EL0, 2 = FP)", tag, s);
    }
    let preempted = pt::stats().cpus[CPU].preemptions - before;
    ensure!(preempted > 0, "no preemption on cpu{}", CPU);
    Ok(format!("3 processes on cpu{}, {} preemptions, TPIDR_EL0 and FP intact", CPU, preempted))
}

fn procs_32_across_cores() -> TestResult {
    let pids: Vec<Pid> = (0..32).map(|_| spawn("spin", &["40"])).collect::<Result<_, _>>()?;
    let procs: Vec<_> = pids.iter().filter_map(|&p| process::find(p)).collect();
    let mut mask = 0;
    for &pid in &pids {
        let s = wait(pid)?;
        ensure!((1..=15).contains(&s), "pid {} exited with {}", pid, s);
        mask |= s;
    }
    let ran = procs.iter().fold(0u8, |m, p| m | p.cpus_ran());
    ensure!(mask == 0b1111 && ran == 0b1111, "cores used: reported {:#06b}, scheduler {:#06b}", mask, ran);
    Ok(format!("32 processes, cores used mask={:#06b}", mask))
}

fn elf_rejected() -> TestResult {
    let hello = vfs::read_file("/bin/hello").map_err(|e| format!("no /bin/hello: {:?}", e))?;
    let hello = &hello[..];
    let expect = |what: &str, img: &[u8], want: Errno| -> Result<(), String> {
        let r = pt_os::spawn(Image::Elf(img), &[b"x"], SpawnOptions::default());
        ensure!(r == Err(want), "{}: {:?} (expected {:?})", what, r, want);
        Ok(())
    };
    expect("garbage", &[0x7f, b'E', b'L', b'F', 1, 2, 3], Errno::ENOEXEC)?;
    expect("truncated", &hello[..200], Errno::ENOEXEC)?;
    // Make the text segment writable as well as executable.
    let mut rwx = hello.to_vec();
    let phoff = u64::from_le_bytes(rwx[32..40].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(rwx[56..58].try_into().unwrap()) as usize;
    let mut patched = false;
    for i in 0..phnum {
        let ph = phoff + i * 56;
        let flags = u32::from_le_bytes(rwx[ph + 4..ph + 8].try_into().unwrap());
        if u32::from_le_bytes(rwx[ph..ph + 4].try_into().unwrap()) == 1 && flags & 1 != 0 {
            rwx[ph + 4..ph + 8].copy_from_slice(&(flags | 2).to_le_bytes());
            patched = true;
        }
    }
    ensure!(patched, "no executable segment in hello");
    expect("W+X segment", &rwx, Errno::ENOEXEC)?;
    // Load address inside the kernel's half.
    let mut low = hello.to_vec();
    let ph = phoff;
    low[ph + 16..ph + 24].copy_from_slice(&0x8_0000u64.to_le_bytes());
    expect("kernel address segment", &low, Errno::ENOEXEC)?;
    let r = pt_os::spawn(Image::Named("no-such-program"), &[b"x"], SpawnOptions::default());
    ensure!(r == Err(Errno::ENOENT), "unknown program: {:?}", r);
    Ok(String::from("garbage, truncated, W+X, kernel-address and unknown images refused"))
}

fn asid_exhaustion() -> TestResult {
    let free = pt_os::stats().asids_free;
    let mut pids = Vec::new();
    let err = loop {
        match pt_os::spawn(Image::Named("/test/secret"), &[b"secret", b"quiet"], SpawnOptions::default()) {
            Ok(pid) => pids.push(pid),
            Err(e) => break e,
        }
        ensure!(pids.len() <= 300, "no limit after 300 processes");
    };
    ensure!(err == Errno::EAGAIN, "spawn #{} failed with {:?} (expected EAGAIN)", pids.len() + 1, err);
    ensure!(pids.len() == free, "{} processes before EAGAIN, {} ASIDs were free", pids.len(), free);
    let t = Instant::now();
    for &p in &pids {
        pt_os::kill(p).map_err(|e| format!("{:?}", e))?;
    }
    for &p in &pids {
        let s = wait(p)?;
        ensure!(s == STATUS_KILLED, "pid {} status {}", p, s);
    }
    let reaped = t.elapsed();
    let (_, status, _) = run("hello", &[])?;
    ensure!(status == 0, "hello after exhaustion exited with {}", status);
    Ok(format!("{} live processes, then EAGAIN; killed and reaped all in {} ms; ASIDs reusable", pids.len(), reaped.as_millis()))
}

/// Spawning many processes cannot take the kernel's last slots or frames,
/// and one process cannot map more than its share of memory.
fn process_limits() -> TestResult {
    // Fill the table, from the kernel, up to the user programs' limit
    // minus one; a process then may not spawn, the kernel still may.
    let mut pids = Vec::new();
    while process::count() + 1 < process::MAX_PROCS - process::RESERVED_PROCS {
        pids.push(pt_os::spawn(Image::Named("/test/secret"), &[b"secret", b"quiet"], SpawnOptions::default()).map_err(|e| format!("filler: {:?}", e))?);
    }
    let r = run("jobctl", &["spawnone"]);
    let hello = run("hello", &[]);
    for &p in &pids {
        let _ = pt_os::kill(p);
    }
    for &p in &pids {
        wait(p)?;
    }
    let (_, st, out) = r?;
    ensure!(st == 0, "a process could spawn into the reserved slots (jobctl status {}, {:?})", st, out);
    let (_, hs, _) = hello?;
    ensure!(hs == 0, "the kernel could not spawn into the reserved slots");
    // One process maps at most a quarter of RAM.
    let (_, st, out) = run("sbrk", &["hog"])?;
    let mib: usize = out.trim().strip_prefix("hog: ").and_then(|s| s.strip_suffix(" MiB")).and_then(|s| s.parse().ok()).ok_or_else(|| format!("sbrk hog said {:?}", out))?;
    let cap = (pt_os::mm::max_process_pages() * 4096) >> 20;
    ensure!(st == 0 && mib + 1 >= cap && mib <= cap, "sbrk hog got {} MiB (cap {} MiB)", mib, cap);
    let (_, hs, _) = run("hello", &[])?;
    ensure!(hs == 0, "hello after sbrk hog exited {}", hs);
    Ok(format!("{} processes: user spawn EAGAIN, kernel spawn ok; sbrk stopped at {} MiB of {} MiB", process::count() + pids.len(), mib, cap))
}

/// Pids wrap around below `i32::MAX`, never to 0, skipping pids in use.
fn pid_wraparound() -> TestResult {
    let keep = spawn("sleep", &["100"])?;
    process::set_next_pid(keep);
    let a = spawn("hello", &[])?;
    ensure!(a != keep, "pid {} handed out twice", keep);
    process::set_next_pid(process::PID_MAX);
    let b = spawn("hello", &[])?;
    let c = spawn("hello", &[])?;
    for p in [a, b, c] {
        wait(p)?;
    }
    pt_os::kill(keep).map_err(|e| format!("{:?}", e))?;
    wait(keep)?;
    ensure!(b == process::PID_MAX, "pid at PID_MAX: {}", b);
    ensure!(c != 0 && c != keep && c < b, "pid after PID_MAX: {}", c);
    Ok(format!("{} skipped (in use) -> {}; {} wraps to {}", keep, a, b, c))
}

/// The ramfs, the inode table and the pipes are bounded; filling them gives
/// ENOSPC / ENFILE and everything comes back.
fn fs_limits() -> TestResult {
    let (_, status, out) = run("fstest", &["limits"])?;
    ensure!(status == 0, "fstest limits failed check {} (output {:?})", status, out);
    let before = vfs::fs_stats();
    let (_, status, out2) = run("fstest", &["full"])?;
    ensure!(status == 0, "fstest full failed check {} (output {:?})", status, out2);
    let after = vfs::fs_stats();
    ensure!(after == before, "file system usage {:?} -> {:?}", before, after);
    Ok(format!("{}; {}", out.trim_end(), out2.trim_end()))
}

fn vfs_files_and_dirs() -> TestResult {
    let (_, status, out) = run("fstest", &["vfs"])?;
    ensure!(status == 0, "fstest vfs failed check {} (output {:?})", status, out);
    // Kernel-side view of the same tree.
    let motd = vfs::read_file("/etc/motd").map_err(|e| format!("/etc/motd: {:?}", e))?;
    ensure!(motd.windows(5).any(|w| w == b"pt-os"), "motd {:?}", String::from_utf8_lossy(&motd));
    ensure!(vfs::lookup("/tmp/t1").is_err(), "fstest left /tmp/t1 behind");
    Ok(String::from(out.trim_end()))
}

fn fd_inheritance() -> TestResult {
    let (_, status, out) = run("fstest", &["inherit"])?;
    ensure!(status == 0, "fstest inherit failed check {} (output {:?})", status, out);
    Ok(String::from(out.trim_end()))
}

fn pipe_eof_and_epipe() -> TestResult {
    let (_, status, out) = run("pipetest", &[])?;
    ensure!(status == 0, "pipetest failed check {} (output {:?})", status, out);
    Ok(String::from(out.lines().last().unwrap_or("").trim_end()))
}

fn pipe_limit() -> TestResult {
    let mut pipes = Vec::new();
    let err = loop {
        match vfs::pipe() {
            Ok(p) => pipes.push(p),
            Err(e) => break e,
        }
        ensure!(pipes.len() <= vfs::MAX_PIPES, "more than {} pipes", vfs::MAX_PIPES);
    };
    let n = pipes.len();
    drop(pipes);
    ensure!(err == Errno::ENFILE, "pipe #{} failed with {:?}", n + 1, err);
    ensure!(vfs::pipe().is_ok(), "no pipe after freeing them all");
    Ok(format!("{} pipes, then ENFILE; reusable", n))
}

/// Wait until process `pid` is blocked (in the kernel).
fn wait_blocked(pid: Pid) -> Result<(), String> {
    let p = process::find(pid).ok_or("process vanished")?;
    let t = Instant::now();
    while p.state() != b'S' {
        ensure!(t.elapsed() < Duration::from_secs(5), "pid {} never blocked (state {})", pid, p.state() as char);
        thread::sleep(Duration::from_millis(2));
    }
    // Give it a moment to really be asleep in the wait queue.
    thread::sleep(Duration::from_millis(10));
    ensure!(p.state() == b'S', "pid {} woke up by itself", pid);
    Ok(())
}

/// Kill `pid` (blocked in the kernel) and check it goes away quickly.
fn kill_blocked(pid: Pid, what: &str) -> Result<u64, String> {
    wait_blocked(pid)?;
    let t = Instant::now();
    pt_os::kill(pid).map_err(|e| format!("{:?}", e))?;
    let s = wait(pid)?;
    let us = t.elapsed().as_micros() as u64;
    ensure!(s == STATUS_KILLED, "{}: status {}", what, s);
    // Without interruptible waits these would hang (or take 100 s for
    // `sleep 100`); allow for a slow emulator host.
    ensure!(us < 1_000_000, "{}: kill took {} us", what, us);
    Ok(us)
}

fn read_interrupted_by_kill() -> TestResult {
    // A kernel thread blocked in a pipe read gets EINTR when interrupted.
    let (r, w) = vfs::pipe().map_err(|e| format!("{:?}", e))?;
    let reader = Builder::new()
        .name("pipe-reader")
        .spawn(move || {
            let mut b = [0u8; 8];
            r.read(&mut b)
        })
        .map_err(|e| format!("{:?}", e))?;
    let t = Instant::now();
    while reader.thread().state() != pt::ThreadState::Blocked {
        ensure!(t.elapsed() < Duration::from_secs(2), "reader never blocked");
        thread::sleep(Duration::from_millis(1));
    }
    reader.thread().interrupt();
    let r = reader.join();
    ensure!(r == Err(Errno::EINTR), "interrupted pipe read returned {:?}", r);
    // Processes blocked in console read, pipe read, pipe write and sleep
    // die at once when killed.
    let console_cat = spawn_with("cat", &[], SpawnOptions { files: Some(FdTable::console()), ..Default::default() })?;
    let t_console = kill_blocked(console_cat, "cat on the console")?;
    let (r2, w2) = vfs::pipe().map_err(|e| format!("{:?}", e))?;
    let mut fds = FdTable::new();
    fds.set(0, r2).map_err(|e| format!("{:?}", e))?;
    fds.set(1, File::console()).map_err(|e| format!("{:?}", e))?;
    let pipe_cat = spawn_with("cat", &[], SpawnOptions { files: Some(fds), ..Default::default() })?;
    let t_pipe = kill_blocked(pipe_cat, "cat on a pipe")?;
    let (r3, w3) = vfs::pipe().map_err(|e| format!("{:?}", e))?;
    let mut fds = FdTable::new();
    fds.set(1, w3).map_err(|e| format!("{:?}", e))?;
    let blocker = spawn_with("pipetest", &["block"], SpawnOptions { files: Some(fds), ..Default::default() })?;
    let t_write = kill_blocked(blocker, "writer on a full pipe")?;
    ensure!(r3.available() == Ok(vfs::PIPE_CAPACITY), "pipe not full: {:?}", r3.available());
    let sleeper = spawn_with("sleep", &["100"], SpawnOptions::default())?;
    let t_sleep = kill_blocked(sleeper, "sleep 100")?;
    drop((w, w2, r3));
    Ok(format!(
        "kernel pipe read -> EINTR; killed while blocked: console read {} us, pipe read {} us, pipe write {} us, sleep {} us",
        t_console, t_pipe, t_write, t_sleep
    ))
}

fn procinfo() -> TestResult {
    const CPU: usize = 3;
    let spin = spawn_with("spin", &["3000"], SpawnOptions { cpu: Some(CPU), ..Default::default() })?;
    let secret = spawn_with("secret", &["quiet"], SpawnOptions::default())?;
    wait_blocked(secret)?;
    let sp = process::find(spin).ok_or("spin vanished")?;
    let t = Instant::now();
    while sp.cpu_time() < Duration::from_millis(20) {
        ensure!(t.elapsed() < Duration::from_secs(5), "spin got no CPU time: {:?}", sp.cpu_time());
        thread::sleep(Duration::from_millis(5));
    }
    let (ps_pid, status, out) = run("ps", &[])?;
    ensure!(status == 0, "ps exited {}", status);
    let row = |pid: Pid| -> Option<Vec<String>> {
        out.lines()
            .map(|l| l.split_whitespace().map(String::from).collect::<Vec<_>>())
            .find(|f| f.first().map(|s| s.as_str()) == Some(format!("{}", pid).as_str()))
    };
    let sr = row(spin).ok_or_else(|| format!("spin missing from {:?}", out))?;
    ensure!((sr[3] == "R" || sr[3] == "Q") && sr[4] == "3" && sr.last().map(|s| s.as_str()) == Some("spin"), "spin row {:?}", sr);
    let cr = row(secret).ok_or_else(|| format!("secret missing from {:?}", out))?;
    ensure!(cr[3] == "S", "secret row {:?}", cr);
    let pr = row(ps_pid).ok_or_else(|| format!("ps missing from {:?}", out))?;
    ensure!(pr[3] == "R", "ps row {:?}", pr);
    let cpu_ms = sp.cpu_time().as_millis();
    pt_os::kill(spin).map_err(|e| format!("{:?}", e))?;
    pt_os::kill(secret).map_err(|e| format!("{:?}", e))?;
    wait(spin)?;
    wait(secret)?;
    Ok(format!("ps: spin R on cpu3 ({} ms CPU), secret S, ps R", cpu_ms))
}

fn wait_captured(out: &Output, needle: &str) -> Result<String, String> {
    wait_for_output(out, needle)
}

fn console_line_discipline() -> TestResult {
    console::flush_input();
    console::capture_start();
    let out = Output::capture();
    let mut fds = FdTable::new();
    fds.set(0, File::console()).map_err(|e| format!("{:?}", e))?;
    fds.set(1, out.file()).map_err(|e| format!("{:?}", e))?;
    let cat = spawn_with("cat", &[], SpawnOptions { files: Some(fds), ..Default::default() })?;
    console::inject(b"hellx\x7fo w\x08\x08 world\r\n");
    wait_captured(&out, "hello world\n")?;
    console::inject(b"partial\x04");
    wait_captured(&out, "hello world\npartial")?;
    console::inject(b"junk\x15line\n");
    wait_captured(&out, "partialline\n")?;
    console::inject(b"\x04");
    let s = wait(cat)?;
    let echo = console::capture_stop();
    ensure!(s == 0, "cat exited {}", s);
    let got = String::from_utf8_lossy(&out.captured()).into_owned();
    ensure!(got == "hello world\npartialline\n", "cat read {:?}", got);
    let echo = String::from_utf8_lossy(&echo).into_owned();
    ensure!(echo.contains("hellx\x08 \x08o w\x08 \x08"), "echo {:?}", echo);
    Ok(String::from("backspace/DEL, CR LF, Ctrl-D flush and EOF, Ctrl-U; echoed"))
}

/// A line typed while a job runs (shell typeahead) is still there when the
/// foreground changes back: it used to be dropped, and the shell then read
/// an empty line (found under HVF, where `sh` ran `rm` before the console
/// thread had seen the Enter of the next line).
fn typeahead_survives_job_switch() -> TestResult {
    console::flush_input();
    console::capture_start();
    console::inject(b"exit 3");
    let t = Instant::now();
    while !String::from_utf8_lossy(&console::captured()).contains("exit 3") {
        ensure!(t.elapsed() < Duration::from_secs(2), "no echo");
        thread::sleep(Duration::from_millis(1));
    }
    // The job starts, then ends: the foreground moves twice.
    let prev = console::set_foreground(4242);
    console::set_foreground(prev);
    console::inject(b"\r");
    let mut buf = [0u8; 32];
    let n = console::read(&mut buf, None).map_err(|e| format!("{:?}", e))?;
    console::capture_stop();
    let got = String::from_utf8_lossy(&buf[..n]).into_owned();
    ensure!(got == "exit 3\n", "read {:?} after the foreground changed", got);
    // Leaving raw mode still drops what raw mode had nothing to do with.
    console::set_raw(true);
    console::set_raw(false);
    ensure!(console::available() == 0, "{} bytes left", console::available());
    Ok(String::from("partial line kept across two foreground changes"))
}

/// Input left over when the console's session ends (typed ahead for the
/// shell, Ctrl-Ds after the one that ended it) is dropped: it used to be
/// read by the next shell, which then ended at once on the next Ctrl-D, and
/// so on (found by the console input fuzz).
fn session_end_drops_input() -> TestResult {
    console::flush_input();
    console::capture_start();
    let sh = start_shell()?;
    // Typed while `sleep` runs: an end of file for sh, then more input.
    console::inject(b"sleep 1\r\x04\x04junk\r");
    let t = Instant::now();
    while !String::from_utf8_lossy(&console::captured()).contains("junk") {
        ensure!(t.elapsed() < Duration::from_secs(2), "typeahead not echoed");
        thread::sleep(Duration::from_millis(2));
    }
    let st = wait(sh)?;
    let left = console::queued();
    console::capture_stop();
    console::flush_input();
    ensure!(st == 0, "sh exit status {}", st);
    ensure!(left == 0, "{} bytes and EOFs of the ended session's input left for the next reader", left);
    Ok(String::from("sh ended on Ctrl-D; the rest of its typeahead was dropped"))
}

fn ctrl_c_kills_foreground() -> TestResult {
    console::flush_input();
    let spin = spawn_with("spin", &["60000"], SpawnOptions { pgid: Some(0), ..Default::default() })?;
    console::set_foreground(spin);
    thread::sleep(Duration::from_millis(30));
    let t = Instant::now();
    console::inject(b"\x03");
    let s = wait(spin)?;
    let us = t.elapsed().as_micros();
    console::set_foreground(0);
    ensure!(s == STATUS_INTERRUPTED, "spin status {}", s);
    // With no foreground job, Ctrl-C abandons the line and hands the
    // reader an empty one.
    let out = Output::capture();
    let mut fds = FdTable::new();
    fds.set(0, File::console()).map_err(|e| format!("{:?}", e))?;
    fds.set(1, out.file()).map_err(|e| format!("{:?}", e))?;
    let cat = spawn_with("cat", &[], SpawnOptions { files: Some(fds), ..Default::default() })?;
    console::inject(b"abandoned\x03");
    wait_captured(&out, "\n")?;
    console::inject(b"\x04");
    ensure!(wait(cat)? == 0, "cat did not exit");
    let got = String::from_utf8_lossy(&out.captured()).into_owned();
    ensure!(got == "\n", "cat read {:?}", got);
    Ok(format!("foreground spin interrupted (status -2) in {} us; no foreground: line abandoned", us))
}

/// Two processes reading the console: one line goes to one of them, and
/// the other keeps waiting (it used to get a false end of file).
fn console_two_readers() -> TestResult {
    console::flush_input();
    let out = Output::capture();
    let reader = |out: &Output| -> Result<Pid, String> {
        let mut fds = FdTable::new();
        fds.set(0, File::console()).map_err(|e| format!("{:?}", e))?;
        fds.set(1, out.file()).map_err(|e| format!("{:?}", e))?;
        spawn_with("cat", &[], SpawnOptions { files: Some(fds), ..Default::default() })
    };
    let a = reader(&out)?;
    let b = reader(&out)?;
    wait_blocked(a)?;
    wait_blocked(b)?;
    for i in 0..20 {
        console::inject(format!("line {}\n", i).as_bytes());
        thread::sleep(Duration::from_millis(3));
        for p in [a, b] {
            let st = process::find(p).and_then(|q| q.status());
            ensure!(st.is_none(), "reader {} exited ({:?}) after line {}", p, st, i);
        }
    }
    wait_captured(&out, "line 19\n")?;
    console::inject(b"\x04");
    console::inject(b"\x04");
    ensure!(wait(a)? == 0 && wait(b)? == 0, "readers did not exit cleanly");
    let got = String::from_utf8_lossy(&out.captured()).into_owned();
    for i in 0..20 {
        let l = format!("line {}\n", i);
        ensure!(got.matches(l.as_str()).count() == 1, "{:?} read {} times: {:?}", l, got.matches(l.as_str()).count(), got);
    }
    Ok(String::from("20 lines, each read once; neither reader saw a false EOF"))
}

/// Ctrl-C (a group kill) while the group is spawning: nothing of the group
/// survives.
fn ctrl_c_races_spawn() -> TestResult {
    let mut total = 0;
    for round in 0..10u64 {
        let g = spawn_with("jobctl", &["spawnloop"], SpawnOptions { pgid: Some(0), ..Default::default() })?;
        thread::sleep(Duration::from_millis(2 + round));
        process::kill_group(g, STATUS_INTERRUPTED);
        let s = wait(g)?;
        ensure!(s == STATUS_INTERRUPTED, "spawner status {}", s);
        let t = Instant::now();
        loop {
            let alive: Vec<Pid> =
                process::list().iter().filter(|p| p.pgid() == g && p.status().is_none()).map(|p| p.pid()).collect();
            if alive.is_empty() {
                break;
            }
            ensure!(t.elapsed() < Duration::from_secs(1), "round {}: group {} members {:?} survived Ctrl-C", round, g, alive);
            thread::sleep(Duration::from_millis(2));
        }
        total += 1;
    }
    // The orphans are reaped by the kernel once they are gone.
    let t = Instant::now();
    while process::list().iter().any(|p| p.name() == "sleep") {
        ensure!(t.elapsed() < Duration::from_secs(2), "orphaned children not reaped");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(format!("{} rounds: the whole group died every time", total))
}

/// Killing one process of a group is not killing the group: a spawn into
/// that group right after (while the killed one is still on its way out)
/// must work. It used to fail with EINTR, as if a Ctrl-C were under way
/// (found by the syscall fuzzer: a worker that killed a child could not
/// start the next one).
fn spawn_after_killing_a_group_member() -> TestResult {
    let leader = spawn_with("spin", &["10000"], SpawnOptions { pgid: Some(0), ..Default::default() })?;
    let mut refused = 0;
    let rounds = 200;
    for _ in 0..rounds {
        let victim = spawn_with("spin", &["10000"], SpawnOptions { pgid: Some(leader), ..Default::default() })?;
        process::kill(victim).map_err(|e| format!("kill: {:?}", e))?;
        match spawn_with("hello", &[], SpawnOptions { pgid: Some(leader), ..Default::default() }) {
            Ok(pid) => {
                wait(pid)?;
            }
            Err(_) => refused += 1,
        }
        wait(victim)?;
    }
    process::kill(leader).map_err(|e| format!("kill: {:?}", e))?;
    wait(leader)?;
    ensure!(refused == 0, "{} of {} spawns into the group refused after one member was killed", refused, rounds);
    Ok(format!("{} spawns right after killing another member of the group", rounds))
}

/// The console's session leader decides the foreground; jobs cannot take
/// it, drop it or switch raw mode while in the background.
fn job_control() -> TestResult {
    console::flush_input();
    let out = Output::capture();
    let pid = spawn_with("jobctl", &["leader"], SpawnOptions { output: out.clone(), console_session: true, ..Default::default() })?;
    let st = wait(pid)?;
    let text = String::from_utf8_lossy(&out.captured()).into_owned();
    ensure!(st == 0, "jobctl leader failed check {} ({:?})", st, text);
    ensure!(console::session() == 0 && console::foreground() == 0, "console still owned after the leader exited");
    Ok(String::from(text.trim_end()))
}

struct Typist {
    mark: usize,
}

impl Typist {
    fn prompts(text: &str) -> usize {
        text.matches("pt-os> ").count()
    }

    /// Type `line` + Enter and return the output up to the next prompt.
    fn command(&mut self, line: &str) -> Result<String, String> {
        let before = Self::prompts(&String::from_utf8_lossy(&console::captured()));
        let mut bytes = Vec::from(line.as_bytes());
        bytes.push(b'\r');
        console::inject(&bytes);
        let t = Instant::now();
        loop {
            let text = String::from_utf8_lossy(&console::captured()).into_owned();
            if Self::prompts(&text) > before {
                let end = text.rfind("pt-os> ").unwrap_or(text.len());
                let out = String::from(&text[self.mark.min(end)..end]);
                self.mark = end + "pt-os> ".len();
                return Ok(out);
            }
            ensure!(t.elapsed() < Duration::from_secs(20), "no prompt after {:?}; output {:?}", line, &text[self.mark.min(text.len())..]);
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn shell_session() -> TestResult {
    console::flush_input();
    console::capture_start();
    let sh = spawn_with("/bin/sh", &[], SpawnOptions { files: Some(FdTable::console()), console_session: true, ..Default::default() })?;
    let t = Instant::now();
    while !String::from_utf8_lossy(&console::captured()).contains("pt-os> ") {
        ensure!(t.elapsed() < Duration::from_secs(5), "no prompt from sh");
        thread::sleep(Duration::from_millis(5));
    }
    let mut ty = Typist { mark: "pt-os> ".len() };
    let expect = |out: &str, needle: &str, what: &str| -> Result<(), String> {
        ensure!(out.contains(needle), "{}: {:?} not in {:?}", what, needle, out);
        Ok(())
    };
    let out = ty.command("echo hi | wc")?;
    expect(&out, "      1       1       3\n", "echo hi | wc")?;
    let out = ty.command("ls /bin")?;
    for p in ["cat", "mandel", "primes", "sh", "top", "wc"] {
        expect(&out, p, "ls /bin")?;
    }
    let bg = ty.command("primes 100000 &")?;
    ensure!(bg.contains("] started on cpu"), "primes &: {:?}", bg);
    let out = ty.command("wait")?;
    let all = String::from(&bg) + &out;
    expect(&all, "primes below 100000: 9592", "wait")?;
    expect(&all, "done (exited 0)", "wait")?;
    ty.command("cat /etc/motd > /tmp/x")?;
    let out = ty.command("cat /tmp/x")?;
    expect(&out, "welcome to pt-os", "cat /tmp/x")?;
    let out = ty.command("cat /tmp/x | grep pt-os | wc")?;
    expect(&out, "      1 ", "3-stage pipeline")?;
    // One line for a fault: the kernel's, with the address and pc.
    let out = ty.command("crash")?;
    expect(&out, "] segfault (write) at 0x0 (pc 0x", "crash")?;
    ensure!(out.matches("segfault").count() == 1, "crash: not one fault line: {:?}", out);
    let out = ty.command("echo one; grep zzz /etc/motd && echo no ; echo two && echo three")?;
    expect(&out, "\none\ntwo\nthree\n", "; and &&")?;
    let out = ty.command("echo 'still  alive'")?;
    expect(&out, "still  alive\n", "after crash")?;
    // Ctrl-C a running job: the shell survives.
    // (Ctrl-C again if the first one came before the shell started the job.)
    console::inject(b"spin 60000\r");
    thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    'ctrl_c: loop {
        console::inject(b"\x03");
        let sent = Instant::now();
        while sent.elapsed() < Duration::from_secs(2) {
            let text = String::from_utf8_lossy(&console::captured()).into_owned();
            let seg = &text[ty.mark.min(text.len())..];
            if seg.contains("] interrupted\n") && seg.rfind("pt-os> ") > seg.find("] interrupted\n") {
                ensure!(seg.contains("^C\n"), "Ctrl-C output {:?}", seg);
                break 'ctrl_c;
            }
            thread::sleep(Duration::from_millis(5));
        }
        ensure!(t.elapsed() < Duration::from_secs(10), "spin never interrupted");
    }
    // Let any extra prompt (from an early Ctrl-C) come out first.
    thread::sleep(Duration::from_millis(200));
    let text = String::from_utf8_lossy(&console::captured()).into_owned();
    ty.mark = text.rfind("pt-os> ").unwrap_or(0) + "pt-os> ".len();
    let out = ty.command("echo back")?;
    expect(&out, "back\n", "after Ctrl-C")?;
    console::inject(b"rm /tmp/x\rexit 3\r");
    let s = wait(sh)?;
    console::capture_stop();
    ensure!(s == 3, "sh exit status {}", s);
    Ok(String::from("echo|wc, ls, primes & + wait, > and cat, 3-stage pipe, crash, ; and &&, Ctrl-C, exit 3"))
}

/// `/test/fuzz`: random and adversarial system calls from processes that
/// never get to write anywhere but their own memory (see the program). The
/// kernel must not panic, and everything the workers took must come back.
/// `PT_FUZZ=<seed>,<rounds>,<calls>` at build time picks the campaign;
/// the default is a short fixed one.
fn fuzz_syscalls() -> TestResult {
    let mut p = option_env!("PT_FUZZ").unwrap_or("1,4,1500").split(',');
    let (seed, rounds, calls) = (p.next().unwrap_or("1"), p.next().unwrap_or("4"), p.next().unwrap_or("1500"));
    let base = pt_os::stats();
    let heap0 = pt::mem::heap_stats().used;
    if let Some(args) = option_env!("PT_FUZZ_ARGS") {
        // Any other mode of the program (debugging).
        let a: Vec<&str> = args.split(' ').collect();
        let (_, status, out) = run("fuzz", &a)?;
        println!("{}", out);
        ensure!(status == 0, "fuzz {} exited {}", args, status);
        return Ok(format!("fuzz {}", args));
    }
    let (_, status, out) = run("fuzz", &[seed, rounds, calls])?;
    // A worker may have switched the console to raw mode.
    console::set_foreground(0);
    console::set_raw(false);
    ensure!(status == 0, "fuzz exited {}: {}", status, out);
    let summary = out.lines().find(|l| l.starts_with("fuzz ok:")).ok_or_else(|| format!("no summary in {:?}", out))?;
    // Orphans of killed workers (a short spin or sleep) finish on their
    // own; a nested worker orphaned while blocked on its own pipe never
    // does, so after a while whatever is left gets killed. Zombies left
    // behind would be a kernel bug: nobody can reap them.
    let t = Instant::now();
    let mut leftovers = String::new();
    loop {
        let now = pt_os::stats();
        if now == base {
            break;
        }
        if t.elapsed() > Duration::from_secs(2) && leftovers.is_empty() {
            for q in process::list() {
                leftovers.push_str(&format!(" [pid {} {:?} parent {} state {}]", q.pid(), q.name(), q.parent(), q.state() as char));
                ensure!(q.state() != b'Z', "zombie left after fuzzing:{}", leftovers);
                let _ = process::kill(q.pid());
            }
            leftovers.push(' ');
        }
        ensure!(t.elapsed() < Duration::from_secs(5), "after fuzzing: baseline {:?}, now {:?};{}", base, now, leftovers);
        thread::sleep(Duration::from_millis(10));
    }
    if let Some(cover) = out.lines().find(|l| l.starts_with("fuzz results")) {
        println!("[fuzz] {}", cover);
    }
    let killed = if leftovers.trim().is_empty() { String::new() } else { format!(" (orphans killed:{})", leftovers.trim_end()) };
    Ok(format!("{}; resources back to baseline{}; kernel heap {} -> {} B", summary, killed, heap0, pt::mem::heap_stats().used))
}

/// Seeded xorshift for the kernel-side fuzz tests.
struct Rng(u64);

impl Rng {
    /// Distinct, non-zero states for distinct seeds.
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// `<seed>,<count>` from a build-time variable, or the defaults.
fn fuzz_env(v: Option<&str>, seed: u64, count: u64) -> (u64, u64) {
    let mut it = v.unwrap_or("").split(',').map(|x| x.parse::<u64>().ok());
    (it.next().flatten().unwrap_or(seed), it.next().flatten().unwrap_or(count))
}

/// Wait until every process but `keep` is gone (orphaned jobs finish or
/// are killed after `grace`).
fn reap_leftovers(keep: &[Pid], grace: Duration) -> Result<usize, String> {
    let t = Instant::now();
    let mut killed = 0;
    loop {
        let left: Vec<Pid> = process::list().iter().map(|q| q.pid()).filter(|p| !keep.contains(p)).collect();
        if left.is_empty() {
            return Ok(killed);
        }
        if t.elapsed() > grace {
            for &p in &left {
                if process::find(p).is_some_and(|q| q.status().is_none()) {
                    let _ = process::kill(p);
                    killed += 1;
                }
            }
        }
        for &p in &left {
            // Zombies of kernel-spawned processes are ours to reap.
            if process::find(p).is_some_and(|q| q.parent() == 0 && q.status().is_some()) {
                let _ = pt_os::process::wait_child(0, Some(p), false, true);
            }
        }
        ensure!(t.elapsed() < grace + Duration::from_secs(5), "processes left: {:?}", left);
        thread::sleep(Duration::from_millis(10));
    }
}

/// Names in directory `dir` (empty if it cannot be read).
fn list_dir(dir: &str) -> Vec<String> {
    let mut v = Vec::new();
    if let Ok(f) = vfs::open(dir, vfs::flags::READ) {
        while let Ok(Some((_, name))) = f.readdir() {
            v.push(name);
        }
    }
    v
}

/// Remove `path` and everything below it.
fn remove_tree(path: &str) {
    for n in list_dir(path) {
        remove_tree(&format!("{}/{}", path.trim_end_matches('/'), n));
    }
    let _ = vfs::unlink(path);
}

/// Start `sh` on the console as its session leader and wait for a prompt.
fn start_shell() -> Result<Pid, String> {
    let mark = console::captured().len();
    let sh = spawn_with("/bin/sh", &[], SpawnOptions { files: Some(FdTable::console()), console_session: true, ..Default::default() })?;
    let t = Instant::now();
    while !String::from_utf8_lossy(&console::captured()[mark..]).contains("pt-os> ") {
        ensure!(t.elapsed() < Duration::from_secs(5), "no prompt from sh");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(sh)
}

/// Random keyboard input (control characters, overlong lines, bursts of
/// Ctrl-C, Ctrl-D and Ctrl-U, raw-mode jobs) typed into a live shell with
/// jobs running. Afterwards the shell (restarted if a Ctrl-D ended it)
/// still runs `echo ok`, and the console is not left in raw mode.
/// `PT_CONSOLE_FUZZ=<seed>,<bursts>` at build time picks the campaign.
fn console_input_fuzz() -> TestResult {
    let (seed, bursts) = fuzz_env(option_env!("PT_CONSOLE_FUZZ"), 7, 40);
    let mut rng = Rng::new(seed);
    let base = pt_os::stats();
    let (root0, tmp0) = (list_dir("/"), list_dir("/tmp"));
    console::flush_input();
    console::capture_start();
    let mut sh = start_shell()?;
    let (mut restarts, mut bytes) = (0, 0usize);
    const JOBS: [&[u8]; 6] = [b"spin 200 &\r", b"top -n 2\r", b"cat\r", b"sleep 1 &\r", b"cat | wc\r", b"primes 3000 &\r"];
    for _ in 0..bursts {
        if rng.below(3) == 0 {
            let job = JOBS[rng.below(JOBS.len() as u64) as usize];
            console::inject(job);
            bytes += job.len();
        }
        let mut b: Vec<u8> = Vec::new();
        let n = if rng.below(8) == 0 { 1100 + rng.below(1500) } else { rng.below(120) };
        for _ in 0..n {
            b.push(match rng.below(16) {
                0 => 0x03,                     // Ctrl-C
                1 if rng.below(8) == 0 => 0x04, // Ctrl-D (ends the shell on an empty line)
                1 => b'x',
                2 => 0x15,                     // Ctrl-U
                3 => b'\r',
                4 => b'\n',
                5 => 0x7f,                     // DEL
                6 => 0x08,                     // backspace
                7 => rng.below(32) as u8,      // any control character
                8 => 0x80 + rng.below(128) as u8,
                _ => 0x20 + rng.below(95) as u8, // printable
            });
        }
        if rng.below(10) == 0 {
            b.extend_from_slice(&[0x03; 8]); // a burst of Ctrl-C
        }
        console::inject(&b);
        bytes += b.len();
        thread::sleep(Duration::from_millis(rng.below(15)));
        // Ctrl-D on an empty line ends the shell, as it should: start a
        // new one (its session's jobs are orphans now).
        if process::find(sh).is_some_and(|q| q.status().is_some()) {
            wait(sh)?;
            sh = start_shell()?;
            restarts += 1;
        }
    }
    // Back to a known state: kill the foreground job, drop the line.
    let mut tries = 0;
    let ok = loop {
        tries += 1;
        console::inject(b"\x03");
        thread::sleep(Duration::from_millis(300));
        if process::find(sh).is_some_and(|q| q.status().is_some()) {
            wait(sh)?;
            sh = start_shell()?;
            restarts += 1;
        }
        let procs: Vec<String> =
            process::list().iter().map(|q| format!("{}:{}:{}:{}:{}", q.pid(), q.pgid(), q.name(), q.state() as char, q.syscall())).collect();
        if tries > 1 {
            println!("[console fuzz] try {}: raw {} fg {} session {} procs {:?}", tries, console::is_raw(), console::foreground(), console::session(), procs);
        }
        console::inject(b"\x15");
        let mark = console::captured().len();
        console::inject(b"echo ok\r");
        let t = Instant::now();
        let mut seen = false;
        while t.elapsed() < Duration::from_secs(3) {
            if String::from_utf8_lossy(&console::captured()[mark..]).contains("\nok\n") {
                seen = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if seen || tries == 3 {
            break seen;
        }
    };
    let raw = console::is_raw();
    let tail = {
        let all = console::captured();
        String::from_utf8_lossy(&all[all.len().saturating_sub(600)..]).into_owned()
    };
    let procs: Vec<String> =
        process::list().iter().map(|q| format!("{}:{}:{}:{}", q.pid(), q.name(), q.state() as char, q.syscall())).collect();
    if !ok {
        println!("[console fuzz] rx pending {}, queued {}", console::rx_pending(), console::queued());
        pt::sched::dump_state();
    }
    console::inject(b"exit 0\r");
    let st = wait(sh)?;
    let killed = reap_leftovers(&[], Duration::from_secs(3))?;
    console::capture_stop();
    console::set_foreground(0);
    console::flush_input();
    ensure!(
        ok,
        "`echo ok` got no answer after {} bursts ({} bytes, {} shell restarts); fg {} raw {} procs {:?}; output ends {:?}",
        bursts,
        bytes,
        restarts,
        console::foreground(),
        raw,
        procs,
        tail
    );
    ensure!(!raw, "console left in raw mode");
    ensure!(st == 0, "sh exit status {}", st);
    // Random typing runs `> name` redirects: remove what they made.
    let mut made = 0;
    for (dir, before) in [("/", &root0), ("/tmp", &tmp0)] {
        for n in list_dir(dir).into_iter().filter(|n| !before.contains(n)) {
            remove_tree(&format!("{}/{}", dir.trim_end_matches('/'), n));
            made += 1;
        }
    }
    let now = pt_os::stats();
    ensure!(now == base, "after console fuzzing: baseline {:?}, now {:?}", base, now);
    Ok(format!(
        "seed {}: {} bursts, {} bytes, {} shell restarts (Ctrl-D), {} leftover jobs killed; echo ok on try {}, canonical mode; {} files made by redirects",
        seed,
        bursts,
        bytes,
        restarts,
        killed,
        tries,
        made
    ))
}

/// Mutated copies of real programs (header fields, program headers,
/// sizes, flags, entry, truncation, flipped bytes) given to `spawn`: each
/// is refused or runs (and exits, faults or is killed); none hurts the
/// kernel, and everything comes back. `PT_ELF_FUZZ=<seed>,<count>`.
fn elf_fuzz() -> TestResult {
    let (seed, count) = fuzz_env(option_env!("PT_ELF_FUZZ"), 5, 200);
    let mut rng = Rng::new(seed);
    let base = pt_os::stats();
    let progs: Vec<Vec<u8>> = ["/bin/hello", "/test/syscalls", "/bin/echo", "/test/regs"]
        .iter()
        .map(|p| vfs::read_file(p).map_err(|e| format!("{}: {:?}", p, e)))
        .collect::<Result<_, _>>()?;
    const VALUES: [u64; 14] = [
        0,
        1,
        0xfff,
        0x1000,
        0x8_0000,
        0x4008_0000,
        0x40_0000_0000,
        0x40_0010_0000,
        0x40_0010_0001,
        0x40_3fff_f000,
        0x40_4000_0000,
        u64::MAX,
        u64::MAX - 0xfff,
        1 << 63,
    ];
    let (mut refused, mut exited, mut faulted, mut killed) = (0, 0, 0, 0);
    for _ in 0..count {
        let mut img = progs[rng.below(progs.len() as u64) as usize].clone();
        let phoff = u64::from_le_bytes(img[32..40].try_into().unwrap()) as usize;
        let phnum = u16::from_le_bytes(img[56..58].try_into().unwrap()) as usize;
        for _ in 0..1 + rng.below(3) {
            let v = if rng.below(3) == 0 { rng.next() >> rng.below(64) } else { VALUES[rng.below(VALUES.len() as u64) as usize] };
            match rng.below(9) {
                0 => {
                    let i = rng.below(64) as usize;
                    img[i] ^= 1 << rng.below(8);
                }
                1 => {
                    // e_entry, e_phoff, e_phentsize/e_phnum, e_type/e_machine
                    let (off, w) = [(24, 8), (32, 8), (54, 2), (56, 2), (16, 2), (18, 2)][rng.below(6) as usize];
                    img[off..off + w].copy_from_slice(&v.to_le_bytes()[..w]);
                }
                2..=5 => {
                    // A program header field: type, flags, offset, vaddr,
                    // paddr, filesz, memsz, align.
                    let ph = phoff + 56 * rng.below(phnum.max(1) as u64) as usize;
                    let (off, w) = [(0, 4), (4, 4), (8, 8), (16, 8), (24, 8), (32, 8), (40, 8), (48, 8)][rng.below(8) as usize];
                    if ph + off + w <= img.len() {
                        img[ph + off..ph + off + w].copy_from_slice(&v.to_le_bytes()[..w]);
                    }
                }
                6 => {
                    let n = rng.below(img.len() as u64) as usize;
                    img.truncate(n);
                }
                7 => {
                    for _ in 0..rng.below(4096) {
                        img.push(rng.next() as u8);
                    }
                }
                _ => {
                    // Flip bytes anywhere: mostly code and data.
                    for _ in 0..1 + rng.below(16) {
                        let i = rng.below(img.len() as u64) as usize;
                        img[i] = rng.next() as u8;
                    }
                }
            }
            if img.len() < 64 {
                break;
            }
        }
        let out = Output::capture();
        let pid = match pt_os::spawn(Image::Elf(&img), &[b"mutant"], SpawnOptions { output: out, ..Default::default() }) {
            Ok(pid) => pid,
            Err(_) => {
                refused += 1;
                continue;
            }
        };
        let t = Instant::now();
        while process::find(pid).is_some_and(|q| q.status().is_none()) && t.elapsed() < Duration::from_millis(200) {
            thread::sleep(Duration::from_millis(2));
        }
        let _ = process::kill(pid);
        let p = process::find(pid).ok_or("mutant vanished")?;
        let st = wait(pid)?;
        if p.fault().is_some() {
            faulted += 1;
        } else if st == STATUS_KILLED {
            killed += 1;
        } else {
            exited += 1;
        }
    }
    console::set_foreground(0);
    console::set_raw(false);
    reap_leftovers(&[], Duration::from_secs(1))?;
    let now = pt_os::stats();
    ensure!(now == base, "after ELF fuzzing: baseline {:?}, now {:?}", base, now);
    Ok(format!(
        "seed {}: {} mutants: {} refused, {} exited, {} faulted, {} killed after 200 ms; resources back to baseline",
        seed, count, refused, exited, faulted, killed
    ))
}

fn resources_back_to_baseline() -> TestResult {
    let base = BASELINE.lock().ok_or("no baseline")?;
    let now = pt_os::stats();
    ensure!(now == base, "baseline {:?}, now {:?}", base, now);
    Ok(format!("frames free {}/{}, ASIDs free {}, processes {}", now.frames_free, now.frames_total, now.asids_free, now.processes))
}
