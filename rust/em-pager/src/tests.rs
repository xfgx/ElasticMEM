use super::*;
use em_cas::{Config, Lz4};
use std::cell::RefCell;

/// Модель гипервизора и памяти хоста: какие страницы отображены гостю и какие закоммичены у хоста.
/// Декоммит портит байты (0xCC), коммит даёт нули — как VirtualFree/VirtualAlloc.
struct Sim {
    base: usize,
    gpa0: u64,
    mapped: RefCell<Vec<bool>>,
    committed: RefCell<Vec<bool>>,
    ro: RefCell<Vec<bool>>,
    /// Сколько следующих коммитов отказать (модель исчерпанного лимита выделения памяти ОС).
    fail_commits: std::cell::Cell<u32>,
    /// Модель RAM на placeholder'ах: восстановление подстановкой, без freeze (freeze тогда — ошибка теста).
    atomic: std::cell::Cell<bool>,
    freezes: std::cell::Cell<u32>,
}

impl Sim {
    fn pg(&self, gpa: u64) -> usize { ((gpa - self.gpa0) / PAGE as u64) as usize }
    fn hp(&self, h: *mut u8) -> usize { (h as usize - self.base) / PAGE }
}

impl Ops for Sim {
    fn map(&self, gpa: u64, _h: *mut u8, len: usize, _w: bool) -> bool {
        // как настоящий WHP: повторное отображение уже отображённого диапазона — ошибка
        let p = self.pg(gpa);
        if self.mapped.borrow()[p..p + len / PAGE].iter().any(|&m| m) {
            return false;
        }
        self.mapped.borrow_mut()[p..p + len / PAGE].fill(true);
        true
    }
    fn unmap(&self, gpa: u64, len: usize) -> bool {
        let p = self.pg(gpa);
        self.mapped.borrow_mut()[p..p + len / PAGE].fill(false);
        true
    }
    fn commit(&self, h: *mut u8, len: usize) -> bool {
        if self.fail_commits.get() > 0 {
            self.fail_commits.set(self.fail_commits.get() - 1);
            return false;
        }
        let p = self.hp(h);
        for k in 0..len / PAGE {
            if !self.committed.borrow()[p + k] {
                unsafe { std::ptr::write_bytes(h.add(k * PAGE), 0, PAGE) };
            }
        }
        self.committed.borrow_mut()[p..p + len / PAGE].fill(true);
        self.ro.borrow_mut()[p..p + len / PAGE].fill(false);
        true
    }
    fn decommit(&self, h: *mut u8, len: usize) {
        unsafe { std::ptr::write_bytes(h, 0xCC, len) };
        let p = self.hp(h);
        self.committed.borrow_mut()[p..p + len / PAGE].fill(false);
    }
    fn protect_ro(&self, h: *mut u8, len: usize) {
        let p = self.hp(h);
        self.ro.borrow_mut()[p..p + len / PAGE].fill(true);
    }
    fn protect_rw(&self, h: *mut u8, len: usize) {
        let p = self.hp(h);
        self.ro.borrow_mut()[p..p + len / PAGE].fill(false);
    }
    fn freeze(&self) {
        self.freezes.set(self.freezes.get() + 1);
    }
    fn can_atomic_fill(&self, _h: *mut u8, _len: usize) -> bool {
        self.atomic.get()
    }
    fn atomic_fill(&self, h: *mut u8, data: &[u8]) -> Option<bool> {
        if !self.atomic.get() {
            return None;
        }
        if self.fail_commits.get() > 0 {
            self.fail_commits.set(self.fail_commits.get() - 1);
            return Some(false);
        }
        let p = self.hp(h);
        assert!(self.committed.borrow()[p..p + data.len() / PAGE].iter().all(|&c| !c), "подстановка поверх живой памяти");
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), h, data.len()) };
        self.committed.borrow_mut()[p..p + data.len() / PAGE].fill(true);
        self.ro.borrow_mut()[p..p + data.len() / PAGE].fill(false);
        Some(true)
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[derive(Clone)]
#[repr(C, align(4096))]
struct Pg([u64; 512]);

