//! Привязка em-pager к Windows/WHP: C ABI для прокси WinHvPlatform.dll, VEH для обращений самого VMM,
//! фоновый компактор с бюджетом проб по доле возвратов и журнал с реальными счётчиками памяти процесса.
//! Переменные окружения: EM_PAGER_CLUSTER (страниц в кластере, 16), EM_PAGER_IDLE_MS (2000),
//! EM_PAGER_MIN_MIB (64), EM_PAGER_GHOST (0/1), EM_PAGER_GHOST_MIB (64), EM_PAGER_CODEC (xpress|lz4),
//! EM_PAGER_DEDUP (1), EM_PAGER_DELTA (0), EM_PAGER_SKETCH (1), EM_PAGER_PREFETCH (8 — co-access prefetch),
//! EM_PAGER_COACCESS_MS (50), EM_PAGER_START_DELAY_S (60), EM_PAGER_TARGET_HITS (20),
//! EM_PAGER_LOG (em-pager.log).

use crate::{Cfg, Cl, Core, Ops};
use em_cas::{CasStore, Config};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

const MEM_COMMIT: u32 = 0x1000;
const MEM_DECOMMIT: u32 = 0x4000;
const PAGE_READONLY: u32 = 0x02;
const PAGE_READWRITE: u32 = 0x04;
const WHV_READ: u32 = 1;
const WHV_WRITE: u32 = 2;
const WHV_EXEC: u32 = 4;

extern "system" {
    fn VirtualAlloc(a: *mut u8, s: usize, t: u32, p: u32) -> *mut u8;
    fn VirtualFree(a: *mut u8, s: usize, t: u32) -> i32;
    fn VirtualProtect(a: *mut u8, s: usize, p: u32, old: *mut u32) -> i32;
    fn GetTickCount64() -> u64;
    fn CreateEventW(attrs: *mut u8, manual: i32, initial: i32, name: *const u16) -> isize;
    fn WaitForSingleObject(h: isize, ms: u32) -> u32;
    fn QueryPerformanceCounter(c: *mut i64) -> i32;
    fn QueryPerformanceFrequency(f: *mut i64) -> i32;
    fn AddVectoredExceptionHandler(first: u32, h: usize) -> *mut core::ffi::c_void;
    fn GetCurrentProcess() -> isize;
    fn K32GetProcessMemoryInfo(h: isize, p: *mut Pmc, cb: u32) -> i32;
    fn GetCurrentThreadId() -> u32;
    fn GetThreadId(h: isize) -> u32;
    fn SuspendThread(h: isize) -> u32;
    fn ResumeThread(h: isize) -> u32;
    fn GetThreadContext(h: isize, ctx: *mut Ctx) -> i32;
    fn CloseHandle(h: isize) -> i32;
    fn SetUnhandledExceptionFilter(f: usize) -> usize;
    fn GetModuleHandleExW(flags: u32, addr: *const u16, out: *mut usize) -> i32;
    fn GetModuleFileNameW(m: usize, buf: *mut u16, n: u32) -> u32;
    fn GetModuleHandleW(name: *const u16) -> usize;
    fn GetProcAddress(m: usize, name: *const u8) -> usize;
    fn CreateFileMappingW(file: isize, attrs: *mut u8, prot: u32, hi: u32, lo: u32, name: *const u16) -> isize;
    fn MapViewOfFile(h: isize, access: u32, hi: u32, lo: u32, n: usize) -> *mut u8;
    fn UnmapViewOfFile(a: *mut u8) -> i32;
}

#[link(name = "ntdll")]
extern "system" {
    fn NtGetNextThread(process: isize, thread: isize, access: u32, attrs: u32, flags: u32, out: *mut isize) -> i32;
}

#[repr(C, align(16))]
struct Ctx([u8; 1232]); // CONTEXT x64

/// Остановленные на время восстановления потоки. Ёмкость выделена заранее: в окне остановки нельзя
/// выделять память (остановленный поток может держать замок кучи).
struct Frozen {
    handles: Vec<isize>,
}

// ---------- vCPU в госте не останавливаются при восстановлении ----------
// Раньше freeze() останавливал ВСЕ потоки, включая vCPU внутри WHvRunVirtualProcessor: каждая остановка выбивала
// их из гостя, и при ~100 восстановлениях в секунду гость целиком стоял ~20 % времени (Edge «зависал»).
// vCPU, который сейчас исполняет гостя, к памяти хоста не обращается: кластер, который восстанавливается, у гостя
// не отображён. Опасен только его выход в код VMM — поэтому на выходе из WHvRunVirtualProcessor поток ждёт, пока
// идёт восстановление (протокол Деккера: восстановитель пишет RESTORING и читает in_guest, vCPU пишет in_guest и
// читает RESTORING; при SeqCst хотя бы один видит запись другого).
const VCPU_SLOTS: usize = 64;
static VCPU_TID: [AtomicU64; VCPU_SLOTS] = [const { AtomicU64::new(0) }; VCPU_SLOTS];
static VCPU_IN_GUEST: [AtomicBool; VCPU_SLOTS] = [const { AtomicBool::new(false) }; VCPU_SLOTS];
static RESTORING: AtomicBool = AtomicBool::new(false);
thread_local! { static VCPU_SLOT: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) }; }

fn vcpu_slot() -> Option<usize> {
    let s = VCPU_SLOT.with(|s| s.get());
    if s != usize::MAX {
        return (s < VCPU_SLOTS).then_some(s);
    }
    let tid = unsafe { GetCurrentThreadId() } as u64;
    for i in 0..VCPU_SLOTS {
        if VCPU_TID[i].compare_exchange(0, tid, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            VCPU_SLOT.with(|s| s.set(i));
            return Some(i);
        }
    }
    VCPU_SLOT.with(|s| s.set(VCPU_SLOTS)); // мест нет: этот поток останавливается как обычный
    None
}

/// Перед WHvRunVirtualProcessor: поток исполняет гостя, останавливать его при восстановлении не нужно.
pub extern "C" fn em_pager_vcpu_enter() {
    if let Some(i) = vcpu_slot() {
        VCPU_IN_GUEST[i].store(true, Ordering::SeqCst);
    }
}

/// После WHvRunVirtualProcessor, до любого кода VMM: дождаться конца идущего восстановления.
pub extern "C" fn em_pager_vcpu_leave() {
    if let Some(i) = vcpu_slot() {
        VCPU_IN_GUEST[i].store(false, Ordering::SeqCst);
        let mut n = 0u32;
        while RESTORING.load(Ordering::SeqCst) {
            n += 1;
            if n < 256 { std::hint::spin_loop() } else { std::thread::yield_now() }
        }
    }
}

fn in_guest(tid: u32) -> bool {
    (0..VCPU_SLOTS).any(|i| VCPU_TID[i].load(Ordering::SeqCst) == tid as u64 && VCPU_IN_GUEST[i].load(Ordering::SeqCst))
}

