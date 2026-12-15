//! Self-checking test kernel.
//!
//! Boots, runs every test below on the scheduler and exits QEMU through
//! semihosting: status 0 if all tests pass, 1 otherwise (a panic exits with
//! 101, a fatal exception with 3; a hang is caught by the runner's timeout).
//!
//! Each test prints one deterministic marker line:
//!
//! ```text
//! [TEST] <name> ... ok (<details>)
//! [TEST] <name> ... FAILED: <reason>
//! ```
//!
//! followed by a final `ALL <n> TESTS PASSED` or `<k> OF <n> TESTS FAILED`.
//!
//! Run with `make test-virt` or `make test-raspi3b`.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use preemptive_threads::sync::{channel, Condvar, Mutex, Semaphore, TryRecvError};
use preemptive_threads::{self as pt, priority, println, thread, Builder, Config, Duration, Instant, SchedPolicy};

type TestResult = Result<String, String>;
type Test = (&'static str, fn() -> TestResult);

macro_rules! ensure {
    ($cond:expr, $($fmt:tt)*) => {
        if !$cond {
            return Err(format!($($fmt)*));
        }
    };
}

const EXPECTED_CPUS: usize = 4;

#[no_mangle]
fn kernel_main() -> ! {
    println!();
    println!("preemptive-threads test kernel ({}, entered at EL{})", pt::platform::NAME, pt::boot_el());
    pt::start(Config::default(), main)
}

/// Index of the running test and when it started (counter ticks).
static CURRENT_TEST: AtomicUsize = AtomicUsize::new(0);
static TEST_STARTED: AtomicU64 = AtomicU64::new(0);
const TEST_DEADLINE: Duration = Duration::from_secs(20);

/// If one test runs for longer than TEST_DEADLINE, print the scheduler
/// state and fail fast instead of waiting for the runner's timeout.
fn watchdog(names: Vec<&'static str>) {
    loop {
        thread::sleep(Duration::from_millis(500));
        let started = TEST_STARTED.load(Ordering::Acquire);
        let running = Duration::from_nanos(pt::arch::timer::ticks_to_ns(Instant::now().ticks().saturating_sub(started)));
        if started != 0 && running > TEST_DEADLINE {
            let name = names.get(CURRENT_TEST.load(Ordering::Acquire)).copied().unwrap_or("?");
            println!("[TEST] {} ... FAILED: no progress after {:?}", name, TEST_DEADLINE);
            pt::sched::dump_state();
            // Twice, 100 ms apart: a core whose counters stand still is stuck.
            for _ in 0..2 {
                let s = pt::stats();
                for (i, c) in s.cpus.iter().enumerate() {
                    println!(
                        "[sched] cpu{}: ticks={} idle_ticks={} switches={} preemptions={} steals={} ipis={}",
                        i, c.ticks, c.idle_ticks, c.context_switches, c.preemptions, c.steals, c.ipis
                    );
                }
                thread::sleep(Duration::from_millis(100));
            }
            pt::sched::dump_state();
            pt::arch::semihosting::exit(2);
        }
    }
}

fn main() {
    let tests: &[Test] = &[
        ("smp_boot", smp_boot),
        ("join_returns_value", join_returns_value),
        ("preemption", preemption),
        ("all_threads_complete", all_threads_complete),
        ("mutex_no_lost_updates", mutex_no_lost_updates),
        ("channel_ordering", channel_ordering),
        ("channel_disconnect", channel_disconnect),
        ("sleep_accuracy", sleep_accuracy),
        ("all_cores_ran_threads", all_cores_ran_threads),
        ("priority_inheritance", priority_inheritance),
        ("pi_boost_while_preempted", pi_boost_while_preempted),
        ("priority_bands", priority_bands),
        ("fifo_policy", fifo_policy),
        ("fifo_wake_beats_low_hogs", fifo_wake_beats_low_hogs),
        ("semaphore_limits_concurrency", semaphore_limits_concurrency),
        ("condvar_producer_consumer", condvar_producer_consumer),
        ("fpu_state_preserved", fpu_state_preserved),
        ("console_write_keeps_irqs_on", console_write_keeps_irqs_on),
        ("memory_map", memory_map),
        ("el1_executes_only_text", el1_executes_only_text),
        ("frame_double_free_refused", frame_double_free_refused),
        ("act_led_heartbeat", act_led_heartbeat),
        ("cpu_time_monotonic", cpu_time_monotonic),
        ("serror_unmasked", serror_unmasked),
        ("early_timer_irq_ignored", early_timer_irq_ignored),
        ("sleep_deadline_saturates", sleep_deadline_saturates),
        ("threads_reaped", threads_reaped),
    ];
    let tests = selected(tests, CRASH_TESTS);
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
    // Every interrupt source the kernel did not enable must stay quiet.
    let stray = pt::stray_irqs();
    if stray != 0 {
        failed += 1;
        println!("[CHECK] no stray interrupts ... FAILED: {} stray IRQs", stray);
    }
    let s = pt::stats();
    println!(
        "[STATS] cpus={} switches={} preemptions={} steals={} spawned={} reaped={} heap_used={}B stray_irqs={}",
        s.cpus_online(),
        s.context_switches(),
        s.preemptions(),
        s.cpus.iter().map(|c| c.steals).sum::<u64>(),
        s.threads_spawned,
        s.threads_reaped,
        s.heap.used,
        stray
    );
    for (i, c) in s.cpus.iter().enumerate().filter(|(_, c)| c.online) {
        println!(
            "[STATS] cpu{}: ticks={} idle_ticks={} switches={} preemptions={} steals={} ipis={}",
            i, c.ticks, c.idle_ticks, c.context_switches, c.preemptions, c.steals, c.ipis
        );
    }
    #[cfg(feature = "stack-paint")]
    pt::sched::print_stack_report();
    // Disarm the progress watchdog: without semihosting (real hardware) the
    // exit below only halts this core and the watchdog would keep running.
    TEST_STARTED.store(0, Ordering::Release);
    if failed == 0 {
        println!("ALL {} TESTS PASSED on {} cores", tests.len(), s.cpus_online());
        pt::arch::semihosting::exit(0);
    } else {
        println!("{} OF {} TESTS FAILED", failed, tests.len());
        pt::arch::semihosting::exit(1);
    }
}

/// Tests that end in a fatal exception when the kernel is right: they run
/// only when named in `PT_TESTS` (see `make test-pxn`).
const CRASH_TESTS: &[Test] = &[("exec_user_frame", exec_user_frame)];

/// The tests to run: all of them, or those named in `PT_TESTS` at build
/// time (comma separated, crash tests included), each repeated
/// `PT_TEST_REPEAT` times, e.g.
/// `PT_TESTS=fifo_wake_beats_low_hogs PT_TEST_REPEAT=200 make test-virt`.
fn selected(all: &[Test], crash: &[Test]) -> Vec<Test> {
    let repeat = option_env!("PT_TEST_REPEAT").and_then(|r| r.parse::<usize>().ok()).unwrap_or(1).max(1);
    let only = option_env!("PT_TESTS").filter(|s| !s.is_empty());
    let named = |t: &&Test| only.is_some_and(|o| o.split(',').any(|n| n == t.0));
    let mut v = Vec::new();
    let chosen = all.iter().filter(|t| only.is_none() || named(t)).chain(crash.iter().filter(named));
    for t in chosen {
        for _ in 0..repeat {
            v.push(*t);
        }
    }
    v
}

/// Busy work the optimiser cannot remove.
fn spin_work(iters: u64) -> u64 {
    let mut x = 0u64;
    for i in 0..iters {
        x = core::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(i));
    }
    x
}