/// Память гостя, выровненная по странице (как у VirtualAlloc).
struct Mem(Vec<Pg>);
impl std::ops::Deref for Mem {
    type Target = [u64];
    fn deref(&self) -> &[u64] {
        unsafe { std::slice::from_raw_parts(self.0.as_ptr() as *const u64, self.0.len() * 512) }
    }
}
impl std::ops::DerefMut for Mem {
    fn deref_mut(&mut self) -> &mut [u64] {
        unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr() as *mut u64, self.0.len() * 512) }
    }
}

fn setup(mib: usize, ghost: bool) -> (Mem, Sim, Core) {
    setup_pf(mib, ghost, 0)
}

fn setup_pf(mib: usize, ghost: bool, prefetch: usize) -> (Mem, Sim, Core) {
    let pages = mib * 256;
    let mut mem = Mem(vec![Pg([0; 512]); pages]);
    let mut r = Rng(42);
    for p in 0..pages {
        let w = &mut mem[p * 512..(p + 1) * 512];
        match p % 10 {
            0..=2 => {} // свободная память гостя (нули)
            3 if p > 32 => {
                let src = (r.next() as usize) % p;
                let (a, b) = mem.split_at_mut(p * 512);
                b[..512].copy_from_slice(&a[src * 512..src * 512 + 512]);
            }
            _ => {
                for (i, x) in w.iter_mut().enumerate() {
                    *x = if i % 4 == 0 { 0x7ff6_1000_0000 + (r.next() & 0xffff) * 16 } else if i % 4 == 1 { r.next() & 0x3ff } else { 0 };
                }
            }
        }
    }
    let base = mem.as_mut_ptr() as usize;
    let sim = Sim { base, gpa0: 0x1_0000_0000, mapped: RefCell::new(vec![true; pages]), committed: RefCell::new(vec![true; pages]), ro: RefCell::new(vec![false; pages]), fail_commits: std::cell::Cell::new(0), atomic: std::cell::Cell::new(false), freezes: std::cell::Cell::new(0) };
    let cfg = Cfg { cluster_pages: 16, idle_ms: 100, min_range_bytes: 1 << 20, keep_ghost: ghost, prefetch_depth: prefetch, coaccess_ms: 50 };
    let mut core = Core::new(cfg, CasStore::new(Box::new(Lz4), Config::default()));
    assert!(core.add_range(sim.gpa0, base as *mut u8, (pages * PAGE) as u64, true));
    (mem, sim, core)
}

/// Гость и VMM пишут в память, пейджер параллельно пробует и вытесняет; в конце память == тень.
fn run(ghost: bool) -> Stats {
    run_with(ghost, false)
}