impl Frozen {
    fn freeze(&mut self) {
        RESTORING.store(true, Ordering::SeqCst);
        const ACCESS: u32 = 0x0002 | 0x0008 | 0x0800; // SUSPEND_RESUME | GET_CONTEXT | QUERY_LIMITED_INFORMATION
        let me = unsafe { GetCurrentThreadId() };
        let mut cur: isize = 0;
        loop {
            let mut next: isize = 0;
            let st = unsafe { NtGetNextThread(GetCurrentProcess(), cur, ACCESS, 0, 0, &mut next) };
            if cur != 0 && !self.handles.contains(&cur) {
                unsafe { CloseHandle(cur) };
            }
            if st < 0 {
                break;
            }
            cur = next;
            let tid = unsafe { GetThreadId(next) };
            if tid == me || self.handles.len() == self.handles.capacity() || in_guest(tid) {
                continue;
            }
            if unsafe { SuspendThread(next) } != u32::MAX {
                // SuspendThread асинхронна: GetThreadContext возвращается, только когда поток действительно стоит
                let mut c = Ctx([0; 1232]);
                c.0[48..52].copy_from_slice(&0x0010_0001u32.to_le_bytes()); // ContextFlags = CONTEXT_CONTROL
                unsafe { GetThreadContext(next, &mut c) };
                self.handles.push(next);
            }
        }
    }
    fn thaw(&mut self) {
        for &h in &self.handles {
            unsafe {
                ResumeThread(h);
                CloseHandle(h);
            }
        }
        self.handles.clear();
        RESTORING.store(false, Ordering::SeqCst);
    }
}

#[repr(C)]
#[derive(Default)]
struct Pmc { cb: u32, faults: u32, peak_ws: usize, ws: usize, qpp: usize, qp: usize, qnpp: usize, qnp: usize, pagefile: usize, peak_pagefile: usize, private: usize }

/// (приватная память МиБ, рабочий набор МиБ) этого процесса по счётчикам Windows.
pub fn proc_mem() -> (f64, f64) {
    let mut p = Pmc { cb: std::mem::size_of::<Pmc>() as u32, ..Default::default() };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut p, p.cb) };
    (p.private as f64 / 1048576.0, p.ws as f64 / 1048576.0)
}

fn now_ms() -> u64 {
    unsafe { GetTickCount64() }
}

type MapFn = unsafe extern "system" fn(part: usize, src: *mut u8, gpa: u64, size: u64, flags: u32) -> i32;
type UnmapFn = unsafe extern "system" fn(part: usize, gpa: u64, size: u64) -> i32;

enum Hv {
    Whp { part: usize, map: MapFn, unmap: UnmapFn },
    /// Модель гипервизора для стенда без WHP: битовая карта отображённых гостевых страниц.
    Sim { mapped: Vec<AtomicU64>, gpa0: u64 },
}

pub struct WinOps {
    hv: Hv,
    frozen: Mutex<Frozen>,
}

impl WinOps {
    fn sim_bit(&self, gpa: u64) -> Option<(usize, u64)> {
        if let Hv::Sim { mapped, gpa0 } = &self.hv {
            if gpa < *gpa0 {
                return None;
            }
            let p = ((gpa - gpa0) / 4096) as usize;
            return (p / 64 < mapped.len()).then_some((p / 64, 1u64 << (p % 64)));
        }
        None
    }
    fn sim_set(&self, gpa: u64, len: usize, on: bool) {
        if let Hv::Sim { mapped, .. } = &self.hv {
            for k in 0..len / 4096 {
                if let Some((w, b)) = self.sim_bit(gpa + (k * 4096) as u64) {
                    if on { mapped[w].fetch_or(b, Ordering::SeqCst); } else { mapped[w].fetch_and(!b, Ordering::SeqCst); }
                }
            }
        }
    }
}

impl Ops for WinOps {
    fn map(&self, gpa: u64, hva: *mut u8, len: usize, write: bool) -> bool {
        match &self.hv {
            Hv::Whp { part, map, .. } => {
                let fl = WHV_READ | WHV_EXEC | if write { WHV_WRITE } else { 0 };
                let hr = unsafe { map(*part, hva, gpa, len as u64, fl) };
                if hr < 0 {
                    MAP_FAILS.fetch_add(1, Ordering::Relaxed);
                    LAST_MAP_HR.store(hr as u32, Ordering::Relaxed);
                }
                hr >= 0
            }
            Hv::Sim { mapped, .. } => {
                // как настоящий WHP: отображение уже отображённого диапазона — ошибка
                for k in 0..len / 4096 {
                    if let Some((wi, b)) = self.sim_bit(gpa + (k * 4096) as u64) {
                        if mapped[wi].load(Ordering::SeqCst) & b != 0 {
                            return false;
                        }
                    }
                }
                self.sim_set(gpa, len, true);
                true
            }
        }
    }
    fn unmap(&self, gpa: u64, len: usize) -> bool {
        match &self.hv {
            Hv::Whp { part, unmap, .. } => {
                let hr = unsafe { unmap(*part, gpa, len as u64) };
                if hr < 0 {
                    UNMAP_FAILS.fetch_add(1, Ordering::Relaxed);
                    LAST_UNMAP_HR.store(hr as u32, Ordering::Relaxed);
                }
                hr >= 0
            }
            Hv::Sim { .. } => {
                self.sim_set(gpa, len, false);
                true
            }
        }
    }
    fn commit(&self, hva: *mut u8, len: usize) -> bool {
        if ph_owns(hva as usize) {
            // RAM на placeholder'ах: «коммит» — новая пустая секция на месте каждого placeholder'а (нули, как у
            // VirtualAlloc). Обычный путь восстановления сюда не идёт — он подставляет уже заполненную секцию.
            return (0..len / PH_GRAN).all(|k| ph_new_view(unsafe { hva.add(k * PH_GRAN) }, None));
        }
        unsafe { !VirtualAlloc(hva, len, MEM_COMMIT, PAGE_READWRITE).is_null() }
    }
    fn decommit(&self, hva: *mut u8, len: usize) {
        if ph_owns(hva as usize) {
            // снять секцию, оставить placeholder: последняя ссылка на секцию — память возвращается ОС
            if let Some(api) = ph_api() {
                for k in 0..len / PH_GRAN {
                    unsafe { (api.uv2)(GetCurrentProcess(), hva.add(k * PH_GRAN), MEM_PRESERVE_PLACEHOLDER) };
                }
            }
            return;
        }
        unsafe { VirtualFree(hva, len, MEM_DECOMMIT) };
    }
    fn can_atomic_fill(&self, hva: *mut u8, len: usize) -> bool {
        len == PH_GRAN && ph_owns(hva as usize)
    }
    fn atomic_fill(&self, hva: *mut u8, data: &[u8]) -> Option<bool> {
        if data.len() != PH_GRAN || !ph_owns(hva as usize) {
            return None;
        }
        Some(ph_new_view(hva, Some(data)))
    }
    fn protect_ro(&self, hva: *mut u8, len: usize) {
        let mut o = 0;
        unsafe { VirtualProtect(hva, len, PAGE_READONLY, &mut o) };
    }
    fn protect_rw(&self, hva: *mut u8, len: usize) {
        let mut o = 0;
        unsafe { VirtualProtect(hva, len, PAGE_READWRITE, &mut o) };
    }
    fn freeze(&self) {
        self.frozen.lock().unwrap().freeze();
    }
    fn thaw(&self) {
        self.frozen.lock().unwrap().thaw();
    }
}