fn spin_for(d: Duration) {
    let t = Instant::now();
    while t.elapsed() < d {
        spin_work(100);
    }
}

fn smp_boot() -> TestResult {
    let s = pt::stats();
    ensure!(s.cpus_online() == EXPECTED_CPUS, "{} of {} cores online", s.cpus_online(), EXPECTED_CPUS);
    Ok(format!("{} cores online", s.cpus_online()))
}

fn join_returns_value() -> TestResult {
    let handles: Vec<_> = (0..16u64).map(|i| thread::spawn(move || i * i)).collect();
    let sum: u64 = handles.into_iter().map(|h| h.join()).sum();
    ensure!(sum == (0..16u64).map(|i| i * i).sum(), "sum of joined values = {}", sum);
    let s = thread::spawn(|| String::from("hello from a thread")).join();
    ensure!(s == "hello from a thread", "string result = {:?}", s);
    Ok(format!("16 joins, sum={}", sum))
}

/// Two threads pinned to one core that never yield: the first spins until
/// it sees the second run, which only a timer preemption allows.
fn preemption() -> TestResult {
    static SECOND_RAN: AtomicBool = AtomicBool::new(false);
    static FIRST_SPINS: AtomicU64 = AtomicU64::new(0);
    let before = pt::stats().cpus[1].preemptions;
    let a = Builder::new().cpu(1).spawn(|| {
        while !SECOND_RAN.load(Ordering::Acquire) {
            FIRST_SPINS.fetch_add(1, Ordering::Relaxed);
            spin_work(50);
        }
    }).unwrap();
    let b = Builder::new().cpu(1).spawn(|| {
        SECOND_RAN.store(true, Ordering::Release);
    }).unwrap();
    a.join();
    b.join();
    let after = pt::stats().cpus[1].preemptions;
    ensure!(after > before, "no preemption recorded on cpu1");
    Ok(format!("cpu1 preemptions +{}", after - before))
}

fn all_threads_complete() -> TestResult {
    static DONE: AtomicUsize = AtomicUsize::new(0);
    let handles: Vec<_> = (0..64)
        .map(|i| {
            Builder::new()
                .priority(if i % 2 == 0 { priority::NORMAL } else { priority::LOW + 1 })
                .spawn(move || {
                    spin_work(20_000 + i * 100);
                    DONE.fetch_add(1, Ordering::Relaxed);
                })
                .unwrap()
        })
        .collect();
    for h in handles {
        h.join();
    }
    let done = DONE.load(Ordering::Relaxed);
    ensure!(done == 64, "{} of 64 threads completed", done);
    Ok(String::from("64/64 threads completed"))
}

fn mutex_no_lost_updates() -> TestResult {
    static COUNTER: Mutex<u64> = Mutex::new(0);
    const THREADS: u64 = 8;
    const ITERS: u64 = 5_000;
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            thread::spawn(|| {
                for _ in 0..ITERS {
                    let mut g = COUNTER.lock();
                    // Read-modify-write with a window for preemption.
                    let v = core::hint::black_box(*g);
                    spin_work(20);
                    *g = v + 1;
                }
            })
        })
        .collect();
    for h in handles {
        h.join();
    }
    let total = *COUNTER.lock();
    ensure!(total == THREADS * ITERS, "counter = {}, expected {}", total, THREADS * ITERS);
    Ok(format!("{} threads x {} increments = {}", THREADS, ITERS, total))
}

fn channel_ordering() -> TestResult {
    const PRODUCERS: u64 = 3;
    const PER: u64 = 1_000;
    let (tx, rx) = channel::<(u64, u64)>(4);
    let producers: Vec<_> = (0..PRODUCERS)
        .map(|p| {
            let tx = tx.clone();
            thread::spawn(move || {
                for seq in 0..PER {
                    tx.send((p, seq)).unwrap();
                }
            })
        })
        .collect();
    drop(tx);
    let mut next = [0u64; PRODUCERS as usize];
    let mut total = 0;
    while let Ok((p, seq)) = rx.recv() {
        ensure!(seq == next[p as usize], "producer {} sent {} but expected {}", p, seq, next[p as usize]);
        next[p as usize] += 1;
        total += 1;
    }
    for h in producers {
        h.join();
    }
    ensure!(total == PRODUCERS * PER, "received {} messages", total);
    Ok(format!("{} messages in per-producer order", total))
}

