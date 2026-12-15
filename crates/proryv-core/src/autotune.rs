//! Проверка сайтов и автоподбор стратегии.
//!
//! Проверка идёт через curl.exe (есть в Windows 10/11), запросы привязываются к
//! физическому адаптеру — так результат не искажает включённый VPN.

use std::{process::Command, time::Duration};

use serde::{Deserialize, Serialize};

use crate::{
    config::Settings,
    engine::{Engine, RunConfig},
    platform::{self, Filter},
};

/// Адреса для проверки пресета: главная, CDN, медиа.
pub fn test_urls(preset_id: &str) -> Vec<&'static str> {
    match preset_id {
        "youtube" => vec![
            "https://www.youtube.com/generate_204",
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/default.jpg",
            "https://redirector.googlevideo.com/report_mapping",
            "https://youtubei.googleapis.com/",
        ],
        "discord" => vec![
            "https://discord.com/api/v9/experiments",
            "https://cdn.discordapp.com/embed/avatars/0.png",
            "https://gateway.discord.gg/",
        ],
        "roblox" => vec!["https://www.roblox.com/", "https://setup.rbxcdn.com/version"],
        // Сайт, API, обложки/скрипты и сам аудиопоток (HLS идёт с soundcloud.cloud).
        "soundcloud" => vec![
            "https://soundcloud.com/",
            "https://api-v2.soundcloud.com/",
            "https://a-v2.sndcdn.com/",
            "https://playback.media-streaming.soundcloud.cloud/",
        ],
        "general" => vec!["https://rutracker.org/forum/index.php", "https://medium.com/", "https://archive.org/"],
        "social" => vec!["https://www.instagram.com/", "https://x.com/", "https://www.facebook.com/"],
        _ => vec![],
    }
}

/// Адреса проверки с учётом настроек: для «Своих доменов» — сайты из списка пользователя.
pub fn urls_for(preset_id: &str, settings: &Settings) -> Vec<String> {
    if preset_id == "universal" {
        return crate::engine::parse_list(&settings.custom_domains).0.into_iter().take(8).map(|d| format!("https://{d}/")).collect();
    }
    test_urls(preset_id).into_iter().map(String::from).collect()
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Check {
    pub url: String,
    pub ok: bool,
    pub code: u16,
    pub ms: u64,
    /// Код ошибки curl (6 — DNS, 7 — нет соединения, 28 — таймаут, 35 — TLS…).
    pub curl_error: i32,
}

/// Один HTTPS-запрос. `iface` — IP адаптера, к которому привязать запрос.
pub fn curl_check(url: &str, iface: Option<&str>, timeout_s: u32) -> Check {
    let mut cmd = Command::new("curl.exe");
    cmd.args(["-s", "-o", "NUL", "-m", &timeout_s.to_string(), "--connect-timeout", "5", "-w", "%{http_code} %{time_total}"]);
    if let Some(ip) = iface {
        cmd.args(["--interface", ip]);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.arg(url).output();
    let (code, ms, err) = match out {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout);
            let mut it = s.split_whitespace();
            let code = it.next().and_then(|c| c.parse().ok()).unwrap_or(0);
            let secs: f64 = it.next().and_then(|c| c.parse().ok()).unwrap_or(0.0);
            (code, (secs * 1000.0) as u64, o.status.code().unwrap_or(-1))
        }
        Err(_) => (0, 0, -1),
    };
    Check { url: url.to_string(), ok: err == 0 && code > 0, code, ms, curl_error: err }
}

/// Замер скорости «как у видео». Видео YouTube идёт с `rrN---sn-….googlevideo.com`,
/// и DPI тормозит именно эти соединения. Настоящий адрес видео без подписи не скачать,
/// поэтому соединяемся с фронтендом Google под именем видеосервера (SNI googlevideo.com —
/// его видит DPI и наш движок), а внутри просим обычный файл www.gstatic.com (~430 КБ).
pub struct SpeedProbe {
    pub url: &'static str,
    pub connect_to: &'static str,
    pub host: &'static str,
}