pub struct Pager {
    core: Mutex<Core>,
    ops: WinOps,
    // фильтр для VEH без замка: hva управляемых диапазонов
    hva_lo: [AtomicUsize; 16],
    hva_hi: [AtomicUsize; 16],
    stop: AtomicBool,
    start_ms: u64,
    log: Mutex<Option<std::fs::File>>,
    qpf: i64,
}

static PAGER: OnceLock<Pager> = OnceLock::new();

/// Ошибки WHvMapGpaRange/WHvUnmapGpaRange пейджера (в строку журнала) и сколько подробных записей уже сделано.
static MAP_FAILS: AtomicU64 = AtomicU64::new(0);
static LAST_MAP_HR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static UNMAP_FAILS: AtomicU64 = AtomicU64::new(0);
static LAST_UNMAP_HR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static EXIT_NOTES: AtomicU64 = AtomicU64::new(0);

/// Сколько vCPU/VEH-потоков ждут замок пейджера. Замок не честный: компактор, который берёт его тысячи раз
/// подряд на короткие операции, иначе «перехватывает» его у ждущего vCPU на десятки миллисекунд.
static WAITERS: AtomicUsize = AtomicUsize::new(0);

fn lock_urgent(p: &Pager) -> std::sync::MutexGuard<'_, Core> {
    WAITERS.fetch_add(1, Ordering::SeqCst);
    let c = p.core.lock().unwrap();
    WAITERS.fetch_sub(1, Ordering::SeqCst);
    c
}

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

fn make_core() -> Core {
    let cfg = Cfg {
        cluster_pages: env_u64("EM_PAGER_CLUSTER", 16).clamp(1, 256) as usize,
        idle_ms: env_u64("EM_PAGER_IDLE_MS", 2000),
        min_range_bytes: env_u64("EM_PAGER_MIN_MIB", 64) << 20,
        keep_ghost: env_u64("EM_PAGER_GHOST", 0) == 1,
        prefetch_depth: env_u64("EM_PAGER_PREFETCH", 8).min(64) as usize,
        coaccess_ms: env_u64("EM_PAGER_COACCESS_MS", 50),
    };
    let name = std::env::var("EM_PAGER_CODEC").unwrap_or_else(|_| "xpress".into());
    let cc = Config {
        dedup: env_u64("EM_PAGER_DEDUP", 1) == 1,
        // Gate 0 на настоящей памяти: XOR-delta ни разу не окупила свой индекс — по умолчанию выключена
        delta: env_u64("EM_PAGER_DELTA", 0) == 1,
        sketch_features: env_u64("EM_PAGER_SKETCH", 1).clamp(1, 3) as usize,
        ..Config::default()
    };
    // auto: холодные кластеры — XPRESS (плотнее), тёплые (уже возвращавшиеся) — LZ4 (быстрее распаковка)
    let cas = if name == "auto" {
        CasStore::with_alt(em_cas::by_name("xpress"), em_cas::by_name("lz4"), cc)
    } else {
        CasStore::new(em_cas::by_name(&name), cc)
    };
    Core::new(cfg, cas)
}

fn init(hv: Hv) -> i32 {
    let mut f = 0i64;
    unsafe { QueryPerformanceFrequency(&mut f) };
    let log = std::env::var("EM_PAGER_LOG").unwrap_or_else(|_| "em-pager.log".into());
    let file = std::fs::OpenOptions::new().create(true).append(true).open(log).ok();
    let p = Pager {
        core: Mutex::new(make_core()),
        ops: WinOps { hv, frozen: Mutex::new(Frozen { handles: Vec::with_capacity(4096) }) },
        hva_lo: [const { AtomicUsize::new(0) }; 16],
        hva_hi: [const { AtomicUsize::new(0) }; 16],
        stop: AtomicBool::new(false),
        start_ms: now_ms(),
        log: Mutex::new(file),
        qpf: f.max(1),
    };
    if PAGER.set(p).is_err() {
        return -1;
    }
    unsafe { AddVectoredExceptionHandler(1, veh as *const () as usize) };
    // Падение процесса VMM (необработанное исключение, panic пейджера) — строка в журнал: иначе после краша QEMU
    // в журнале пейджера нет ничего, кроме последней строки статистики.
    unsafe { PREV_FILTER.store(SetUnhandledExceptionFilter(crash_filter as *const () as usize), Ordering::SeqCst) };
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(p) = PAGER.get() {
            p.logln_try(&format!("EM_PAGER PANIC {info}"));
        }
        prev_hook(info);
    }));
    let pg = PAGER.get().unwrap();
    let (cfg, codec) = {
        let c = pg.core.lock().unwrap();
        (c.cfg, c.cas.codec_name())
    };
    pg.logln(&format!("EM_PAGER start cfg={cfg:?} codec={codec} placeholder_ram_mib={} placeholder_api={}", PH_BYTES.load(Ordering::Relaxed) >> 20, ph_api().is_some()));
    std::thread::Builder::new().name("em-pager-compactor".into()).spawn(compactor).ok();
    std::thread::Builder::new().name("em-pager-presence".into()).spawn(presence).ok();
    0
}

