//! The scheduler.
//!
//! # Model
//!
//! Every core has a run queue with four priority bands ([`runqueue::band`]),
//! an idle thread (its boot context) and a `current` thread. Threads move
//! between these states:
//!
//! ```text
//!            spawn / wake                pick
//!   Blocked ─────────────► Ready ───────────────► Running
//!      ▲                    ▲  ◄───────────────────  │ │
//!      │                    │   preempt / yield      │ │
//!      └────────────────────┼────────────────────────┘ │ block (wait queue, sleep, join)
//!                           │                          │
//!                                                      ▼ exit
//!                                                     Dead ──► reaped (stack back to the pool)
//! ```
//!
//! `schedule` is the only place a switch happens. It runs with IRQs
//! masked and no locks held, re-queues the previous thread if it is still
//! `Running`, picks the next one (local queue, then work stealing, then the
//! idle thread) and calls [`crate::arch::context::switch_context`].
//!
//! A thread that has just been switched away from keeps `on_cpu = true`
//! until the next thread on that core has finished the switch
//! (`finish_switch`). Pick and steal skip threads that are still on a
//! core, so a thread is never resumed on two cores at once and cores never
//! spin waiting on each other.
//!
//! # Policies
//!
//! - [`SchedPolicy::RoundRobin`]: threads in the same band share the core in
//!   time slices of `Config::time_slice_ticks` timer ticks.
//! - [`SchedPolicy::Fifo`]: a thread runs until it blocks, yields or a
//!   higher band becomes ready.
//!
//! In both policies a higher band always preempts a lower one (on the next
//! IRQ exit, triggered immediately with an IPI when the target is another
//! core).

pub mod percpu;
pub mod runqueue;
pub mod sleep;

use crate::arch::{self, context};
use crate::mem::{Stack, StackPool};
use crate::platform::{self, MAX_CPUS};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use percpu::{this_cpu, PerCpu, PERCPU};
use runqueue::band;

/// Common priority values (0-255, higher runs first).
pub mod priority {
    /// Only runs when nothing else is ready.
    pub const IDLE: u8 = 0;
    /// Background work.
    pub const LOW: u8 = 32;
    /// Default for new threads.
    pub const NORMAL: u8 = 128;
    /// Latency-sensitive work.
    pub const HIGH: u8 = 224;
}

/// Scheduling policy within a priority band.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedPolicy {
    /// Time-sliced round-robin.
    RoundRobin,
    /// First come, first served: no time slicing.
    Fifo,
}

/// Unique thread identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadId(pub(crate) u64);

impl ThreadId {
    /// Numeric value.
    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl core::fmt::Display for ThreadId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Thread lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ThreadState {
    /// In a run queue.
    Ready = 0,
    /// Executing on a core.
    Running = 1,
    /// Waiting on a wait queue, the sleep queue or a join.
    Blocked = 2,
    /// Finished; resources are reclaimed after the switch away.
    Dead = 3,
}

const READY: u8 = ThreadState::Ready as u8;
const RUNNING: u8 = ThreadState::Running as u8;
const BLOCKED: u8 = ThreadState::Blocked as u8;
const DEAD: u8 = ThreadState::Dead as u8;

type StartFn = Box<dyn FnOnce() + Send + 'static>;

/// Thread control block.
pub struct Tcb {
    pub(crate) id: ThreadId,
    pub(crate) name: Option<String>,
    base_prio: AtomicU8,
    prio: AtomicU8,
    state: AtomicU8,
    pub(crate) on_cpu: AtomicBool,
    saved_sp: UnsafeCell<usize>,
    stack: UnsafeCell<Option<Stack>>,
    affinity: Option<usize>,
    pub(crate) last_cpu: AtomicUsize,
    pub(crate) rq_cpu: AtomicUsize,
    slice_left: AtomicU32,
    pub(crate) cpus_ran: AtomicU8,
    pub(crate) is_idle: bool,
    start: UnsafeCell<Option<StartFn>>,
    /// TTBR0_EL1 to load while this thread runs (0 = the kernel tables).
    ttbr0: AtomicU64,
    /// Set by [`interrupt_user`]: leave user mode at the next opportunity.
    user_interrupt: AtomicBool,
    /// Set by [`interrupt`]: interruptible waits return early (sticky).
    pub(crate) interrupt_pending: AtomicBool,
    /// What the thread is blocked on in an interruptible wait, so
    /// [`interrupt`] can take it off that queue and wake it.
    pub(crate) blocked_on: crate::sync::spin::IrqSpinLock<BlockedOn>,
    /// Counter ticks spent running, up to the last switch out.
    run_ticks: AtomicU64,
    /// Counter value when the thread was last switched in.
    switched_in: AtomicU64,
    /// Largest value [`run_ticks`] has returned (keeps it monotonic).
    run_ticks_seen: AtomicU64,
}

/// Where a thread in an interruptible wait is queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockedOn {
    /// Not in an interruptible wait.
    Nothing,
    /// A [`crate::sync::WaitQueue`] (its address).
    Queue(usize),
    /// The sleep queue.
    Sleep,
}

// SAFETY: the UnsafeCell fields are only touched by the scheduler under the
// on_cpu / state protocol described in the module docs.
unsafe impl Sync for Tcb {}
// SAFETY: as above.
unsafe impl Send for Tcb {}

