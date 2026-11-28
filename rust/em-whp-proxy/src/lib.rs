//! Прокси WinHvPlatform.dll для НЕМОДИФИЦИРОВАННОГО QEMU (-accel whpx).
//!
//! QEMU грузит WHP через LoadLibrary("WinHvPlatform.dll") и GetProcAddress. Положенная рядом с
//! qemu-system-x86_64.exe, эта DLL встаёт между QEMU и настоящей System32\WinHvPlatform.dll:
//!  * все функции из списка QEMU пробрасываются как есть;
//!  * WHvMapGpaRange — после успешного отображения записываемой RAM диапазон отдаётся пейджеру em-pager;
//!  * WHvUnmapGpaRange — перед снятием отображения пейджер возвращает все байты диапазона в память хоста;
//!  * WHvRunVirtualProcessor — memory-access exit с GpaUnmapped по диапазону пейджера обрабатывается здесь же
//!    (кластер восстанавливается и отображается), и vCPU сразу запускается снова: QEMU этого exit'а не видит.
//! Пейджер включается только при EM_PAGER=1. Иначе — чистый проброс.
//! Экспортируются функции, которые ищет QEMU 11.1 (include/system/whpx-internal.h), и те, что ищет ElasticVM
//! (наша сборка QEMU, vm/elasticvm: doorbell'ы для ioeventfd, журнал грязных страниц). У всех не больше
//! 6 аргументов — поэтому универсальный проброс 6 машинных слов корректен для x64.

#![allow(non_snake_case)]
#![cfg(windows)]

use em_pager::win::{em_pager_add_ram, em_pager_del_ram, em_pager_init, em_pager_mem_exit, em_pager_ph_alloc, em_pager_ph_free, em_pager_ph_owns, em_pager_prepare_io, em_pager_vcpu_enter, em_pager_vcpu_leave, PH_GRAN};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

extern "system" {
    fn GetModuleHandleW(name: *const u16) -> usize;
    fn VirtualProtect(a: *mut u8, n: usize, p: u32, old: *mut u32) -> i32;
    fn LoadLibraryW(name: *const u16) -> usize;
    fn GetProcAddress(m: usize, name: *const u8) -> usize;
    fn GetSystemDirectoryW(buf: *mut u16, n: u32) -> u32;
}

static REAL: AtomicUsize = AtomicUsize::new(0);
static INITED: AtomicBool = AtomicBool::new(false);
static INIT_TRIED: AtomicBool = AtomicBool::new(false);
static RAM_HOOKS: AtomicBool = AtomicBool::new(false);
static RAM_HOOK_VA: AtomicBool = AtomicBool::new(false);
static RAM_HOOK_VF: AtomicBool = AtomicBool::new(false);

/// Перехват выделения RAM — при загрузке прокси, до любого кода VMM, который мог бы выделить RAM гостя раньше
/// первого вызова WHP (так делает стенд harness; QEMU — после инициализации ускорителя). В DllMain только
/// правка таблицы импорта, без загрузки библиотек и журнала.
#[no_mangle]
pub extern "system" fn DllMain(_h: usize, reason: u32, _r: usize) -> i32 {
    if reason == 1 && enabled() && !RAM_HOOKS.swap(true, Ordering::SeqCst) {
        let (a, f) = hook_ram();
        RAM_HOOK_VA.store(a, Ordering::Relaxed);
        RAM_HOOK_VF.store(f, Ordering::Relaxed);
    }
    1
}
const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;

