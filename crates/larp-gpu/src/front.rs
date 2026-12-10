//! bandaid: whether the game's window is the one in front, said in the log, and what the process may ask of the
//! system for itself when it is not.
//!
//! The same process can run a few milliseconds a frame faster with its window in front than behind another
//! window. Windows treats the two differently (its documentation, "Quality of Service" and "Priority Boosts"): a
//! process whose window is in focus has High quality of service, one whose window is only visible Medium
//! ("varies by platform, between High and Low", which on processors of two kinds of cores may prefer the efficient
//! ones), one minimized or fully covered Low; the process of the foreground window has its priority class raised
//! over the background processes'. So the log says which of the two states a run was in, and where its threads ran:
//!
//! - once a presented frame, on the presenting thread ([`frame`]): is the foreground window one of this process's
//!   (two plain queries, under a microsecond), with a line at every change;
//! - once a list reset, an execute, a translated list and a present ([`here`]): the class of the processor the
//!   thread is on at that moment (one read of the processor's number; the classes are the host's own description,
//!   `GetLogicalProcessorInformationEx`, read once), so a run behind another window that is moved to the efficient
//!   cores shows it;
//! - with the frame line every five seconds ([`line`]): both, with the card scheduler's priority class of the
//!   process (`D3DKMTGetProcessSchedulingPriorityClass`) and what DXGI tells of how the swap chain's frames reach
//!   the screen (`IDXGISwapChainMedia::GetFrameStatisticsMedia`'s composition mode, if this swap chain answers
//!   that interface at all; the certain way is the system's present events, which need a trace).
//!
//! The switches (all off by default; none names a processor, a core or a mask):
//! - `LARP_GPU_PRIORITY=high`: the layer's three host queues are made with `D3D12_COMMAND_QUEUE_PRIORITY_HIGH`
//!   ([`queue_priority`]; a queue the device refuses at that priority is made as today's);
//! - `LARP_GPU_CLASS=above|high`: the process asks the card's scheduler for that priority class of its own
//!   (`D3DKMTSetProcessSchedulingPriorityClass`, [`start`]); the answer and the class read back are logged, and a
//!   refusal changes nothing.
//! (`LARP_QOS=high` and `LARP_CPU_CLASS` are the processor's side: `larp_hle::runtime::use_console_timers`.)

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dxgi::{DXGI_FRAME_STATISTICS_MEDIA, IDXGISwapChain3, IDXGISwapChainMedia};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, IsIconic};
use windows::core::Interface;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> isize;
    fn GetCurrentProcessId() -> u32;
    fn GetCurrentProcessorNumber() -> u32;
    fn GetLogicalProcessorInformationEx(relation: u32, buffer: *mut u8, len: *mut u32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTSetProcessSchedulingPriorityClass(process: isize, class: i32) -> i32;
    fn D3DKMTGetProcessSchedulingPriorityClass(process: isize, class: *mut i32) -> i32;
}

/// The kinds of thread [`here`] is asked from.
pub(crate) const RECORDING: usize = 0;
pub(crate) const EXECUTING: usize = 1;
pub(crate) const TRANSLATING: usize = 2;
pub(crate) const PRESENTING: usize = 3;
const KINDS: [&str; 4] = ["recording (a list reset)", "executing", "translating (a list)", "presenting"];

/// Per kind: asks, and those that found the thread on a processor of a lower efficiency class than the host's
/// highest (an efficient core, where the host has two kinds). Since the last line.
static WHERE: [[AtomicU64; 2]; 4] = [const { [const { AtomicU64::new(0) }; 2] }; 4];

/// The host's processors: per processor number (of the first group; a host of more than 64 is not classed) whether
/// its efficiency class is below the highest, and how many classes there are.
fn classes() -> &'static ([bool; 64], usize) {
    static CLASSES: OnceLock<([bool; 64], usize)> = OnceLock::new();
    CLASSES.get_or_init(|| {
        const CORE: u32 = 0; // RelationProcessorCore
        let mut class = [0u8; 64];
        let mut len = 0u32;
        // SAFETY: the first call asks the length; the second fills a buffer of that length.
        unsafe { GetLogicalProcessorInformationEx(CORE, std::ptr::null_mut(), &mut len) };
        let mut bytes = vec![0u8; len as usize];
        // SAFETY: as above.
        if len == 0 || unsafe { GetLogicalProcessorInformationEx(CORE, bytes.as_mut_ptr(), &mut len) } == 0 {
            return ([false; 64], 1);
        }
        // Each entry: relationship u32, size u32, then the core's flags u8, efficiency class u8, 20 reserved bytes,
        // group count u16, and per group a mask of processors (u64) with its group number (u16).
        let mut at = 0usize;
        let mut seen: Vec<u8> = Vec::new();
        while at + 48 <= (len as usize).min(bytes.len()) {
            let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or_default()) as usize;
            if size < 48 || at + size > bytes.len() {
                break;
            }
            let efficiency = bytes[at + 9];
            let mask = u64::from_le_bytes(bytes[at + 32..at + 40].try_into().unwrap_or_default());
            let group = u16::from_le_bytes(bytes[at + 40..at + 42].try_into().unwrap_or_default());
            if group == 0 {
                for (p, c) in class.iter_mut().enumerate() {
                    if (mask >> p) & 1 == 1 {
                        *c = efficiency;
                    }
                }
            }
            if !seen.contains(&efficiency) {
                seen.push(efficiency);
            }
            at += size;
        }
        let top = seen.iter().copied().max().unwrap_or(0);
        (class.map(|c| c < top), seen.len().max(1))
    })
}

/// Counts where this thread runs right now, as one of `kind` ([`RECORDING`] and the others).
#[inline]
pub(crate) fn here(kind: usize) {
    let (lower, kinds) = classes();
    if *kinds < 2 {
        return;
    }
    // SAFETY: a plain query.
    let p = unsafe { GetCurrentProcessorNumber() } as usize;
    WHERE[kind][0].fetch_add(1, Relaxed);
    if lower.get(p).copied().unwrap_or(false) {
        WHERE[kind][1].fetch_add(1, Relaxed);
    }
}

// ---------------------------------------------------------------- bandaid: LARP_PLACE
//
// `LARP_PLACE=fast` (off by default): larp's own threads on the card's path (the translating threads `larp-xlate`,
// `larp-feed-send`, `larp-feed-copy`, `larp-heap-ahead`, `larp-relay`, `larp-land`, `larp-textures`) and the title's
// submitting thread (the one that calls ExecuteCommandLists, at its first execute) prefer the processors of the
// host's highest efficiency class: `SetThreadSelectedCpuSets` with the CPU set ids of that class within the
// process's processors (a preference the scheduler keeps where it can, not a mask; the host's own description,
// `GetSystemCpuSetInformation`). A host with one class, a host that does not describe its sets, or a refused call:
// nothing is changed (today's path), said once. `LARP_PLACE_PRIO=above|highest` (off by default): the same threads
// also get THREAD_PRIORITY_ABOVE_NORMAL (1) or THREAD_PRIORITY_HIGHEST (2). Each thread's result is counted and
// the counts are said once at the start and with each `line`.

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemCpuSetInformation(info: *mut u8, len: u32, returned: *mut u32, process: isize, flags: u32) -> i32;
    fn SetThreadSelectedCpuSets(thread: isize, ids: *const u32, count: u32) -> i32;
    fn GetCurrentThread() -> isize;
    fn SetThreadPriority(thread: isize, priority: i32) -> i32;
    fn GetProcessAffinityMask(process: isize, mask: *mut usize, system: *mut usize) -> i32;
    fn GetThreadPriority(thread: isize) -> i32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
    fn GetCurrentThreadId() -> u32;
}