impl Tcb {
    /// Effective priority (including priority inheritance boosts).
    ///
    /// SeqCst: queueing stores `rq_cpu` and then reads this, a boost stores
    /// this and then reads `rq_cpu` (see `set_effective_priority`).
    pub fn priority(&self) -> u8 {
        self.prio.load(Ordering::SeqCst)
    }

    /// Priority the thread was created with (or last set to).
    pub fn base_priority(&self) -> u8 {
        self.base_prio.load(Ordering::Relaxed)
    }

    /// Current lifecycle state.
    pub fn state(&self) -> ThreadState {
        match self.state.load(Ordering::Acquire) {
            READY => ThreadState::Ready,
            RUNNING => ThreadState::Running,
            BLOCKED => ThreadState::Blocked,
            _ => ThreadState::Dead,
        }
    }

    fn set_state(&self, s: u8) {
        self.state.store(s, Ordering::Release);
    }

    fn allowed_on(&self, cpu: usize) -> bool {
        self.affinity.is_none_or(|c| c == cpu)
    }
}

// ---------------------------------------------------------------------------
// Global state
// ---------------------------------------------------------------------------

pub(crate) static STACKS: StackPool = StackPool::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
pub(crate) static LIVE_THREADS: AtomicUsize = AtomicUsize::new(0);
pub(crate) static SPAWNED: AtomicU64 = AtomicU64::new(0);
pub(crate) static REAPED: AtomicU64 = AtomicU64::new(0);
static POLICY_FIFO: AtomicBool = AtomicBool::new(false);
static TIME_SLICE: AtomicU32 = AtomicU32::new(10);
static TICK_TICKS: AtomicU64 = AtomicU64::new(0);
/// Every thread ever created that is still allocated (for `dump_state`).
static REGISTRY: crate::sync::spin::IrqSpinLock<alloc::vec::Vec<alloc::sync::Weak<Tcb>>> =
    crate::sync::spin::IrqSpinLock::new(alloc::vec::Vec::new());

/// Configure policy, slice length and tick period (counter ticks).
pub(crate) fn configure(policy: SchedPolicy, slice_ticks: u32, tick_period: u64) {
    POLICY_FIFO.store(policy == SchedPolicy::Fifo, Ordering::Relaxed);
    TIME_SLICE.store(slice_ticks.max(1), Ordering::Relaxed);
    TICK_TICKS.store(tick_period, Ordering::Relaxed);
}

/// Change the scheduling policy at run time (takes effect at the next tick).
pub fn set_policy(policy: SchedPolicy) {
    POLICY_FIFO.store(policy == SchedPolicy::Fifo, Ordering::Relaxed);
}

/// The current scheduling policy.
pub fn policy() -> SchedPolicy {
    if POLICY_FIFO.load(Ordering::Relaxed) {
        SchedPolicy::Fifo
    } else {
        SchedPolicy::RoundRobin
    }
}

// ---------------------------------------------------------------------------
// Thread creation
// ---------------------------------------------------------------------------

/// Parameters for [`create_thread`].
pub(crate) struct NewThread {
    pub name: Option<String>,
    pub priority: u8,
    pub stack_size: usize,
    pub cpu: Option<usize>,
}

/// Allocate a thread and make it ready. `f` runs on the new thread.
pub(crate) fn create_thread(p: NewThread, f: StartFn) -> Result<Arc<Tcb>, crate::errors::SpawnError> {
    use crate::errors::SpawnError;
    if let Some(c) = p.cpu {
        // A thread pinned to a core that is not online would never run.
        if c >= MAX_CPUS || !PERCPU[c].online.load(Ordering::Acquire) {
            return Err(SpawnError::InvalidCpu);
        }
    }
    let stack = STACKS.allocate(p.stack_size).ok_or(SpawnError::OutOfMemory)?;
    let tcb = Arc::new(Tcb {
        id: ThreadId(NEXT_ID.fetch_add(1, Ordering::Relaxed)),
        name: p.name,
        base_prio: AtomicU8::new(p.priority),
        prio: AtomicU8::new(p.priority),
        state: AtomicU8::new(READY),
        on_cpu: AtomicBool::new(false),
        saved_sp: UnsafeCell::new(0),
        stack: UnsafeCell::new(None),
        affinity: p.cpu,
        last_cpu: AtomicUsize::new(p.cpu.unwrap_or(0)),
        rq_cpu: AtomicUsize::new(0),
        slice_left: AtomicU32::new(0),
        cpus_ran: AtomicU8::new(0),
        is_idle: false,
        start: UnsafeCell::new(Some(f)),
        ttbr0: AtomicU64::new(0),
        user_interrupt: AtomicBool::new(false),
        interrupt_pending: AtomicBool::new(false),
        blocked_on: crate::sync::spin::IrqSpinLock::new(BlockedOn::Nothing),
        run_ticks: AtomicU64::new(0),
        switched_in: AtomicU64::new(0),
        run_ticks_seen: AtomicU64::new(0),
    });
    // SAFETY: the stack is fresh and exclusively ours; the TCB is not yet
    // visible to any other core.
    unsafe {
        *tcb.saved_sp.get() = context::init_stack(stack.top(), Arc::as_ptr(&tcb) as usize);
        *tcb.stack.get() = Some(stack);
    }
    LIVE_THREADS.fetch_add(1, Ordering::Relaxed);
    SPAWNED.fetch_add(1, Ordering::Relaxed);
    {
        let mut reg = REGISTRY.lock();
        reg.retain(|w| w.strong_count() > 0);
        reg.push(Arc::downgrade(&tcb));
    }
    make_ready(tcb.clone());
    Ok(tcb)
}