fn real_module() -> usize {
    let m = REAL.load(Ordering::Acquire);
    if m != 0 {
        return m;
    }
    let path: Vec<u16> = match std::env::var("EM_WHP_REAL") {
        Ok(p) if !p.is_empty() => p.encode_utf16().chain([0]).collect(),
        _ => {
            let mut buf = [0u16; 260];
            let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), 260) } as usize;
            let mut v: Vec<u16> = buf[..n].to_vec();
            v.extend("\\WinHvPlatform.dll".encode_utf16());
            v.push(0);
            v
        }
    };
    let m = unsafe { LoadLibraryW(path.as_ptr()) };
    REAL.store(m, Ordering::Release);
    let (a, f) = (RAM_HOOK_VA.load(Ordering::Relaxed), RAM_HOOK_VF.load(Ordering::Relaxed));
    proxy_log(&format!("EM_WHP_PROXY ram_hooks virtual_alloc={a} virtual_free={f}"));
    // Для проверки набора: QEMU действительно загрузил прокси из своей папки.
    proxy_log(&format!("EM_WHP_PROXY loaded real_whp={} pager_enabled={}", if m != 0 { "ok" } else { "missing" }, enabled()));
    m
}

/// Строка в EM_WHP_PROXY_LOG, а при включённом пейджере — и в журнал пейджера (EM_PAGER_LOG).
fn proxy_log(s: &str) {
    use std::io::Write;
    for k in ["EM_WHP_PROXY_LOG", "EM_PAGER_LOG"] {
        if let Ok(log) = std::env::var(k) {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
                let _ = writeln!(f, "{s}");
            }
        }
    }
}

fn real(name: &str) -> usize {
    let m = real_module();
    if m == 0 {
        return 0;
    }
    let mut n = name.as_bytes().to_vec();
    n.push(0);
    unsafe { GetProcAddress(m, n.as_ptr()) }
}

fn enabled() -> bool {
    matches!(std::env::var("EM_PAGER"), Ok(v) if !v.is_empty() && v != "0")
}

type F6 = unsafe extern "system" fn(usize, usize, usize, usize, usize, usize) -> i32;

macro_rules! forward {
    ($($name:ident),* $(,)?) => {$(
        #[no_mangle]
        pub unsafe extern "system" fn $name(a: usize, b: usize, c: usize, d: usize, e: usize, f: usize) -> i32 {
            static P: AtomicUsize = AtomicUsize::new(0);
            let mut p = P.load(Ordering::Relaxed);
            if p == 0 {
                p = real(stringify!($name));
                if p == 0 { return E_NOTIMPL; }
                P.store(p, Ordering::Relaxed);
            }
            let fp: F6 = std::mem::transmute(p);
            fp(a, b, c, d, e, f)
        }
    )*};
}

// LIST_WINHVPLATFORM_FUNCTIONS и LIST_WINHVPLATFORM_FUNCTIONS_SUPPLEMENTAL из QEMU, кроме трёх перехватываемых.
forward!(
    WHvGetCapability, WHvCreatePartition, WHvSetupPartition, WHvDeletePartition, WHvGetPartitionProperty,
    WHvSetPartitionProperty, WHvTranslateGva, WHvCreateVirtualProcessor, WHvDeleteVirtualProcessor,
    WHvCancelRunVirtualProcessor, WHvGetVirtualProcessorRegisters, WHvSetVirtualProcessorRegisters,
    WHvSuspendPartitionTime, WHvRequestInterrupt, WHvGetVirtualProcessorInterruptControllerState2,
    WHvSetVirtualProcessorInterruptControllerState2, WHvResetPartition, WHvGetVirtualProcessorXsaveState,
    WHvSetVirtualProcessorXsaveState, WHvGetVirtualProcessorState, WHvSetVirtualProcessorState,
    WHvGetVirtualProcessorCpuidOutput,
    // ElasticVM (vm/elasticvm/patches): без них doorbell'ы молча выключались бы под прокси
    WHvRegisterPartitionDoorbellEvent, WHvUnregisterPartitionDoorbellEvent, WHvQueryGpaRangeDirtyBitmap,
);

type MapFn = unsafe extern "system" fn(usize, usize, u64, u64, u32) -> i32;
type UnmapFn = unsafe extern "system" fn(usize, u64, u64) -> i32;
type RunFn = unsafe extern "system" fn(usize, u32, *mut u8, u32) -> i32;

static P_MAP: AtomicUsize = AtomicUsize::new(0);
static P_UNMAP: AtomicUsize = AtomicUsize::new(0);
static P_RUN: AtomicUsize = AtomicUsize::new(0);