fn run_with(ghost: bool, atomic: bool) -> Stats {
    let (mem, sim, mut core) = setup(16, ghost);
    sim.atomic.set(atomic);
    let pages = mem.len() / 512;
    let mut shadow: Vec<u64> = mem.to_vec();
    let base = sim.base;
    let mut r = Rng(7);
    let hot: Vec<usize> = (0..pages / 16).filter(|_| r.next() % 8 == 0).collect(); // горячие кластеры
    let mut now = 0u64;
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    for step in 0..4000u64 {
        now += 10;
        // гость: горячие кластеры часто, случайные редко
        for _ in 0..8 {
            let p = if r.next() % 16 != 0 { hot[r.next() as usize % hot.len()] * 16 + (r.next() as usize % 16) } else { r.next() as usize % pages };
            let gpa = sim.gpa0 + (p * PAGE) as u64;
            if !sim.mapped.borrow()[p] {
                let (ri, cl) = core.find_gpa(gpa).unwrap();
                assert!(core.on_exit(ri, cl, now, 0, &sim).unwrap());
            }
            assert!(sim.mapped.borrow()[p] && sim.committed.borrow()[p], "guest saw unmapped/decommitted page");
            let w = p * 512 + 7;
            let v = unsafe { *((base + w * 8) as *const u64) };
            assert_eq!(v, shadow[w], "guest read wrong bytes at page {p}");
            unsafe { *((base + w * 8) as *mut u64) = v + 1 };
            shadow[w] = v + 1;
        }
        // VMM (эмуляция устройства) напрямую в память хоста
        if step % 3 == 0 {
            let p = r.next() as usize % pages;
            if !sim.committed.borrow()[p] || sim.ro.borrow()[p] {
                let (ri, cl) = core.find_hva(base + p * PAGE).unwrap();
                assert!(core.on_host_fault(ri, cl, now, 1, &sim).unwrap());
            }
            let w = p * 512 + 300;
            let v = unsafe { *((base + w * 8) as *const u64) };
            assert_eq!(v, shadow[w], "host read wrong bytes at page {p}");
            unsafe { *((base + w * 8) as *mut u64) = v ^ 0xABCD };
            shadow[w] = v ^ 0xABCD;
        }
        if step % 5 == 0 {
            probe.clear();
            idle.clear();
            core.candidates(now, 64, 4096, &mut probe, &mut idle);
            for &(ri, cl) in &idle {
                core.evict(ri, cl, now, &sim);
            }
            for &(ri, cl) in &probe {
                core.begin_probe(ri, cl, now, &sim);
            }
            core.maintain(256, 1 << 20);
        }
    }
    let st = core.stats();
    assert!(st.evicted_cl > 0 && st.exit_restores > 0 && st.probe_hits > 0, "{st:?}");
    core.del_range(sim.gpa0, (pages * PAGE) as u64, &sim).unwrap();
    assert!(sim.mapped.borrow().iter().all(|&m| m) && sim.committed.borrow().iter().all(|&c| c));
    let bad = (0..pages).filter(|&p| mem[p * 512..(p + 1) * 512] != shadow[p * 512..(p + 1) * 512]).count();
    assert_eq!(bad, 0, "pages differ after del_range");
    assert_eq!(core.cas.stats().live_entries, 0, "все записи хранилища освобождены");
    if atomic {
        assert_eq!(sim.freezes.get(), 0, "восстановление подстановкой не останавливает потоки");
        assert!(st.atomic_restores > 0);
    }
    st
}

/// RAM на placeholder'ах: тот же стенд без потерь, ни одной остановки потоков.
#[test]
fn placeholder_restores_are_lossless_without_freezing_threads() {
    run_with(false, true);
}

