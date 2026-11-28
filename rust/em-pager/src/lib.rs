//! em-pager — пейджер памяти гостя для VMM на Windows Hypervisor Platform (QEMU -accel whpx).
//!
//! Память гостя — обычная память процесса VMM, отображённая в раздел через WHvMapGpaRange. Пейджер владеет
//! холодной её частью, кластерами по `cluster_pages` страниц (по умолчанию 16 = 64 КиБ: один exit WHP стоит
//! ~0,17 мс, поэтому восстанавливаем сразу кластер):
//!
//!  1. Resident -> Probing: снять отображение кластера у гостя (WHvUnmapGpaRange). Байты остаются на месте.
//!  2. Гость тронул кластер: memory-access exit с GpaUnmapped. Отображаем обратно, кластер горячий
//!     (пауза перед следующей пробой 2 с, ×2, до 2 мин), инструкция гостя повторяется.
//!  3. Probing дольше idle_ms: хостовые страницы только на чтение, каждая страница -> em-cas
//!     (zero / dedup / XOR-delta / временна́я дельта), память хоста освобождается (MEM_DECOMMIT) -> Evicted.
//!  4. Обращение к Evicted: гость — через exit, сам VMM (эмуляция дисков, DMA) — через access violation
//!     (VEH). Коммит, распаковка с проверкой CRC32 и generation, отображение обратно.
//!
//! Ядро переносимое: все системные действия — через трейт Ops, поэтому логика тестируется без Windows.
//! Любая ошибка восстановления возвращается как Err: вызывающий обязан остановиться (fail-closed).

use em_cas::{CasError, CasStore, Kind, Ref, PAGE};

#[cfg(windows)]
pub mod win;

#[derive(Clone, Copy, Debug)]
pub struct Cfg {
    pub cluster_pages: usize,
    pub idle_ms: u64,
    /// Диапазоны меньше этого (ROM, VGA, низкая память) не трогаем.
    pub min_range_bytes: u64,
    /// Временна́я дельта: после восстановления держать прошлые версии страниц базами следующего вытеснения.
    pub keep_ghost: bool,
    /// Co-access: сколько кластеров по выученной цепочке «после A обычно нужен B» восстанавливать заодно с
    /// запрошенным (0 — выкл). Один exit WHP стоит ~0,2 мс, восстановление пачкой — одна остановка потоков.
    pub prefetch_depth: usize,
    /// Окно (мс): два восстановления ближе этого считаются совместным доступом.
    pub coaccess_ms: u64,
}

impl Default for Cfg {
    fn default() -> Self {
        Cfg { cluster_pages: 16, idle_ms: 2000, min_range_bytes: 64 << 20, keep_ghost: false, prefetch_depth: 0, coaccess_ms: 50 }
    }
}