fn ptr(slot: &AtomicUsize, name: &str) -> usize {
    let mut p = slot.load(Ordering::Relaxed);
    if p == 0 {
        p = real(name);
        slot.store(p, Ordering::Relaxed);
    }
    p
}

// ---------- ввод-вывод QEMU в память гостя ----------
// Чтение диска QEMU делает ReadFile прямо в память гостя (и WriteFile — из неё). Если там вытесненный кластер,
// ядро Windows не вызывает VEH, а возвращает ошибку ввода-вывода: гость видит сбой диска (0xc000007b при загрузке,
// синий экран), QEMU может остановить ВМ. Поэтому ReadFile/WriteFile в таблице импорта QEMU подменяются: перед
// вызовом пейджер возвращает и закрепляет кластеры буфера.

type RwFn = unsafe extern "system" fn(isize, *mut u8, u32, *mut u32, *mut u8) -> i32;
static REAL_READ: AtomicUsize = AtomicUsize::new(0);
static REAL_WRITE: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn hook_read_file(h: isize, buf: *mut u8, n: u32, done: *mut u32, ov: *mut u8) -> i32 {
    em_pager_prepare_io(buf as usize, n as usize);
    (std::mem::transmute::<usize, RwFn>(REAL_READ.load(Ordering::Acquire)))(h, buf, n, done, ov)
}

unsafe extern "system" fn hook_write_file(h: isize, buf: *mut u8, n: u32, done: *mut u32, ov: *mut u8) -> i32 {
    em_pager_prepare_io(buf as usize, n as usize);
    (std::mem::transmute::<usize, RwFn>(REAL_WRITE.load(Ordering::Acquire)))(h, buf, n, done, ov)
}

/// Подменить в таблице импорта главного модуля KERNEL32!name. Возвращает прежний адрес (0 — не найдено).
unsafe fn patch_import(name: &[u8], hook: usize) -> usize {
    let base = GetModuleHandleW(std::ptr::null()) as *mut u8;
    if base.is_null() {
        return 0;
    }
    let rd32 = |p: *const u8| std::ptr::read_unaligned(p as *const u32) as usize;
    let nt = base.add(rd32(base.add(0x3c)));
    let opt = nt.add(24);
    if std::ptr::read_unaligned(opt as *const u16) != 0x20b {
        return 0; // не PE32+
    }
    let imp_rva = rd32(opt.add(112 + 8));
    if imp_rva == 0 {
        return 0;
    }
    let mut d = base.add(imp_rva);
    loop {
        let (oft, nm, ft) = (rd32(d), rd32(d.add(12)), rd32(d.add(16)));
        if nm == 0 {
            return 0;
        }
        let dll = std::ffi::CStr::from_ptr(base.add(nm) as *const std::ffi::c_char).to_bytes().to_ascii_lowercase();
        if dll == b"kernel32.dll" {
            let mut i = 0;
            loop {
                let ent = std::ptr::read_unaligned(base.add(if oft != 0 { oft } else { ft } + i * 8) as *const u64);
                if ent == 0 {
                    break;
                }
                if ent >> 63 == 0 {
                    let fname = std::ffi::CStr::from_ptr(base.add(ent as usize + 2) as *const std::ffi::c_char).to_bytes();
                    if fname == name {
                        let slot = base.add(ft + i * 8) as *mut usize;
                        let mut old = 0u32;
                        VirtualProtect(slot as *mut u8, 8, 0x04, &mut old);
                        let prev = std::ptr::read_volatile(slot);
                        std::ptr::write_volatile(slot, hook);
                        VirtualProtect(slot as *mut u8, 8, old, &mut old);
                        return prev;
                    }
                }
                i += 1;
            }
        }
        d = d.add(20);
    }
}