/// Подстановка не удалась на середине пачки: уже подставленные снова отданы, пачка остаётся Evicted, без потерь.
#[test]
fn placeholder_restore_failure_is_all_or_nothing() {
    let (mem, sim, mut core) = setup(2, false);
    sim.atomic.set(true);
    let shadow: Vec<u64> = mem.to_vec();
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    core.candidates(0, 100_000, 100_000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 0, &sim);
    }
    probe.clear();
    core.candidates(500, 0, 100_000, &mut probe, &mut idle);
    let ev: Vec<(usize, usize)> = idle.iter().copied().filter(|&(ri, cl)| core.evict(ri, cl, 500, &sim)).collect();
    assert!(ev.len() >= 4);
    for &(ri, cl) in &ev[..4] {
        core.ranges[ri].last_hot[cl] = 400; // недавно нужные — пойдут в wake_restore пачкой
    }
    sim.fail_commits.set(0);
    // вторая подстановка пачки откажет
    struct FailSecond<'a>(&'a Sim, std::cell::Cell<u32>);
    impl Ops for FailSecond<'_> {
        fn map(&self, g: u64, h: *mut u8, l: usize, w: bool) -> bool { self.0.map(g, h, l, w) }
        fn unmap(&self, g: u64, l: usize) -> bool { self.0.unmap(g, l) }
        fn commit(&self, h: *mut u8, l: usize) -> bool { self.0.commit(h, l) }
        fn decommit(&self, h: *mut u8, l: usize) { self.0.decommit(h, l) }
        fn protect_ro(&self, h: *mut u8, l: usize) { self.0.protect_ro(h, l) }
        fn protect_rw(&self, h: *mut u8, l: usize) { self.0.protect_rw(h, l) }
        fn freeze(&self) { self.0.freeze() }
        fn can_atomic_fill(&self, h: *mut u8, l: usize) -> bool { self.0.can_atomic_fill(h, l) }
        fn atomic_fill(&self, h: *mut u8, d: &[u8]) -> Option<bool> {
            self.1.set(self.1.get() + 1);
            if self.1.get() == 2 { Some(false) } else { self.0.atomic_fill(h, d) }
        }
    }
    let f = FailSecond(&sim, std::cell::Cell::new(0));
    let batch = core.wake_set(4, 600, 600_000);
    assert_eq!(batch.len(), 4);
    assert!(core.wake_restore(&batch, 600, &f).is_err());
    assert!(batch.iter().all(|&(ri, cl)| core.ranges[ri].st[cl] == Cl::Evicted));
    assert!(batch.iter().all(|&(_, cl)| !sim.committed.borrow()[cl * 16]), "подставленная часть пачки снова отдана");
    assert_eq!(core.wake_restore(&batch, 700, &sim).unwrap(), 4);
    assert_eq!(sim.freezes.get(), 0);
    let pages = mem.len() / 512;
    core.del_range(sim.gpa0, (pages * PAGE) as u64, &sim).unwrap();
    let bad = (0..pages).filter(|&p| mem[p * 512..(p + 1) * 512] != shadow[p * 512..(p + 1) * 512]).count();
    assert_eq!(bad, 0);
}

#[test]
fn pager_is_lossless_under_guest_and_host_access() {
    let st = run(false);
    assert!(st.host_restores > 0 || st.exit_restores > 0);
}

#[test]
fn pager_with_temporal_delta_is_lossless() {
    run(true);
}

#[test]
fn aliased_ranges_are_not_managed() {
    let (mut mem, sim, mut core) = setup(2, false);
    let base = mem.as_mut_ptr() as *mut u8;
    assert!(!core.add_range(0x2_0000_0000, base, (2 << 20) as u64, true));
    assert!(core.find_gpa(sim.gpa0).is_none(), "первый диапазон тоже снят с управления");
    assert!(!core.add_range(0x3_0000_0000, base, 4096, false));
}

#[test]
fn corrupted_store_fails_closed() {
    let (_mem, sim, mut core) = setup(2, false);
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    core.candidates(0, 1000, 1000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 0, &sim);
    }
    probe.clear();
    core.candidates(1000, 0, 1000, &mut probe, &mut idle);
    let mut victim = None;
    for &(ri, cl) in &idle {
        if core.evict(ri, cl, 1000, &sim) && victim.is_none() {
            let r = core.ranges[ri].refs[cl * 16..cl * 16 + 16].iter().copied().find(|r| *r != Ref::Zero);
            if let Some(r) = r {
                core.cas.corrupt_for_test(r);
                victim = Some((ri, cl));
            }
        }
    }
    let (ri, cl) = victim.expect("some cluster evicted");
    assert!(core.on_exit(ri, cl, 2000, 0, &sim).is_err(), "повреждение должно вернуть ошибку, а не байты");
}

