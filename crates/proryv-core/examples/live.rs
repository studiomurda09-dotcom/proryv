//! «Живой обход» на настоящем провайдере: live.exe [пресет…]
//! Сколько сайтов открывает без обхода, с обычной стратегией и с каждой собранной.
//! Нужны права администратора и PRORYV_WINDIVERT_DIR (или WinDivert рядом с exe).

use proryv_core::{
    autotune::{urls_for, Measured, OwnEngine, Trial},
    base,
    config::Settings,
    live::Gene,
    platform::{procs, windivert},
};

fn show(name: &str, m: &Measured, of: usize) {
    let bad: Vec<String> = m.checks.iter().filter(|c| !c.ok).map(|c| format!("{} {}", c.url.split('/').nth(2).unwrap_or(""), c.reason)).collect();
    println!("  {name:<34} {}/{of}  {} мс  {}", m.ok, m.ms, bad.join(", "));
}

fn main() {
    let start = std::time::Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let presets = if args.is_empty() { vec!["youtube".into(), "discord".into()] } else { args };
    let iface = windivert::direct_source_ip();
    println!("прямой адаптер найден: {}, другие обходы и VPN: {:?}", iface.is_some(), procs::conflicts().iter().map(|c| &c.name).collect::<Vec<_>>());
    if iface.is_none() {
        return println!("без прямого адаптера проверка пошла бы через VPN — выходим");
    }
    let s = Settings { live: true, ..Settings::default() };
    let mut t = OwnEngine::new(&s);
    for p in &presets {
        let urls = urls_for(p, &s);
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        println!("[{p}]");
        let mut run = |name: &str, r: Result<(), String>, t: &mut OwnEngine| match r {
            Ok(()) => show(name, &t.measure(&urls, None, iface.as_deref()), urls.len()),
            Err(e) => println!("  {name}: ошибка {e}"),
        };
        let r = t.apply(p, None);
        run("без обхода", r, &mut t);
        let first = base::presets().into_iter().find(|x| &x.id == p).and_then(|x| x.strategies.first().cloned()).unwrap_or_default();
        let r = t.apply(p, Some(&first));
        run(&format!("обычная {first}"), r, &mut t);
        for g in Gene::primitives() {
            let st = g.strategy();
            let r = t.apply_new(p, &st);
            run(&st.name, r, &mut t);
        }
    }
    println!("всего {:.0} с", start.elapsed().as_secs_f32());
}