impl Pager {
    fn qpc(&self) -> i64 {
        let mut t = 0i64;
        unsafe { QueryPerformanceCounter(&mut t) };
        t
    }
    /// Операция под замком пейджера с учётом времени удержания (вид op из HOLD_NAMES).
    fn with_core<R>(&self, op: usize, f: impl FnOnce(&mut Core) -> R) -> R {
        // фоновая работа уступает замок срочным (exit vCPU, VEH): не больше ~2 мс ожидания на операцию
        for i in 0..64 {
            if WAITERS.load(Ordering::SeqCst) == 0 {
                break;
            }
            if i < 32 {
                std::hint::spin_loop();
            } else {
                std::thread::sleep(std::time::Duration::from_micros(50));
            }
        }
        let mut c = self.core.lock().unwrap();
        let t0 = self.qpc();
        let r = f(&mut c);
        let us = self.us_since(t0);
        c.record_hold_us(op, us);
        r
    }
    /// Для пути падения: не ждать замок журнала (его может держать упавший поток).
    fn logln_try(&self, s: &str) {
        if let Ok(mut g) = self.log.try_lock() {
            if let Some(f) = g.as_mut() {
                let _ = writeln!(f, "{s}");
                let _ = f.flush();
            }
        }
    }
    fn logln(&self, s: &str) {
        if let Some(f) = self.log.lock().unwrap().as_mut() {
            let _ = writeln!(f, "{s}");
            let _ = f.flush();
        }
    }
    fn us_since(&self, t0: i64) -> u64 {
        let mut t = 0i64;
        unsafe { QueryPerformanceCounter(&mut t) };
        ((t - t0) as u128 * 1_000_000 / self.qpf as u128) as u64
    }
    fn refresh_filter(&self, core: &Core) {
        let mut it = core.ranges.iter().filter(|r| r.managed);
        for i in 0..16 {
            let (lo, hi) = it.next().map(|r| (r.hva, r.hva + r.bytes as usize)).unwrap_or((0, 0));
            self.hva_lo[i].store(lo, Ordering::SeqCst);
            self.hva_hi[i].store(hi, Ordering::SeqCst);
        }
    }
    fn fail_closed(&self, what: &str) -> ! {
        self.logln(&format!("EM_PAGER FATAL {what}: страницу нельзя восстановить без потерь — процесс остановлен, чтобы не испортить память гостя"));
        std::process::abort();
    }
}

// ------------------------------ C ABI ------------------------------

/// partition — WHV_PARTITION_HANDLE; map/unmap — настоящие WHvMapGpaRange/WHvUnmapGpaRange.
pub extern "C" fn em_pager_init(partition: usize, map: usize, unmap: usize) -> i32 {
    if partition == 0 || map == 0 || unmap == 0 {
        return -1;
    }
    let hv = Hv::Whp { part: partition, map: unsafe { std::mem::transmute::<usize, MapFn>(map) }, unmap: unsafe { std::mem::transmute::<usize, UnmapFn>(unmap) } };
    init(hv)
}

pub extern "C" fn em_pager_add_ram(gpa: u64, hva: *mut u8, size: u64, writable: i32) {
    let Some(p) = PAGER.get() else { return };
    let mut c = p.core.lock().unwrap();
    let ok = c.add_range(gpa, hva, size, writable != 0);
    p.refresh_filter(&c);
    drop(c);
    p.logln(&format!("EM_PAGER add_ram gpa={gpa:#x} size_mib={} managed={ok}", size >> 20));
}

pub extern "C" fn em_pager_del_ram(gpa: u64, size: u64) {
    let Some(p) = PAGER.get() else { return };
    let mut c = p.core.lock().unwrap();
    if c.del_range(gpa, size, &p.ops).is_err() {
        p.fail_closed("del_ram restore");
    }
    p.refresh_filter(&c);
    drop(c);
    p.logln(&format!("EM_PAGER del_ram gpa={gpa:#x} size_mib={}", size >> 20));
}

/// Буфер ввода-вывода VMM в памяти гостя: вернуть и закрепить кластеры до ReadFile/WriteFile (ядро не вызывает VEH).
pub extern "C" fn em_pager_prepare_io(addr: usize, len: usize) {
    let Some(p) = PAGER.get() else { return };
    if len == 0 || !(0..16).any(|i| addr < p.hva_hi[i].load(Ordering::Acquire) && addr + len > p.hva_lo[i].load(Ordering::Acquire)) {
        return;
    }
    let mut since = None;
    loop {
        let mut c = lock_urgent(p);
        match c.prepare_io(addr, len, now_ms(), &p.ops) {
            Ok(_) => return,
            Err(em_cas::CasError::NoMemory) => {
                drop(c);
                if !wait_for_memory(p, "io", &mut since) {
                    p.fail_closed("io buffer restore NoMemory");
                }
            }
            Err(e) => p.fail_closed(&format!("io buffer restore {e:?}")),
        }
    }
}

thread_local! { static NOMEM_SINCE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) }; }
thread_local! { static LAST_EXIT: std::cell::Cell<(u64, u32)> = const { std::cell::Cell::new((u64::MAX, 0)) }; }

/// Memory-access exit vCPU. 1 — наш кластер обработан (повторить инструкцию), 0 — не наш (MMIO для VMM).
/// `access_info` — WHV_MEMORY_ACCESS_INFO целиком (биты 0-1 — тип доступа, бит 2 — GpaUnmapped).
pub extern "C" fn em_pager_mem_exit(gpa: u64, access_info: u32) -> i32 {
    let Some(p) = PAGER.get() else { return 0 };
    let mut t0 = 0i64;
    unsafe { QueryPerformanceCounter(&mut t0) };
    let mut c = lock_urgent(p);
    let Some((ri, cl)) = c.find_gpa(gpa) else { return 0 };
    if access_info & 4 == 0 {
        // exit по RAM пейджера, хотя отображение есть (GpaUnmapped=0): обновить отображение кластера и повторить
        let st = c.ranges[ri].st[cl];
        if EXIT_NOTES.fetch_add(1, Ordering::Relaxed) < 64 {
            p.logln(&format!("EM_PAGER exit_mapped gpa={gpa:#x} access_info={access_info:#x} state={st:?}"));
        }
        if st == Cl::Resident {
            let remapped = c.remap_cl(ri, cl, &p.ops);
            drop(c);
            return if remapped { exit_retry(p, gpa) } else { p.fail_closed("remap after mapped-gpa exit") };
        }
    }
    let was_evicted = c.ranges[ri].st[cl] == Cl::Evicted;
    if was_evicted {
        let wait = p.us_since(t0);
        c.record_wait_us(wait);
    }
    let th = p.qpc();
    // Все vCPU — один поток обучения co-access (гость один, его обращения связаны между vCPU),
    // обращения самого VMM через VEH — отдельные потоки по id (это эмуляция устройств, у неё свой порядок).
    let (mut ri, mut cl) = (ri, cl);
    let mut since = None;
    let res = loop {
        match c.on_exit(ri, cl, now_ms(), 0, &p.ops) {
            Err(em_cas::CasError::NoMemory) => {
                drop(c);
                if !wait_for_memory(p, "exit", &mut since) {
                    p.fail_closed("exit restore NoMemory");
                }
                c = lock_urgent(p);
                // пока замок был отпущен, диапазоны могли поменяться
                let Some(f) = c.find_gpa(gpa) else { return exit_retry(p, gpa) };
                (ri, cl) = f;
            }
            r => break r,
        }
    };
    let hold = p.us_since(th);
    c.record_hold_us(0, hold);
    match res {
        Ok(true) => {
            if was_evicted {
                let us = p.us_since(t0);
                c.record_restore_us(us);
            }
            drop(c);
            exit_retry(p, gpa)
        }
        Ok(false) => {
            // отобразить не удалось даже после повторов: в VMM этот exit отдавать нельзя (принял бы за MMIO).
            // Повторяем инструкцию гостя — следующий exit попробует снова; бесконечный цикл ловит exit_retry.
            let st = c.ranges[ri].st[cl];
            drop(c);
            if EXIT_NOTES.fetch_add(1, Ordering::Relaxed) < 64 {
                p.logln(&format!(
                    "EM_PAGER map_failed gpa={gpa:#x} state={st:?} map_fails={} last_map_hr={:#010x} unmap_fails={} last_unmap_hr={:#010x}",
                    MAP_FAILS.load(Ordering::Relaxed), LAST_MAP_HR.load(Ordering::Relaxed), UNMAP_FAILS.load(Ordering::Relaxed), LAST_UNMAP_HR.load(Ordering::Relaxed)
                ));
            }
            exit_retry(p, gpa)
        }
        Err(e) => p.fail_closed(&format!("exit restore {e:?}")),
    }
}