// ---------------------------------------------------------------- bandaid: LARP_YIELD
//
// `LARP_YIELD=1` (off by default): the work that is not on the card's path gives way to the title's threads (a
// sampled heavy scene: at the frame's start 12-13 threads of the process wait for a processor, the title's recording
// threads 44 % of the time they could run). larp's threads of that kind (`background_thread`: the XMA decoder;
// not the pipeline workers, which the menu's hold waits for) run at THREAD_PRIORITY_BELOW_NORMAL and prefer the processors of the
// host's lowest efficiency class (CPU sets; nothing changed on a host of one class); work done inside a title call
// that the title does not wait for in its frame (`background_section`: the audio decoder's Opus packets inside
// XApuEnqueueCommand) runs at below-normal priority on the calling thread and its priority is put back after.

/// `LARP_YIELD=1`, read once.
pub fn yield_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_YIELD").is_ok_and(|v| v.trim() == "1");
        if on {
            let ids = lowest_sets();
            tracing::info!(
                "bandaid yield (LARP_YIELD=1): background work at below-normal priority, preferring {} processors of the lowest efficiency class",
                ids.len()
            );
        }
        on
    })
}

/// The CPU set ids of the host's lowest efficiency class within the process's processors; empty on a host of one
/// class or one that does not describe its sets.
fn lowest_sets() -> &'static Vec<u32> {
    &class_sets().0
}

/// The CPU set ids of the host's highest efficiency class within the process's processors (as [`lowest_sets`]).
fn highest_sets() -> &'static Vec<u32> {
    &class_sets().1
}

/// ([`lowest_sets`], [`highest_sets`]).
fn class_sets() -> &'static (Vec<u32>, Vec<u32>) {
    static IDS: OnceLock<(Vec<u32>, Vec<u32>)> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut len = 0u32;
        // SAFETY: the first call asks the length; the second fills a buffer of that length (8-byte words).
        unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, 0, 0) };
        let mut words = vec![0u64; (len as usize).div_ceil(8)];
        if len == 0 || unsafe { GetSystemCpuSetInformation(words.as_mut_ptr().cast(), len, &mut len, 0, 0) } == 0 {
            return (Vec::new(), Vec::new());
        }
        let (mut allowed, mut system) = (0usize, 0usize);
        // SAFETY: this process's pseudo handle and places for the answers.
        let masked = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } != 0;
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
        let mut sets: Vec<(u32, u8)> = Vec::new();
        let mut at = 0usize;
        while at + 20 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default()) as usize;
            if size < 20 || at + size > bytes.len() {
                break;
            }
            let kind = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or_default());
            let group = u16::from_le_bytes(bytes[at + 12..at + 14].try_into().unwrap_or_default());
            let p = bytes[at + 14];
            if kind == 0 && group == 0 && (!masked || p >= 64 || (allowed >> p) & 1 == 1) {
                sets.push((u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap_or_default()), bytes[at + 18]));
            }
            at += size;
        }
        let (Some(low), Some(high)) = (sets.iter().map(|s| s.1).min(), sets.iter().map(|s| s.1).max()) else {
            return (Vec::new(), Vec::new());
        };
        if low == high {
            return (Vec::new(), Vec::new());
        }
        (sets.iter().filter(|s| s.1 == low).map(|s| s.0).collect(), sets.iter().filter(|s| s.1 == high).map(|s| s.0).collect())
    })
}

// ---------------------------------------------------------------- bandaid: LARP_CORES=smt
//
// Both hardware threads of a fast core were busy most of the time in heavy scenes, so each ran at
// about two thirds of a core. `LARP_CORES=smt` (off by default; it includes `spill`): from the host's description
// (CPU sets: logical processor, core, efficiency class), the fast class's cores are split into their first hardware
// threads ("primaries") and the others ("siblings"); the slower classes stay as they are. The title's frame-critical
// threads (its job pool placed on console processors 0-7, the threads it places on all fourteen (the render and
// submit threads), every thread that has reset a command list or executed one) prefer the fast class whole, with an
// ideal processor on a primary, one after another; everything else of the title's and the layer's throughput threads
// prefer the siblings and the slower classes, so no primary runs anything but frame-critical work. CPU sets only (a
// preference the scheduler keeps where it can), no mask; nothing on a host without a second hardware thread on its
// fast cores.

/// The sets of [`smt_on`]: (whole fast class, siblings and slower classes, the primaries' processor numbers).
struct SmtSets {
    whole: Vec<u32>,
    shared: Vec<u32>,
    primaries: Vec<u8>,
    said: String,
}

fn smt_sets() -> &'static Option<SmtSets> {
    static SETS: OnceLock<Option<SmtSets>> = OnceLock::new();
    SETS.get_or_init(|| {
        let mut len = 0u32;
        // SAFETY: the first call asks the length; the second fills a buffer of that length (8-byte words).
        unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, 0, 0) };
        let mut words = vec![0u64; (len as usize).div_ceil(8)];
        if len == 0 || unsafe { GetSystemCpuSetInformation(words.as_mut_ptr().cast(), len, &mut len, 0, 0) } == 0 {
            return None;
        }
        let (mut allowed, mut system) = (0usize, 0usize);
        // SAFETY: this process's pseudo handle and places for the answers.
        let masked = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } != 0;
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
        // (id, logical processor, core, class)
        let mut sets: Vec<(u32, u8, u8, u8)> = Vec::new();
        let mut at = 0usize;
        while at + 20 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default()) as usize;
            if size < 20 || at + size > bytes.len() {
                break;
            }
            let kind = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or_default());
            let group = u16::from_le_bytes(bytes[at + 12..at + 14].try_into().unwrap_or_default());
            let p = bytes[at + 14];
            if kind == 0 && group == 0 && p < 64 && (!masked || (allowed >> p) & 1 == 1) {
                let id = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap_or_default());
                sets.push((id, p, bytes[at + 15], bytes[at + 18]));
            }
            at += size;
        }
        let high = sets.iter().map(|s| s.3).max()?;
        let mut cores: Vec<u8> = sets.iter().filter(|s| s.3 == high).map(|s| s.2).collect();
        cores.sort_unstable();
        cores.dedup();
        let (mut whole, mut shared, mut primaries) = (Vec::new(), Vec::new(), Vec::new());
        let mut siblings = 0;
        for core in &cores {
            let mut lps: Vec<&(u32, u8, u8, u8)> = sets.iter().filter(|s| s.3 == high && s.2 == *core).collect();
            lps.sort_unstable_by_key(|s| s.1);
            for (k, s) in lps.iter().enumerate() {
                whole.push(s.0);
                if k == 0 {
                    primaries.push(s.1);
                } else {
                    shared.push(s.0);
                    siblings += 1;
                }
            }
        }
        if siblings == 0 {
            return None;
        }
        let slower: Vec<u32> = sets.iter().filter(|s| s.3 < high).map(|s| s.0).collect();
        let said = format!(
            "{} fast cores ({} primaries, {siblings} siblings), {} processors of slower classes",
            cores.len(),
            primaries.len(),
            slower.len()
        );
        shared.extend(slower);
        Some(SmtSets { whole, shared, primaries, said })
    })
}

/// `LARP_CORES=smt`, read once; false on a host without a second hardware thread on its fast cores.
pub(crate) fn smt_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var("LARP_CORES").is_ok_and(|v| v.trim() == "smt");
        let on = asked && smt_sets().is_some();
        if asked {
            tracing::info!(
                on,
                host = smt_sets().as_ref().map_or("no second hardware threads on the fast cores", |s| s.said.as_str()),
                "bandaid: LARP_CORES=smt: the title's frame-critical threads prefer the fast cores whole (an ideal \
                 processor on a primary), every other thread of the title's and the layer's throughput threads the \
                 siblings and the slower classes"
            );
        }
        on
    })
}

