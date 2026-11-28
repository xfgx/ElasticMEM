//! em-presence: присутствие пользователя у окна гостя — для пейджера em-pager (rust/em-pager/src/win.rs, presence).
//!
//! Хост видит ввод раньше гостя: клик или движение мыши над окном удалённого рабочего стола (mstsc) доходит до
//! гостя по RDP через миллисекунды, а мы узнаём о нём сразу. Отсюда два события в сеансе пользователя:
//!   Local\ElasticMemFocus — взведено, пока человек работает с окном гостя (на переднем плане или под курсором,
//!                           ввод не старше --away-s): пейджер не трогает память гостя;
//!   Local\ElasticMemWake  — импульс на каждое возвращение: пейджер заранее возвращает тёплый рабочий набор.
//! Запуск: em-presence.exe [--away-s 20] [--parent <pid qemu>] [--log файл] [--process mstsc.exe]
//! С --parent завершается вместе с QEMU.

#![cfg_attr(not(windows), allow(dead_code))]

#[cfg(windows)]
mod win {
    #[repr(C)]
    #[derive(Clone, Copy, Default, PartialEq)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }
    #[repr(C)]
    pub struct LastInput {
        pub cb: u32,
        pub time: u32,
    }
    #[link(name = "user32")]
    extern "system" {
        pub fn GetForegroundWindow() -> isize;
        pub fn GetWindowThreadProcessId(h: isize, pid: *mut u32) -> u32;
        pub fn GetCursorPos(p: *mut Point) -> i32;
        pub fn WindowFromPoint(p: Point) -> isize;
        pub fn GetAncestor(h: isize, flags: u32) -> isize;
        pub fn IsIconic(h: isize) -> i32;
        pub fn GetLastInputInfo(li: *mut LastInput) -> i32;
    }
    extern "system" {
        pub fn GetTickCount() -> u32;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        pub fn QueryFullProcessImageNameW(h: isize, flags: u32, buf: *mut u16, n: *mut u32) -> i32;
        pub fn CloseHandle(h: isize) -> i32;
        pub fn CreateEventW(attrs: *mut u8, manual: i32, initial: i32, name: *const u16) -> isize;
        pub fn SetEvent(h: isize) -> i32;
        pub fn ResetEvent(h: isize) -> i32;
        pub fn WaitForSingleObject(h: isize, ms: u32) -> u32;
    }
}

/// Решение по одному опросу: работает ли человек с гостем сейчас. Отдельно от Win32 — для тестов.
#[derive(Default)]
pub struct Presence {
    pub away_ms: u32,
    focus: bool,
    last_on_guest: bool,
    act_tick: u32,
}