/// Системные операции пейджера (WHP + VirtualAlloc на Windows, модель в тестах).
pub trait Ops {
    fn map(&self, gpa: u64, hva: *mut u8, len: usize, write: bool) -> bool;
    fn unmap(&self, gpa: u64, len: usize) -> bool;
    fn commit(&self, hva: *mut u8, len: usize) -> bool;
    fn decommit(&self, hva: *mut u8, len: usize);
    fn protect_ro(&self, hva: *mut u8, len: usize);
    fn protect_rw(&self, hva: *mut u8, len: usize);
    /// Остановить все остальные потоки процесса VMM на время «коммит + заполнение» кластера.
    /// Иначе поток, который тронет страницу сразу после коммита, увидит нули, а его запись затрётся
    /// восстановлением: ОС считает свежезакоммиченную страницу доступной (demand-zero) ещё до заполнения.
    fn freeze(&self) {}
    fn thaw(&self) {}
    /// Атомарное восстановление: память кластера появляется по адресу сразу с данными (RAM на placeholder'ах:
    /// заполненная секция подставляется на место одной операцией), поэтому останавливать потоки не нужно.
    /// Some(true) — подставлено, Some(false) — ОС не дала память, None — для этого адреса не поддерживается.
    fn atomic_fill(&self, _hva: *mut u8, _data: &[u8]) -> Option<bool> {
        None
    }
    /// Поддерживается ли atomic_fill для этого кластера (не меняя его).
    fn can_atomic_fill(&self, _hva: *mut u8, _len: usize) -> bool {
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cl {
    Resident,
    Probing,
    Evicted,
}

pub struct Range {
    pub gpa: u64,
    pub hva: usize,
    pub bytes: u64,
    pub managed: bool,
    pub st: Vec<Cl>,
    next_probe: Vec<u64>,
    backoff: Vec<u32>,
    probe_at: Vec<u64>,
    refs: Vec<Ref>,          // по странице
    ghost: Vec<Option<Ref>>, // по странице (только при keep_ghost)
    pf: Vec<bool>,           // по кластеру: восстановлен prefetch'ем и ещё не тронут гостем
    /// По кластеру: до какого момента (мс) кластер нельзя пробовать и вытеснять — он буфер ввода-вывода VMM.
    pin_until: Vec<u64>,
    /// По кластеру: когда гость последний раз его возвращал (мс, 0 — ни разу). По нему — набор пробуждения.
    pub last_hot: Vec<u64>,
}

/// Сколько держать буфер ввода-вывода резидентным после вызова ReadFile/WriteFile (асинхронный ввод-вывод
/// может завершиться позже возврата из вызова).
pub const IO_PIN_MS: u64 = 30_000;

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub guest_bytes: u64,
    pub resident_cl: u64,
    pub probing_cl: u64,
    pub evicted_cl: u64,
    pub zero_pages_evicted: u64,
    pub probes: u64,
    pub probe_hits: u64,
    pub evictions: u64,
    pub evict_rollbacks: u64,
    pub exit_restores: u64,
    pub host_restores: u64,
    /// Кластеры, возвращённые заранее под буфер ввода-вывода VMM (ReadFile/WriteFile).
    pub io_restores: u64,
    pub ghost_pages: u64,
    /// Кластеры, восстановленные заранее по цепочке co-access.
    pub prefetched: u64,
    /// Самопроверка предсказаний (каждое 8-е и все, пока точность потока низкая, не выполняются, а только
    /// проверяются: был ли предсказанный кластер запрошен вскоре). Prefetch потока включён при точности ≥ 50 %;
    /// pf_active — состояние для vCPU гостя (поток 0).
    pub pf_checks: u64,
    pub pf_check_hits: u64,
    pub pf_active: bool,
    /// Точность самопроверки для vCPU гостя (поток 0): попадания / проверки с затуханием, в процентах.
    pub pf_vcpu_acc_pct: u32,
    /// Из них гость точно трогал: следующая проба такого кластера закончилась попаданием (нижняя оценка —
    /// обращения до пробы не видны, ведь кластер отображён и exit'а нет).
    pub prefetch_used: u64,

    /// Гистограмма времени восстановления: корзина k — до 2^(k+1) мкс.
    pub restore_us_hist: [u64; 24],

    /// Присутствие (focus): пользователь сейчас работает с окном гостя — пробы и вытеснение остановлены.
    pub focus: bool,
    /// Сколько раз пользователь возвращался к окну гостя (переход away -> focus).
    pub wakes: u64,
    /// Восстановления без остановки потоков (RAM на placeholder'ах).
    pub atomic_restores: u64,
    /// Тёплые кластеры, возвращённые заранее при возвращении пользователя (до обращения гостя).
    pub wake_restored: u64,
    /// Пробы, отменённые при переходе в focus (кластер снова отображён гостю без exit'а).
    pub probes_cancelled: u64,
}

pub struct Core {
    pub cfg: Cfg,
    pub cas: CasStore,
    pub ranges: Vec<Range>,
    pub st: Stats,
    cursor: (usize, usize),
    ghost_fifo: std::collections::VecDeque<(usize, usize)>,
    ghost_live: usize,
    scratch: Vec<u8>,
    restore_us: Vec<u32>, // последние 8192 времени восстановления (мкс) для точных квантилей
    restore_n: usize,
    wait_us: Vec<u32>, // последние 8192 ожиданий замка пейджера vCPU-потоком (мкс)
    wait_n: usize,
    /// Сколько замок пейджера удерживался, по видам операций (HOLD_NAMES), последние 2048 на вид.
    hold_us: [Vec<u32>; 6],
    hold_n: [usize; 6],
    /// Выученные множества co-access: кластер A -> до 8 кластеров, которые восстанавливались в окне после A
    /// (с числом таких случаев). Множество, а не цепочка: порядок обращений разных vCPU от раза к разу разный.
    succ: std::collections::HashMap<u64, Vec<(u64, u8)>>,
    /// Недавние восстановления по потоку обучения (vCPU гостя — один поток, VMM — свои): (кластер, время).
    last_restore: std::collections::HashMap<u32, std::collections::VecDeque<(u64, u64)>>,
    pending: Vec<(u64, u64, u32)>, // предсказания на проверке: (кластер, срок, поток-предсказатель)
    acc: std::collections::HashMap<u32, (f64, f64)>, // по потоку: (попадания, проверки) с затуханием
    pf_n: u64,
    shadow_until: u64, // пока идёт проверка, prefetch не выполняется вовсе — иначе он сам «съедал» бы проверяемые запросы
    /// Присутствие пользователя (см. set_focus): пока true, пейджер не пробует и не вытесняет.
    focus: bool,
}

pub const HOLD_NAMES: [&str; 6] = ["exit", "veh", "evict", "probe", "scan", "maintain"];

fn ring_push(v: &mut Vec<u32>, n: &mut usize, us: u64) {
    let u = us.min(u32::MAX as u64) as u32;
    if v.len() < 8192 {
        v.push(u);
    } else {
        v[*n % 8192] = u;
    }
    *n += 1;
}

/// Квантиль по выборке (мкс).
pub fn quantile(v: &[u32], q: f64) -> u64 {
    if v.is_empty() {
        return 0;
    }
    let mut v = v.to_vec();
    v.sort_unstable();
    v[((v.len() as f64 * q) as usize).min(v.len() - 1)] as u64
}

fn grow(b: u32) -> u32 {
    if b < 1000 { 2000 } else { b.saturating_mul(2).min(120_000) }
}

impl Core {
    pub fn new(cfg: Cfg, cas: CasStore) -> Self {
        Core { cfg, cas, ranges: Vec::new(), st: Stats::default(), cursor: (0, 0), ghost_fifo: Default::default(), ghost_live: 0, scratch: Vec::new(), restore_us: Vec::new(), restore_n: 0, wait_us: Vec::new(), wait_n: 0, hold_us: Default::default(), hold_n: [0; 6], succ: Default::default(), last_restore: Default::default(), pending: Vec::new(), acc: Default::default(), pf_n: 0, shadow_until: 0, focus: false }
    }