/// Тот же файл напрямую с www.gstatic.com — его не тормозят, это «скорость канала».
pub const REF_SPEED: SpeedProbe =
    SpeedProbe { url: "https://www.gstatic.com/firebasejs/10.12.0/firebase-firestore.js", connect_to: "", host: "" };

pub fn speed_probe(preset_id: &str) -> Option<SpeedProbe> {
    (preset_id == "youtube").then_some(SpeedProbe {
        url: "https://rr4---sn-4g5e6nzz.googlevideo.com/firebasejs/10.12.0/firebase-firestore.js",
        connect_to: "::www.gstatic.com:",
        host: "www.gstatic.com",
    })
}

/// Скорость скачивания, байт/с. `None` — замер не удался по нашей вине (сервер ответил
/// не тем), `Some(0)` — соединение не прошло.
pub fn speed_check(p: &SpeedProbe, iface: Option<&str>) -> Option<u64> {
    let mut cmd = Command::new("curl.exe");
    cmd.args(["-s", "-o", "NUL", "-m", "6", "--connect-timeout", "5", "-w", "%{http_code} %{size_download} %{time_total}"]);
    if !p.connect_to.is_empty() {
        cmd.args(["--connect-to", p.connect_to, "-H", &format!("Host: {}", p.host)]);
    }
    if let Some(ip) = iface {
        cmd.args(["--interface", ip]);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let o = cmd.arg(p.url).output().ok()?;
    let s = String::from_utf8_lossy(&o.stdout);
    let mut it = s.split_whitespace();
    let code: u16 = it.next()?.parse().ok()?;
    let size: f64 = it.next()?.parse().ok()?;
    let secs: f64 = it.next()?.parse().ok()?;
    match code {
        0 => Some(0),
        // 200 — скачали; таймаут посреди файла (curl 28) — тоже замер, просто медленный.
        200 if secs > 0.0 => Some((size / secs) as u64),
        _ => None,
    }
}

/// «Медленно»: скорость видео меньше трети скорости канала.
pub fn is_slow(speed: Option<u64>, reference: Option<u64>) -> bool {
    match (speed, reference) {
        (Some(v), Some(r)) => r > 0 && v * 3 < r,
        _ => false,
    }
}

/// Удаётся ли открыть TCP-соединение на 443 порт. curl telnet:// после соединения
/// ждёт данных до таймаута, поэтому смотрим на time_connect, а не на код выхода.
pub fn tcp_connects(ip: &str, iface: Option<&str>) -> bool {
    let mut cmd = Command::new("curl.exe");
    cmd.args(["-s", "-o", "NUL", "-m", "4", "--connect-timeout", "4", "-w", "%{time_connect}"]);
    if let Some(i) = iface {
        cmd.args(["--interface", i]);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.arg(format!("telnet://{ip}:443"))
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<f64>().ok())
        .is_some_and(|t| t > 0.0)
}

/// Есть ли вообще интернет: открывается хоть один незаблокированный сайт.
/// Без этого пропавшая сеть выглядит как поломка обхода и запускает бесполезный переподбор.
pub fn internet_ok(iface: Option<&str>) -> bool {
    check_all(&["https://ya.ru/", "https://vk.com/"], iface).0 > 0
}

/// Проверить все адреса параллельно: время шага — самый медленный сайт, а не сумма.
pub fn check_all(urls: &[&str], iface: Option<&str>) -> (usize, u64, Vec<Check>) {
    let checks: Vec<Check> = std::thread::scope(|s| {
        let jobs: Vec<_> = urls.iter().map(|u| s.spawn(move || curl_check(u, iface, 7))).collect();
        jobs.into_iter().map(|j| j.join().expect("curl_check")).collect()
    });
    let ok = checks.iter().filter(|c| c.ok).count();
    let ms = checks.iter().map(|c| if c.ok { c.ms } else { 7000 }).sum();
    (ok, ms, checks)
}

#[derive(Serialize, Clone, Debug)]
pub struct Progress {
    pub preset: String,
    /// "baseline" — без обхода, иначе id стратегии.
    pub strategy: String,
    pub strategy_name: String,
    pub index: usize,
    pub total: usize,
    pub ok: usize,
    pub of: usize,
    pub ms: u64,
    pub done: bool,
    /// Скорость «как у видео», байт/с (только YouTube).
    pub speed: Option<u64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Outcome {
    pub preset: String,
    pub baseline_ok: usize,
    pub of: usize,
    /// Лучшая стратегия (None — ни одна не помогла или сайт и так открывается).
    pub best: Option<String>,
    pub best_name: Option<String>,
    pub results: Vec<Progress>,
    pub direct_ip: Option<String>,
    /// Скорость канала (тот же файл без торможения), байт/с.
    pub ref_speed: Option<u64>,
}

/// Как включать стратегию на время проверки.
pub trait Trial {
    /// `sid: None` — сайты пресета без обхода (замер «как есть»).
    fn apply(&mut self, preset_id: &str, sid: Option<&str>) -> Result<(), String>;
}

/// Отдельный движок только для проверяемого пресета — когда основной выключен.
pub struct OwnEngine {
    base: Settings,
    engine: Option<Engine>,
}

impl OwnEngine {
    pub fn new(base: &Settings) -> Self {
        OwnEngine { base: base.clone(), engine: None }
    }
}

impl Trial for OwnEngine {
    fn apply(&mut self, preset_id: &str, sid: Option<&str>) -> Result<(), String> {
        if let Some(mut e) = self.engine.take() {
            e.stop();
        }
        let Some(sid) = sid else { return Ok(()) };
        let s = Settings {
            enabled_presets: vec![preset_id.to_string()],
            strategy_override: vec![(preset_id.to_string(), sid.to_string())],
            custom_domains: self.base.custom_domains.clone(),
            excluded_domains: self.base.excluded_domains.clone(),
            random_fakes: self.base.random_fakes,
            block_quic: self.base.block_quic,
            ..Default::default()
        };
        let cfg = RunConfig::from_settings(&s);
        let filter: Filter = cfg.filter();
        let io = platform::open_default(&filter).map_err(|e| e.to_string())?;
        let mut engine = Engine::default();
        engine.start(cfg, io);
        self.engine = Some(engine);
        std::thread::sleep(Duration::from_millis(250));
        Ok(())
    }
}

/// Открыть адреса и замерить скорость — всё параллельно.
fn measure(urls: &[&str], probe: Option<&SpeedProbe>, iface: Option<&str>) -> (usize, u64, Option<u64>) {
    std::thread::scope(|s| {
        let speed = probe.map(|p| s.spawn(move || speed_check(p, iface)));
        let (ok, ms, _) = check_all(urls, iface);
        (ok, ms, speed.and_then(|j| j.join().ok().flatten()))
    })
}

/// Проверить одну стратегию на пресете (кнопка «Проверить» в режиме разработчика).
/// Основной движок на время проверки должен быть остановлен.
pub fn check_one(preset_id: &str, sid: &str, base: &Settings) -> Result<(usize, usize), String> {
    let urls = urls_for(preset_id, base);
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    if urls.is_empty() {
        return Err("для этого пресета нет адресов проверки".into());
    }
    #[cfg(windows)]
    let iface = platform::windivert::direct_source_ip();
    #[cfg(not(windows))]
    let iface: Option<String> = None;
    let mut own = OwnEngine::new(base);
    own.apply(preset_id, Some(sid))?;
    let (ok, _, _) = check_all(&urls, iface.as_deref());
    own.apply(preset_id, None)?;
    Ok((ok, urls.len()))
}

/// Скорость считается хорошей, если не меньше половины скорости канала.
fn fast_enough(speed: Option<u64>, reference: Option<u64>) -> bool {
    match (speed, reference) {
        (Some(v), Some(r)) => v * 2 >= r,
        (Some(0), None) => false,
        _ => true,
    }
}

/// Лучше ли результат, чем базовый: открылось больше сайтов или столько же, но видео заметно быстрее.
fn better(ok: usize, speed: Option<u64>, base_ok: usize, base_speed: Option<u64>) -> bool {
    ok > base_ok || (ok == base_ok && ok > 0 && speed.unwrap_or(0) > base_speed.unwrap_or(u64::MAX).saturating_mul(2))
}

/// Перебрать стратегии пресета и найти лучшую. `prefer` — те, что уже работали
/// (в этой сети), их пробуем первыми. `trial` включает каждую стратегию на время проверки.
/// `baseline` — с чем сравнивать: `None` — без обхода (ручной подбор), `Some(текущая)` —
/// самолечение: обход у пресета не выключается, а сменить можно только на что-то лучше текущей.
pub fn run(
    preset_id: &str,
    base: &Settings,
    prefer: &[String],
    baseline: Option<&str>,
    trial: &mut dyn Trial,
    mut on_progress: impl FnMut(&Progress),
) -> Result<Outcome, String> {
    let preset = crate::base::presets().into_iter().find(|p| p.id == preset_id).ok_or("неизвестный пресет")?;
    let urls = urls_for(preset_id, base);
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    if urls.is_empty() {
        return Err(if preset_id == "universal" { "добавьте сайты в «Свои домены»".into() } else { "для этого пресета нет адресов проверки".into() });
    }
    let all = crate::base::strategies();
    let names: std::collections::HashMap<String, String> = all.iter().map(|s| (s.id.clone(), s.name.clone())).collect();

    #[cfg(windows)]
    let iface = platform::windivert::direct_source_ip();
    #[cfg(not(windows))]
    let iface: Option<String> = None;
    let probe = speed_probe(preset_id);

    // Для своих доменов перебираем все стратегии: ищем одну, которая откроет больше всего сайтов.
    let mut order: Vec<String> = prefer.iter().filter(|id| names.contains_key(*id)).cloned().collect();
    order.extend(preset.strategies.iter().cloned());
    if preset_id == "universal" {
        order.extend(all.iter().map(|s| s.id.clone()).filter(|id| id != "http_hostcase"));
    }
    let mut seen = std::collections::HashSet::new();
    order.retain(|id| seen.insert(id.clone()));
    // Самолечение: текущая только что не прошла перепроверку — снова её не пробуем,
    // иначе она «проходит» случайно и обход скачет туда-обратно.
    order.retain(|id| Some(id.as_str()) != baseline);
    // Стратегия, которая у провайдера работает через раз, два раза подряд проходит легко, три — редко.
    let passes = if baseline.is_some() { 3 } else { 2 };
    let total = order.len() + 1;
    let mut results = Vec::new();

    let baseline = baseline.filter(|id| names.contains_key(*id));
    trial.apply(preset_id, baseline)?;
    let ref_speed = probe.as_ref().and_then(|_| speed_check(&REF_SPEED, iface.as_deref()));
    let (base_ok, base_ms, base_speed) = measure(&urls, probe.as_ref(), iface.as_deref());
    let base_name = if baseline.is_some() { "Текущая стратегия" } else { "Без обхода" };
    let p = Progress {
        preset: preset_id.into(), strategy: "baseline".into(), strategy_name: base_name.into(),
        index: 0, total, ok: base_ok, of: urls.len(), ms: base_ms, done: false, speed: base_speed,
    };
    on_progress(&p);
    results.push(p);

    for (i, sid) in order.iter().enumerate() {
        trial.apply(preset_id, Some(sid))?;
        let (ok, ms, speed) = measure(&urls, probe.as_ref(), iface.as_deref());
        let p = Progress {
            preset: preset_id.into(), strategy: sid.clone(), strategy_name: names.get(sid).cloned().unwrap_or_default(),
            index: i + 1, total, ok, of: urls.len(), ms, done: false, speed,
        };
        on_progress(&p);
        results.push(p);
        // Всё открылось быстро — проверяем ещё раз (одна удача бывает случайной) и заканчиваем.
        if ok == urls.len() && ms < 3000 && fast_enough(speed, ref_speed) {
            let mut stable = true;
            for _ in 1..passes {
                let (ok2, _, speed2) = measure(&urls, probe.as_ref(), iface.as_deref());
                if ok2 != urls.len() || !fast_enough(speed2, ref_speed) {
                    // Повтор не прошёл — засчитываем худший замер и ищем дальше.
                    if let Some(last) = results.last_mut() {
                        last.ok = ok2;
                        last.speed = speed2;
                    }
                    stable = false;
                    break;
                }
            }
            if stable {
                break;
            }
        }
    }
    trial.apply(preset_id, baseline)?;

    // Скорость сравниваем грубо (шаг 200 КБ/с), чтобы шум замера не решал за открывшиеся сайты.
    let bucket = |r: &Progress| r.speed.map_or(0, |v| v / 200_000);
    let best = results
        .iter()
        .filter(|r| r.strategy != "baseline")
        // Лучше, чем без обхода: открылось больше сайтов или всё открылось и так, но видео заметно быстрее.
        .filter(|r| better(r.ok, r.speed, base_ok, base_speed))
        .max_by(|a, b| a.ok.cmp(&b.ok).then(bucket(a).cmp(&bucket(b))).then(b.ms.cmp(&a.ms)));
    // Самолечение: если связь пропала, пока мерили текущую стратегию, любая следующая окажется «лучше»,
    // и обход переключился бы на случайную. Поэтому перед сменой меряем текущую ещё раз.
    let best = match (baseline, best) {
        (Some(_), Some(b)) => {
            let (ok, _, speed) = measure(&urls, probe.as_ref(), iface.as_deref());
            better(b.ok, b.speed, ok, speed).then_some(b)
        }
        (_, b) => b,
    };
    let best = best.map(|r| (r.strategy.clone(), r.strategy_name.clone()));
    Ok(Outcome {
        preset: preset_id.into(),
        baseline_ok: base_ok,
        of: urls.len(),
        best_name: best.as_ref().map(|b| b.1.clone()),
        best: best.map(|b| b.0),
        results,
        direct_ip: iface,
        ref_speed,
    })
}

// ---------------------------------------------------------------- диагностика

#[derive(Serialize, Clone, Debug)]
pub struct Diagnosis {
    pub host: String,
    pub ips: Vec<String>,
    /// "ok" | "dns" | "ip" | "dpi" | "other"
    pub verdict: String,
    pub message: String,
    pub direct: Option<Check>,
    /// Проверка шла напрямую через физический адаптер (мимо VPN).
    pub direct_path: bool,
}

pub fn diagnose(host: &str) -> Diagnosis {
    use std::net::ToSocketAddrs;
    let host = host.trim().trim_start_matches("https://").trim_start_matches("http://").split('/').next().unwrap_or("").to_string();
    #[cfg(windows)]
    let iface = platform::windivert::direct_source_ip();
    #[cfg(not(windows))]
    let iface: Option<String> = None;

    let ips: Vec<String> = (host.as_str(), 443)
        .to_socket_addrs()
        .map(|a| a.filter(|s| s.is_ipv4()).map(|s| s.ip().to_string()).collect())
        .unwrap_or_default();
    let mk = |verdict: &str, message: String, direct: Option<Check>| Diagnosis {
        host: host.clone(), ips: ips.clone(), verdict: verdict.into(), message, direct, direct_path: iface.is_some(),
    };
    if host.is_empty() {
        return mk("other", "Введите адрес сайта".into(), None);
    }
    if ips.is_empty() {
        return mk("dns", "Не удалось узнать адрес сайта (DNS). Проверьте имя сайта.".into(), None);
    }
    if ips.iter().any(|ip| ip.starts_with("198.18.") || ip.starts_with("198.19.")) {
        return mk("other", "Адрес выдан VPN-клиентом (fake-IP) — сайт идёт через VPN, проверить его напрямую нельзя.".into(), None);
    }
    let bogus = ips.iter().any(|ip| ip.starts_with("0.") || ip.starts_with("127.") || ip.starts_with("10.") || ip == "195.208.4.1");
    if bogus {
        return mk("dns", format!("DNS вернул подменённый адрес ({}). Это DNS-блокировка — включите «Безопасный DNS» в браузере или смените DNS в Windows на 1.1.1.1.", ips[0]), None);
    }
    if !tcp_connects(&ips[0], iface.as_deref()) {
        return mk("ip", format!("Сервер {} недоступен даже по TCP — похоже на блокировку по IP. Обход DPI тут не поможет, нужен VPN/прокси.", ips[0]), None);
    }
    let https = curl_check(&format!("https://{host}/"), iface.as_deref(), 8);
    if https.ok {
        return mk("ok", format!("Сайт открывается (HTTP {}, {} мс).", https.code, https.ms), Some(https));
    }
    mk(
        "dpi",
        "Соединение есть, но рукопожатие TLS обрывается — это блокировка DPI. Добавьте сайт в «Свои домены» и подберите стратегию.".into(),
        Some(https),
    )
}

/// Итог проверки пресета для человека: "ok" | "slow" | "partial" | "fail" | "none" (нечего проверять).
pub fn health_verdict(opened: usize, total: usize, slow: bool) -> &'static str {
    if total == 0 {
        "none"
    } else if opened == 0 {
        "fail"
    } else if opened < total {
        "partial"
    } else if slow {
        "slow"
    } else {
        "ok"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_verdicts() {
        assert_eq!(health_verdict(0, 0, false), "none");
        assert_eq!(health_verdict(0, 4, false), "fail");
        assert_eq!(health_verdict(0, 4, true), "fail");
        assert_eq!(health_verdict(3, 4, false), "partial");
        assert_eq!(health_verdict(4, 4, true), "slow");
        assert_eq!(health_verdict(4, 4, false), "ok");
    }

    #[derive(Default)]
    struct Recorded(Vec<Option<String>>);

    impl Trial for Recorded {
        fn apply(&mut self, _: &str, sid: Option<&str>) -> Result<(), String> {
            self.0.push(sid.map(String::from));
            Ok(())
        }
    }

    /// Сайт, который сразу отказывает в соединении: проверка ничего не ждёт.
    fn dead_site() -> Settings {
        Settings { custom_domains: vec!["127.0.0.1:9".into()], ..Default::default() }
    }

    #[test]
    fn healing_never_turns_the_bypass_off() {
        let mut t = Recorded::default();
        let out = run("universal", &dead_site(), &[], Some("alt11"), &mut t, |_| {}).unwrap();
        assert!(t.0.iter().all(Option::is_some), "пресет на время проверки остался без обхода: {:?}", t.0);
        assert_eq!(t.0.iter().filter(|s| s.as_deref() == Some("alt11")).count(), 2, "сломанную текущую не перебираем: {:?}", t.0);
        assert_eq!(t.0.first().unwrap().as_deref(), Some("alt11"));
        assert_eq!(t.0.last().unwrap().as_deref(), Some("alt11"), "после проверки возвращаем текущую");
        assert_eq!(out.best, None, "ничего не лучше текущей — не переключаем");
    }

    #[test]
    fn switch_only_when_really_better() {
        assert!(better(4, None, 2, None));
        assert!(!better(4, None, 4, None), "текущая снова открыла всё — оставляем её");
        assert!(!better(3, None, 4, None));
        assert!(better(4, Some(900_000), 4, Some(100_000)), "то же, но видео в разы быстрее");
        assert!(!better(0, Some(900_000), 0, Some(100_000)), "ничего не открылось — скорость не в счёт");
    }

    #[test]
    fn manual_tune_still_compares_with_no_bypass() {
        let mut t = Recorded::default();
        run("universal", &dead_site(), &[], None, &mut t, |_| {}).unwrap();
        assert_eq!(t.0.first(), Some(&None));
    }
}