// ---------- RAM гостя на placeholder'ах (см. em-pager/src/win.rs) ----------
// QEMU выделяет RAM гостя одним VirtualAlloc(NULL, size, MEM_COMMIT, PAGE_READWRITE) (util/oslib-win32.c) и
// освобождает VirtualFree(ptr, 0, MEM_RELEASE). Большие такие выделения пейджер делает сам — placeholder'ами
// по 64 КиБ с секцией в каждом: тогда восстановление вытесненного кластера не останавливает потоки VMM.

type VaFn = unsafe extern "system" fn(usize, usize, u32, u32) -> usize;
type VfFn = unsafe extern "system" fn(usize, usize, u32) -> i32;
static REAL_VA: AtomicUsize = AtomicUsize::new(0);
static REAL_VF: AtomicUsize = AtomicUsize::new(0);
const MEM_COMMIT: u32 = 0x1000;
const MEM_RELEASE: u32 = 0x8000;

unsafe extern "system" fn hook_virtual_alloc(addr: usize, size: usize, kind: u32, prot: u32) -> usize {
    let min = std::env::var("EM_PAGER_MIN_MIB").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(64) << 20;
    if addr == 0 && kind & MEM_COMMIT != 0 && prot == 0x04 && size >= min && size % PH_GRAN == 0 {
        let p = em_pager_ph_alloc(size);
        if !p.is_null() {
            proxy_log(&format!("EM_WHP_PROXY placeholder_ram base=0x{:x} mib={}", p as usize, size >> 20));
            return p as usize;
        }
        proxy_log(&format!("EM_WHP_PROXY placeholder_ram unavailable mib={} (обычный VirtualAlloc)", size >> 20));
    }
    (std::mem::transmute::<usize, VaFn>(REAL_VA.load(Ordering::Acquire)))(addr, size, kind, prot)
}

unsafe extern "system" fn hook_virtual_free(addr: usize, size: usize, kind: u32) -> i32 {
    if kind == MEM_RELEASE && size == 0 && em_pager_ph_free(addr as *mut u8) == 1 {
        return 1;
    }
    (std::mem::transmute::<usize, VfFn>(REAL_VF.load(Ordering::Acquire)))(addr, size, kind)
}

fn hook_ram() -> (bool, bool) {
    if matches!(std::env::var("EM_PAGER_PLACEHOLDER"), Ok(v) if v.trim() == "0") {
        return (false, false);
    }
    unsafe {
        // адрес настоящей функции — до подмены: hook может быть вызван сразу после записи в таблицу
        let k: Vec<u16> = "kernel32.dll".encode_utf16().chain([0]).collect();
        let m = GetModuleHandleW(k.as_ptr());
        REAL_VA.store(GetProcAddress(m, b"VirtualAlloc ".as_ptr()), Ordering::Release);
        REAL_VF.store(GetProcAddress(m, b"VirtualFree ".as_ptr()), Ordering::Release);
        if REAL_VA.load(Ordering::Acquire) == 0 || REAL_VF.load(Ordering::Acquire) == 0 {
            return (false, false);
        }
        let a = patch_import(b"VirtualAlloc", hook_virtual_alloc as *const () as usize) != 0;
        let f = patch_import(b"VirtualFree", hook_virtual_free as *const () as usize) != 0;
        (a, f)
    }
}

fn hook_io() -> (bool, bool) {
    unsafe {
        let r = patch_import(b"ReadFile", hook_read_file as *const () as usize);
        if r != 0 {
            REAL_READ.store(r, Ordering::Release);
        }
        let w = patch_import(b"WriteFile", hook_write_file as *const () as usize);
        if w != 0 {
            REAL_WRITE.store(w, Ordering::Release);
        }
        (r != 0, w != 0)
    }
}