/// Нехватка памяти ОС при восстановлении (VirtualAlloc MEM_COMMIT отказал: исчерпан лимит выделения системы —
/// например, параллельно другой процесс занял много памяти). Это временно и без потерь: байты кластера остались в
/// хранилище. Поток ждёт (замок пейджера отпущен) и повторяет до 120 с; FATAL — только если память так и не нашлась.
const NOMEM_WAIT_MS: u64 = 120_000;
static NOMEM_WAITS: AtomicU64 = AtomicU64::new(0);

fn wait_for_memory(p: &Pager, what: &str, since: &mut Option<u64>) -> bool {
    let now = now_ms();
    let t0 = *since.get_or_insert(now);
    if now - t0 > NOMEM_WAIT_MS {
        return false;
    }
    if now == t0 && NOMEM_WAITS.fetch_add(1, Ordering::Relaxed) < 32 {
        p.logln(&format!("EM_PAGER nomem {what}: ОС не дала память под восстановление, жду и повторяю (до {} с)", NOMEM_WAIT_MS / 1000));
    }
    std::thread::sleep(std::time::Duration::from_millis(20));
    true
}

/// Повторить инструкцию гостя (1). Страховка от бесконечного цикла exit'ов по одному адресу.
fn exit_retry(p: &Pager, gpa: u64) -> i32 {
    let looping = LAST_EXIT.with(|l| {
        let (g, n) = l.get();
        let n = if g == gpa >> 12 { n + 1 } else { 0 };
        l.set((gpa >> 12, n));
        n > 100_000
    });
    if looping {
        p.logln(&format!(
            "EM_PAGER loop gpa={gpa:#x} map_fails={} last_map_hr={:#010x} unmap_fails={} last_unmap_hr={:#010x}",
            MAP_FAILS.load(Ordering::Relaxed), LAST_MAP_HR.load(Ordering::Relaxed), UNMAP_FAILS.load(Ordering::Relaxed), LAST_UNMAP_HR.load(Ordering::Relaxed)
        ));
        p.fail_closed("exit loop on one gpa");
    }
    1
}

// ------------------------------ стенд без WHP ------------------------------

/// Пейджер с моделью гипервизора (pager-sim): gpa0 — начало модели, pages — её размер.
pub fn sim_init(gpa0: u64, pages: usize) -> i32 {
    let mapped = (0..(pages + 63) / 64).map(|_| AtomicU64::new(u64::MAX)).collect();
    init(Hv::Sim { mapped, gpa0 })
}

pub fn sim_is_mapped(gpa: u64) -> bool {
    let Some(p) = PAGER.get() else { return true };
    match (p.ops.sim_bit(gpa), &p.ops.hv) {
        (Some((w, b)), Hv::Sim { mapped, .. }) => mapped[w].load(Ordering::SeqCst) & b != 0,
        _ => true,
    }
}

pub fn stop() {
    if let Some(p) = PAGER.get() {
        p.stop.store(true, Ordering::SeqCst);
    }
}

pub fn stats_line() -> String {
    let Some(p) = PAGER.get() else { return String::new() };
    line(p)
}

/// Строка журнала. Под замком только копируются счётчики; квантили и форматирование — после.
fn line(p: &Pager) -> String {
    let (s, cs, clb, meta_b, (rs, wt), holds) = {
        let c = p.core.lock().unwrap();
        let meta_b = c.ranges.iter().map(|r| r.st.len() as u64 * 24 + (r.st.len() * c.cfg.cluster_pages) as u64 * 12).sum::<u64>();
        (c.stats(), c.cas.stats(), (c.cfg.cluster_pages * 4096) as u64, meta_b, c.latency_samples(), c.hold_samples())
    };
    let hold_s: Vec<String> = crate::HOLD_NAMES.iter().zip(&holds).map(|(n, v)| format!("{n}:{}/{}", crate::quantile(v, 0.99), v.iter().max().copied().unwrap_or(0))).collect();
    let evicted_b = s.evicted_cl * clb;
    let store_b = cs.total_bytes();
    let (pv, ws) = proc_mem();
    let q = |f: f64| crate::quantile(&rs, f);
    let qw = |f: f64| crate::quantile(&wt, f);
    let mib = |b: u64| b as f64 / 1048576.0;
    format!(
        "t_s={} guest_mib={} resident_cl={} probing_cl={} evicted_cl={} evicted_mib={:.1} store_mib={:.1} payload_mib={:.1} tables_mib={:.1} saved_mib={:.1} zero_pages={} dedup={} delta={} temporal={} full={} incompressible={} ghost_pages={} probes={} probe_hits={} evictions={} rollbacks={} exit_restores={} host_restores={} io_restores={} prefetched={} prefetch_used={} pf_checks={} pf_check_hits={} pf_active={} pf_vcpu_acc_pct={} restore_p50_us={} restore_p99_us={} lock_wait_p50_us={} lock_wait_p99_us={} crc_failures={} segments_released={} proc_private_mib={:.1} proc_ws_mib={:.1} hold_p99/max_us={} focus={} wakes={} wake_restored={} probes_cancelled={} placeholder_mib={} atomic_restores={}",
        (now_ms() - p.start_ms) / 1000,
        s.guest_bytes >> 20, s.resident_cl, s.probing_cl, s.evicted_cl,
        mib(evicted_b), mib(store_b), mib(cs.payload_bytes), mib(meta_b),
        (evicted_b as f64 - store_b as f64 - meta_b as f64) / 1048576.0,
        s.zero_pages_evicted, cs.put_dedup, cs.put_delta, cs.put_temporal, cs.put_full, cs.put_incompressible, s.ghost_pages,
        s.probes, s.probe_hits, s.evictions, s.evict_rollbacks, s.exit_restores, s.host_restores, s.io_restores, s.prefetched, s.prefetch_used, s.pf_checks, s.pf_check_hits, s.pf_active, s.pf_vcpu_acc_pct, q(0.5), q(0.99), qw(0.5), qw(0.99),
        cs.crc_failures, cs.segments_released, pv, ws, hold_s.join(","), s.focus as u8, s.wakes, s.wake_restored, s.probes_cancelled, PH_BYTES.load(Ordering::Relaxed) >> 20, s.atomic_restores
    ) + &format!(" map_fails={} unmap_fails={}", MAP_FAILS.load(Ordering::Relaxed), UNMAP_FAILS.load(Ordering::Relaxed))
}