    fn clb(&self) -> u64 {
        (self.cfg.cluster_pages * PAGE) as u64
    }

    /// Новый отображённый диапазон RAM гостя. Возвращает, взят ли он под управление.
    pub fn add_range(&mut self, gpa: u64, hva: *mut u8, bytes: u64, writable: bool) -> bool {
        let clb = self.clb();
        let hva = hva as usize;
        let overlap = self.ranges.iter().position(|r| hva < r.hva + r.bytes as usize && r.hva < hva + bytes as usize);
        let mut managed = writable && bytes >= self.cfg.min_range_bytes && gpa % clb == 0 && hva as u64 % PAGE as u64 == 0;
        if let Some(i) = overlap {
            // одна и та же память гостя видна по двум GPA (алиас): вытеснять через один из них нельзя
            if self.ranges[i].st.iter().all(|&s| s == Cl::Resident) {
                self.ranges[i].managed = false;
            }
            managed = false;
        }
        let n = if managed { (bytes / clb) as usize } else { 0 };
        let pages = n * self.cfg.cluster_pages;
        self.ranges.push(Range {
            gpa, hva, bytes, managed,
            st: vec![Cl::Resident; n], next_probe: vec![0; n], backoff: vec![0; n], probe_at: vec![0; n],
            refs: vec![Ref::Zero; pages],
            ghost: if self.cfg.keep_ghost { vec![None; pages] } else { Vec::new() },
            pf: vec![false; n],
            pin_until: vec![0; n],
            last_hot: vec![0; n],
        });
        managed
    }

    /// Диапазон уходит из раздела: сначала вернуть все его байты в память хоста (и отображение гостю —
    /// для частей вне удаляемого окна), затем забыть.
    pub fn del_range(&mut self, gpa: u64, bytes: u64, ops: &dyn Ops) -> Result<(), CasError> {
        let mut i = 0;
        while i < self.ranges.len() {
            let r = &self.ranges[i];
            if gpa < r.gpa + r.bytes && r.gpa < gpa + bytes {
                for cl in 0..self.ranges[i].st.len() {
                    match self.ranges[i].st[cl] {
                        Cl::Resident => {}
                        Cl::Probing => {
                            self.map_cl(i, cl, ops);
                            self.ranges[i].st[cl] = Cl::Resident;
                        }
                        Cl::Evicted => {
                            self.restore(i, cl, ops)?;
                            self.map_cl(i, cl, ops);
                        }
                    }
                }
                self.drop_ghosts(i);
                self.ranges.remove(i);
                self.ghost_fifo.retain(|&(ri, _)| ri != i);
                for g in self.ghost_fifo.iter_mut() {
                    if g.0 > i {
                        g.0 -= 1;
                    }
                }
                self.cursor = (0, 0);
            } else {
                i += 1;
            }
        }
        Ok(())
    }

    fn drop_ghosts(&mut self, ri: usize) {
        let gs: Vec<Ref> = self.ranges[ri].ghost.iter_mut().filter_map(|g| g.take()).collect();
        for g in gs {
            self.cas.release(g);
            self.ghost_live -= 1;
        }
    }

    pub fn find_gpa(&self, gpa: u64) -> Option<(usize, usize)> {
        let clb = self.clb();
        self.ranges.iter().enumerate().find_map(|(i, r)| {
            if !r.managed || gpa < r.gpa || gpa >= r.gpa + r.bytes {
                return None;
            }
            let cl = ((gpa - r.gpa) / clb) as usize;
            (cl < r.st.len()).then_some((i, cl))
        })
    }

    pub fn find_hva(&self, a: usize) -> Option<(usize, usize)> {
        let clb = self.clb() as usize;
        self.ranges.iter().enumerate().find_map(|(i, r)| {
            if !r.managed || a < r.hva || a >= r.hva + r.bytes as usize {
                return None;
            }
            let cl = (a - r.hva) / clb;
            (cl < r.st.len()).then_some((i, cl))
        })
    }

    fn cl_addr(&self, ri: usize, cl: usize) -> (u64, *mut u8) {
        let r = &self.ranges[ri];
        let off = cl as u64 * self.clb();
        (r.gpa + off, (r.hva + off as usize) as *mut u8)
    }

    #[cfg(test)]
    pub(crate) fn find_gpa_addr(&self, ri: usize, cl: usize) -> u64 {
        self.cl_addr(ri, cl).0
    }

    fn map_cl(&self, ri: usize, cl: usize, ops: &dyn Ops) -> bool {
        let (g, h) = self.cl_addr(ri, cl);
        ops.map(g, h, self.clb() as usize, true)
    }

    /// Отобразить кластер гостю, когда гость ждёт его на exit'е. Если WHvMapGpaRange не прошёл (часть диапазона
    /// осталась отображённой, временная ошибка гипервизора), снять отображение и повторить: exit по RAM пейджера,
    /// отданный VMM, тот принял бы за MMIO (QEMU эмулирует инструкцию над памятью гостя и падает).
    pub fn remap_cl(&self, ri: usize, cl: usize, ops: &dyn Ops) -> bool {
        if self.map_cl(ri, cl, ops) {
            return true;
        }
        let (g, _) = self.cl_addr(ri, cl);
        for _ in 0..3 {
            let _ = ops.unmap(g, self.clb() as usize);
            if self.map_cl(ri, cl, ops) {
                return true;
            }
        }
        false
    }