/// Threads placed by [`smt_on`]: frame-critical, shared, refused.
static SMT_PLACED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Thread ids made frame-critical by what they did here (a list reset, an execute).
static SMT_CRITICAL: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// Places `thread` (a handle with the right to set its information) as [`smt_on`] says for a frame-critical thread
/// or another; its mask is lifted to the process's processors.
fn smt_place(thread: isize, critical: bool) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadAffinityMask(thread: isize, mask: usize) -> usize;
        fn SetThreadIdealProcessor(thread: isize, ideal: u32) -> u32;
    }
    let Some(sets) = smt_sets() else { return };
    let ids = if critical { &sets.whole } else { &sets.shared };
    let (mut allowed, mut system) = (0usize, 0usize);
    // SAFETY: plain calls on our own process and a thread of it; ids the host listed.
    let ok = unsafe {
        GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) != 0
            && allowed != 0
            && SetThreadAffinityMask(thread, allowed) != 0
            && SetThreadSelectedCpuSets(thread, ids.as_ptr(), ids.len() as u32) != 0
    };
    if ok && critical {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let k = NEXT.fetch_add(1, Relaxed) as usize % sets.primaries.len();
        // SAFETY: as above; a processor of the process.
        unsafe { SetThreadIdealProcessor(thread, u32::from(sets.primaries[k])) };
    }
    SMT_PLACED[if !ok { 2 } else if critical { 0 } else { 1 }].fetch_add(1, Relaxed);
}

/// `larp_hle`'s placement: the title places `thread` on console processors; `critical`: as one of its
/// frame-critical kinds (its 0-7 pool, all fourteen). A thread that reset or executed a list here is critical
/// whatever the title places it as. Nothing without [`smt_on`].
pub fn smt_title_place(thread: isize, critical: bool) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetThreadId(thread: isize) -> u32;
    }
    if !smt_on() {
        return;
    }
    // SAFETY: a handle the title passed.
    let tid = unsafe { GetThreadId(thread) };
    let critical = critical || SMT_CRITICAL.lock().unwrap_or_else(|e| e.into_inner()).contains(&tid);
    smt_place(thread, critical);
}

/// The calling title thread resets or executes command lists: frame-critical from now on ([`smt_on`]); once a
/// thread (a thread-local test after that).
pub(crate) fn smt_self_critical() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if DONE.get() || !smt_on() {
        return;
    }
    DONE.set(true);
    SMT_CRITICAL.lock().unwrap_or_else(|e| e.into_inner()).push(unsafe { GetCurrentThreadId() });
    // SAFETY: this thread's pseudo handle.
    smt_place(unsafe { GetCurrentThread() }, true);
}

/// The sets a throughput thread prefers ([`prefer_slow`]): the siblings and slower classes with [`smt_on`], else the
/// lowest class.
fn throughput_sets() -> &'static Vec<u32> {
    if smt_on()
        && let Some(sets) = smt_sets()
    {
        return &sets.shared;
    }
    lowest_sets()
}

/// The line's part for [`smt_on`].
fn smt_said() -> String {
    let demand = if demand_on() {
        let v: Vec<u64> = DEMAND_RAISED.iter().map(|c| c.swap(0, Relaxed)).collect();
        format!("; LARP_PLACE=demand workers raised since the last line: translators {}, storage {}, audio {}", v[0], v[1], v[2])
    } else {
        String::new()
    };
    if !smt_on() {
        return demand;
    }
    let v: Vec<u64> = SMT_PLACED.iter().map(|c| c.load(Relaxed)).collect();
    format!("; LARP_CORES=smt placements so far: frame-critical {}, shared {}, refused {}{demand}", v[0], v[1], v[2])
}

// ---------------------------------------------------------------- bandaid: LARP_XLATE_PLACE=slow-first
//
// In heavy scenes, while the title's workers fill the fast processors, the slow ones can stand idle about
// half the time. `LARP_XLATE_PLACE=slow-first` (off by default): work nobody waits for prefers the host's lowest
// efficiency class (CPU sets, a preference the scheduler keeps where it can): the translating threads while no
// execute waits for a translation (when one does, they prefer the highest class until every such wait has ended,
// with the raise of [`boost`]), and the layer's frame threads off the chain (feed-send, land, batch, textures; they
// are not bound then, as with `LARP_CORES=spill`) and the XMA decoder. From the host's description only; nothing on a
// host of one class.

/// `LARP_XLATE_PLACE=slow-first`, read once; false on a host of one class.
pub(crate) fn slow_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // (bandaid: `LARP_PLACE=demand` keeps every worker pool on the slow side by default too, [`demand_on`].)
        let asked = std::env::var("LARP_XLATE_PLACE").is_ok_and(|v| v.trim() == "slow-first") || demand_asked();
        let on = asked && !lowest_sets().is_empty() && !highest_sets().is_empty();
        if asked {
            tracing::info!(
                on,
                slow = lowest_sets().len(),
                fast = highest_sets().len(),
                "bandaid: translators and the layer's throughput threads prefer the slow class while nothing waits for them (LARP_XLATE_PLACE=slow-first)"
            );
        }
        on
    })
}

/// `LARP_PLACE=demand` asked (read once).
fn demand_asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_PLACE").is_ok_and(|v| v.trim() == "demand"))
}

/// bandaid, `LARP_PLACE=demand` (off by default): one placement for the layer's worker pools
/// (translators, storage workers, the audio decoder ahead): each lives on the slow side (the slow class, and the
/// fast cores' siblings with `LARP_CORES=smt`) at its own priority; the moment a critical thread waits for a
/// work item one of them holds (an execute for a list a translator runs, a title thread at a storage status entry,
/// an audio dequeue), that worker alone is raised to the title's level and the fast class
/// ([`waited_thread`]) until the item is done; an item no worker has begun is done by the waiting thread itself.
/// Nothing on a host of one class without second hardware threads.
pub fn demand_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = demand_asked() && (!lowest_sets().is_empty() || smt_sets().is_some());
        if demand_asked() {
            tracing::info!(
                on,
                "bandaid: LARP_PLACE=demand: worker pools on the slow side, the one worker a critical thread waits for                  raised to the title's level and the fast class until its item is done; an item nobody began done by                  the waiter"
            );
        }
        on
    })
}

/// Workers raised by [`demand_on`] (counted at [`waited_thread`]'s raise), by pool: translators, storage, audio.
pub static DEMAND_RAISED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The calling thread (throughput work nobody waits for) prefers the lowest class ([`slow_first`]), and with
/// `LARP_ECOQOS=1` asks Windows for the efficiency quality of service ([`eco_qos`]).
pub(crate) fn prefer_slow() {
    if !slow_first() {
        return;
    }
    let ids = throughput_sets();
    // SAFETY: this thread's pseudo handle and ids the host listed.
    unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
    eco_qos();
}

/// A storage thread of `larp_hle` (inflating, detiling) starts: with `LARP_XLATE_PLACE=slow-first` it prefers the
/// lowest efficiency class as the layer's other throughput threads do ([`prefer_slow`]). Nothing otherwise.
pub fn throughput_thread() {
    // bandaid (`LARP_STORAGE_PLACE=fast`, off by default): the storage threads are left where the
    // scheduler puts them (in the slowest frames the title waits for a storage request whose
    // worker stands ready with no processor, about 6 ms a frame more than in typical frames).
    static FAST: OnceLock<bool> = OnceLock::new();
    if *FAST.get_or_init(|| {
        let on = std::env::var("LARP_STORAGE_PLACE").is_ok_and(|v| v.trim() == "fast");
        if on {
            tracing::info!("bandaid: storage threads not placed on the slow side (LARP_STORAGE_PLACE=fast)");
        }
        on
    }) {
        return;
    }
    prefer_slow();
}

/// bandaid (`LARP_STORAGE_HELP=1`, `LARP_APU_AHEAD=1`): a throughput thread of the layer's the title now
/// waits for (`up`) runs as chain work: at the title's top worker level and preferring the fast class, as the
/// translators do for an execute's wait ([`boost`]); then back (`up` false): normal priority and, with `slow_side`,
/// the throughput sets ([`prefer_slow`]), else no preference. `thread`: a handle with the right to set its
/// information.
pub fn waited_thread(thread: isize, up: bool, slow_side: bool) {
    let empty: Vec<u32> = Vec::new();
    let (ids, prio) = if up {
        (highest_sets(), chain_prio().max(0))
    } else if slow_side && slow_first() {
        (throughput_sets(), 0)
    } else {
        (&empty, 0)
    };
    // SAFETY: the caller's handle; ids the host listed (none: the thread's selection cleared).
    unsafe {
        SetThreadPriority(thread, prio);
        SetThreadSelectedCpuSets(thread, if ids.is_empty() { std::ptr::null() } else { ids.as_ptr() }, ids.len() as u32);
    }
}