fn channel_disconnect() -> TestResult {
    let (tx, rx) = channel::<u32>(2);
    let h = thread::spawn(move || {
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        thread::sleep(Duration::from_millis(5));
    });
    ensure!(rx.recv() == Ok(1), "first message");
    ensure!(rx.recv() == Ok(2), "second message");
    ensure!(rx.recv().is_err(), "recv after all senders dropped should fail");
    ensure!(rx.try_recv() == Err(TryRecvError::Disconnected), "try_recv should report disconnect");
    h.join();
    let (tx, rx) = channel::<u32>(1);
    drop(rx);
    ensure!(tx.send(7).is_err(), "send without receivers should fail");
    Ok(String::from("disconnect reported on both ends"))
}

fn sleep_accuracy() -> TestResult {
    let mut report = String::new();
    let ticks = || pt::stats().cpus.iter().map(|c| c.ticks).sum::<u64>();
    for ms in [5u64, 20, 50] {
        let (t, k) = (Instant::now(), ticks());
        thread::sleep(Duration::from_millis(ms));
        let got = t.elapsed();
        ensure!(got >= Duration::from_millis(ms), "sleep({} ms) returned after {:?}", ms, got);
        // Late only counts if the cores kept ticking: under `-icount` QEMU's
        // clock can jump ahead with no timer interrupts in between, and
        // then nobody could have woken us.
        let ticked = ticks() - k;
        let expected = got.as_millis() as u64 * pt::stats().cpus_online() as u64;
        ensure!(
            got < Duration::from_millis(ms + 40) || ticked * 10 < expected * 9,
            "sleep({} ms) took {:?} although the cores ticked {} times",
            ms,
            got,
            ticked
        );
        report += &format!("{}ms->{}us ", ms, got.as_micros());
    }
    // Concurrent sleepers wake in deadline order. Each one reports its own
    // deadline: a thread that started late (under `-icount` a core can fall
    // behind the others by more than the 10 ms between the sleeps) has a
    // later deadline, and must then wake later. Deadlines in the same tick
    // may wake on two cores at once, in either order.
    let (tx, rx) = channel::<(u64, u64, u64)>(8);
    let hs: Vec<_> = [40u64, 10, 30, 20]
        .into_iter()
        .map(|ms| {
            let tx = tx.clone();
            thread::spawn(move || {
                let deadline = Instant::now().ticks() + pt::arch::timer::ns_to_ticks(ms * 1_000_000);
                thread::sleep(Duration::from_millis(ms));
                tx.send((deadline, ms, Instant::now().ticks())).unwrap();
            })
        })
        .collect();
    drop(tx);
    let k = ticks();
    let woke: Vec<(u64, u64, u64)> = core::iter::from_fn(|| rx.recv().ok()).collect();
    let k = ticks() - k;
    for h in hs {
        h.join();
    }
    let order: Vec<u64> = woke.iter().map(|w| w.1).collect();
    // By when each one ran, not by who got to the channel first: sleepers
    // woken in the same tick (deadlines close together, or passed at once
    // by a clock jump) run on several cores at the same time.
    let slack = pt::arch::timer::ns_to_ticks(2_000_000);
    let in_order = woke.iter().all(|a| woke.iter().all(|b| a.0 >= b.0 || a.2 <= b.2 + slack));
    ensure!(
        woke.len() == 4 && in_order,
        "wake order {:?}: deadlines {:?}, ran at {:?} (the cores ticked {} times)",
        order,
        woke.iter().map(|w| w.0).collect::<Vec<_>>(),
        woke.iter().map(|w| w.2).collect::<Vec<_>>(),
        k
    );
    Ok(format!("{}order {:?}", report, order))
}

fn all_cores_ran_threads() -> TestResult {
    let before: Vec<u64> = pt::stats().cpus.iter().map(|c| c.context_switches).collect();
    let handles: Vec<_> = (0..8)
        .map(|_| {
            thread::spawn(|| {
                spin_for(Duration::from_millis(40));
                (thread::current().cpus_ran(), thread::current_cpu())
            })
        })
        .collect();
    let mut mask = 0u8;
    for h in handles {
        let (ran, _) = h.join();
        mask |= ran;
    }
    let after = pt::stats();
    ensure!(mask == 0b1111, "threads only ran on cores {:#06b}", mask);
    for (i, c) in after.cpus.iter().enumerate() {
        ensure!(c.context_switches > before[i], "cpu{} performed no switches", i);
    }
    Ok(format!("cores used mask={:#06b}", mask))
}

/// Low-priority L holds a mutex; high-priority H wants it; medium M hogs
/// the core. Without inheritance, M starves L forever and H never gets the
/// lock (the runner's timeout would fire).
fn priority_inheritance() -> TestResult {
    static LOCK: Mutex<u32> = Mutex::new(0);
    static L_HOLDS: AtomicBool = AtomicBool::new(false);
    static H_DONE: AtomicBool = AtomicBool::new(false);
    static L_MAX_PRIO: AtomicU8 = AtomicU8::new(0);
    const CPU: usize = 3;

    let l = Builder::new().name("L").cpu(CPU).priority(priority::LOW).spawn(|| {
        let mut g = LOCK.lock();
        L_HOLDS.store(true, Ordering::Release);
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(30) {
            L_MAX_PRIO.fetch_max(thread::current().priority(), Ordering::Relaxed);
            spin_work(200);
        }
        *g += 1; // L's critical section
    }).unwrap();
    while !L_HOLDS.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(1));
    }
    let m = Builder::new().name("M").cpu(CPU).priority(priority::NORMAL).spawn(|| {
        let mut spins = 0u64;
        while !H_DONE.load(Ordering::Acquire) {
            spin_work(100);
            spins += 1;
        }
        spins
    }).unwrap();
    thread::sleep(Duration::from_millis(5));
    let h = Builder::new().name("H").cpu(CPU).priority(priority::HIGH).spawn(|| {
        let mut g = LOCK.lock();
        *g += 10; // runs strictly after L's critical section
        let v = *g;
        H_DONE.store(true, Ordering::Release);
        v
    }).unwrap();
    let hv = h.join();
    l.join();
    m.join();
    let boosted = L_MAX_PRIO.load(Ordering::Relaxed);
    ensure!(hv == 11, "H saw {} (expected L's update first)", hv);
    ensure!(boosted == priority::HIGH, "L ran at max priority {} (expected {})", boosted, priority::HIGH);
    ensure!(l_priority_restored(), "L priority not restored");
    Ok(format!("L boosted {}->{} while H waited", priority::LOW, boosted))
}