/// Co-access: гость обходит группы разбросанных кластеров в одном и том же порядке (как связный список).
/// С prefetch exit'ов на восстановление заметно меньше, данные без потерь.
fn groups_run(prefetch: usize) -> (u64, Stats) {
    let (mem, sim, mut core) = setup_pf(64, false, prefetch);
    let pages = mem.len() / 512;
    let ncl = pages / 16;
    let base = sim.base;
    let mut shadow: Vec<u64> = mem.to_vec();
    let mut r = Rng(99);
    let groups: Vec<Vec<usize>> = (0..16).map(|_| (0..8).map(|_| r.next() as usize % ncl).collect()).collect();
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    let mut now = 0u64;
    let mut restores_by_exit = 0u64;
    for round in 0..64u64 {
        let g = &groups[(round % 16) as usize];
        for &cl in g {
            now += 1; // обход группы укладывается в окно co-access
            let p = cl * 16 + 3;
            let gpa = sim.gpa0 + (p * PAGE) as u64;
            if !sim.mapped.borrow()[p] {
                let (ri, c) = core.find_gpa(gpa).unwrap();
                if core.ranges[ri].st[c] == Cl::Evicted {
                    restores_by_exit += 1;
                }
                assert!(core.on_exit(ri, c, now, 0, &sim).unwrap());
            }
            let w = p * 512 + 9;
            let v = unsafe { *((base + w * 8) as *const u64) };
            assert_eq!(v, shadow[w]);
            unsafe { *((base + w * 8) as *mut u64) = v + 1 };
            shadow[w] = v + 1;
        }
        // между раундами пейджер успевает всё пробовать и вытеснить (без пауз для горячих кластеров)
        for _ in 0..3 {
            now += 3_000_000;
            probe.clear();
            idle.clear();
            core.candidates(now, 1 << 20, 1 << 20, &mut probe, &mut idle);
            for &(ri, cl) in &idle {
                core.evict(ri, cl, now, &sim);
            }
            for &(ri, cl) in &probe {
                core.begin_probe(ri, cl, now, &sim);
            }
        }
    }
    core.del_range(sim.gpa0, (pages * PAGE) as u64, &sim).unwrap();
    let bad = (0..pages).filter(|&p| mem[p * 512..(p + 1) * 512] != shadow[p * 512..(p + 1) * 512]).count();
    assert_eq!(bad, 0);
    (restores_by_exit, core.stats())
}

#[test]
fn coaccess_prefetch_cuts_restore_exits() {
    let (without, _) = groups_run(0);
    let (with, st) = groups_run(8);
    eprintln!("coaccess: restore exits without prefetch {without}, with {with}; prefetched={} checks={} hits={} active={}", st.prefetched, st.pf_checks, st.pf_check_hits, st.pf_active);
    assert!(st.prefetched > 0 && st.pf_active, "{st:?}");
    assert!(with * 10 < without * 8, "exits with prefetch {with}, without {without}");
}

/// Два vCPU получают exit по одному и тому же кластеру: первый его возвращает, второй приходит, когда кластер уже
/// Resident и отображён. Второй exit тоже должен считаться обработанным (повторить инструкцию), а не уйти в QEMU
/// как MMIO — на настоящем госте это давало «Unimplemented handler for PUSH» и синий экран.
#[test]
fn second_vcpu_exit_on_already_restored_cluster_is_handled() {
    let (_mem, sim, mut core) = setup(2, false);
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    core.candidates(0, 1000, 1000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 0, &sim);
    }
    let (ri, cl) = probe[0];
    // probing: оба vCPU получили exit, обрабатываются по очереди
    assert!(core.on_exit(ri, cl, 10, 0, &sim).unwrap());
    assert!(core.on_exit(ri, cl, 10, 0, &sim).unwrap(), "второй exit по уже возвращённому кластеру");
    // evicted: то же самое
    probe.clear();
    idle.clear();
    core.candidates(5000, 1000, 1000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 5000, &sim);
    }
    probe.clear();
    core.candidates(9000, 0, 1000, &mut probe, &mut idle);
    let mut ev = None;
    for &(ri, cl) in &idle {
        if core.evict(ri, cl, 9000, &sim) && ev.is_none() {
            ev = Some((ri, cl));
        }
    }
    let (ri, cl) = ev.expect("evicted cluster");
    assert!(core.on_exit(ri, cl, 9100, 0, &sim).unwrap());
    assert!(core.on_exit(ri, cl, 9100, 0, &sim).unwrap(), "второй exit по уже восстановленному кластеру");
    assert!(core.on_host_fault(ri, cl, 9100, 1, &sim).unwrap());
}