/// bandaid, `LARP_ECOQOS=1` (off by default; with `LARP_XLATE_PLACE=slow-first`): the calling throughput thread asks
/// for Windows' efficiency quality of service (`SetThreadInformation` ThreadPowerThrottling, execution speed
/// throttled), which Intel's guidance for hybrid processors names beside CPU sets for such work. Counted in the
/// placement line's refusals if refused.
fn eco_qos() {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| {
        let on = std::env::var("LARP_ECOQOS").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("bandaid: throughput threads ask for the efficiency quality of service (LARP_ECOQOS=1)");
        }
        on
    }) {
        return;
    }
    #[repr(C)]
    struct PowerThrottling {
        version: u32,
        control: u32,
        state: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadInformation(thread: isize, class: i32, info: *const std::ffi::c_void, size: u32) -> i32;
    }
    // THREAD_POWER_THROTTLING_CURRENT_VERSION 1, THREAD_POWER_THROTTLING_EXECUTION_SPEED 1; ThreadPowerThrottling 3.
    let p = PowerThrottling { version: 1, control: 1, state: 1 };
    // SAFETY: this thread's pseudo handle and a structure of the documented layout.
    let ok = unsafe { SetThreadInformation(GetCurrentThread(), 3, std::ptr::from_ref(&p).cast(), size_of::<PowerThrottling>() as u32) } != 0;
    PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
}

/// Threads given way: those placed, those refused.
static YIELDED: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

/// The calling thread does work off the card's path: below-normal priority, the lowest efficiency class preferred
/// (`LARP_YIELD=1`; nothing without it).
pub fn background_thread() {
    if !yield_on() {
        // bandaid (`LARP_XLATE_PLACE=slow-first`): the XMA decoder prefers the slow class.
        prefer_slow();
        return;
    }
    // SAFETY: this thread's pseudo handle, a documented priority, ids the host listed.
    let ok = unsafe { SetThreadPriority(GetCurrentThread(), -1) } != 0 && {
        let ids = lowest_sets();
        ids.is_empty() || unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } != 0
    };
    YIELDED[usize::from(!ok)].fetch_add(1, Relaxed);
}

/// [`background_thread`] whether or not `LARP_YIELD` is on (for `LARP_YIELD_PIPES`).
pub(crate) fn background_thread_anyway() {
    // SAFETY: this thread's pseudo handle, a documented priority, ids the host listed.
    let ok = unsafe { SetThreadPriority(GetCurrentThread(), -1) } != 0 && {
        let ids = lowest_sets();
        ids.is_empty() || unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } != 0
    };
    YIELDED[usize::from(!ok)].fetch_add(1, Relaxed);
}

/// `f`, work inside a title call that the title's frame does not wait for, at below-normal priority on this thread
/// (`LARP_YIELD=1`), the thread's priority put back after.
pub fn background_section<R>(f: impl FnOnce() -> R) -> R {
    if !yield_on() {
        return f();
    }
    // SAFETY: this thread's pseudo handle and documented priorities.
    let was = unsafe { GetThreadPriority(GetCurrentThread()) };
    let lowered = was > -1 && was != 0x7fff_ffff && unsafe { SetThreadPriority(GetCurrentThread(), -1) } != 0;
    let r = f();
    if lowered {
        // SAFETY: as above.
        unsafe { SetThreadPriority(GetCurrentThread(), was) };
    }
    r
}

/// What `LARP_PLACE` / `LARP_PLACE_PRIO` ask for, read once: (the CPU set ids of the highest class, or none; the
/// priority, 0 none).
fn place_plan() -> &'static (Vec<u32>, i32) {
    static PLAN: OnceLock<(Vec<u32>, i32)> = OnceLock::new();
    PLAN.get_or_init(|| {
        // `fast`: larp's few threads on the card's path and the title's submitting thread; `all`: the translating
        // threads too (eight translators on the performance class crowded the title's threads,
        // which are bound there, and the feed's and heap pass's threads with them).
        let place = std::env::var("LARP_PLACE").map(|v| v.trim().to_owned()).unwrap_or_default();
        let fast = place == "fast" || place == "all";
        TRANSLATORS_TOO.store(place == "all", Relaxed);
        let prio = match std::env::var("LARP_PLACE_PRIO").as_deref().map(str::trim) {
            Ok("above") => 1,
            Ok("highest") => 2,
            Ok("" | "0" | "normal") | Err(_) => 0,
            Ok(other) => {
                tracing::warn!("LARP_PLACE_PRIO={other}: not known (above, highest); no priority asked");
                0
            }
        };
        let mut ids = Vec::new();
        let mut said = String::from("not asked");
        if fast {
            let mut len = 0u32;
            // SAFETY: the first call asks the length; the second fills a buffer of that length (8-byte words).
            unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, 0, 0) };
            let mut words = vec![0u64; (len as usize).div_ceil(8)];
            let ok = len != 0 && unsafe { GetSystemCpuSetInformation(words.as_mut_ptr().cast(), len, &mut len, 0, 0) } != 0;
            let (mut allowed, mut system) = (0usize, 0usize);
            // SAFETY: this process's pseudo handle and places for the answers.
            let masked = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } != 0;
            if !ok {
                said = "the host does not describe its CPU sets: nothing changed".into();
            } else {
                let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
                // Each entry: size u32, type u32 (0: a CPU set), id u32, group u16, logical processor u8, core u8,
                // last-level cache u8, NUMA node u8, efficiency class u8, flags u8, ...
                let mut sets: Vec<(u32, u8, u8)> = Vec::new(); // (id, processor, class) of group 0
                let mut at = 0usize;
                while at + 20 <= bytes.len() {
                    let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default()) as usize;
                    if size < 20 || at + size > bytes.len() {
                        break;
                    }
                    let kind = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or_default());
                    let group = u16::from_le_bytes(bytes[at + 12..at + 14].try_into().unwrap_or_default());
                    if kind == 0 && group == 0 {
                        let id = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap_or_default());
                        sets.push((id, bytes[at + 14], bytes[at + 18]));
                    }
                    at += size;
                }
                let inside = |p: u8| !masked || p >= 64 || (allowed >> p) & 1 == 1;
                let sets: Vec<(u32, u8, u8)> = sets.into_iter().filter(|s| inside(s.1)).collect();
                let top = sets.iter().map(|s| s.2).max();
                let classes = { let mut c: Vec<u8> = sets.iter().map(|s| s.2).collect(); c.sort_unstable(); c.dedup(); c.len() };
                match top {
                    Some(top) if classes >= 2 => {
                        ids = sets.iter().filter(|s| s.2 == top).map(|s| s.0).collect();
                        let procs: Vec<String> = sets.iter().filter(|s| s.2 == top).map(|s| s.1.to_string()).collect();
                        said = format!(
                            "the {} processors of efficiency class {top} of {} ({}) preferred (of {} classes)",
                            ids.len(),
                            sets.len(),
                            procs.join(" "),
                            classes
                        );
                    }
                    _ => said = format!("{} CPU sets of one efficiency class: nothing changed", sets.len()),
                }
            }
        }
        tracing::info!(
            "bandaid placement (LARP_PLACE={}, LARP_PLACE_PRIO={}): {said}",
            if !fast { "off" } else if place == "all" { "all (translating threads too)" } else { "fast (not the translating threads)" },
            match prio { 1 => "above", 2 => "highest", _ => "off" },
        );
        (ids, prio)
    })
}