/// Turn the calling core's boot context into its idle thread.
pub(crate) fn init_idle_thread(cpu: &PerCpu) {
    let idle = Arc::new(Tcb {
        id: ThreadId(u64::MAX - cpu.id as u64),
        name: None,
        base_prio: AtomicU8::new(0),
        prio: AtomicU8::new(0),
        state: AtomicU8::new(RUNNING),
        on_cpu: AtomicBool::new(true),
        saved_sp: UnsafeCell::new(0),
        stack: UnsafeCell::new(None),
        affinity: Some(cpu.id),
        last_cpu: AtomicUsize::new(cpu.id),
        rq_cpu: AtomicUsize::new(cpu.id),
        slice_left: AtomicU32::new(0),
        cpus_ran: AtomicU8::new(1 << cpu.id),
        is_idle: true,
        start: UnsafeCell::new(None),
        ttbr0: AtomicU64::new(0),
        user_interrupt: AtomicBool::new(false),
        interrupt_pending: AtomicBool::new(false),
        blocked_on: crate::sync::spin::IrqSpinLock::new(BlockedOn::Nothing),
        run_ticks: AtomicU64::new(0),
        switched_in: AtomicU64::new(0),
        run_ticks_seen: AtomicU64::new(0),
    });
    // SAFETY: called once per core during boot, IRQs masked.
    unsafe {
        *cpu.idle.get() = Some(idle.clone());
        *cpu.current.get() = Some(idle);
    }
}

/// First Rust code on a new thread (called from `__pt_thread_entry`).
pub(crate) extern "C" fn thread_start(prev: usize, tcb: *const Tcb) -> ! {
    finish_switch(prev);
    // SAFETY: `tcb` is the running thread (kept alive by PerCpu::current);
    // `start` is only taken here, once.
    let f = unsafe { (*(*tcb).start.get()).take() };
    arch::serror_enable();
    arch::irq_enable();
    if let Some(f) = f {
        f();
    }
    exit_current()
}

// ---------------------------------------------------------------------------
// Current thread
// ---------------------------------------------------------------------------

/// The thread running on the calling core.
pub fn current() -> Arc<Tcb> {
    let irq = arch::irq_save();
    // SAFETY: own core, IRQs masked.
    let t = unsafe { (*this_cpu().current.get()).as_ref().expect("no current thread").clone() };
    arch::irq_restore(irq);
    t
}

/// Run `f` on the current thread's TCB without touching its refcount.
pub(crate) fn with_current<R>(f: impl FnOnce(&Arc<Tcb>) -> R) -> R {
    let irq = arch::irq_save();
    // SAFETY: own core, IRQs masked.
    let r = f(unsafe { (*this_cpu().current.get()).as_ref().expect("no current thread") });
    arch::irq_restore(irq);
    r
}

// ---------------------------------------------------------------------------
// Ready / wake / priority
// ---------------------------------------------------------------------------

/// Pick a core for a thread that just became ready.
fn select_cpu(t: &Tcb) -> usize {
    if let Some(c) = t.affinity {
        return c;
    }
    let last = t.last_cpu.load(Ordering::Relaxed);
    let online = |c: &&PerCpu| c.online.load(Ordering::Acquire);
    if PERCPU[last].online.load(Ordering::Acquire)
        && PERCPU[last].is_idle.load(Ordering::Relaxed)
        && PERCPU[last].nr_queued.load(Ordering::Relaxed) == 0
    {
        return last;
    }
    if let Some(c) = PERCPU
        .iter()
        .filter(online)
        .find(|c| c.is_idle.load(Ordering::Relaxed) && c.nr_queued.load(Ordering::Relaxed) == 0)
    {
        return c.id;
    }
    PERCPU
        .iter()
        .filter(online)
        .min_by_key(|c| (c.nr_queued.load(Ordering::Relaxed), c.id != last))
        .map(|c| c.id)
        .unwrap_or(0)
}

/// Whether a thread of priority `prio` queued on `c` should run there
/// before what `c` is running now. Call it with `c.rq` locked: `pick_next`
/// publishes `current_prio` and `is_idle` under that lock, so the answer
/// cannot be based on a pick that has already been superseded.
fn should_preempt(c: &PerCpu, prio: u8) -> bool {
    c.is_idle.load(Ordering::Relaxed) || band(prio) > band(c.current_prio.load(Ordering::Relaxed))
}

/// Ask `cpu` to reschedule if a thread of priority `prio` should run
/// there before what it is running now.
fn maybe_preempt(cpu: usize, prio: u8) {
    let c = &PERCPU[cpu];
    let preempt = {
        let _rq = c.rq.lock();
        should_preempt(c, prio)
    };
    if preempt {
        kick(cpu);
    }
}