    /// Вернуть байты Evicted-кластера в память хоста (без отображения гостю). Сначала распаковка с проверкой
    /// в буфер, затем — при остановленных остальных потоках — коммит и копирование: никто не увидит
    /// закоммиченную, но ещё не заполненную страницу.
    fn restore(&mut self, ri: usize, cl: usize, ops: &dyn Ops) -> Result<(), CasError> {
        self.restore_batch(&[(ri, cl)], ops)
    }

    /// Восстановить пачку Evicted-кластеров за одну остановку потоков.
    fn restore_batch(&mut self, cls: &[(usize, usize)], ops: &dyn Ops) -> Result<(), CasError> {
        let n = self.cfg.cluster_pages;
        let cb = n * PAGE;
        let mut buf = std::mem::take(&mut self.scratch);
        buf.resize(cb * cls.len(), 0);
        for (j, &(ri, cl)) in cls.iter().enumerate() {
            for k in 0..n {
                let r = self.ranges[ri].refs[cl * n + k];
                if let Err(e) = self.cas.get(r, &mut buf[j * cb + k * PAGE..j * cb + (k + 1) * PAGE]) {
                    self.scratch = buf;
                    return Err(e);
                }
            }
        }
        if cls.iter().all(|&(ri, cl)| ops.can_atomic_fill(self.cl_addr(ri, cl).1, cb)) {
            // Без остановки потоков: до подстановки адрес недоступен (placeholder) — поток VMM, который туда
            // обратится, встанет в VEH на замке пейджера и повторит обращение уже по восстановленной памяти.
            let mut done = 0;
            for (j, &(ri, cl)) in cls.iter().enumerate() {
                if ops.atomic_fill(self.cl_addr(ri, cl).1, &buf[j * cb..(j + 1) * cb]) != Some(true) {
                    break;
                }
                done += 1;
            }
            if done < cls.len() {
                for &(pri, pcl) in &cls[..done] {
                    ops.decommit(self.cl_addr(pri, pcl).1, cb); // всё или ничего, как в пути с остановкой
                }
                self.scratch = buf;
                return Err(CasError::NoMemory);
            }
            self.scratch = buf;
            self.st.atomic_restores += cls.len() as u64;
            self.finish_restore(cls);
            return Ok(());
        }
        ops.freeze();
        let mut ok = true;
        for (j, &(ri, cl)) in cls.iter().enumerate() {
            let (_, h) = self.cl_addr(ri, cl);
            if !ops.commit(h, cb) {
                ok = false;
                // ОС не дала память (исчерпан лимит выделения). Уже заполненные кластеры пачки снова отдать ОС:
                // они остаются Evicted, а запись VMM в закоммиченную страницу затёрлась бы повторным восстановлением.
                for &(pri, pcl) in &cls[..=j] {
                    ops.decommit(self.cl_addr(pri, pcl).1, cb);
                }
                break;
            }
            unsafe { std::ptr::copy_nonoverlapping(buf.as_ptr().add(j * cb), h, cb) };
        }
        ops.thaw();
        self.scratch = buf;
        if !ok {
            return Err(CasError::NoMemory);
        }
        self.finish_restore(cls);
        Ok(())
    }

    /// Учёт восстановленных кластеров: ссылки хранилища освобождаются (или остаются базой временно́й дельты).
    fn finish_restore(&mut self, cls: &[(usize, usize)]) {
        let n = self.cfg.cluster_pages;
        for &(ri, cl) in cls {
            for k in 0..n {
                let pi = cl * n + k;
                let r = std::mem::replace(&mut self.ranges[ri].refs[pi], Ref::Zero);
                if self.cfg.keep_ghost && r != Ref::Zero {
                    self.ranges[ri].ghost[pi] = Some(r);
                    self.ghost_live += 1;
                    self.ghost_fifo.push_back((ri, pi));
                } else {
                    self.cas.release(r);
                }
            }
            self.ranges[ri].st[cl] = Cl::Resident;
        }
    }

    fn ckey(ri: usize, cl: usize) -> u64 {
        (ri as u64) << 32 | cl as u64
    }

    /// Запомнить совместный доступ: `key` восстановлен в окне coaccess_ms после недавних восстановлений потока.
    fn note_coaccess(&mut self, stream: u32, key: u64, now: u64) {
        if self.last_restore.len() > 4096 {
            self.last_restore.clear();
        }
        let w = self.cfg.coaccess_ms;
        let recent = self.last_restore.entry(stream).or_default();
        while recent.front().is_some_and(|&(_, t)| now.saturating_sub(t) > w) || recent.len() > 16 {
            recent.pop_front();
        }
        let prevs: Vec<u64> = recent.iter().map(|&(k, _)| k).filter(|&k| k != key).collect();
        recent.push_back((key, now));
        for prev in prevs {
            let set = self.succ.entry(prev).or_default();
            match set.iter().position(|e| e.0 == key) {
                Some(i) => set[i].1 = set[i].1.saturating_add(1).min(8),
                None if set.len() < 8 => set.push((key, 1)),
                None => {
                    // вытеснить самый редкий член, остальным «состарить» счёт
                    let (i, _) = set.iter().enumerate().min_by_key(|(_, e)| e.1).unwrap();
                    set[i] = (key, 1);
                    for e in set.iter_mut() {
                        e.1 = e.1.saturating_sub(1).max(1);
                    }
                }
            }
        }
    }