/// Per kind of result: threads whose preference was taken, refused; priorities taken, refused.
static PLACED: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
/// `LARP_PLACE=all`.
static TRANSLATORS_TOO: AtomicBool = AtomicBool::new(false);

/// A translating thread: placed as [`critical`] only with `LARP_PLACE=all`. With `LARP_XLATE_PRIO=below|lowest`
/// (off by default; for when the title's recording threads and job pools stand ready with no processor much
/// of their runnable time) it runs at THREAD_PRIORITY_BELOW_NORMAL (-1) or THREAD_PRIORITY_LOWEST (-2): the title's
/// threads are given a processor first, the translations take what is left (the efficient cores' idle time among it).
pub(crate) fn translator() {
    let _ = place_plan();
    if TRANSLATORS_TOO.load(Relaxed) {
        critical();
    }
    static PRIO: OnceLock<i32> = OnceLock::new();
    let prio = *PRIO.get_or_init(|| {
        let p = match std::env::var("LARP_XLATE_PRIO").as_deref().map(str::trim) {
            Ok("below") => -1,
            Ok("lowest") => -2,
            _ => 0,
        };
        if p != 0 {
            tracing::info!("deferred lists: translating threads at priority {p} (LARP_XLATE_PRIO)");
        }
        p
    });
    if xlate_fast() {
        // bandaid (`LARP_XLATE_CLASS=fast`): the fast class, normal priority, always.
        let ids = highest_sets();
        if !ids.is_empty() {
            // SAFETY: this thread's pseudo handle and ids the host listed.
            unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
        }
    } else if slow_first() {
        // (CPU sets only: no efficiency QoS on a thread that moves to the fast class when waited for.)
        let ids = throughput_sets();
        // SAFETY: this thread's pseudo handle and ids the host listed.
        unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
    }
    if prio != 0 || chain_mode() != 0 || slow_first() {
        if prio != 0 {
            // SAFETY: this thread's pseudo handle and a documented priority.
            let ok = unsafe { SetThreadPriority(GetCurrentThread(), prio) } != 0;
            PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
        }
        // A handle another thread may raise it with ([`boost`]): THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION.
        // SAFETY: plain calls.
        let handle = unsafe { OpenThread(0x0060, 0, GetCurrentThreadId()) };
        if handle != 0 {
            BOOST.lock().unwrap_or_else(|e| e.into_inner()).1.push(handle);
        }
        XLATE_PRIO.store(prio, Relaxed);
        BOOSTING.store(true, Relaxed);
    }
}

/// bandaid, `LARP_XLATE_CLASS=fast` (off by default): the translating threads prefer the fast class at
/// all times (the frame waits for their lists; in spike frames they are among the largest items ready with
/// no processor), whatever `LARP_XLATE_PLACE` or `LARP_PLACE=demand` do with the other pools.
pub(crate) fn xlate_fast() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_XLATE_CLASS").is_ok_and(|v| v.trim() == "fast") && !highest_sets().is_empty();
        if on {
            tracing::info!("deferred lists: translating threads on the fast class at all times (LARP_XLATE_CLASS=fast)");
        }
        on
    })
}

/// bandaid (`LARP_XLATE_LEVEL=title|above`, off by default): the translating threads run at the title's
/// top worker level (the level `LARP_CHAIN_PRIO=title` finds from the title's own threads and raises them to during
/// an execute's wait) at all times, never lowered; `above` one step over it (capped at THREAD_PRIORITY_HIGHEST). In
/// heavy scenes the translators can be off their cores half their working time, mostly preempted by the
/// title's job pools. At their level they share the processor round robin instead. 0 off, 1 title, 2 above.
pub(crate) fn xlate_level_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = match std::env::var("LARP_XLATE_LEVEL").as_deref().map(str::trim) {
            Ok("title") => 1,
            Ok("above") => 2,
            _ => 0,
        };
        if m != 0 {
            tracing::info!("deferred lists: translating threads at the title's top worker level{} at all times (LARP_XLATE_LEVEL)", if m == 2 { " + 1" } else { "" });
        }
        m
    })
}

/// [`xlate_level_mode`]: the calling translating thread put at the level now (set only when the level found
/// changed). Called before each job.
pub(crate) fn xlate_level_now() {
    let mode = xlate_level_mode();
    if mode == 0 {
        return;
    }
    thread_local!(static SET: std::cell::Cell<i32> = const { std::cell::Cell::new(i32::MIN) });
    let level = title_level_cached();
    if level == i32::MIN {
        return;
    }
    let want = (level.max(0) + i32::from(mode == 2)).min(2);
    if SET.get() != want {
        SET.set(want);
        // SAFETY: this thread's pseudo handle and a documented relative priority.
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), want) } != 0;
        PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
        tracing::info!(level = want, "deferred lists: a translating thread at the title's level (LARP_XLATE_LEVEL)");
    }
}

/// Translators' handles are kept for [`boost`] (`LARP_XLATE_PRIO` or `LARP_CHAIN_PRIO`).
static BOOSTING: AtomicBool = AtomicBool::new(false);

/// `LARP_XLATE_PRIO`'s priority (0: off); the waits that raised the translators now, and their handles.
static XLATE_PRIO: AtomicI32 = AtomicI32::new(0);
static BOOST: std::sync::Mutex<(u32, Vec<isize>)> = std::sync::Mutex::new((0, Vec::new()));
static BOOSTS: AtomicU64 = AtomicU64::new(0);

/// A title thread waits for a list a translating thread is translating (`crate::defer::settle` at an execute): with
/// `LARP_XLATE_PRIO` the translating threads run at normal priority until every such wait has ended (`up` false).
pub(crate) fn boost(up: bool) {
    // (`LARP_PLACE=demand`: only the translator a wait needs is raised, `crate::defer`.)
    if !BOOSTING.load(Relaxed) || demand_on() {
        return;
    }
    let prio = XLATE_PRIO.load(Relaxed);
    let high = boost_level();
    let moving = slow_first() && !xlate_fast();
    if prio == high && !moving {
        return;
    }
    // (`LARP_XLATE_LEVEL`: the translators stay at their level; a boost would lower them after.)
    if xlate_level_mode() != 0 && !moving {
        return;
    }
    let mut b = BOOST.lock().unwrap_or_else(|e| e.into_inner());
    let set = if up {
        b.0 += 1;
        (b.0 == 1).then_some(high)
    } else {
        b.0 = b.0.saturating_sub(1);
        (b.0 == 0).then_some(prio)
    };
    if let Some(p) = set {
        if p == high {
            BOOSTS.fetch_add(1, Relaxed);
        }
        let ids = if p == high { highest_sets() } else { throughput_sets() };
        for &h in &b.1 {
            // SAFETY: handles opened with the right to set the priority (which grants the CPU sets' too); ids the
            // host listed.
            unsafe {
                if prio != high {
                    SetThreadPriority(h, p);
                }
                if moving {
                    SetThreadSelectedCpuSets(h, ids.as_ptr(), ids.len() as u32);
                }
            }
        }
    }
}

/// The calling thread, one of larp's on the card's path (or the title's submitting thread), placed as
/// `LARP_PLACE` / `LARP_PLACE_PRIO` say. Nothing without them.
pub(crate) fn critical() {
    let (ids, prio) = place_plan();
    if !ids.is_empty() {
        // SAFETY: this thread's pseudo handle and ids the host listed.
        let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } != 0;
        PLACED[usize::from(!ok)].fetch_add(1, Relaxed);
    }
    if *prio != 0 {
        // SAFETY: this thread's pseudo handle and a documented priority.
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), *prio) } != 0;
        PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
    }
}