/// Make `cpu` run its scheduler soon.
pub(crate) fn kick(cpu: usize) {
    let c = &PERCPU[cpu];
    c.need_resched.store(true, Ordering::Release);
    let irq = arch::irq_save();
    let me = this_cpu().id;
    arch::irq_restore(irq);
    if cpu != me && c.online.load(Ordering::Acquire) {
        platform::send_resched_ipi(cpu);
    }
}

/// Queue a `Ready` thread on a suitable core.
fn make_ready(t: Arc<Tcb>) {
    let cpu = select_cpu(&t);
    let c = &PERCPU[cpu];
    let preempt = {
        let mut rq = c.rq.lock();
        t.rq_cpu.store(cpu, Ordering::SeqCst);
        let prio = t.priority();
        rq.push(t);
        c.nr_queued.fetch_add(1, Ordering::Relaxed);
        // Decided under the lock: either the core's last pick came first
        // (and published what it runs), or it comes later and sees `t`.
        should_preempt(c, prio)
    };
    if preempt {
        kick(cpu);
    }
}

/// Wake a blocked thread. Returns `false` if it was not blocked.
pub(crate) fn wake(t: Arc<Tcb>) -> bool {
    if t.state.compare_exchange(BLOCKED, READY, Ordering::SeqCst, Ordering::Acquire).is_ok() {
        make_ready(t);
        true
    } else {
        false
    }
}

/// Change a thread's effective priority, moving it between bands if it is
/// queued (used by priority inheritance).
///
/// Serialised with queueing and picking by the run-queue locks. The new
/// priority is stored (SeqCst) before `rq_cpu` and `last_cpu` are read;
/// every enqueue stores `rq_cpu` and every pick stores `last_cpu` (SeqCst,
/// under the lock) before reading the priority. So either the enqueue or
/// pick sees the new priority, or we see where it went and fix up its band
/// (or the priority its core publishes) under that core's lock.
pub(crate) fn set_effective_priority(t: &Arc<Tcb>, prio: u8) {
    let old = t.prio.swap(prio, Ordering::SeqCst);
    if old == prio {
        return;
    }
    // Queued: move it to the new band. Re-check `rq_cpu` under the lock, in
    // case it was being queued somewhere else meanwhile.
    loop {
        let cpu = t.rq_cpu.load(Ordering::SeqCst);
        let c = &PERCPU[cpu];
        let mut rq = c.rq.lock();
        if t.rq_cpu.load(Ordering::SeqCst) != cpu {
            continue;
        }
        if rq.remove(t) {
            rq.push(t.clone());
            let preempt = should_preempt(c, prio);
            drop(rq);
            if preempt {
                kick(cpu);
            }
        }
        break;
    }
    // Running: update what its core publishes, if it is still the one
    // running there.
    let cpu = t.last_cpu.load(Ordering::SeqCst);
    let c = &PERCPU[cpu];
    let preempt = {
        let rq = c.rq.lock();
        if c.current_tid.load(Ordering::Relaxed) == t.id.0 {
            c.current_prio.store(prio, Ordering::Relaxed);
            // Dropping a boost may leave a higher band waiting on that core.
            prio < old && rq.top_band().is_some_and(|b| b > band(prio))
        } else {
            false
        }
    };
    if preempt {
        kick(cpu);
    }
}

/// Set a thread's base priority (and effective priority unless boosted).
pub(crate) fn set_base_priority(t: &Arc<Tcb>, prio: u8) {
    let old_base = t.base_prio.swap(prio, Ordering::Relaxed);
    if t.priority() == old_base || prio > t.priority() {
        set_effective_priority(t, prio);
    }
}

// ---------------------------------------------------------------------------
// Switching
// ---------------------------------------------------------------------------

/// Publish what `cpu` is about to run, for [`should_preempt`]. Called with
/// `cpu.rq` locked.
fn publish_current(cpu: &PerCpu, t: &Tcb) {
    // Before reading the priority: see `set_effective_priority`.
    t.last_cpu.store(cpu.id, Ordering::SeqCst);
    cpu.current_prio.store(t.priority(), Ordering::Relaxed);
    cpu.current_tid.store(t.id.0, Ordering::Relaxed);
    cpu.is_idle.store(t.is_idle, Ordering::Relaxed);
}

/// Pick the next thread for `cpu` (`None`: run the idle thread). What the
/// core will run is published under its run-queue lock, together with the
/// pick, so a thread queued here concurrently either is picked or sees an
/// up-to-date `current_prio` and kicks the core.
fn pick_next(cpu: &PerCpu, prev: &Arc<Tcb>) -> Option<Arc<Tcb>> {
    // A thread that is still on another core cannot be resumed yet.
    let runnable = |t: &Arc<Tcb>| !t.on_cpu.load(Ordering::SeqCst) || Arc::ptr_eq(t, prev);
    {
        let mut rq = cpu.rq.lock_irqs_off();
        if let Some(t) = rq.pop_where(runnable) {
            cpu.nr_queued.fetch_sub(1, Ordering::Relaxed);
            publish_current(cpu, &t);
            return Some(t);
        }
        // Look idle while stealing: whoever queues a thread here meanwhile
        // kicks us, and we pick it up on the next pass.
        // SAFETY: own core, IRQs masked.
        let idle = unsafe { (*cpu.idle.get()).as_ref().expect("no idle thread") };
        publish_current(cpu, idle);
    }
    let t = try_steal_work(cpu)?;
    let _rq = cpu.rq.lock_irqs_off();
    publish_current(cpu, &t);
    Some(t)
}