    /// Demand-восстановление кластера + prefetch его множества co-access (только Evicted, самые частые первыми).
    fn restore_with_prefetch(&mut self, ri: usize, cl: usize, now: u64, stream: u32, ops: &dyn Ops) -> Result<(), CasError> {
        let key = Self::ckey(ri, cl);
        self.note_coaccess(stream, key, now);
        // проверка ранее сделанных предсказаний: запрос этого кластера — попадание; просроченные — промахи
        if let Some(i) = self.pending.iter().position(|&(k, d, _)| k == key && now <= d) {
            let (_, _, ps) = self.pending.swap_remove(i);
            let a = self.acc.entry(ps).or_insert((0.0, 0.0));
            a.0 += 1.0;
            a.1 += 1.0;
            self.st.pf_checks += 1;
            self.st.pf_check_hits += 1;
        }
        let mut expired = Vec::new();
        self.pending.retain(|&(_, d, ps)| {
            if now > d {
                expired.push(ps);
            }
            now <= d
        });
        for ps in expired {
            self.acc.entry(ps).or_insert((0.0, 0.0)).1 += 1.0;
            self.st.pf_checks += 1;
        }
        for a in self.acc.values_mut() {
            if a.1 > 256.0 {
                *a = (a.0 / 2.0, a.1 / 2.0);
            }
        }
        if self.acc.len() > 4096 {
            self.acc.clear();
        }
        let mut batch = vec![(ri, cl)];
        if let Some(set) = self.succ.get(&key) {
            let mut members: Vec<(u64, u8)> = set.clone();
            members.sort_by(|a, b| b.1.cmp(&a.1));
            for (nx, _) in members.into_iter().take(self.cfg.prefetch_depth) {
                let (nri, ncl) = ((nx >> 32) as usize, (nx & 0xffff_ffff) as usize);
                if nri < self.ranges.len() && ncl < self.ranges[nri].st.len() && self.ranges[nri].st[ncl] == Cl::Evicted && !batch.contains(&(nri, ncl)) {
                    batch.push((nri, ncl));
                }
            }
        }
        // Выполнять prefetch, только пока самопроверка подтверждает точность ≥ 50 % (не меньше 16 проверок);
        // каждая 8-я цепочка всё равно идёт на проверку, чтобы оценка не устаревала.
        if batch.len() > 1 {
            self.pf_n += 1;
            let a = self.acc.get(&stream).copied().unwrap_or((0.0, 0.0));
            let active = a.1 >= 16.0 && a.0 >= 0.5 * a.1;
            if stream == 0 {
                self.st.pf_active = active;
            }
            if !active || self.pf_n % 8 == 0 || now < self.shadow_until {
                let deadline = now + self.cfg.coaccess_ms * (batch.len() as u64);
                self.shadow_until = self.shadow_until.max(deadline);
                for &(pri, pcl) in &batch[1..] {
                    let k = Self::ckey(pri, pcl);
                    if let Some(i) = self.pending.iter().position(|p| p.0 == k) {
                        self.pending[i].1 = self.pending[i].1.max(deadline); // уже на проверке — одно предсказание
                    } else if self.pending.len() < 256 {
                        self.pending.push((k, deadline, stream));
                    }
                }
                batch.truncate(1);
            }
        }
        self.restore_batch(&batch, ops)?;
        self.ranges[ri].pf[cl] = false;
        for &(pri, pcl) in &batch[1..] {
            self.map_cl(pri, pcl, ops);
            self.mark_hot(pri, pcl, now);
            self.ranges[pri].pf[pcl] = true;
            self.st.prefetched += 1;
        }
        Ok(())
    }

    fn mark_hot(&mut self, ri: usize, cl: usize, now: u64) {
        let r = &mut self.ranges[ri];
        r.last_hot[cl] = now.max(1);
        r.backoff[cl] = grow(r.backoff[cl]);
        r.next_probe[cl] = now + r.backoff[cl] as u64;
    }

    /// Memory-access exit гостя по GPA этого кластера. Ok(true) — повторить инструкцию.
    /// `stream` — кто обращается (vCPU / поток): для обучения цепочек co-access.
    pub fn on_exit(&mut self, ri: usize, cl: usize, now: u64, stream: u32, ops: &dyn Ops) -> Result<bool, CasError> {
        match self.ranges[ri].st[cl] {
            Cl::Resident => {
                // Другой vCPU (или VEH) уже вернул и отобразил кластер, пока этот exit ждал замок: exit устарел,
                // инструкцию нужно просто повторить. Повторное WHvMapGpaRange по отображённому диапазону завершится
                // ошибкой — это не повод отдавать exit в QEMU как MMIO (на настоящем госте это ломало гостя).
                // Если отображения вдруг действительно нет, эта попытка его вернёт.
                let _ = self.map_cl(ri, cl, ops);
                Ok(true)
            }
            Cl::Probing => {
                if !self.remap_cl(ri, cl, ops) {
                    return Ok(false);
                }
                self.ranges[ri].st[cl] = Cl::Resident;
                self.st.probe_hits += 1;
                if std::mem::take(&mut self.ranges[ri].pf[cl]) {
                    self.st.prefetch_used += 1; // кластер из prefetch'а гостю действительно понадобился
                }
                self.mark_hot(ri, cl, now);
                Ok(true)
            }
            Cl::Evicted => {
                self.restore_with_prefetch(ri, cl, now, stream, ops)?;
                let ok = self.remap_cl(ri, cl, ops);
                self.st.exit_restores += 1;
                self.mark_hot(ri, cl, now);
                Ok(ok)
            }
        }
    }