/// Буфер ввода-вывода VMM: вытесненные кластеры возвращаются до вызова, закреплённые не пробуются и не вытесняются.
#[test]
fn io_buffer_is_restored_and_pinned() {
    let (_mem, sim, mut core) = setup(2, false);
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    core.candidates(0, 1000, 1000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 0, &sim);
    }
    probe.clear();
    core.candidates(5000, 0, 1000, &mut probe, &mut idle);
    for &(ri, cl) in &idle {
        core.evict(ri, cl, 5000, &sim);
    }
    let evicted: Vec<usize> = (0..core.ranges[0].st.len()).filter(|&c| core.ranges[0].st[c] == Cl::Evicted).collect();
    assert!(evicted.len() > 4);
    let base = core.ranges[0].hva;
    let (c0, c1) = (evicted[0], evicted[1]);
    // буфер на стыке двух кластеров
    let a = base + c0 * 16 * PAGE + 100;
    let len = (c1 - c0) * 16 * PAGE + 50;
    let n = core.prepare_io(a, len, 6000, &sim).unwrap();
    assert!(n >= 2);
    for c in c0..=c1 {
        assert_eq!(core.ranges[0].st[c], Cl::Resident, "cluster {c} must be resident");
        assert!(sim.committed.borrow()[c * 16] && sim.mapped.borrow()[c * 16]);
    }
    // закреплённый кластер не пробуется
    assert!(!core.begin_probe(0, c0, 6000 + 3_000_000.min(IO_PIN_MS - 1), &sim));
    assert!(core.begin_probe(0, c0, 6000 + IO_PIN_MS + 1, &sim) || core.ranges[0].st[c0] != Cl::Resident);
}

/// Probing-кластер, у которого WHvMapGpaRange не проходит (часть страниц осталась отображённой): exit всё равно
/// обрабатывается (снять отображение и отобразить заново), а не уходит в QEMU как MMIO — на настоящем госте
/// Windows 11 QEMU падал на «failed to decode instruction» сразу после начала проб.
#[test]
fn exit_on_probing_cluster_with_failing_map_is_handled() {
    let (_mem, sim, mut core) = setup(2, false);
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    core.candidates(0, 1000, 1000, &mut probe, &mut idle);
    let (ri, cl) = probe[0];
    assert!(core.begin_probe(ri, cl, 0, &sim));
    let p = sim.pg(core.find_gpa_addr(ri, cl));
    sim.mapped.borrow_mut()[p + 3] = true; // одна страница кластера «осталась» отображённой
    assert!(core.on_exit(ri, cl, 10, 0, &sim).unwrap(), "exit должен быть обработан");
    assert_eq!(core.ranges[ri].st[cl], Cl::Resident);
    assert!(sim.mapped.borrow()[p..p + core.cfg.cluster_pages].iter().all(|&m| m), "кластер отображён целиком");
}