/// Take a ready thread from another core's queue.
fn try_steal_work(cpu: &PerCpu) -> Option<Arc<Tcb>> {
    for i in 1..MAX_CPUS {
        let victim = &PERCPU[(cpu.id + i) % MAX_CPUS];
        if !victim.online.load(Ordering::Acquire) || victim.nr_queued.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let mut rq = victim.rq.lock_irqs_off();
        if let Some(t) = rq.pop_where(|t| t.allowed_on(cpu.id) && !t.on_cpu.load(Ordering::SeqCst)) {
            victim.nr_queued.fetch_sub(1, Ordering::Relaxed);
            cpu.steals.fetch_add(1, Ordering::Relaxed);
            return Some(t);
        }
    }
    None
}

/// Run the scheduler on the calling core.
///
/// Must be called with IRQs masked and no spinlocks held. Returns when the
/// calling thread is scheduled again (immediately if it is still the best
/// choice). A `Dead` caller never returns.
pub(crate) fn schedule() {
    schedule_impl(false);
}

fn schedule_impl(preempting: bool) {
    debug_assert!(!arch::irqs_enabled());
    let cpu = this_cpu();
    cpu.need_resched.store(false, Ordering::Relaxed);
    // SAFETY: own core, IRQs masked.
    let prev = unsafe { (*cpu.current.get()).take().expect("no current thread") };
    let prev_state = prev.state.load(Ordering::Acquire);

    if !prev.is_idle {
        // SAFETY: the stack of a thread that is on this core is not touched
        // by anyone else.
        if let Some(stack) = unsafe { &*prev.stack.get() } {
            if !stack.canary_ok() {
                panic!("stack overflow in thread {}", prev.id);
            }
        }
        if prev_state == RUNNING {
            prev.set_state(READY);
            let mut rq = cpu.rq.lock_irqs_off();
            prev.rq_cpu.store(cpu.id, Ordering::SeqCst);
            rq.push(prev.clone());
            cpu.nr_queued.fetch_add(1, Ordering::Relaxed);
        }
    }

    let next = match pick_next(cpu, &prev) {
        Some(t) => t,
        // SAFETY: own core, IRQs masked.
        None => unsafe { (*cpu.idle.get()).clone().expect("no idle thread") },
    };

    if Arc::ptr_eq(&next, &prev) {
        prev.set_state(RUNNING);
        // SAFETY: own core, IRQs masked.
        unsafe { *cpu.current.get() = Some(prev) };
        return;
    }

    let now = arch::timer::counter();
    prev.run_ticks.fetch_add(now.saturating_sub(prev.switched_in.load(Ordering::Relaxed)), Ordering::Relaxed);
    // Everything a reader of a `Running` thread may look at (`last_cpu`,
    // stored by the pick, `switched_in`, `cpus_ran`) is stored before the
    // state, which is a release store.
    next.switched_in.store(now, Ordering::Relaxed);
    next.on_cpu.store(true, Ordering::Relaxed);
    next.cpus_ran.fetch_or(1 << cpu.id, Ordering::Relaxed);
    next.slice_left.store(TIME_SLICE.load(Ordering::Relaxed), Ordering::Relaxed);
    next.set_state(RUNNING);
    cpu.switches.fetch_add(1, Ordering::Relaxed);
    if preempting && prev_state == RUNNING && !prev.is_idle {
        cpu.preemptions.fetch_add(1, Ordering::Relaxed);
    }
    load_ttbr0(cpu, next.ttbr0.load(Ordering::Relaxed));

    // SAFETY: `next` is not on any core (checked by pick) so its saved SP
    // is stable; `prev`'s saved_sp slot stays alive because we hand a
    // strong reference to the next thread, which drops it in
    // finish_switch only after the switch completed.
    unsafe {
        let next_sp = *next.saved_sp.get();
        let prev_sp_slot = prev.saved_sp.get();
        *cpu.current.get() = Some(next);
        let handoff = Arc::into_raw(prev) as usize;
        let from = context::switch_context(prev_sp_slot, next_sp, handoff);
        finish_switch(from);
    }
}

/// Bookkeeping after a switch, run by the thread that was switched in.
/// `prev` is the raw `Arc<Tcb>` of the thread that was switched out.
fn finish_switch(prev: usize) {
    // SAFETY: produced by Arc::into_raw in schedule().
    let prev = unsafe { Arc::from_raw(prev as *const Tcb) };
    // Clear `on_cpu` before looking at the state. A waker that queues
    // `prev` elsewhere does it the other way round (state, then queue,
    // then the target's pick reads `on_cpu`), all SeqCst: either that pick
    // sees `on_cpu` clear, or we see `Ready` here and kick the target.
    prev.on_cpu.store(false, Ordering::SeqCst);
    match prev.state.load(Ordering::SeqCst) {
        DEAD => reap(prev),
        READY => {
            // It may be queued on a core that skipped it while it was still
            // on this one, and that is now running something it outranks.
            let cpu = prev.rq_cpu.load(Ordering::SeqCst);
            if cpu != this_cpu().id {
                maybe_preempt(cpu, prev.priority());
            }
        }
        _ => {}
    }
}