    /// Буфер ввода-вывода VMM (ReadFile/WriteFile в память гостя). Ядро Windows, в отличие от кода VMM, не
    /// вызывает VEH при обращении к декоммиченной памяти — оно просто возвращает ошибку ввода-вывода (QEMU тогда
    /// останавливает ВМ или отдаёт гостю ошибку диска). Поэтому до вызова все кластеры буфера возвращаются в
    /// память хоста и закрепляются на IO_PIN_MS: не пробуются и не вытесняются. Возвращает число восстановленных.
    pub fn prepare_io(&mut self, hva: usize, len: usize, now: u64, ops: &dyn Ops) -> Result<usize, CasError> {
        let clb = self.clb() as usize;
        let mut todo = Vec::new();
        for ri in 0..self.ranges.len() {
            let r = &self.ranges[ri];
            if !r.managed || hva + len <= r.hva || hva >= r.hva + r.bytes as usize {
                continue;
            }
            let a = hva.max(r.hva) - r.hva;
            let b = (hva + len).min(r.hva + r.bytes as usize) - r.hva;
            for cl in a / clb..((b + clb - 1) / clb).min(r.st.len()) {
                self.ranges[ri].pin_until[cl] = now + IO_PIN_MS;
                if self.ranges[ri].st[cl] == Cl::Evicted {
                    todo.push((ri, cl));
                }
            }
        }
        for chunk in todo.chunks(64) {
            self.restore_batch(chunk, ops)?;
            for &(ri, cl) in chunk {
                self.map_cl(ri, cl, ops);
                self.ranges[ri].pf[cl] = false;
            }
        }
        self.st.io_restores += todo.len() as u64;
        Ok(todo.len())
    }

    /// Обращение самого VMM к памяти Evicted-кластера (access violation). Ok(true) — повторить инструкцию.
    pub fn on_host_fault(&mut self, ri: usize, cl: usize, now: u64, stream: u32, ops: &dyn Ops) -> Result<bool, CasError> {
        match self.ranges[ri].st[cl] {
            Cl::Evicted => {
                self.restore_with_prefetch(ri, cl, now, stream, ops)?;
                self.map_cl(ri, cl, ops);
                self.st.host_restores += 1;
                self.mark_hot(ri, cl, now);
                Ok(true)
            }
            // Resident/Probing: память хоста закоммичена и доступна на запись — отказ был в окне вытеснения
            _ => Ok(true),
        }
    }

    // ---------------- присутствие пользователя (focus / away) ----------------
    //
    // Хост видит ввод пользователя раньше гостя и знает то, чего не знают ни гость, ни Dynamic Memory Hyper-V:
    // смотрит ли человек сейчас на окно ВМ. Пока смотрит (focus), любая проба — это риск exit'а прямо под рукой
    // пользователя, поэтому пейджер в focus не трогает память гостя вовсе. Память освобождается, пока человек
    // отошёл (away). А при возвращении весь тёплый рабочий набор (кластеры, которые гость уже хотя бы раз
    // возвращал) восстанавливается пачками заранее, параллельно с тем, как ввод идёт к гостю по RDP, — гость
    // находит свою память на месте, без тысяч exit'ов по одному кластеру.

    /// Включить/выключить focus. При включении все идущие пробы отменяются: кластер снова отображён гостю,
    /// байты не трогались. Возвращает число отменённых проб.
    pub fn set_focus(&mut self, on: bool, ops: &dyn Ops) -> usize {
        self.set_focus_flag(on);
        if !on {
            return 0;
        }
        self.cancel_probes(usize::MAX, ops)
    }

    /// Только флаг (дёшево, под замком на микросекунды); пробы отменяет cancel_probes порциями.
    pub fn set_focus_flag(&mut self, on: bool) {
        if on && !self.focus {
            self.st.wakes += 1;
        }
        self.focus = on;
    }

    /// Отменить до max идущих проб (кластер снова отображён гостю). На ПК одна отмена всех проб разом держала
    /// замок пейджера десятки мс (26 961 проба, lock_wait_p99 71 мс) — поэтому порциями, замок между ними отпускается.
    pub fn cancel_probes(&mut self, max: usize, ops: &dyn Ops) -> usize {
        let mut n = 0;
        'all: for ri in 0..self.ranges.len() {
            for cl in 0..self.ranges[ri].st.len() {
                if n >= max {
                    break 'all;
                }
                if self.ranges[ri].st[cl] == Cl::Probing && self.remap_cl(ri, cl, ops) {
                    self.ranges[ri].st[cl] = Cl::Resident;
                    n += 1;
                }
            }
        }
        self.st.probes_cancelled += n as u64;
        n
    }

    /// Сколько кластеров сейчас в пробе (сняты с отображения гостя, ещё не вытеснены).
    pub fn probing_count(&self) -> usize {
        self.ranges.iter().map(|r| r.st.iter().filter(|&&c| c == Cl::Probing).count()).sum()
    }

    pub fn focus(&self) -> bool {
        self.focus
    }