/// ОС временно не дала память под восстановление (лимит выделения исчерпан другим процессом): ошибка NoMemory,
/// кластер остаётся Evicted с байтами в хранилище; повтор, когда память есть, восстанавливает его без потерь.
/// На настоящем ПК это случилось во время em-pagestat и останавливало QEMU (FATAL).
#[test]
fn restore_without_os_memory_is_retryable_and_lossless() {
    let (mem, sim, mut core) = setup(2, false);
    let snapshot: Vec<u64> = mem.to_vec();
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    core.candidates(0, 1000, 1000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 0, &sim);
    }
    probe.clear();
    core.candidates(5000, 0, 1000, &mut probe, &mut idle);
    let ev: Vec<(usize, usize)> = idle.iter().copied().filter(|&(ri, cl)| core.evict(ri, cl, 5000, &sim)).collect();
    let (ri, cl) = *ev.iter().find(|&&(ri, cl)| {
        let n = core.cfg.cluster_pages;
        snapshot[cl * n * 512..(cl + 1) * n * 512].iter().any(|&x| x != 0) && ri == 0
    }).expect("evicted non-zero cluster");
    sim.fail_commits.set(1);
    assert!(matches!(core.on_exit(ri, cl, 5100, 0, &sim), Err(em_cas::CasError::NoMemory)));
    assert_eq!(core.ranges[ri].st[cl], Cl::Evicted, "кластер остался в хранилище");
    assert!(core.on_exit(ri, cl, 5200, 0, &sim).unwrap(), "повтор, когда память есть");
    let n = core.cfg.cluster_pages;
    assert_eq!(&mem[cl * n * 512..(cl + 1) * n * 512], &snapshot[cl * n * 512..(cl + 1) * n * 512], "байты без потерь");
}


/// Присутствие: в focus пейджер не пробует; при возвращении пользователя тёплый рабочий набор возвращается
/// заранее (без exit'ов гостя), холодное остаётся вытесненным; байты целы.
#[test]
fn focus_stops_probing_and_wake_restores_warm_set_only() {
    let (mem, sim, mut core) = setup(4, false);
    let shadow: Vec<u64> = mem.to_vec();
    let pages = mem.len() / 512;
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    // t=0: пробуем всё; гость трогает кластеры 0..8 — они тёплые (backoff > 0)
    core.candidates(0, 100_000, 100_000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 0, &sim);
    }
    let ri = probe[0].0;
    for cl in 0..8 {
        assert!(core.on_exit(ri, cl, 10, 0, &sim).unwrap());
    }
    // t=200: нетронутые вытесняются (холодные)
    probe.clear();
    idle.clear();
    core.candidates(200, 0, 100_000, &mut probe, &mut idle);
    for &(ri, cl) in &idle {
        core.evict(ri, cl, 200, &sim);
    }
    // t=2100: срок тёплых подошёл — проба; t=2300: пользователь отошёл, они тоже вытеснены
    probe.clear();
    idle.clear();
    core.candidates(2100, 100_000, 100_000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 2100, &sim);
    }
    probe.clear();
    idle.clear();
    core.candidates(2300, 0, 100_000, &mut probe, &mut idle);
    for &(ri, cl) in &idle {
        core.evict(ri, cl, 2300, &sim);
    }
    let warm: Vec<usize> = (0..8).filter(|&cl| core.ranges[ri].st[cl] == Cl::Evicted).collect();
    assert!(warm.len() >= 6, "тёплые кластеры вытеснены: {warm:?}");

    // проба, идущая в момент возвращения пользователя, отменяется без exit'а
    let one = (ri, 20);
    if core.ranges[ri].st[20] == Cl::Evicted {
        assert!(core.on_exit(ri, 20, 2350, 0, &sim).unwrap()); // гость вернул холодный кластер
    }
    core.ranges[ri].next_probe[20] = 0;
    assert!(core.begin_probe(ri, 20, 2400, &sim));
    let evicted_before = core.stats().evicted_cl;
    assert!(core.set_focus(true, &sim) >= 1);
    assert_eq!(core.ranges[one.0].st[one.1], Cl::Resident);
    assert!(sim.mapped.borrow()[one.1 * 16]);

    // focus: ни кандидатов, ни проб
    probe.clear();
    idle.clear();
    core.candidates(1_000_000, 100_000, 100_000, &mut probe, &mut idle);
    assert!(probe.is_empty() && idle.is_empty());
    assert!(!core.begin_probe(ri, 10, 1_000_000, &sim));

    // возвращение: только тёплые, горячие первыми
    let ws = core.wake_set(1 << 20, 2500, 600_000);
    assert_eq!(ws.len(), warm.len(), "в наборе пробуждения только тёплые: {ws:?}");
    assert!(ws.iter().all(|&(r, cl)| r == ri && cl < 8));
    let exits_before = core.stats().exit_restores;
    let mut n = 0;
    for ch in ws.chunks(3) {
        n += core.wake_restore(ch, 2500, &sim).unwrap();
    }
    assert_eq!(n, warm.len());
    for &cl in &warm {
        for k in 0..16 {
            let p = cl * 16 + k;
            assert!(sim.mapped.borrow()[p] && sim.committed.borrow()[p]);
            assert_eq!(mem[p * 512..(p + 1) * 512], shadow[p * 512..(p + 1) * 512], "страница {p} после пробуждения");
        }
    }
    let st = core.stats();
    assert_eq!(st.exit_restores, exits_before, "пробуждение без exit'ов гостя");
    assert_eq!(st.evicted_cl, evicted_before - warm.len() as u64, "холодное осталось вытесненным");
    assert!(st.evicted_cl > 0 && st.focus && st.wakes == 1 && st.wake_restored == warm.len() as u64);
    // повторное пробуждение ничего не делает, away снова разрешает пробы
    assert_eq!(core.wake_restore(&ws, 2600, &sim).unwrap(), 0);
    core.set_focus(false, &sim);
    probe.clear();
    idle.clear();
    core.candidates(1_000_000, 100_000, 100_000, &mut probe, &mut idle);
    assert!(!probe.is_empty());
    core.del_range(sim.gpa0, (pages * PAGE) as u64, &sim).unwrap();
    let bad = (0..pages).filter(|&p| mem[p * 512..(p + 1) * 512] != shadow[p * 512..(p + 1) * 512]).count();
    assert_eq!(bad, 0);
}