fn reap(t: Arc<Tcb>) {
    // SAFETY: the thread is dead and no longer on any core.
    if let Some(stack) = unsafe { (*t.stack.get()).take() } {
        #[cfg(feature = "stack-paint")]
        record_stack_use(&t, &stack);
        STACKS.release(stack);
    }
    LIVE_THREADS.fetch_sub(1, Ordering::Relaxed);
    REAPED.fetch_add(1, Ordering::Relaxed);
}

/// Make `ttbr0` (0 = the kernel tables) the active TTBR0_EL1 of `cpu`.
/// Kernel mappings are global and identical in every table, so a thread
/// keeps running normally across the switch.
fn load_ttbr0(cpu: &PerCpu, ttbr0: u64) {
    if cpu.ttbr0.load(Ordering::Relaxed) != ttbr0 {
        let value = if ttbr0 == 0 { arch::mmu::kernel_ttbr0() } else { ttbr0 };
        // SAFETY: `value` is either the boot tables or a user address space
        // whose kernel half is a copy of them (callers of
        // `set_address_space` guarantee that), so kernel code and data stay
        // mapped.
        unsafe { arch::mmu::set_ttbr0(value) };
        cpu.ttbr0.store(ttbr0, Ordering::Relaxed);
    }
}

/// Give the calling thread its own TTBR0_EL1 value (translation table
/// base and ASID, as built by [`arch::mmu::AddressSpace::ttbr0`]) and load
/// it now. The scheduler reloads it whenever the thread is switched in.
/// Pass 0 to go back to the kernel tables.
///
/// # Safety
///
/// The tables must map the kernel exactly like the boot tables do and stay
/// alive until the thread has switched back to 0 (or another value) with
/// this function.
pub unsafe fn set_address_space(ttbr0: u64) {
    let irq = arch::irq_save();
    let cpu = this_cpu();
    // SAFETY: own core, IRQs masked.
    let t = unsafe { (*cpu.current.get()).as_ref().expect("no current thread") };
    t.ttbr0.store(ttbr0, Ordering::Relaxed);
    load_ttbr0(cpu, ttbr0);
    arch::irq_restore(irq);
}

/// Ask `t` to leave user mode: its [`arch::user::run_user`] returns
/// [`arch::user::UserExit::Interrupted`] as soon as possible, even if the
/// user code never makes a system call (a reschedule IPI interrupts it if it
/// is running on a core right now).
pub(crate) fn interrupt_user(t: &Arc<Tcb>) {
    t.user_interrupt.store(true, Ordering::Release);
    if t.state.load(Ordering::Acquire) == RUNNING {
        kick(t.last_cpu.load(Ordering::Relaxed));
    }
}

/// Interrupt `t`: mark it interrupted (sticky), make it leave user mode,
/// and if it is blocked in an interruptible wait, take it off that queue
/// and wake it so the wait returns [`crate::sync::Interrupted`].
///
/// Lock order: the thread's `blocked_on` lock, then the queue's lock. A
/// waiter only takes them one at a time, and checks `interrupt_pending`
/// under the queue lock before queueing itself, so either it sees the flag
/// or this finds it queued.
pub(crate) fn interrupt(t: &Arc<Tcb>) {
    t.interrupt_pending.store(true, Ordering::SeqCst);
    interrupt_user(t);
    let b = t.blocked_on.lock();
    let removed = match *b {
        BlockedOn::Nothing => false,
        // SAFETY: the waiter clears `blocked_on` (under this lock) before
        // its wait returns, and the queue outlives the wait call that
        // borrows it; we hold the lock, so the queue is still alive.
        BlockedOn::Queue(addr) => unsafe { (*(addr as *const crate::sync::WaitQueue)).remove(t) },
        BlockedOn::Sleep => sleep::remove(t),
    };
    if removed {
        wake(t.clone());
    }
}

/// Record what the calling thread is about to wait on (interruptibly).
pub(crate) fn set_blocked_on(t: &Tcb, b: BlockedOn) {
    *t.blocked_on.lock() = b;
}

/// Counter ticks `t` has spent running, including the current stint.
///
/// The three fields are read without a lock while the thread may be
/// switching, so a single reading can be a little behind (a stint already
/// over but not yet added). Readers never see it go backwards: the result
/// is the largest value returned so far.
pub(crate) fn run_ticks(t: &Tcb) -> u64 {
    let base = t.run_ticks.load(Ordering::Acquire);
    let v = if t.state.load(Ordering::Acquire) == RUNNING && t.on_cpu.load(Ordering::Acquire) {
        base + arch::timer::counter().saturating_sub(t.switched_in.load(Ordering::Acquire))
    } else {
        base
    };
    t.run_ticks_seen.fetch_max(v, Ordering::Relaxed).max(v)
}

/// The core `t` runs on, last ran on, or is queued on.
pub(crate) fn thread_cpu(t: &Tcb) -> usize {
    match t.state.load(Ordering::Acquire) {
        READY => t.rq_cpu.load(Ordering::Relaxed),
        _ => t.last_cpu.load(Ordering::Relaxed),
    }
}