    /// Набор пробуждения: вытесненные кластеры, которые гость возвращал за последние window_ms (недавний рабочий
    /// набор), самые свежие первыми, не больше max. Раньше брались все когда-либо тёплые — на ПК это было 733 МиБ
    /// за 16 возвращений, лишняя работа ровно в тот момент, когда пользователь вернулся.
    /// Холодное и давно не нужное остаётся вытесненным — это и есть освобождённая память.
    pub fn wake_set(&self, max: usize, now: u64, window_ms: u64) -> Vec<(usize, usize)> {
        let mut v: Vec<(u64, usize, usize)> = Vec::new();
        for (ri, r) in self.ranges.iter().enumerate() {
            for cl in 0..r.st.len() {
                let t = r.last_hot[cl];
                if r.st[cl] == Cl::Evicted && t > 0 && now.saturating_sub(t) <= window_ms {
                    v.push((t, ri, cl));
                }
            }
        }
        v.sort_by(|a, b| b.0.cmp(&a.0));
        v.into_iter().take(max).map(|(_, ri, cl)| (ri, cl)).collect()
    }

    /// Восстановить пачку из wake_set заранее (одна остановка потоков) и отобразить гостю. Кластеры, которые за
    /// это время уже вернул exit, пропускаются. Следующая проба — не раньше обычного срока кластера.
    pub fn wake_restore(&mut self, cls: &[(usize, usize)], now: u64, ops: &dyn Ops) -> Result<usize, CasError> {
        let todo: Vec<(usize, usize)> = cls.iter().copied()
            .filter(|&(ri, cl)| ri < self.ranges.len() && cl < self.ranges[ri].st.len() && self.ranges[ri].st[cl] == Cl::Evicted)
            .collect();
        if todo.is_empty() {
            return Ok(0);
        }
        self.restore_batch(&todo, ops)?;
        for &(ri, cl) in &todo {
            self.map_cl(ri, cl, ops);
            let r = &mut self.ranges[ri];
            r.next_probe[cl] = now + r.backoff[cl] as u64;
            r.pf[cl] = true; // проба потом покажет, понадобился ли он гостю (prefetch_used)
        }
        self.st.wake_restored += todo.len() as u64;
        Ok(todo.len())
    }

    /// Кандидаты за один проход: пробовать (Resident, срок подошёл) и вытеснять (Probing дольше idle_ms).
    /// В focus кандидатов нет. Сканирует не больше `scan` кластеров от курсора по кругу.
    pub fn candidates(&mut self, now: u64, budget: usize, scan: usize, probe: &mut Vec<(usize, usize)>, idle: &mut Vec<(usize, usize)>) {
        let total: usize = self.ranges.iter().map(|r| r.st.len()).sum();
        if total == 0 || self.focus {
            return;
        }
        let (mut ri, mut cl) = self.cursor;
        for _ in 0..scan.min(total) {
            while ri >= self.ranges.len() || cl >= self.ranges[ri].st.len() {
                if ri >= self.ranges.len() {
                    ri = 0;
                } else {
                    ri += 1;
                }
                cl = 0;
            }
            let r = &self.ranges[ri];
            match r.st[cl] {
                Cl::Resident if probe.len() < budget && now >= r.next_probe[cl] => probe.push((ri, cl)),
                Cl::Probing if now >= r.probe_at[cl] + self.cfg.idle_ms => idle.push((ri, cl)),
                _ => {}
            }
            cl += 1;
        }
        self.cursor = (ri, cl);
    }

    pub fn begin_probe(&mut self, ri: usize, cl: usize, now: u64, ops: &dyn Ops) -> bool {
        if ri >= self.ranges.len() || cl >= self.ranges[ri].st.len() {
            return false;
        }
        let r = &self.ranges[ri];
        if self.focus || r.st[cl] != Cl::Resident || now < r.next_probe[cl] || now < r.pin_until[cl] {
            return false;
        }
        let (g, _) = self.cl_addr(ri, cl);
        if !ops.unmap(g, self.clb() as usize) {
            return false;
        }
        let r = &mut self.ranges[ri];
        r.st[cl] = Cl::Probing;
        r.probe_at[cl] = now;
        self.st.probes += 1;
        true
    }

