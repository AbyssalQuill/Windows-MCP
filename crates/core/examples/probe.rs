use wm_core::{Stopwatch, win};

fn main() {
    win::init_process();
    let t = Stopwatch::start();
    let mons = win::monitors();
    let t_mon = t.ms();
    let t2 = Stopwatch::start();
    let wins = win::enum_windows(Default::default());
    let t_win = t2.ms();
    let t3 = Stopwatch::start();
    let fg = win::foreground_window();
    let found = win::find_windows("claude");
    let t_find = t3.ms();
    for m in &mons {
        println!("monitor {} {} primary={} rect={} work={} dpi={}", m.index, m.device, m.primary, m.rect, m.work, m.dpi);
    }
    for w in &wins {
        println!("z={:2} {:>10} {:<12} {:?} {} {:?}", w.z, w.hwnd, w.process, w.state, w.frame, w.title);
    }
    println!("fg={fg:?} claude={:?}", found.first().map(|w| (&w.title, w.hwnd)));
    println!("monitors {t_mon:.3} ms, enum_windows {t_win:.3} ms ({} windows), find {t_find:.3} ms", wins.len());
}