/// Consume the calling thread's leave-user-mode request.
pub(crate) fn take_user_interrupt() -> bool {
    with_current(|t| t.user_interrupt.swap(false, Ordering::AcqRel))
}

/// Mark the current thread blocked. The caller must already have published
/// it somewhere a waker will find it, and must call `schedule` next.
/// IRQs must be masked.
pub(crate) fn mark_current_blocked() -> Arc<Tcb> {
    debug_assert!(!arch::irqs_enabled());
    // SAFETY: own core, IRQs masked.
    let t = unsafe { (*this_cpu().current.get()).as_ref().expect("no current thread").clone() };
    t.set_state(BLOCKED);
    t
}

/// Voluntarily give up the core.
pub fn yield_now() {
    let irq = arch::irq_save();
    schedule();
    arch::irq_restore(irq);
}

/// Reschedule now if a higher-priority thread became ready on this core.
pub(crate) fn preempt_point() {
    if arch::irqs_enabled() && this_cpu().need_resched.load(Ordering::Relaxed) {
        yield_now();
    }
}

/// Terminate the current thread.
pub(crate) fn exit_current() -> ! {
    arch::irq_disable();
    // SAFETY: own core, IRQs masked.
    let t = unsafe { (*this_cpu().current.get()).as_ref().expect("no current thread").clone() };
    assert!(!t.is_idle, "idle thread cannot exit");
    t.set_state(DEAD);
    drop(t);
    schedule();
    unreachable!("dead thread was rescheduled");
}

// ---------------------------------------------------------------------------
// Timer tick and idle loop
// ---------------------------------------------------------------------------

/// Program the first tick on the calling core.
pub(crate) fn start_tick() {
    let cpu = this_cpu();
    let next = arch::timer::counter() + TICK_TICKS.load(Ordering::Relaxed);
    cpu.next_tick.store(next, Ordering::Relaxed);
    arch::timer::set_deadline(next);
}

/// Timer interrupt (IRQ context).
pub(crate) fn on_tick() {
    let cpu = this_cpu();
    let period = TICK_TICKS.load(Ordering::Relaxed);
    let now = arch::timer::counter();
    let due = cpu.next_tick.load(Ordering::Relaxed);
    if now < due {
        // Early or spurious (e.g. a comparator someone else reprogrammed):
        // not a tick. Re-arm for the real one and do nothing else.
        arch::timer::set_deadline(due);
        return;
    }
    let mut next = due + period;
    if next <= now {
        next = now + period;
    }
    cpu.next_tick.store(next, Ordering::Relaxed);
    arch::timer::set_deadline(next);
    cpu.ticks.fetch_add(1, Ordering::Relaxed);

    sleep::wake_expired(now);

    // SAFETY: own core, IRQs masked (IRQ context).
    let cur = unsafe { (*cpu.current.get()).as_ref().expect("no current thread") };
    if cur.is_idle {
        cpu.idle_ticks.fetch_add(1, Ordering::Relaxed);
        // Look for work to steal.
        if PERCPU.iter().any(|c| c.nr_queued.load(Ordering::Relaxed) > 0) {
            cpu.need_resched.store(true, Ordering::Relaxed);
        }
    } else if !POLICY_FIFO.load(Ordering::Relaxed) {
        let left = cur.slice_left.load(Ordering::Relaxed);
        if left <= 1 {
            cur.slice_left.store(TIME_SLICE.load(Ordering::Relaxed), Ordering::Relaxed);
            let competing = cpu.nr_queued.load(Ordering::Relaxed) > 0
                || PERCPU.iter().any(|c| c.id != cpu.id && c.nr_queued.load(Ordering::Relaxed) > 1);
            if competing {
                cpu.need_resched.store(true, Ordering::Relaxed);
            }
        } else {
            cur.slice_left.store(left - 1, Ordering::Relaxed);
        }
    }
}

/// Called on IRQ exit with IRQs masked, on the interrupted thread's stack.
pub(crate) fn irq_exit() {
    if this_cpu().need_resched.load(Ordering::Relaxed) {
        schedule_impl(true);
    }
}

/// The idle loop each core's boot context ends up in.
pub(crate) fn idle_loop() -> ! {
    arch::serror_enable();
    loop {
        arch::irq_disable();
        let cpu = this_cpu();
        if cpu.need_resched.load(Ordering::Relaxed) || cpu.nr_queued.load(Ordering::Relaxed) > 0 {
            schedule();
            // Back on the idle thread: work may have been queued, or a kick
            // without an IPI (from this core) may have come in, since the
            // pick. Look again (taking any pending IRQ) before sleeping.
            arch::irq_enable();
            continue;
        }
        // WFI with IRQs masked still wakes on a pending interrupt, which is
        // then taken as soon as IRQs are unmasked: no lost wake-ups.
        arch::wfi();
        arch::irq_enable();
    }
}