// ------------------------------ RAM гостя на placeholder'ах ------------------------------
//
// Прежнее восстановление: VirtualAlloc(MEM_COMMIT) делает страницу доступной (нулевой) сразу, ещё до заполнения,
// поэтому на время «коммит + копирование» останавливались все потоки VMM — это 0,5 мс в среднем и до десятков мс,
// когда поток не останавливается сразу (p99 26 мс, удержание до 76 мс в прогонах на ПК).
// Теперь RAM гостя (большое VirtualAlloc QEMU, перехваченное прокси) — это placeholder'ы по 64 КиБ, в каждом
// отображение своей секции. Вытеснение: секция снимается (UnmapViewOfFile2 + MEM_PRESERVE_PLACEHOLDER), память
// возвращается ОС, адрес недоступен. Восстановление: новая секция заполняется через временное отображение в
// другом месте и подставляется на место placeholder'а одной операцией (MapViewOfFile3 + MEM_REPLACE_PLACEHOLDER).
// Адрес переходит из «недоступен» сразу в «доступен с данными» — останавливать потоки не нужно.
// API — Windows 10 1803+ (kernelbase); без них, при EM_PAGER_PLACEHOLDER=0 или кластере не 64 КиБ — прежний путь.

const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const MEM_RESERVE_PLACEHOLDER: u32 = 0x0004_0000;
const MEM_REPLACE_PLACEHOLDER: u32 = 0x0000_4000;
const MEM_PRESERVE_PLACEHOLDER: u32 = 0x0000_0002;
const PAGE_NOACCESS: u32 = 0x01;
const FILE_MAP_WRITE: u32 = 0x0002;
pub const PH_GRAN: usize = 64 << 10;

type VirtualAlloc2Fn = unsafe extern "system" fn(isize, *mut u8, usize, u32, u32, *mut u8, u32) -> *mut u8;
type MapViewOfFile3Fn = unsafe extern "system" fn(isize, isize, *mut u8, u64, usize, u32, u32, *mut u8, u32) -> *mut u8;
type UnmapViewOfFile2Fn = unsafe extern "system" fn(isize, *mut u8, u32) -> i32;

struct PhApi {
    va2: VirtualAlloc2Fn,
    mv3: MapViewOfFile3Fn,
    uv2: UnmapViewOfFile2Fn,
}

static PH_API: OnceLock<Option<PhApi>> = OnceLock::new();
static PH_REGIONS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());
// фильтр без замка для частых вызовов: [lo, hi) всех регионов
static PH_LO: AtomicUsize = AtomicUsize::new(usize::MAX);
static PH_HI: AtomicUsize = AtomicUsize::new(0);
static PH_BYTES: AtomicU64 = AtomicU64::new(0);

fn ph_api() -> Option<&'static PhApi> {
    PH_API.get_or_init(|| unsafe {
        let name: Vec<u16> = "kernelbase.dll".encode_utf16().chain([0]).collect();
        let m = GetModuleHandleW(name.as_ptr());
        if m == 0 {
            return None;
        }
        let f = |n: &str| GetProcAddress(m, format!("{n}\0").as_ptr());
        let (a, b, c) = (f("VirtualAlloc2"), f("MapViewOfFile3"), f("UnmapViewOfFile2"));
        if a == 0 || b == 0 || c == 0 {
            return None;
        }
        Some(PhApi { va2: std::mem::transmute::<usize, VirtualAlloc2Fn>(a), mv3: std::mem::transmute::<usize, MapViewOfFile3Fn>(b), uv2: std::mem::transmute::<usize, UnmapViewOfFile2Fn>(c) })
    }).as_ref()
}

fn ph_owns(a: usize) -> bool {
    if a < PH_LO.load(Ordering::Acquire) || a >= PH_HI.load(Ordering::Acquire) {
        return false;
    }
    PH_REGIONS.lock().unwrap().iter().any(|&(b, n)| a >= b && a < b + n)
}

/// Новая секция 64 КиБ (заполненная data, иначе нули) на месте placeholder'а addr.
fn ph_new_view(addr: *mut u8, data: Option<&[u8]>) -> bool {
    let Some(api) = ph_api() else { return false };
    unsafe {
        let sec = CreateFileMappingW(-1, std::ptr::null_mut(), PAGE_READWRITE, 0, PH_GRAN as u32, std::ptr::null());
        if sec == 0 {
            return false;
        }
        if let Some(d) = data {
            let tmp = MapViewOfFile(sec, FILE_MAP_WRITE, 0, 0, PH_GRAN);
            if tmp.is_null() {
                CloseHandle(sec);
                return false;
            }
            std::ptr::copy_nonoverlapping(d.as_ptr(), tmp, PH_GRAN);
            UnmapViewOfFile(tmp);
        }
        let v = (api.mv3)(sec, GetCurrentProcess(), addr, 0, PH_GRAN, MEM_REPLACE_PLACEHOLDER, PAGE_READWRITE, std::ptr::null_mut(), 0);
        CloseHandle(sec); // отображение держит секцию; снимут его — секция и её память уйдут
        !v.is_null()
    }
}

fn ph_release_piece(api: &PhApi, a: *mut u8) {
    unsafe {
        if (api.uv2)(GetCurrentProcess(), a, 0) == 0 {
            VirtualFree(a, 0, MEM_RELEASE); // это был пустой placeholder
        }
    }
}