/// bandaid (`LARP_REC_PRIO=above`, off by default): a thread of the title's that resets a list (a recording
/// thread) runs at THREAD_PRIORITY_ABOVE_NORMAL, once set at its first reset: the recording span is the frame's
/// loop, and its threads can wait for a processor a large part of their runnable time.
#[inline]
pub(crate) fn recording_once() {
    thread_local!(static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| {
        let on = std::env::var("LARP_REC_PRIO").is_ok_and(|v| v.trim() == "above");
        if on {
            tracing::info!("the title's recording threads at above-normal priority (LARP_REC_PRIO=above)");
        }
        on
    }) {
        // SAFETY: this thread's pseudo handle and a documented priority.
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), 1) } != 0;
        PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
    }
}

/// [`critical`] once for each thread that executes (the title's submitting thread).
#[inline]
pub(crate) fn critical_once() {
    thread_local!(static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if !DONE.with(|d| d.replace(true)) {
        critical();
        crate::framewaits::submitter();
        no_boost_once();
    }
}

// ---------------------------------------------------------------- bandaid: LARP_NO_BOOST, LARP_CHAIN_PRIO
//
// In a traced heavy scene the game thread that makes larp's pieces (the title's streaming and resource
// thread, normal priority 8) lost its core while runnable 15-25 ms a frame, most often to a title worker of pool A
// at priority 10 freshly woken; larp-heap-ahead (8) likewise. `LARP_NO_BOOST=1` (off by default): the system's
// dynamic boosts of a woken thread are turned off for the whole process (`SetProcessPriorityBoost`), so a woken
// thread runs at its own priority. `LARP_CHAIN_PRIO=above|highest` (off by default): the threads that make larp's
// pieces (at their first making, `crate::pieces`) and larp-heap-ahead run at THREAD_PRIORITY_ABOVE_NORMAL (1) or
// THREAD_PRIORITY_HIGHEST (2), never lowered (a thread already at that or more is left as it is). By role, not by
// processor. Counted in the placement line.

fn no_boost_once() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        if !std::env::var("LARP_NO_BOOST").is_ok_and(|v| v.trim() == "1") {
            return;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetProcessPriorityBoost(process: isize, disable: i32) -> i32;
        }
        // SAFETY: this process's pseudo handle.
        let ok = unsafe { SetProcessPriorityBoost(GetCurrentProcess() as isize, 1) } != 0;
        tracing::info!(ok, "bandaid: the system's dynamic priority boosts are off for the process (LARP_NO_BOOST=1)");
    });
}

/// bandaid, `LARP_CORES=spill` (off by default; `fast` otherwise, `larp_hle`'s placement): the threads the title
/// itself runs under normal priority, and the layer's frame threads that are not the chain's (all but
/// larp-heap-ahead and larp-relay), are not bound to the better cores and may run on every processor of the process;
/// the title's other threads stay as `fast` binds them. A thread the title runs low is unbound when the threads'
/// priorities are looked at ([`title_level`], at most every two seconds) and, made a chain thread
/// ([`chain_thread`]), at its raise. Nothing on a host of one efficiency class.
pub(crate) fn spill_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // (bandaid: `smt` includes `spill`.)
        let asked = std::env::var("LARP_CORES").is_ok_and(|v| matches!(v.trim(), "spill" | "smt"));
        let on = asked && !lowest_sets().is_empty();
        if asked {
            tracing::info!(
                on,
                "bandaid: LARP_CORES=spill: the title's threads under normal priority and the layer's frame threads off the chain                  may run on every processor (nothing on a host of one efficiency class)"
            );
        }
        on
    })
}

/// The calling thread is one of the layer's chain threads by name (larp-heap-ahead, larp-relay).
pub(crate) fn chain_named() -> bool {
    matches!(std::thread::current().name(), Some("larp-heap-ahead" | "larp-relay"))
}

/// Threads unbound by [`spill_on`], since the start.
static SPILLED: AtomicU64 = AtomicU64::new(0);

/// `thread` (a handle with the right to set its information) may run on every processor of the process.
fn unbind(thread: isize) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadAffinityMask(thread: isize, mask: usize) -> usize;
    }
    let (mut allowed, mut system) = (0usize, 0usize);
    // SAFETY: plain calls on our own process and a thread of it.
    let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } != 0
        && allowed != 0
        && unsafe { SetThreadAffinityMask(thread, allowed) } != 0;
    if ok {
        SPILLED.fetch_add(1, Relaxed);
    }
    ok
}

/// `LARP_CHAIN_PRIO`: 0 off, -1 `title` (the level is found from the title's threads, [`title_level`]), else the
/// priority asked; read once.
fn chain_mode() -> i32 {
    static MODE: OnceLock<i32> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("LARP_CHAIN_PRIO").as_deref().map(str::trim) {
        Ok("above") => 1,
        Ok("highest") => 2,
        Ok("title") => -1,
        _ => 0,
    })
}

/// The priority chain work runs at (0: off): with `LARP_CHAIN_PRIO=title`, the highest relative priority the
/// process's threads hold under THREAD_PRIORITY_TIME_CRITICAL (the title's top worker level; never above a
/// time-critical thread such as an audio mixer), looked at anew at each call (cheap: a snapshot of the threads,
/// made a few times a run); every level found is said when it changes.
fn chain_prio() -> i32 {
    match chain_mode() {
        0 => 0,
        -1 => title_level_cached(),
        p => {
            static SAID: OnceLock<()> = OnceLock::new();
            SAID.get_or_init(|| tracing::info!("bandaid: chain threads at priority {p} (LARP_CHAIN_PRIO)"));
            p
        }
    }
}

/// The level [`title_level`] found last (`i32::MIN`: not yet). Found on a thread of its own (`larp-levels`, below
/// normal priority, every two seconds; started at the first ask): the threads' snapshot takes milliseconds, which a
/// chain thread must not spend (done on the asking thread it made a 40-80 ms frame every two seconds).
static LEVEL_FOUND: AtomicI32 = AtomicI32::new(i32::MIN);

fn title_level_cached() -> i32 {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new().name("larp-levels".into()).spawn(|| {
            // SAFETY: this thread's pseudo handle and a documented priority.
            unsafe { SetThreadPriority(GetCurrentThread(), -1) };
            loop {
                LEVEL_FOUND.store(title_level(), Relaxed);
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        });
    });
    LEVEL_FOUND.load(Relaxed).max(0)
}

/// With `LARP_LOCK_BOOST=1`: the level a lock's holder is raised to, found anew at most every two seconds
/// (called by the chain's threads: the heap pass, a making of pieces).
pub(crate) fn refresh_levels() {
    if larp_tracy::locks::boost_on() || spill_on() {
        let _ = title_level_cached();
    }
}