/// Набор пробуждения — только недавно нужное (окно), свежее первым, с ограничением; отмена проб — порциями.
#[test]
fn wake_set_takes_recent_first_and_probes_cancel_in_chunks() {
    let (_mem, sim, mut core) = setup(4, false);
    let (mut probe, mut idle) = (Vec::new(), Vec::new());
    core.candidates(0, 100_000, 100_000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 0, &sim);
    }
    let total = core.probing_count();
    assert!(total > 10);
    core.set_focus_flag(true);
    assert_eq!(core.cancel_probes(5, &sim), 5);
    assert_eq!(core.probing_count(), total - 5);
    while core.cancel_probes(5, &sim) == 5 {}
    assert_eq!(core.probing_count(), 0);
    assert_eq!(core.stats().wakes, 1);
    core.set_focus_flag(false);
    // всё в пробу и вытеснение; «гость возвращал» 0..3 давно, 4..7 недавно
    probe.clear();
    core.candidates(10, 100_000, 100_000, &mut probe, &mut idle);
    for &(ri, cl) in &probe {
        core.begin_probe(ri, cl, 10, &sim);
    }
    probe.clear();
    idle.clear();
    core.candidates(500, 0, 100_000, &mut probe, &mut idle);
    for &(ri, cl) in &idle {
        core.evict(ri, cl, 500, &sim);
    }
    let ri = idle[0].0;
    for cl in 0..8 {
        assert_eq!(core.ranges[ri].st[cl], Cl::Evicted);
        core.ranges[ri].last_hot[cl] = if cl < 4 { 1 } else { 900_000 + cl as u64 };
    }
    let ws = core.wake_set(100, 1_000_000, 600_000);
    assert_eq!(ws, vec![(ri, 7), (ri, 6), (ri, 5), (ri, 4)], "только недавние, свежие первыми");
    assert_eq!(core.wake_set(2, 1_000_000, 600_000), vec![(ri, 7), (ri, 6)]);
}