/// Priority inheritance under fire: LOW L (core 1) keeps taking a mutex
/// that HIGH H (core 2) wants, while NORMAL M (core 1) keeps waking up and
/// preempting L, and then spins for as long as H is waiting. Every boost
/// of L races with L being preempted and re-queued; a boost that lands in
/// the old band leaves L behind M and H waiting for M's 100 ms cap.
fn pi_boost_while_preempted() -> TestResult {
    static LOCK: Mutex<u64> = Mutex::new(0);
    static STOP: AtomicBool = AtomicBool::new(false);
    static H_WANTS: AtomicBool = AtomicBool::new(false);
    const RUN_FOR: Duration = Duration::from_millis(300);
    const BOUND: Duration = Duration::from_millis(50);
    STOP.store(false, Ordering::Release);
    let l = Builder::new().name("L").cpu(1).priority(priority::LOW).spawn(|| {
        while !STOP.load(Ordering::Acquire) {
            let mut g = LOCK.lock();
            spin_work(300);
            *g += 1;
        }
    }).unwrap();
    let m = Builder::new().name("M").cpu(1).priority(priority::NORMAL).spawn(|| {
        while !STOP.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
            let t = Instant::now();
            while H_WANTS.load(Ordering::Acquire) && t.elapsed() < Duration::from_millis(100) {
                spin_work(50);
            }
        }
    }).unwrap();
    let h = Builder::new().name("H").cpu(2).priority(priority::HIGH).spawn(|| {
        let t0 = Instant::now();
        let (mut n, mut worst) = (0u32, Duration::ZERO);
        while t0.elapsed() < RUN_FOR {
            H_WANTS.store(true, Ordering::Release);
            let t = Instant::now();
            let g = LOCK.lock();
            H_WANTS.store(false, Ordering::Release);
            worst = worst.max(t.elapsed());
            drop(g);
            n += 1;
            spin_work(500);
        }
        (n, worst)
    }).unwrap();
    let (n, worst) = h.join();
    STOP.store(true, Ordering::Release);
    l.join();
    m.join();
    ensure!(worst < BOUND, "H waited {} us for the lock (boost of preempted L lost?)", worst.as_micros());
    Ok(format!("{} contended locks, worst wait {} us", n, worst.as_micros()))
}

fn l_priority_restored() -> bool {
    // L has exited; check the mechanism on the current thread instead:
    // lock/unlock without contention must not change our priority.
    let p = thread::current().priority();
    static M: Mutex<()> = Mutex::new(());
    drop(M.lock());
    thread::current().priority() == p
}