/// Print the scheduler state of every core (for debugging hangs).
///
/// Run queues that are locked at the time are reported as such instead of
/// waiting for them.
pub fn dump_state() {
    if let Some(reg) = REGISTRY.try_lock() {
        for t in reg.iter().filter_map(|w| w.upgrade()) {
            crate::println!(
                "[sched] thread {} {:?}: state={:?} prio={}/{} on_cpu={} last_cpu={} rq_cpu={}",
                t.id.0,
                t.name.as_deref().unwrap_or(""),
                t.state(),
                t.priority(),
                t.base_priority(),
                t.on_cpu.load(Ordering::Relaxed),
                t.last_cpu.load(Ordering::Relaxed),
                t.rq_cpu.load(Ordering::Relaxed)
            );
        }
    }
    for c in PERCPU.iter().filter(|c| c.online.load(Ordering::Acquire)) {
        let queued = match c.rq.try_lock() {
            Some(rq) => {
                let mut v = alloc::vec::Vec::new();
                rq.for_each(|t| v.push((t.id.0, t.priority(), t.state() as u8, t.on_cpu.load(Ordering::Relaxed))));
                alloc::format!("{:?}", v)
            }
            None => alloc::string::String::from("<locked>"),
        };
        crate::println!(
            "[sched] cpu{}: current={} prio={} idle={} need_resched={} queued={} (id,prio,state,on_cpu)={}",
            c.id,
            c.current_tid.load(Ordering::Relaxed),
            c.current_prio.load(Ordering::Relaxed),
            c.is_idle.load(Ordering::Relaxed),
            c.need_resched.load(Ordering::Relaxed),
            c.nr_queued.load(Ordering::Relaxed),
            queued
        );
    }
}

/// Bitmask of cores a thread has run on.
pub(crate) fn cpus_ran(t: &Tcb) -> u8 {
    t.cpus_ran.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Stack high-water marks (feature `stack-paint`)
// ---------------------------------------------------------------------------

/// How deep one stack (or the deepest of a kind) has been used.
#[cfg(feature = "stack-paint")]
#[derive(Debug, Clone)]
pub struct StackUse {
    /// Which stack: `irq cpu0`, `boot/idle cpu0`, `thread "name"`,
    /// `process "pid7"`.
    pub what: String,
    /// High-water mark in bytes.
    pub used: usize,
    /// Size of the stack in bytes.
    pub size: usize,
}

/// Deepest reaped thread stack ([0]) and process kernel stack ([1]).
#[cfg(feature = "stack-paint")]
static DEEPEST: crate::sync::spin::IrqSpinLock<[(usize, usize, Option<String>); 2]> =
    crate::sync::spin::IrqSpinLock::new([(0, 0, None), (0, 0, None)]);

/// pt-os names the thread of process `n` `pid<n>`: its stack is that
/// process's kernel stack.
#[cfg(feature = "stack-paint")]
fn stack_kind(t: &Tcb) -> usize {
    usize::from(t.name.as_deref().is_some_and(|n| n.starts_with("pid")))
}

#[cfg(feature = "stack-paint")]
fn record_stack_use(t: &Tcb, stack: &crate::mem::Stack) {
    let used = crate::mem::stack::paint::used(stack.bottom(), stack.top());
    let mut d = DEEPEST.lock();
    let k = stack_kind(t);
    if used > d[k].0 {
        d[k] = (used, stack.size(), t.name.clone());
    }
}

/// High-water marks of every IRQ and boot (idle) stack, and of the deepest
/// thread stack and process kernel stack, live or reaped.
#[cfg(feature = "stack-paint")]
pub fn stack_report() -> alloc::vec::Vec<StackUse> {
    use crate::mem::stack::paint;
    use alloc::format;
    let mut v = alloc::vec::Vec::new();
    for c in PERCPU.iter().filter(|c| c.online.load(Ordering::Acquire)) {
        let top = percpu::irq_stack_top(c);
        v.push(StackUse {
            what: format!("irq cpu{}", c.id),
            used: paint::used(top - percpu::IRQ_STACK_SIZE, top),
            size: percpu::IRQ_STACK_SIZE,
        });
        let (bottom, top) = arch::boot::boot_stack(c.id);
        v.push(StackUse { what: format!("boot/idle cpu{}", c.id), used: paint::used(bottom, top), size: top - bottom });
    }
    let mut deepest = DEEPEST.lock().clone();
    if let Some(reg) = REGISTRY.try_lock() {
        for t in reg.iter().filter_map(|w| w.upgrade()) {
            // SAFETY: only the stack's address range is read; a live
            // thread's stack stays allocated while we hold the TCB.
            if let Some(st) = unsafe { &*t.stack.get() } {
                let used = paint::used(st.bottom(), st.top());
                let k = stack_kind(&t);
                if used > deepest[k].0 {
                    deepest[k] = (used, st.size(), t.name.clone());
                }
            }
        }
    }
    for (k, (used, size, name)) in deepest.into_iter().enumerate() {
        if size != 0 {
            let kind = if k == 0 { "thread" } else { "process" };
            v.push(StackUse { what: format!("{} {:?} (deepest)", kind, name.unwrap_or_default()), used, size });
        }
    }
    v
}

/// Print [`stack_report`], one `[stack]` line per stack, flagging any
/// that has used more than half of its size.
#[cfg(feature = "stack-paint")]
pub fn print_stack_report() {
    for s in stack_report() {
        crate::println!(
            "[stack] {}: {} of {} bytes ({}%){}",
            s.what,
            s.used,
            s.size,
            s.used * 100 / s.size.max(1),
            if s.used * 2 > s.size { " OVER HALF" } else { "" }
        );
    }
}