/// [`chain_prio`] for `title`: the process's threads' relative priorities now (a toolhelp snapshot), the highest
/// under 15; said with the whole count by level whenever the answer changes.
pub(crate) fn title_level() -> i32 {
    #[repr(C)]
    struct ThreadEntry32 {
        size: u32,
        usage: u32,
        thread: u32,
        owner: u32,
        base_pri: i32,
        delta_pri: i32,
        flags: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
        fn Thread32First(snap: isize, e: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snap: isize, e: *mut ThreadEntry32) -> i32;
        fn CloseHandle(h: isize) -> i32;
    }
    static LAST: AtomicI32 = AtomicI32::new(i32::MIN);
    let me = unsafe { GetCurrentProcessId() };
    let mut levels = std::collections::BTreeMap::<i32, u32>::new();
    // SAFETY: a snapshot of the system's threads, read entry by entry, closed after; each thread of ours opened with
    // the query right only and closed after.
    unsafe {
        let snap = CreateToolhelp32Snapshot(0x4, 0);
        if snap == -1 || snap == 0 {
            return LAST.load(Relaxed).max(0);
        }
        let mut e = ThreadEntry32 { size: size_of::<ThreadEntry32>() as u32, usage: 0, thread: 0, owner: 0, base_pri: 0, delta_pri: 0, flags: 0 };
        let mut more = Thread32First(snap, &mut e) != 0;
        while more {
            if e.owner == me {
                let h = OpenThread(0x0800, 0, e.thread); // THREAD_QUERY_LIMITED_INFORMATION
                if h != 0 {
                    let p = GetThreadPriority(h);
                    if p != 0x7fff_ffff {
                        *levels.entry(p).or_default() += 1;
                    }
                    CloseHandle(h);
                    // `LARP_CORES=spill`: a thread run under normal priority may run on every processor (once).
                    if p < 0 && spill_on() {
                        static DONE: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
                        let mut done = DONE.lock().unwrap_or_else(|e| e.into_inner());
                        if !done.contains(&e.thread) {
                            done.push(e.thread);
                            let s = OpenThread(0x0060, 0, e.thread); // THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION
                            if s != 0 {
                                unbind(s);
                                CloseHandle(s);
                            }
                        }
                    }
                }
            }
            more = Thread32Next(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    let level = levels.keys().copied().filter(|&p| p < 15).max().unwrap_or(0).max(0);
    larp_tracy::locks::set_boost_level(level);
    if LAST.swap(level, Relaxed) != level {
        let all: Vec<String> = levels.iter().map(|(p, n)| format!("{p}: {n}")).collect();
        tracing::info!(
            "bandaid: the title's top worker level {level} (chain threads with LARP_CHAIN_PRIO=title, lock holders raised to it with LARP_LOCK_BOOST=1); the process's threads by relative priority: {}; threads unbound by LARP_CORES=spill so far {}",
            all.join(", "),
            SPILLED.load(Relaxed)
        );
    }
    level
}

/// The calling thread does chain work ([`chain_prio`]): raised to the level, never below its own; again when the
/// level found changes (cheap otherwise: a thread-local and the level found last).
pub(crate) fn chain_thread() {
    if chain_mode() == 0 {
        return;
    }
    thread_local! {
        /// The level last applied here (`i32::MIN`: none), and the thread's own priority before the first.
        static APPLIED: std::cell::Cell<(i32, i32)> = const { std::cell::Cell::new((i32::MIN, 0)) };
    }
    let p = chain_prio();
    let (applied, own) = APPLIED.get();
    if applied == p {
        return;
    }
    // SAFETY: this thread's pseudo handle and documented priorities.
    let own = if applied == i32::MIN { unsafe { GetThreadPriority(GetCurrentThread()) } } else { own };
    APPLIED.set((p, own));
    if own == 0x7fff_ffff {
        return;
    }
    let want = p.max(own);
    // `LARP_CORES=spill`: a thread the title runs under normal priority stays unbound while raised.
    if applied == i32::MIN && own < 0 && spill_on() {
        unbind(unsafe { GetCurrentThread() });
    }
    let ok = unsafe { SetThreadPriority(GetCurrentThread(), want) } != 0;
    PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
    CHAIN_RAISED.fetch_add(1, Relaxed);
    tracing::debug!(own, level = want, "bandaid: a chain thread's priority set (LARP_CHAIN_PRIO)");
}

/// Chain threads' priorities set ([`chain_thread`]).
static CHAIN_RAISED: AtomicU64 = AtomicU64::new(0);

/// The level a translator runs at while an execute waits for it ([`boost`]): `LARP_CHAIN_PRIO`'s, else normal.
fn boost_level() -> i32 {
    chain_prio().max(0)
}

/// Presented frames since the last line: all, with the window in front, with it minimized.
static FRAMES: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
/// The state at the frame before: 0 none yet, 1 in front, 2 behind; and the frames it has lasted.
static WAS: AtomicU8 = AtomicU8::new(0);
static LASTED: AtomicU64 = AtomicU64::new(0);

/// A frame was presented to `hwnd` (on the presenting thread).
pub(crate) fn frame(hwnd: HWND) {
    here(PRESENTING);
    crate::host::exec_presented();
    burn_presented();
    let mut process = 0u32;
    // SAFETY: plain queries; no foreground window gives process 0.
    let (front, small) = unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut process));
        (process == GetCurrentProcessId(), IsIconic(hwnd).as_bool())
    };
    FRAMES[0].fetch_add(1, Relaxed);
    if front {
        FRAMES[1].fetch_add(1, Relaxed);
    }
    if small {
        FRAMES[2].fetch_add(1, Relaxed);
    }
    let now = if front { 1 } else { 2 };
    let was = WAS.swap(now, Relaxed);
    let lasted = LASTED.fetch_add(1, Relaxed);
    if was != now {
        LASTED.store(1, Relaxed);
        tracing::info!(
            "bandaid window: the game's window is now {} ({}); the card scheduler's class of the process: {}",
            if front { "IN FRONT (the foreground window)" } else { "BEHIND (another process's window is the foreground window)" },
            if was == 0 { "the first presented frame".to_owned() } else { format!("after {lasted} frames the other way") },
            class_name(gpu_class()),
        );
    }
}

/// The card scheduler's priority class of this process, or the refusal's status.
fn gpu_class() -> Result<i32, i32> {
    // Wine/Proton has no D3DKMTGetProcessSchedulingPriorityClass: calling Wine's stub aborts the
    // process. The class is only reported, so under Wine it is "not told".
    if crate::host::on_wine() {
        return Err(-1);
    }
    let mut class = 0i32;
    // SAFETY: this process's pseudo handle and a place for the answer.
    let status = unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut class) };
    if status == 0 { Ok(class) } else { Err(status) }
}

fn class_name(class: Result<i32, i32>) -> String {
    match class {
        Ok(c) => ["idle", "below normal", "normal", "above normal", "high", "realtime"]
            .get(c as usize)
            .map_or_else(|| format!("{c}"), |n| (*n).to_owned()),
        Err(-1) => "not told (not available under Wine)".to_owned(),
        Err(status) => format!("not told (status {status:#x})"),
    }
}

/// `LARP_GPU_PRIORITY=high`: the priority the layer's host queues are made with (0: normal, today's).
pub(crate) fn queue_priority() -> i32 {
    match std::env::var("LARP_GPU_PRIORITY").as_deref().map(str::trim) {
        Ok("high") => 100, // D3D12_COMMAND_QUEUE_PRIORITY_HIGH
        Ok("" | "0" | "normal") | Err(_) => 0,
        Ok(other) => {
            tracing::warn!("LARP_GPU_PRIORITY={other}: not known (high); the queues are made as without it");
            0
        }
    }
}

/// At the host device's making: the card scheduler's class of the process is logged, and asked for first with
/// `LARP_GPU_CLASS=above|high` (the process's own scheduling attribute, gone with the process).
pub(crate) fn start() {
    let (_, kinds) = classes();
    let _ = place_plan();
    let before = gpu_class();
    let asked = match std::env::var("LARP_GPU_CLASS").as_deref().map(str::trim) {
        Ok("above") => Some(("above normal", 3)),
        Ok("high") => Some(("high", 4)),
        Ok("" | "0" | "normal") | Err(_) => None,
        Ok(other) => {
            tracing::warn!("LARP_GPU_CLASS={other}: not known (above, high); nothing asked");
            None
        }
    };
    let said = match asked {
        // SAFETY: this process's pseudo handle and a class of the documented list.
        Some((name, _)) if crate::host::on_wine() => {
            format!("; asked for {name} (LARP_GPU_CLASS): not available under Wine, nothing asked")
        }
        Some((name, class)) => match unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class) } {
            0 => format!("; asked for {name} (LARP_GPU_CLASS): taken, now {}", class_name(gpu_class())),
            status => format!("; asked for {name} (LARP_GPU_CLASS): refused (status {status:#x}), still {}", class_name(gpu_class())),
        },
        None => String::new(),
    };
    tracing::info!(
        "bandaid window (front): the card scheduler's class of the process at the start: {}{said}; host queues' priority {} \
         (LARP_GPU_PRIORITY); the host's processors have {kinds} efficiency class(es)",
        class_name(before),
        queue_priority(),
    );
}