/// Для прокси: замена большого VirtualAlloc(NULL, size, MEM_COMMIT, PAGE_READWRITE) VMM — RAM гостя.
/// null — не берёмся (прокси вызовет настоящий VirtualAlloc).
pub extern "C" fn em_pager_ph_alloc(size: usize) -> *mut u8 {
    let null = std::ptr::null_mut();
    if env_u64("EM_PAGER_PLACEHOLDER", 1) == 0 || env_u64("EM_PAGER_CLUSTER", 16) * 4096 != PH_GRAN as u64 || size % PH_GRAN != 0 || size < PH_GRAN {
        return null;
    }
    let Some(api) = ph_api() else { return null };
    let base = unsafe { (api.va2)(0, null, size, MEM_RESERVE | MEM_RESERVE_PLACEHOLDER, PAGE_NOACCESS, null, 0) };
    if base.is_null() {
        return null;
    }
    let n = size / PH_GRAN;
    let mut ok = true;
    // разрезать на placeholder'ы по 64 КиБ: каждый VirtualFree(MEM_RELEASE|MEM_PRESERVE_PLACEHOLDER) отрезает первый
    for k in 0..n - 1 {
        if unsafe { VirtualFree(base.add(k * PH_GRAN), PH_GRAN, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) } == 0 {
            ok = false;
            break;
        }
    }
    let mut made = 0;
    if ok {
        while made < n && ph_new_view(unsafe { base.add(made * PH_GRAN) }, None) {
            made += 1;
        }
        ok = made == n;
    }
    if !ok {
        for k in 0..n {
            ph_release_piece(api, unsafe { base.add(k * PH_GRAN) });
        }
        return null;
    }
    let mut r = PH_REGIONS.lock().unwrap();
    r.push((base as usize, size));
    PH_LO.fetch_min(base as usize, Ordering::AcqRel);
    PH_HI.fetch_max(base as usize + size, Ordering::AcqRel);
    PH_BYTES.fetch_add(size as u64, Ordering::Relaxed);
    base
}

/// Для прокси: VirtualFree(base, 0, MEM_RELEASE) региона em_pager_ph_alloc. 1 — наш и освобождён.
pub extern "C" fn em_pager_ph_free(base: *mut u8) -> i32 {
    let size = {
        let mut r = PH_REGIONS.lock().unwrap();
        let Some(i) = r.iter().position(|&(b, _)| b == base as usize) else { return 0 };
        r.remove(i).1
    };
    if let Some(api) = ph_api() {
        for k in 0..size / PH_GRAN {
            ph_release_piece(api, unsafe { base.add(k * PH_GRAN) });
        }
    }
    PH_BYTES.fetch_sub(size as u64, Ordering::Relaxed);
    1
}

/// Для прокси: адрес внутри RAM на placeholder'ах (WHvMapGpaRange тогда при отказе отображается по 64 КиБ).
pub extern "C" fn em_pager_ph_owns(a: usize) -> i32 {
    ph_owns(a) as i32
}

// ------------------------------ присутствие пользователя ------------------------------
//
// em-presence.exe (хост) следит, работает ли человек с окном гостя (mstsc на переднем плане или под курсором,
// ввод не старше EM_PRESENCE_AWAY_S), и держит два события в сеансе пользователя:
//   Local\ElasticMemFocus — ручной сброс: взведено, пока пользователь с гостем;
//   Local\ElasticMemWake  — импульс на каждое возвращение (раньше, чем ввод дойдёт до гостя по RDP).
// Без em-presence события никто не взводит: пейджер работает как раньше (всегда away).

fn open_event(name: &str, manual: bool) -> isize {
    let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
    unsafe { CreateEventW(std::ptr::null_mut(), manual as i32, 0, w.as_ptr()) }
}