    /// Вытеснить нетронутый Probing-кластер в em-cas. false — не вытеснен (уже не Probing / не выгодно).
    pub fn evict(&mut self, ri: usize, cl: usize, now: u64, ops: &dyn Ops) -> bool {
        if ri >= self.ranges.len() || cl >= self.ranges[ri].st.len() || self.ranges[ri].st[cl] != Cl::Probing {
            return false;
        }
        if now < self.ranges[ri].pin_until[cl] {
            // стал буфером ввода-вывода, пока был в пробе: не вытесняем, возвращаем гостю
            self.map_cl(ri, cl, ops);
            self.ranges[ri].st[cl] = Cl::Resident;
            return false;
        }
        let n = self.cfg.cluster_pages;
        let (_, h) = self.cl_addr(ri, cl);
        ops.protect_ro(h, n * PAGE); // VMM, пишущий сюда, встанет на замок пейджера и повторит запись после
        let src = unsafe { std::slice::from_raw_parts(h, n * PAGE) };
        let mut refs = [Ref::Zero; 256];
        let (mut zero, mut kept_raw, mut stored) = (0u64, 0usize, 0usize);
        let mut ok = true;
        for k in 0..n {
            let pi = cl * n + k;
            let hint = if self.cfg.keep_ghost { self.ranges[ri].ghost[pi] } else { None };
            // Phase-aware: кластер, который уже возвращали (тёплый), сжимается быстрым кодеком (если задан),
            // холодный — плотным. Без второго кодека put_warm == put.
            let page = &src[k * PAGE..(k + 1) * PAGE];
            let res = if self.ranges[ri].backoff[cl] > 0 { self.cas.put_warm(page, hint) } else { self.cas.put(page, hint) };
            match res {
                Ok((r, kind)) => {
                    refs[k] = r;
                    match kind {
                        Kind::Zero => zero += 1,
                        Kind::Raw => kept_raw += 1,
                        _ => {}
                    }
                    stored += self.cas.stored_len(r);
                }
                Err(_) => {
                    ok = false;
                    for r in refs.iter().take(k) {
                        self.cas.release(*r);
                    }
                    break;
                }
            }
        }
        // Выгода меньше четверти кластера (почти всё несжимаемо) — не вытесняем, кластер надолго горячий.
        if ok && (kept_raw * 4 > n * 3 || stored * 4 > n * PAGE * 3) {
            for r in refs.iter().take(n) {
                self.cas.release(*r);
            }
            ok = false;
        }
        if self.cfg.keep_ghost {
            for k in 0..n {
                if let Some(g) = self.ranges[ri].ghost[cl * n + k].take() {
                    self.cas.release(g);
                    self.ghost_live -= 1;
                }
            }
        }
        if !ok {
            ops.protect_rw(h, n * PAGE);
            self.map_cl(ri, cl, ops);
            let r = &mut self.ranges[ri];
            r.st[cl] = Cl::Resident;
            r.backoff[cl] = 120_000;
            r.next_probe[cl] = now + 120_000;
            self.st.evict_rollbacks += 1;
            return false;
        }
        self.ranges[ri].refs[cl * n..cl * n + n].copy_from_slice(&refs[..n]);
        self.ranges[ri].pf[cl] = false;
        ops.decommit(h, n * PAGE);
        self.ranges[ri].st[cl] = Cl::Evicted;
        self.st.evictions += 1;
        self.st.zero_pages_evicted += zero;
        true
    }

    /// Обслуживание: уплотнить хранилище и ограничить число прошлых версий (временна́я дельта).
    pub fn maintain(&mut self, max_moves: usize, ghost_budget_bytes: u64) -> usize {
        let max_ghost = (ghost_budget_bytes / PAGE as u64) as usize;
        while self.ghost_live > max_ghost {
            let Some((ri, pi)) = self.ghost_fifo.pop_front() else { break };
            if let Some(g) = self.ranges.get_mut(ri).and_then(|r| r.ghost.get_mut(pi)).and_then(|g| g.take()) {
                self.cas.release(g);
                self.ghost_live -= 1;
            }
        }
        if self.ghost_fifo.len() > 4 * max_ghost + 4096 {
            let rs = &self.ranges;
            self.ghost_fifo.retain(|&(ri, pi)| rs.get(ri).and_then(|r| r.ghost.get(pi)).is_some_and(|g| g.is_some()));
        }
        self.cas.compact(max_moves)
    }

    /// Выборки задержек (восстановление целиком, ожидание замка) — копии, чтобы считать квантили вне замка.
    pub fn latency_samples(&self) -> (Vec<u32>, Vec<u32>) {
        (self.restore_us.clone(), self.wait_us.clone())
    }

    pub fn record_hold_us(&mut self, op: usize, us: u64) {
        let v = &mut self.hold_us[op];
        let u = us.min(u32::MAX as u64) as u32;
        if v.len() < 2048 {
            v.push(u);
        } else {
            v[self.hold_n[op] % 2048] = u;
        }
        self.hold_n[op] += 1;
    }

    pub fn hold_samples(&self) -> [Vec<u32>; 6] {
        self.hold_us.clone()
    }

    pub fn record_wait_us(&mut self, us: u64) {
        ring_push(&mut self.wait_us, &mut self.wait_n, us);
    }

    /// Всего кластеров под управлением.
    pub fn clusters(&self) -> usize {
        self.ranges.iter().map(|r| r.st.len()).sum()
    }

    pub fn record_restore_us(&mut self, us: u64) {
        ring_push(&mut self.restore_us, &mut self.restore_n, us);
        let k = (64 - us.max(1).leading_zeros() as usize).saturating_sub(1).min(23);
        self.st.restore_us_hist[k] += 1;
    }

    pub fn stats(&self) -> Stats {
        let mut s = self.st.clone();
        s.focus = self.focus;
        s.guest_bytes = 0;
        s.resident_cl = 0;
        s.probing_cl = 0;
        s.evicted_cl = 0;
        for r in &self.ranges {
            s.guest_bytes += r.bytes;
            for c in &r.st {
                match c {
                    Cl::Resident => s.resident_cl += 1,
                    Cl::Probing => s.probing_cl += 1,
                    Cl::Evicted => s.evicted_cl += 1,
                }
            }
        }
        s.ghost_pages = self.ghost_live as u64;
        if let Some(a) = self.acc.get(&0) {
            s.pf_vcpu_acc_pct = if a.1 > 0.0 { (100.0 * a.0 / a.1) as u32 } else { 0 };
        }
        s
    }
}

#[cfg(test)]
mod tests;