/// Asked by [`line`], answered at the next present ([`presented`]): how DXGI says the frames reach the screen.
static ASK_MODE: AtomicBool = AtomicBool::new(true);
/// The answer: the composition mode (0 composed, 1 overlay, 2 none, 3 composition failure), -1 not asked yet,
/// -2 the swap chain has no such interface, -3 the call failed ([`MODE_ERROR`]).
static MODE: AtomicI32 = AtomicI32::new(-1);
static MODE_ERROR: AtomicI32 = AtomicI32::new(0);

/// Right after the swap chain's present (the presenting thread): answers [`ASK_MODE`], once a line.
pub(crate) fn presented(swap_chain: &IDXGISwapChain3) {
    if !ASK_MODE.swap(false, Relaxed) {
        return;
    }
    let Ok(media) = swap_chain.cast::<IDXGISwapChainMedia>() else {
        MODE.store(-2, Relaxed);
        return;
    };
    let mut stats = DXGI_FRAME_STATISTICS_MEDIA::default();
    // SAFETY: a live swap chain and a place for the answer.
    match unsafe { media.GetFrameStatisticsMedia(&mut stats) } {
        Ok(()) => MODE.store(stats.CompositionMode.0, Relaxed),
        Err(e) => {
            MODE_ERROR.store(e.code().0, Relaxed);
            MODE.store(-3, Relaxed);
        }
    }
}

/// The line with the frame line (every five seconds), over the frames since the last.
pub(crate) fn line() {
    let [all, front, small] = [0, 1, 2].map(|i| FRAMES[i].swap(0, Relaxed));
    if all == 0 {
        return;
    }
    let (_, kinds) = classes();
    let places = if *kinds < 2 {
        "one class of processors on this host".to_owned()
    } else {
        let said: Vec<String> = WHERE
            .iter()
            .zip(KINDS)
            .map(|(w, kind)| {
                let (asks, lower) = (w[0].swap(0, Relaxed), w[1].swap(0, Relaxed));
                if asks == 0 { format!("{kind} none") } else { format!("{kind} {:.0}% of {asks}", lower as f64 * 100.0 / asks as f64) }
            })
            .collect();
        said.join(", ")
    };
    let mode = match MODE.load(Relaxed) {
        0 => "composed by the desktop".to_owned(),
        1 => "on an overlay plane".to_owned(),
        2 => "none".to_owned(),
        3 => "composition failure".to_owned(),
        -1 => "not asked yet".to_owned(),
        -2 => "not told (this swap chain has no IDXGISwapChainMedia)".to_owned(),
        -3 => format!("not told (the call failed, {:#x})", MODE_ERROR.load(Relaxed)),
        other => format!("{other}"),
    };
    ASK_MODE.store(true, Relaxed);
    let placed = PLACED.iter().map(|p| p.load(Relaxed)).collect::<Vec<_>>();
    let places = if yield_on() {
        format!("{places}; LARP_YIELD threads given way {} (refused {})", YIELDED[0].load(Relaxed), YIELDED[1].load(Relaxed))
    } else {
        places
    };
    let places = if XLATE_PRIO.load(Relaxed) != 0 {
        format!("{places}; translating threads raised for an execute's wait {} times since the last line", BOOSTS.swap(0, Relaxed))
    } else {
        places
    };
    let places = if placed.iter().any(|&p| p != 0) {
        format!(
            "{places}; LARP_PLACE threads preferred {} (refused {}), priority raised {} (refused {})",
            placed[0], placed[1], placed[2], placed[3]
        )
    } else {
        places
    };
    let places = format!("{places}{}", smt_said());
    tracing::info!(
        "bandaid window (front): the game's window was the foreground window at {:.0}% of {all} presents (now {}{}); \
         asks that found the thread on a processor of a lower efficiency class: {places}; the card scheduler's class of the \
         process: {}; the frames as DXGI tells: {mode}",
        f64::from(front) * 100.0 / f64::from(all),
        if WAS.load(Relaxed) == 1 { "in front" } else { "behind" },
        if small != 0 { ", minimized" } else { "" },
        class_name(gpu_class()),
    );
}

// ---------------------------------------------------------------- bandaid: LARP_BURN (measuring only)
//
// `LARP_BURN=<threads>:<ms>:<fast|slow|any>:<normal|below|title>` (off by default): that many threads of the layer's
// each spin that many ms of processor after every present (woken by it, then asleep until the next), preferring the
// named efficiency class by CPU sets (`any`: no preference) at the named priority (`title`: the title's top worker
// level, [`title_level`]). Work that nothing waits for, added on purpose: what a frame costs per ms of processor
// added, by where and at which priority it runs. Said at the start; the spins done are counted on a line every 5 s.

/// (threads, ms, class 0 any / 1 fast / 2 slow, priority mode 0 normal / 1 below / 2 title), parsed once.
fn burn_plan() -> Option<(usize, u64, u8, u8)> {
    static PLAN: OnceLock<Option<(usize, u64, u8, u8)>> = OnceLock::new();
    *PLAN.get_or_init(|| {
        let v = std::env::var("LARP_BURN").ok()?;
        let parts: Vec<&str> = v.split(':').map(str::trim).collect();
        let [n, ms, class, prio] = parts.as_slice() else {
            tracing::warn!("LARP_BURN={v}: not <threads>:<ms>:<fast|slow|any>:<normal|below|title>; nothing burnt");
            return None;
        };
        let (Ok(n), Ok(ms)) = (n.parse::<usize>(), ms.parse::<u64>()) else { return None };
        let class = match *class { "fast" => 1, "slow" => 2, _ => 0 };
        let prio = match *prio { "below" => 1, "title" => 2, _ => 0 };
        tracing::info!(threads = n, ms, class = ["any", "fast", "slow"][class as usize], prio = ["normal", "below", "title"][prio as usize],
            "bandaid: threads that spin after every present, a measuring load (LARP_BURN)");
        Some((n.min(32), ms.min(200), class, prio))
    })
}

/// Presents so far, for the burning threads; and the spins they did.
static BURN_GEN: (std::sync::Mutex<u64>, std::sync::Condvar) = (std::sync::Mutex::new(0), std::sync::Condvar::new());
static BURNT: AtomicU64 = AtomicU64::new(0);

fn burn_presented() {
    let Some((n, ms, class, prio)) = burn_plan() else { return };
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        for i in 0..n {
            let _ = std::thread::Builder::new().name(format!("larp-burn-{i}")).spawn(move || {
                let ids = match class {
                    1 => highest_sets().clone(),
                    2 => lowest_sets().clone(),
                    _ => Vec::new(),
                };
                // SAFETY: this thread's pseudo handle, ids the host listed, documented priorities.
                unsafe {
                    if !ids.is_empty() {
                        SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32);
                    }
                }
                let mut seen = 0u64;
                let mut said = std::time::Instant::now();
                loop {
                    let level = match prio {
                        1 => -1,
                        2 => title_level_cached(),
                        _ => 0,
                    };
                    // SAFETY: as above.
                    unsafe { SetThreadPriority(GetCurrentThread(), level) };
                    {
                        let mut g = BURN_GEN.0.lock().unwrap_or_else(|e| e.into_inner());
                        while *g == seen {
                            g = BURN_GEN.1.wait(g).unwrap_or_else(|e| e.into_inner());
                        }
                        seen = *g;
                    }
                    let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
                    let mut x = 0u64;
                    while std::time::Instant::now() < until {
                        for k in 0..1000u64 {
                            x = x.wrapping_mul(6364136223846793005).wrapping_add(k);
                        }
                        std::hint::black_box(x);
                    }
                    BURNT.fetch_add(1, Relaxed);
                    if i == 0 && said.elapsed().as_secs() >= 5 {
                        said = std::time::Instant::now();
                        tracing::info!(spins = BURNT.swap(0, Relaxed), level, "bandaid burn (LARP_BURN): spins in the last 5 s, all threads");
                    }
                }
            });
        }
    });
    let mut g = BURN_GEN.0.lock().unwrap_or_else(|e| e.into_inner());
    *g += 1;
    drop(g);
    BURN_GEN.1.notify_all();
}