/// A HIGH thread made ready on a busy core preempts the running NORMAL one.
fn priority_bands() -> TestResult {
    static STOP: AtomicBool = AtomicBool::new(false);
    static HIGH_RAN_AT: AtomicU64 = AtomicU64::new(0);
    const CPU: usize = 2;
    let hog = Builder::new().cpu(CPU).priority(priority::NORMAL).spawn(|| {
        while !STOP.load(Ordering::Acquire) {
            spin_work(100);
        }
    }).unwrap();
    thread::sleep(Duration::from_millis(5));
    let t0 = Instant::now();
    let hi = Builder::new().cpu(CPU).priority(priority::HIGH).spawn(move || {
        HIGH_RAN_AT.store(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
        STOP.store(true, Ordering::Release);
    }).unwrap();
    hi.join();
    hog.join();
    let us = HIGH_RAN_AT.load(Ordering::Relaxed);
    // Must not wait for the hog's 10 ms slice: it is preempted by IPI.
    ensure!(us < 5_000, "HIGH thread started after {} us", us);
    Ok(format!("HIGH preempted NORMAL after {} us", us))
}

/// Under FIFO, equal-priority threads on one core run to completion in
/// arrival order instead of time-slicing.
fn fifo_policy() -> TestResult {
    static ORDER: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    const CPU: usize = 1;
    pt::sched::set_policy(SchedPolicy::Fifo);
    let gate = Builder::new().cpu(CPU).priority(priority::HIGH).spawn(|| {
        // Hold the core while the workers are queued behind us.
        spin_for(Duration::from_millis(5));
    }).unwrap();
    let workers: Vec<_> = (0..3u32)
        .map(|i| {
            Builder::new().cpu(CPU).spawn(move || {
                ORDER.lock().push(i * 10);
                spin_for(Duration::from_millis(25)); // > 2 RR slices
                ORDER.lock().push(i * 10 + 1);
            }).unwrap()
        })
        .collect();
    gate.join();
    for w in workers {
        w.join();
    }
    pt::sched::set_policy(SchedPolicy::RoundRobin);
    let order = ORDER.lock().clone();
    ensure!(order == [0, 1, 10, 11, 20, 21], "FIFO order {:?}", order);
    Ok(format!("order {:?}", order))
}

/// Under FIFO, with a LOW-priority CPU hog on every core, a NORMAL thread
/// that blocks and is woken again and again must get a core within a bound
/// every time. A waker that decides "no preemption needed" from a stale
/// view of the target core (its current priority published after the run
/// queue unlock, or a thread still on its old core when it was queued)
/// would leave it queued behind a hog that never yields.
fn fifo_wake_beats_low_hogs() -> TestResult {
    static STOP: AtomicBool = AtomicBool::new(false);
    const ROUNDS: u32 = 20_000;
    const RUN_FOR: Duration = Duration::from_millis(300);
    const BOUND: Duration = Duration::from_millis(200);
    STOP.store(false, Ordering::Release); // PT_TEST_REPEAT runs it again
    pt::sched::set_policy(SchedPolicy::Fifo);
    let hogs: Vec<_> = (0..EXPECTED_CPUS)
        .map(|c| {
            Builder::new().cpu(c).priority(priority::LOW).spawn(|| {
                while !STOP.load(Ordering::Acquire) {
                    spin_work(50);
                }
            }).unwrap()
        })
        .collect();
    let (to_w, w_rx) = channel::<u32>(1);
    let (to_main, main_rx) = channel::<u32>(1);
    let w = Builder::new().priority(priority::NORMAL).spawn(move || {
        while let Ok(i) = w_rx.recv() {
            if to_main.send(i).is_err() {
                break;
            }
        }
    }).unwrap();
    let t0 = Instant::now();
    let mut worst = Duration::ZERO;
    let mut result = Ok(());
    let mut rounds = 0;
    for i in 0..ROUNDS {
        if t0.elapsed() > RUN_FOR {
            break;
        }
        rounds += 1;
        let t = Instant::now();
        to_w.send(i).unwrap();
        // Ping-pong: W wakes us and blocks again right away, so our next
        // send races with its core switching to the hog.
        loop {
            match main_rx.try_recv() {
                Ok(v) if v == i => break,
                Ok(v) => {
                    result = Err(format!("round {}: got {}", i, v));
                    break;
                }
                Err(_) if t.elapsed() > BOUND => {
                    result = Err(format!("round {}: woken NORMAL thread got no core for {:?}", i, BOUND));
                    break;
                }
                Err(_) => thread::yield_now(),
            }
        }
        if result.is_err() {
            break;
        }
        worst = worst.max(t.elapsed());
    }
    drop(to_w);
    STOP.store(true, Ordering::Release);
    for h in hogs {
        h.join();
    }
    w.join();
    pt::sched::set_policy(SchedPolicy::RoundRobin);
    result?;
    ensure!(rounds >= 100, "only {} wake-ups in {:?}", rounds, RUN_FOR);
    Ok(format!("{} wake-ups in {} ms, worst {} us", rounds, t0.elapsed().as_millis(), worst.as_micros()))
}

fn semaphore_limits_concurrency() -> TestResult {
    static SEM: Semaphore = Semaphore::new(2);
    static INSIDE: AtomicUsize = AtomicUsize::new(0);
    static MAX_INSIDE: AtomicUsize = AtomicUsize::new(0);
    let hs: Vec<_> = (0..6)
        .map(|_| {
            thread::spawn(|| {
                for _ in 0..20 {
                    SEM.acquire();
                    let n = INSIDE.fetch_add(1, Ordering::AcqRel) + 1;
                    MAX_INSIDE.fetch_max(n, Ordering::Relaxed);
                    spin_work(2_000);
                    INSIDE.fetch_sub(1, Ordering::AcqRel);
                    SEM.release();
                }
            })
        })
        .collect();
    for h in hs {
        h.join();
    }
    let max = MAX_INSIDE.load(Ordering::Relaxed);
    ensure!(max <= 2, "{} threads inside a 2-permit semaphore", max);
    ensure!(SEM.available() == 2, "{} permits left", SEM.available());
    Ok(format!("max concurrent holders {}", max))
}

fn condvar_producer_consumer() -> TestResult {
    static QUEUE: Mutex<VecDeque<u32>> = Mutex::new(VecDeque::new());
    static NOT_EMPTY: Condvar = Condvar::new();
    const N: u32 = 2_000;
    let consumer = thread::spawn(|| {
        let mut sum = 0u64;
        let mut expected = 0;
        while expected < N {
            let mut q = NOT_EMPTY.wait_while(QUEUE.lock(), |q| q.is_empty());
            while let Some(v) = q.pop_front() {
                if v != expected {
                    return Err(format!("got {} expected {}", v, expected));
                }
                expected += 1;
                sum += v as u64;
            }
        }
        Ok(sum)
    });
    for i in 0..N {
        QUEUE.lock().push_back(i);
        NOT_EMPTY.notify_one();
        if i % 64 == 0 {
            thread::yield_now();
        }
    }
    let sum = consumer.join()?;
    ensure!(sum == (N as u64 - 1) * N as u64 / 2, "sum {}", sum);
    Ok(format!("{} items, sum {}", N, sum))
}

/// Floating-point/SIMD state must survive preemption.
fn fpu_state_preserved() -> TestResult {
    fn series(seed: f64, n: u32) -> f64 {
        let mut acc = seed;
        for i in 1..=n {
            let x = core::hint::black_box(i as f64 + seed);
            acc = acc * 0.999_9 + 1.0 / (x * 1.000_1 + acc);
        }
        acc
    }
    let hs: Vec<_> = (0..8u32)
        .map(|t| {
            thread::spawn(move || {
                let seed = t as f64 * 1.5 + 0.25;
                let expected = series(seed, 2_000);
                let start = Instant::now();
                let mut rounds = 0u32;
                while start.elapsed() < Duration::from_millis(60) {
                    let got = series(seed, 2_000);
                    if got.to_bits() != expected.to_bits() {
                        return Err(format!("thread {} round {}: {} != {}", t, rounds, got, expected));
                    }
                    rounds += 1;
                }
                Ok(rounds)
            })
        })
        .collect();
    let mut rounds = 0;
    for h in hs {
        rounds += h.join()?;
    }
    Ok(format!("{} FP rounds bit-exact across preemptions", rounds))
}

/// A long console write must not keep interrupts masked: the console lock
/// is held one chunk at a time. Only meaningful with a UART that takes real
/// time (`--features slow-uart`, or real hardware): there 1 KiB takes about
/// 90 ms and the writing core has to keep taking its 1 kHz tick meanwhile.
fn console_write_keeps_irqs_on() -> TestResult {
    let h = Builder::new().cpu(2).spawn(|| {
        let mut text = Vec::new();
        for i in 0..13 {
            text.extend_from_slice(format!("[console] line {:2} ", i).as_bytes());
            text.resize(text.len() + 60, b'-');
            text.push(b'\n');
        }
        // This core's tick rate first: QEMU's TCG often delivers well under
        // one tick per millisecond on a loaded host (HVF and hardware: one).
        let base = pt::stats().cpus[2].ticks;
        spin_for(Duration::from_millis(10));
        let base = pt::stats().cpus[2].ticks - base;
        let ticks = pt::stats().cpus[2].ticks;
        let t0 = Instant::now();
        pt::console::write_bytes(&text);
        (text.len(), t0.elapsed(), pt::stats().cpus[2].ticks - ticks, base)
    }).unwrap();
    let (len, took, ticks, base) = h.join();
    let ms = took.as_millis() as u64;
    // Half the tick count at the rate measured before, with slack for the
    // first and last tick: masked IRQs would give next to none.
    ensure!(
        ticks * 2 + 4 >= ms * base.min(10) / 10,
        "{} B took {} ms but cpu2 took only {} ticks ({} in 10 ms before): IRQs were masked",
        len,
        ms,
        ticks,
        base
    );
    Ok(format!("{} B in {} ms, cpu2 ticks +{} ({} in 10 ms before)", len, ms, ticks, base))
}

/// The identity map covers the kernel and all of the RAM the frame
/// allocator hands out; on the Pi, the RAM range comes from the firmware
/// and the GPU's memory above it is not mapped at all.
fn memory_map() -> TestResult {
    use pt::arch::mmu::is_mapped;
    let end = pt::platform::ram_end();
    let (kstart, kend) = pt::arch::boot::kernel_region();
    ensure!(is_mapped(kstart) && is_mapped(kend - 1), "kernel image {:#x}-{:#x} not mapped", kstart, kend);
    ensure!(is_mapped(end - 1), "last byte of RAM {:#x} not mapped", end - 1);
    #[cfg(not(feature = "qemu-virt"))]
    {
        let gpu = end.next_multiple_of(2 << 20);
        ensure!(!is_mapped(gpu) && !is_mapped(0x3eff_ffff), "GPU memory {:#x}-0x3f000000 is mapped", gpu);
        ensure!(is_mapped(0x3f20_0000), "GPIO block not mapped");
        let Some(fw) = pt::platform::firmware_info() else {
            return Err(String::from("the firmware memory query failed"));
        };
        let fw_end = fw.arm_base as usize + fw.arm_size as usize;
        ensure!(fw.arm_base == 0 && fw_end >= end, "using RAM up to {:#x}, firmware says {:#x}+{:#x}", end, fw.arm_base, fw.arm_size);
        Ok(format!("ram ends at {:#x} (firmware: {:#x}), {:#x}-0x3f000000 unmapped, board rev {:#x}", end, fw_end, gpu, fw.board_revision))
    }
    #[cfg(feature = "qemu-virt")]
    Ok(format!("ram ends at {:#x}", end))
}

/// EL1 may execute the kernel's code and nothing else: the pages of
/// `__kernel_start..__text_end` are executable (and read-only), every other
/// page of their 2 MiB block, every other block of RAM, MMIO, a fresh frame
/// and the frame of a user code page are not; SCTLR_EL1.WXN is set.
fn el1_executes_only_text() -> TestResult {
    use pt::arch::mmu::{el1_executable, AddressSpace, PagePerms, USER_BASE};
    const BLOCK: usize = 2 << 20;
    let (start, end) = pt::arch::boot::kernel_text();
    let block = start & !(BLOCK - 1);
    for va in (block..block + BLOCK).step_by(4096) {
        let want = (start..end).contains(&va);
        ensure!(el1_executable(va) == want, "page {:#x}: EL1-executable {}, want {}", va, !want, want);
    }
    // Blocks are mapped whole: one probe per 2 MiB block.
    let ram_start = pt::platform::memory_map::RAM_START;
    for va in (ram_start..pt::platform::ram_end()).step_by(BLOCK).filter(|&va| va != block) {
        ensure!(!el1_executable(va), "RAM block {:#x} is EL1-executable", va);
    }
    #[cfg(feature = "qemu-virt")]
    const MMIO: usize = 0x0900_0000;
    #[cfg(not(feature = "qemu-virt"))]
    const MMIO: usize = 0x3f20_0000;
    ensure!(!el1_executable(MMIO), "MMIO {:#x} is EL1-executable", MMIO);
    let frame = pt::mem::frame::alloc_frame().ok_or("no frame")?;
    let fresh = el1_executable(frame);
    pt::mem::frame::free_frame(frame);
    ensure!(!fresh, "fresh frame {:#x} is EL1-executable", frame);
    ensure!(frame >= block + BLOCK, "frame {:#x} shares the kernel text's 2 MiB block", frame);
    let mut space = AddressSpace::new().map_err(|e| format!("{:?}", e))?;
    let code = space.map(USER_BASE + 0x10_0000, PagePerms::RX).map_err(|e| format!("{:?}", e))?;
    ensure!(!el1_executable(code), "user code frame {:#x} is EL1-executable", code);
    drop(space);
    let sctlr: u64;
    // SAFETY: reading SCTLR_EL1 has no side effects.
    unsafe { core::arch::asm!("mrs {}, sctlr_el1", out(reg) sctlr, options(nomem, nostack, preserves_flags)) };
    ensure!(sctlr & (1 << 19) != 0, "SCTLR_EL1.WXN clear ({:#x})", sctlr);
    Ok(format!("EL1 executes only {:#x}-{:#x}; WXN on", start, end))
}

/// `free_frame` refuses a frame that is already free, and one the
/// allocator never handed out, and the counters stay right.
fn frame_double_free_refused() -> TestResult {
    use pt::mem::frame::{alloc_frame, try_free_frame, FreeError};
    let before = pt::mem::frame_stats().free;
    let a = alloc_frame().ok_or("no frame")?;
    let b = alloc_frame().ok_or("no frame")?;
    ensure!(try_free_frame(a) == Ok(()), "first free of {:#x} refused", a);
    let again = try_free_frame(a);
    ensure!(again == Err(FreeError::DoubleFree), "second free of {:#x}: {:?}", a, again);
    let (kernel, _) = pt::arch::boot::kernel_region();
    for bad in [b + 8, kernel, pt::platform::ram_end()] {
        let r = try_free_frame(bad);
        ensure!(r == Err(FreeError::BadFrame), "free of {:#x}: {:?}", bad, r);
    }
    // The refused frees left the free list alone: `a` comes back once.
    let c = alloc_frame().ok_or("no frame")?;
    ensure!(c == a, "realloc gave {:#x}, not {:#x}", c, a);
    ensure!(try_free_frame(c) == Ok(()) && try_free_frame(b) == Ok(()), "freeing {:#x}, {:#x} failed", c, b);
    let after = pt::mem::frame_stats().free;
    ensure!(after == before, "free frames {} -> {}", before, after);
    Ok(format!("double free of {:#x} and 3 bad frames refused", a))
}

/// Negative test (crash test, `make test-pxn`): kernel code calls into the
/// frame of a user code page through the identity map. PXN must stop it
/// with an instruction abort (a fatal exception, exit status 3); returning
/// is a failure.
fn exec_user_frame() -> TestResult {
    use pt::arch::mmu::{sync_icache, AddressSpace, PagePerms, USER_BASE};
    let mut space = AddressSpace::new().map_err(|e| format!("{:?}", e))?;
    let pa = space.map(USER_BASE + 0x10_0000, PagePerms::RX).map_err(|e| format!("{:?}", e))?;
    // SAFETY: the frame is mapped into `space` only, which no core runs.
    unsafe { (pa as *mut u32).write_volatile(0xd65f_03c0) }; // ret
    sync_icache(pa, 4);
    println!("[PXN] calling user frame {:#018x} at EL1: expect an instruction abort", pa);
    // SAFETY: the frame holds a `ret`; with PXN this never runs.
    let f = unsafe { core::mem::transmute::<*const (), extern "C" fn()>(pa as *const ()) };
    f();
    Err(format!("EL1 executed user frame {:#x}", pa))
}

/// On the Pi, GPIO29 (the Zero 2 W's ACT LED) is an output and core 0's
/// timer tick toggles it every 500 ms: read back from GPFSEL2 and GPLEV0
/// (QEMU `raspi3b` records the level of an output pin there). QEMU `virt`
/// has no such GPIO, and the kernel does not touch one.
fn act_led_heartbeat() -> TestResult {
    #[cfg(not(feature = "qemu-virt"))]
    {
        use core::ptr::read_volatile;
        const GPFSEL2: usize = 0x3f20_0008;
        const GPLEV0: usize = 0x3f20_0034;
        // SAFETY: GPIO MMIO reads have no side effects.
        let fsel = (unsafe { read_volatile(GPFSEL2 as *const u32) } >> 27) & 7;
        ensure!(fsel == 1, "GPIO29 function {:#05b}, not output", fsel);
        // SAFETY: as above.
        let level = || (unsafe { read_volatile(GPLEV0 as *const u32) } >> 29) & 1;
        let start = Instant::now();
        let mut last = level();
        let mut flips: Vec<Instant> = Vec::new();
        while flips.len() < 3 && start.elapsed() < Duration::from_millis(2000) {
            thread::sleep(Duration::from_millis(2));
            let l = level();
            if l != last {
                flips.push(Instant::now());
                last = l;
            }
        }
        ensure!(flips.len() >= 3, "GPIO29 toggled {} times in 2 s", flips.len());
        let gaps: Vec<u64> = flips.windows(2).map(|w| (w[1] - w[0]).as_millis() as u64).collect();
        ensure!(gaps.iter().all(|g| (350..=650).contains(g)), "GPIO29 toggles {:?} ms apart, not ~500", gaps);
        Ok(format!("GPIO29 output, toggles {:?} ms apart", gaps))
    }
    #[cfg(feature = "qemu-virt")]
    Ok(String::from("no ACT LED on QEMU virt"))
}

/// `Thread::cpu_time` of a thread that keeps switching in and out (and
/// between cores) never goes backwards, seen from two other cores.
fn cpu_time_monotonic() -> TestResult {
    static STOP: AtomicBool = AtomicBool::new(false);
    STOP.store(false, Ordering::Release);
    let worker = Builder::new().spawn(|| {
        let mut i = 0u64;
        while !STOP.load(Ordering::Acquire) {
            spin_work(200);
            i += 1;
            if i.is_multiple_of(3) {
                thread::yield_now();
            } else if i.is_multiple_of(7) {
                thread::sleep(Duration::from_micros(100));
            }
        }
    }).unwrap();
    let target = worker.thread().clone();
    let watchers: Vec<_> = [1usize, 2]
        .into_iter()
        .map(|c| {
            let t = target.clone();
            Builder::new().cpu(c).spawn(move || {
                let start = Instant::now();
                let (mut last, mut samples) = (Duration::ZERO, 0u64);
                while start.elapsed() < Duration::from_millis(200) {
                    let now = t.cpu_time();
                    if now < last {
                        return Err(format!("cpu_time went back from {:?} to {:?}", last, now));
                    }
                    last = now;
                    samples += 1;
                }
                Ok((samples, last))
            }).unwrap()
        })
        .collect();
    let mut report = String::new();
    let mut result = Ok(());
    for w in watchers {
        match w.join() {
            Ok((n, last)) => report += &format!("{} samples up to {} us; ", n, last.as_micros()),
            Err(e) => result = Err(e),
        }
    }
    STOP.store(true, Ordering::Release);
    worker.join();
    result?;
    ensure!(target.cpu_time() > Duration::ZERO, "worker used no CPU time");
    Ok(report + "never decreasing")
}

/// Threads run with SErrors unmasked (so a kernel SError is reported at
/// EL1, where it happened), from their first instruction and across
/// switches.
fn serror_unmasked() -> TestResult {
    let h = thread::spawn(|| {
        let first = pt::arch::serrors_enabled();
        thread::yield_now();
        let after_yield = pt::arch::serrors_enabled();
        thread::sleep(Duration::from_millis(2));
        let after_sleep = pt::arch::serrors_enabled();
        spin_for(Duration::from_millis(15)); // preempted at least once
        (first, after_yield, after_sleep, pt::arch::serrors_enabled())
    });
    let r = h.join();
    ensure!(r == (true, true, true, true), "SError unmasked at start/yield/sleep/preemption: {:?}", r);
    ensure!(pt::arch::serrors_enabled(), "SError masked in the test thread");
    Ok(String::from("DAIF.A clear in new threads, after yield, sleep and preemption"))
}

/// A timer interrupt before the tick is due (here: the comparator moved to
/// "now" by hand) is ignored and the real tick re-armed. Counting it as a
/// tick would push the next real one out by a whole period every time.
fn early_timer_irq_ignored() -> TestResult {
    const CPU: usize = 2;
    let h = Builder::new().cpu(CPU).spawn(|| {
        // This core's tick rate before: under TCG it is often well below
        // one per millisecond (HVF and hardware: one per millisecond).
        let base = pt::stats().cpus[CPU].ticks;
        spin_for(Duration::from_millis(50));
        let base = pt::stats().cpus[CPU].ticks - base;
        let before = pt::stats().cpus[CPU].ticks;
        let t0 = Instant::now();
        for _ in 0..200 {
            let now = pt::arch::timer::counter();
            pt::arch::timer::set_deadline(now);
            // Wait until the interrupt was taken (the handler re-arms it).
            while pt::arch::timer::deadline() <= now {
                spin_work(10);
            }
        }
        let took = t0.elapsed();
        let early = pt::stats().cpus[CPU].ticks - before;
        // The real tick still comes.
        let mid = pt::stats().cpus[CPU].ticks;
        spin_for(Duration::from_millis(50));
        (early, took, pt::stats().cpus[CPU].ticks - mid, base)
    }).unwrap();
    let (ticks, took, later, base) = h.join();
    let ms = took.as_millis() as u64;
    ensure!(ticks <= ms + 2, "200 early timer IRQs in {} ms counted as {} ticks", ms, ticks);
    // The real tick keeps coming, at about the rate it came before.
    ensure!(later >= 1 && later * 2 >= base, "only {} ticks in the 50 ms after the early IRQs ({} before)", later, base);
    Ok(format!("200 early IRQs in {} ms: {} ticks; then {} ticks in 50 ms ({} before)", ms, ticks, later, base))
}

/// A sleep whose deadline is past the end of the counter means "forever"
/// (it used to overflow and panic).
fn sleep_deadline_saturates() -> TestResult {
    let mut report = String::new();
    for d in [Duration::MAX, Duration::from_secs(u64::MAX / 4)] {
        let h = thread::spawn(move || thread::sleep_interruptible(d));
        let t = Instant::now();
        while h.thread().state() != pt::ThreadState::Blocked {
            ensure!(!h.is_finished(), "sleep({:?}) returned at once: {:?}", d, h.join());
            ensure!(t.elapsed() < Duration::from_secs(2), "sleeper never blocked");
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(5));
        ensure!(!h.is_finished(), "sleep({:?}) woke up by itself", d);
        h.thread().interrupt();
        let r = h.join();
        ensure!(r.is_err(), "interrupted sleep returned {:?}", r);
        report += &format!("{}s ", d.as_secs());
    }
    Ok(report + "slept until interrupted")
}

fn threads_reaped() -> TestResult {
    // Reaping happens on the next switch after a thread exits.
    let settle = || thread::sleep(Duration::from_millis(5));
    settle();
    let base = pt::stats();
    for _ in 0..50 {
        thread::spawn(|| spin_work(100)).join();
    }
    settle();
    let warm = pt::stats();
    for _ in 0..400 {
        thread::spawn(|| spin_work(100)).join();
    }
    settle();
    let s = pt::stats();
    ensure!(s.threads_live == base.threads_live, "live threads {} -> {}", base.threads_live, s.threads_live);
    ensure!(s.stacks.in_use == base.stacks.in_use, "stacks in use {} -> {}", base.stacks.in_use, s.stacks.in_use);
    ensure!(s.stacks.allocated == warm.stacks.allocated, "stacks allocated grew {} -> {}", warm.stacks.allocated, s.stacks.allocated);
    ensure!(s.heap.used <= warm.heap.used + 4096, "heap grew {} -> {} bytes", warm.heap.used, s.heap.used);
    Ok(format!(
        "450 spawn/join cycles, live={} stacks_in_use={} heap {}B -> {}B",
        s.threads_live, s.stacks.in_use, warm.heap.used, s.heap.used
    ))
}