#[derive(Debug, PartialEq)]
pub enum Change {
    None,
    /// Пользователь вернулся к гостю: взвести Focus и импульс Wake.
    Wake(&'static str),
    /// Отошёл: сбросить Focus.
    Away(&'static str),
}

impl Presence {
    pub fn new(away_ms: u32) -> Self {
        Presence { away_ms, ..Default::default() }
    }
    /// on_guest — окно гостя на переднем плане (не свёрнуто) или под курсором; idle_ms — с последнего ввода в системе.
    pub fn step(&mut self, now: u32, on_guest: bool, idle_ms: u32) -> Change {
        if on_guest && !self.last_on_guest {
            self.act_tick = now; // окно гостя только что активировали — это уже возвращение, ещё до ввода
        }
        self.last_on_guest = on_guest;
        let since = idle_ms.min(now.wrapping_sub(self.act_tick));
        let active = on_guest && since < self.away_ms;
        let ch = match (self.focus, active) {
            (false, true) => Change::Wake(if idle_ms < self.away_ms { "input" } else { "activate" }),
            (true, false) => Change::Away(if on_guest { "idle" } else { "other-window" }),
            _ => Change::None,
        };
        self.focus = active;
        ch
    }
}

#[cfg(windows)]
fn main() {
    use win::*;
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let away_s: u32 = arg("--away-s").and_then(|v| v.parse().ok()).unwrap_or(20);
    let proc_name = arg("--process").unwrap_or_else(|| "mstsc.exe".into()).to_ascii_lowercase();
    let log = arg("--log");
    let parent = arg("--parent").and_then(|v| v.parse::<u32>().ok()).map(|pid| unsafe { OpenProcess(0x0010_0000, 0, pid) }).filter(|&h| h != 0);
    let say = |s: String| {
        use std::io::Write;
        println!("{s}");
        if let Some(l) = &log {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(l) {
                let _ = writeln!(f, "{s}");
            }
        }
    };
    let ev = |name: &str, manual: bool| {
        let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
        unsafe { CreateEventW(std::ptr::null_mut(), manual as i32, 0, w.as_ptr()) }
    };
    let (focus, wake) = (ev("Local\\ElasticMemFocus", true), ev("Local\\ElasticMemWake", false));
    if focus == 0 || wake == 0 {
        say("EM_PRESENCE error: events not created".into());
        std::process::exit(1);
    }
    say(format!("EM_PRESENCE start away_s={away_s} process={proc_name}"));
    // кэш «pid -> это окно гостя?»: OpenProcess на каждый опрос не нужен
    let mut cache: Vec<(u32, bool)> = Vec::new();
    let mut is_guest = |hwnd: isize| -> bool {
        if hwnd == 0 {
            return false;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if let Some(&(_, g)) = cache.iter().find(|e| e.0 == pid) {
            return g;
        }
        let h = unsafe { OpenProcess(0x1000, 0, pid) };
        let mut g = false;
        if h != 0 {
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            if unsafe { QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut n) } != 0 {
                g = String::from_utf16_lossy(&buf[..n as usize]).to_ascii_lowercase().ends_with(&proc_name);
            }
            unsafe { CloseHandle(h) };
        }
        if cache.len() > 64 {
            cache.clear();
        }
        cache.push((pid, g));
        g
    };
    let mut pr = Presence::new(away_s * 1000);
    let t0 = unsafe { GetTickCount() };
    loop {
        if let Some(h) = parent {
            if unsafe { WaitForSingleObject(h, 0) } == 0 {
                say("EM_PRESENCE stop: parent exited".into());
                unsafe { ResetEvent(focus) };
                return;
            }
        }
        let now = unsafe { GetTickCount() };
        let fg = unsafe { GetForegroundWindow() };
        let fg_guest = fg != 0 && unsafe { IsIconic(fg) } == 0 && is_guest(fg);
        let mut pt = Point::default();
        let hover = unsafe { GetCursorPos(&mut pt) } != 0 && is_guest(unsafe { GetAncestor(WindowFromPoint(pt), 2) });
        let mut li = LastInput { cb: 8, time: now };
        unsafe { GetLastInputInfo(&mut li) };
        let idle = now.wrapping_sub(li.time);
        match pr.step(now, fg_guest || hover, idle) {
            Change::Wake(why) => {
                unsafe { SetEvent(focus); SetEvent(wake) };
                say(format!("EM_PRESENCE t_ms={} focus=1 reason={why} foreground={fg_guest} hover={hover}", now.wrapping_sub(t0)));
            }
            Change::Away(why) => {
                unsafe { ResetEvent(focus) };
                say(format!("EM_PRESENCE t_ms={} focus=0 reason={why}", now.wrapping_sub(t0)));
            }
            Change::None => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("em-presence: only for Windows");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_on_activation_input_and_away_on_idle_or_other_window() {
        let mut p = Presence::new(20_000);
        assert_eq!(p.step(1000, false, 0), Change::None, "ввод в другом окне — не гость");
        // окно гостя активировали после долгого простоя: возвращение сразу, ещё до ввода
        assert_eq!(p.step(100_000, true, 90_000), Change::Wake("activate"));
        assert_eq!(p.step(110_000, true, 100_000), Change::None);
        assert_eq!(p.step(121_000, true, 111_000), Change::Away("idle"), "20 с без ввода");
        // ввод (клик, мышь над окном) — снова возвращение
        assert_eq!(p.step(130_000, true, 5), Change::Wake("input"));
        assert_eq!(p.step(131_000, false, 5), Change::Away("other-window"));
        // счётчик GetTickCount переполняется через 49,7 суток
        let mut q = Presence::new(20_000);
        assert_eq!(q.step(u32::MAX - 10, true, 0), Change::Wake("input"));
        assert_eq!(q.step(5, true, 3), Change::None);
    }
}