fn presence() {
    let p = PAGER.get().unwrap();
    if env_u64("EM_PAGER_PRESENCE", 1) == 0 {
        return;
    }
    let (focus, wake) = (open_event("Local\\ElasticMemFocus", true), open_event("Local\\ElasticMemWake", false));
    if focus == 0 || wake == 0 {
        p.logln("EM_PAGER presence off: events not created");
        return;
    }
    p.logln("EM_PAGER presence ready (Local\\ElasticMemFocus, Local\\ElasticMemWake)");
    let mut was = false;
    while !p.stop.load(Ordering::Relaxed) {
        let woke = unsafe { WaitForSingleObject(wake, 250) } == 0;
        let on = unsafe { WaitForSingleObject(focus, 0) } == 0;
        if on == was && !woke {
            continue;
        }
        p.with_core(3, |c| c.set_focus_flag(on));
        let mut cancelled = 0;
        if on {
            // порциями по 128: между порциями exit'ы vCPU берут замок
            loop {
                let n = p.with_core(3, |c| c.cancel_probes(128, &p.ops));
                cancelled += n;
                if n < 128 || p.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
        }
        let (mut restored, mut planned, mut ms) = (0usize, 0usize, 0u64);
        if on {
            // недавний рабочий набор, свежее первым, пачками по 32 кластера (2 МиБ)
            let t0 = now_ms();
            let window = env_u64("EM_PAGER_WAKE_WINDOW_S", 600) * 1000;
            let cap = ((env_u64("EM_PAGER_WAKE_MIB", 512) << 20) / (p.core.lock().unwrap().cfg.cluster_pages as u64 * 4096)) as usize;
            let set = p.with_core(4, |c| c.wake_set(cap, now_ms(), window));
            planned = set.len();
            for ch in set.chunks(32) {
                match p.with_core(2, |c| c.wake_restore(ch, now_ms(), &p.ops)) {
                    Ok(n) => restored += n,
                    Err(em_cas::CasError::NoMemory) => {
                        p.logln("EM_PAGER presence wake stopped: OS out of commit memory");
                        break;
                    }
                    Err(e) => p.fail_closed(&format!("wake restore: {e:?}")),
                }
                if p.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            ms = now_ms() - t0;
        }
        p.logln(&format!("EM_PAGER presence focus={} wake_pulse={woke} probes_cancelled={cancelled} wake_planned={planned} wake_restored={restored} wake_ms={ms}", on as u8));
        was = on;
    }
}

fn compactor() {
    let p = PAGER.get().unwrap();
    let delay = env_u64("EM_PAGER_START_DELAY_S", 60);
    let target = env_u64("EM_PAGER_TARGET_HITS", 20) as f64; // возвратов горячих кластеров на проход 100 мс
    let ghost_budget = env_u64("EM_PAGER_GHOST_MIB", 64) << 20;
    let t_start = now_ms();
    while now_ms() < t_start + delay * 1000 {
        if p.stop.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    p.logln("EM_PAGER compactor active");
    // Пределы проб: на ПК бюджет дорос до 999 за проход, и в пробе одновременно было 26 961 кластер (1,7 ГиБ
    // снято с отображения гостя) — тысячи лишних exit'ов. Не больше max_budget за проход и max_probing всего.
    let max_budget = env_u64("EM_PAGER_MAX_BUDGET", 256).max(8) as f64;
    let max_probing = env_u64("EM_PAGER_MAX_PROBING", 4096) as usize;
    let mut budget = 64f64;
    let (mut last_log, mut last_maint) = (0u64, 0u64);
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    let (mut probed_prev, mut hits_prev) = (0u64, 0u64);
    while !p.stop.load(Ordering::Relaxed) {
        let now = now_ms();
        probe.clear();
        idle.clear();
        // сканирование кусками по 4096 кластеров: каждый кусок — отдельный короткий захват замка
        let (total, probing) = {
            let c = p.core.lock().unwrap();
            (c.clusters(), c.probing_count())
        };
        let allowed = (budget as usize).min(max_probing.saturating_sub(probing));
        let mut scanned = 0;
        while scanned < total && (probe.len() < allowed || scanned == 0) {
            p.with_core(4, |c| c.candidates(now, allowed, 4096, &mut probe, &mut idle));
            scanned += 4096;
        }
        // по одному кластеру под замком: exit'ы vCPU ждут не дольше одной операции над кластером
        for &(ri, cl) in &idle {
            p.with_core(2, |c| c.evict(ri, cl, now, &p.ops));
        }
        let mut n = 0u64;
        for &(ri, cl) in &probe {
            if p.with_core(3, |c| c.begin_probe(ri, cl, now, &p.ops)) {
                n += 1;
            }
        }
        // бюджет по доле возвратов (как TMO / active-trim): пробуем столько, чтобы возвращалось ~target за проход
        let hits = p.core.lock().unwrap().st.probe_hits;
        let dh = (hits - hits_prev) as f64;
        hits_prev = hits;
        if probed_prev > 0 {
            let ratio = (dh / probed_prev as f64).max(0.005);
            // нижняя граница 8 проб за проход: при 64 горячий гость (Edge) получал сотни лишних exit'ов в секунду
            budget = (0.5 * budget + 0.5 * (target / ratio)).clamp(8.0, max_budget);
        }
        probed_prev = n;
        if now >= last_maint + 1000 {
            for _ in 0..16 {
                if p.with_core(5, |c| c.maintain(256, ghost_budget)) < 256 {
                    break;
                }
            }
            last_maint = now;
        }
        if now >= last_log + 5000 {
            let l = line(p);
            p.logln(&format!("EM_PAGER {l} budget={}", budget as u64));
            last_log = now;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

// ------------------------------ падение процесса ------------------------------

static PREV_FILTER: AtomicUsize = AtomicUsize::new(0);

/// Последний шанс перед завершением процесса: код исключения, модуль и смещение, адрес обращения и чем он был
/// для пейджера (память гостя: состояние кластера). Дальше — прежний фильтр (WER, отчёт Windows).
unsafe extern "system" fn crash_filter(info: *mut ExceptionPointers) -> i32 {
    let rec = if info.is_null() { std::ptr::null_mut() } else { (*info).rec };
    if let (Some(p), false) = (PAGER.get(), rec.is_null()) {
        let pc = (*rec).address as usize;
        let (op, a) = if (*rec).nparams >= 2 { ((*rec).info[0], (*rec).info[1]) } else { (usize::MAX, 0) };
        let mut m = 0usize;
        // GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | UNCHANGED_REFCOUNT
        GetModuleHandleExW(4 | 2, pc as *const u16, &mut m);
        let mut buf = [0u16; 260];
        let n = if m != 0 { GetModuleFileNameW(m, buf.as_mut_ptr(), 260) as usize } else { 0 };
        let path = String::from_utf16_lossy(&buf[..n.min(260)]);
        let module = path.rsplit('\\').next().unwrap_or("?").to_string();
        let in_ram = (0..16).any(|i| a >= p.hva_lo[i].load(Ordering::Acquire) && a < p.hva_hi[i].load(Ordering::Acquire));
        let state = if !in_ram {
            "not-guest-ram".to_string()
        } else {
            match p.core.try_lock() {
                Ok(c) => match c.find_hva(a) {
                    Some((ri, cl)) => format!("{:?}", c.ranges[ri].st[cl]),
                    None => "unmanaged".to_string(),
                },
                Err(_) => "core-locked".to_string(),
            }
        };
        p.logln_try(&format!(
            "EM_PAGER CRASH code={:#010x} module={} offset={:#x} access={} addr={:#x} guest_ram={} cluster={} thread={}",
            (*rec).code, if module.is_empty() { "?" } else { &module }, pc.wrapping_sub(m), op as isize, a, in_ram, state, GetCurrentThreadId()
        ));
    }
    let prev = PREV_FILTER.load(Ordering::SeqCst);
    if prev != 0 {
        return std::mem::transmute::<usize, unsafe extern "system" fn(*mut ExceptionPointers) -> i32>(prev)(info);
    }
    0 // EXCEPTION_CONTINUE_SEARCH
}

// ------------------------------ VEH: обращения самого VMM ------------------------------

#[repr(C)]
struct ExceptionRecord { code: u32, flags: u32, record: *mut core::ffi::c_void, address: *mut core::ffi::c_void, nparams: u32, info: [usize; 15] }
#[repr(C)]
struct ExceptionPointers { rec: *mut ExceptionRecord, ctx: *mut core::ffi::c_void }

unsafe extern "system" fn veh(info: *mut ExceptionPointers) -> i32 {
    const CONTINUE_EXECUTION: i32 = -1;
    const CONTINUE_SEARCH: i32 = 0;
    let rec = (*info).rec;
    if rec.is_null() || (*rec).code != 0xC000_0005 || (*rec).nparams < 2 {
        return CONTINUE_SEARCH;
    }
    let a = (*rec).info[1];
    let Some(p) = PAGER.get() else { return CONTINUE_SEARCH };
    if !(0..16).any(|i| a >= p.hva_lo[i].load(Ordering::Acquire) && a < p.hva_hi[i].load(Ordering::Acquire)) {
        return CONTINUE_SEARCH;
    }
    let mut c = lock_urgent(p);
    let Some((ri, cl)) = c.find_hva(a) else { return CONTINUE_SEARCH };
    let th = p.qpc();
    let res = c.on_host_fault(ri, cl, now_ms(), GetCurrentThreadId() | 0x8000_0000, &p.ops);
    let hold = p.us_since(th);
    c.record_hold_us(1, hold);
    match res {
        Ok(true) => {
            NOMEM_SINCE.with(|s| s.set(None));
            // отказ по закоммиченной RW-памяти повторяется без конца — значит, он не наш
            let again = LAST_EXIT.with(|l| {
                let (g, n) = l.get();
                let n = if g == (a as u64 >> 12) | 1 << 63 { n + 1 } else { 0 };
                l.set(((a as u64 >> 12) | 1 << 63, n));
                n > 10_000
            });
            if again { CONTINUE_SEARCH } else { CONTINUE_EXECUTION }
        }
        Ok(false) => CONTINUE_SEARCH,
        Err(em_cas::CasError::NoMemory) => {
            // временная нехватка памяти ОС: подождать и повторить ту же инструкцию VMM (снова отказ -> снова сюда)
            drop(c);
            let mut since = NOMEM_SINCE.with(|s| s.get());
            let waited = wait_for_memory(p, "host", &mut since);
            NOMEM_SINCE.with(|s| s.set(since));
            if waited { CONTINUE_EXECUTION } else { p.fail_closed("host-side restore NoMemory") }
        }
        Err(e) => p.fail_closed(&format!("host-side restore {e:?}")),
    }
}