#[no_mangle]
pub unsafe extern "system" fn WHvMapGpaRange(part: usize, src: usize, gpa: u64, size: u64, flags: u32) -> i32 {
    let p = ptr(&P_MAP, "WHvMapGpaRange");
    if p == 0 {
        return E_NOTIMPL;
    }
    let mapf = std::mem::transmute::<usize, MapFn>(p);
    let mut r = mapf(part, src, gpa, size, flags);
    if r < 0 && em_pager_ph_owns(src) == 1 && size as usize % PH_GRAN == 0 {
        // RAM на placeholder'ах — это много отдельных отображений; если гипервизор не берёт диапазон, который их
        // пересекает, отображаем по 64 КиБ (пейджер и так отображает гостю по кластеру)
        let u = ptr(&P_UNMAP, "WHvUnmapGpaRange");
        let unmap = std::mem::transmute::<usize, UnmapFn>(u);
        let _ = unmap(part, gpa, size);
        let first = r;
        let n = size as usize / PH_GRAN;
        let mut k = 0;
        while k < n && mapf(part, src + k * PH_GRAN, gpa + (k * PH_GRAN) as u64, PH_GRAN as u64, flags) >= 0 {
            k += 1;
        }
        if k == n {
            r = 0;
        } else {
            for j in 0..k {
                let _ = unmap(part, gpa + (j * PH_GRAN) as u64, PH_GRAN as u64);
            }
        }
        proxy_log(&format!("EM_WHP_PROXY map_per_64k gpa=0x{gpa:x} mib={} whole_hr=0x{:08x} ok={}", size >> 20, first as u32, k == n));
    }
    if r >= 0 && flags & 2 != 0 && enabled() {
        if !INIT_TRIED.swap(true, Ordering::SeqCst) {
            let u = ptr(&P_UNMAP, "WHvUnmapGpaRange");
            let ok = em_pager_init(part, p, u) == 0;
            INITED.store(ok, Ordering::SeqCst);
            if ok {
                let (r, w) = hook_io();
                proxy_log(&format!("EM_WHP_PROXY io_hooks read_file={r} write_file={w}"));
            }
        }
        if INITED.load(Ordering::Acquire) {
            em_pager_add_ram(gpa, src as *mut u8, size, 1);
        }
    }
    r
}

#[no_mangle]
pub unsafe extern "system" fn WHvUnmapGpaRange(part: usize, gpa: u64, size: u64) -> i32 {
    let p = ptr(&P_UNMAP, "WHvUnmapGpaRange");
    if p == 0 {
        return E_NOTIMPL;
    }
    if INITED.load(Ordering::Acquire) {
        em_pager_del_ram(gpa, size); // вернуть байты диапазона в память хоста до снятия отображения
    }
    (std::mem::transmute::<usize, UnmapFn>(p))(part, gpa, size)
}

// WHV_RUN_VP_EXIT_CONTEXT (x64, winhvplatformdefs.h): ExitReason @0; MemoryAccess @48: AccessInfo @68
// (биты 0-1 — тип доступа, бит 2 — GpaUnmapped), Gpa @72.
const EXIT_MEMORY_ACCESS: u32 = 1;

#[no_mangle]
pub unsafe extern "system" fn WHvRunVirtualProcessor(part: usize, vp: u32, ctx: *mut u8, size: u32) -> i32 {
    let p = ptr(&P_RUN, "WHvRunVirtualProcessor");
    if p == 0 {
        return E_NOTIMPL;
    }
    let run: RunFn = std::mem::transmute(p);
    loop {
        let inited = INITED.load(Ordering::Acquire);
        if inited {
            em_pager_vcpu_enter();
        }
        let r = run(part, vp, ctx, size);
        if inited {
            em_pager_vcpu_leave(); // до любого кода VMM: дождаться конца идущего восстановления
        }
        if r < 0 || !INITED.load(Ordering::Acquire) || ctx.is_null() || size < 80 {
            return r;
        }
        if *(ctx as *const u32) == EXIT_MEMORY_ACCESS {
            // Любой memory-access exit по RAM пейджера обрабатывается здесь (в том числе без GpaUnmapped):
            // QEMU принял бы его за MMIO и стал бы эмулировать инструкцию над обычной памятью гостя.
            let ai = *(ctx.add(68) as *const u32);
            let gpa = *(ctx.add(72) as *const u64);
            if em_pager_mem_exit(gpa, ai) == 1 {
                continue; // наш кластер восстановлен — повторить ту же инструкцию гостя
            }
        }
        return r;
    }
}
