//! Автоподбор, самолечение и сторож.
//!
//! Подбор при включённом обходе идёт «на ходу»: проверяемый пресет получает пробную
//! стратегию прямо в работающем движке, а остальные пресеты (Discord с голосом и т.д.)
//! в это время продолжают работать. Раньше на весь перебор обход выключался целиком.

use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    panic::{catch_unwind, AssertUnwindSafe},
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use proryv_core::{
    autotune::{self, OwnEngine, Outcome, Progress, Trial},
    base,
    config::Settings,
    engine::RunConfig,
    live::Learned,
    platform::procs,
    strategy::Strategy,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};

use crate::{is_en, is_running, notify, preset_title, start_engine, AppState, Lock};
use proryv_core::engine::EngineState;

/// Запись в истории самолечения (видна в «Диагностике» и в отчёте).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HealEvent {
    /// Unix-время, секунды.
    pub at: u64,
    pub preset: String,
    /// "retrans" — соединения не проходят, "watch" — сторож не открыл сайт,
    /// "slow" — видео тормозит, "network" — сменилась сеть, "manual" — кнопка.
    pub reason: Cow<'static, str>,
    /// "fixed" — нашли и включили, "not_found" — не нашли, "false_alarm" — перепроверка прошла,
    /// "known" — включили стратегию, которая уже работала в этой сети.
    pub result: Cow<'static, str>,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// Последняя проверка сторожа по пресету (для пометки «Медленно» на главной).
#[derive(Serialize, Clone)]
pub struct PresetHealth {
    pub ok: usize,
    pub of: usize,
    /// Закрыты по IP или подменён DNS: (сайт, причина). Стратегия тут не виновата.
    pub blocked: Vec<(String, String)>,
    pub speed: Option<u64>,
    pub ref_speed: Option<u64>,
    pub slow: bool,
    pub at: u64,
}

const HISTORY_CAP: usize = 30;
/// После лечения пресет не трогаем столько времени.
const COOLDOWN: Duration = Duration::from_secs(10 * 60);
/// «Не нашлась стратегия» показываем не чаще.
const FAIL_NOTIFY_EVERY: Duration = Duration::from_secs(60 * 60);
const WATCH_EVERY: Duration = Duration::from_secs(5 * 60);
/// Скорость сторож мерит реже: это ~0,4 МБ трафика, а у многих мобильный интернет.
const SPEED_EVERY: Duration = Duration::from_secs(15 * 60);

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn direct_ip() -> Option<String> {
    #[cfg(windows)]
    return proryv_core::platform::windivert::direct_source_ip();
    #[cfg(not(windows))]
    None
}

/// Ключ сети, для которой запоминаем стратегии: провайдер (ASN), а если он не
/// определился — подсеть прямого адаптера. В отчёт и интерфейс подсеть не попадает.
pub fn net_key() -> String {
    if let Some(i) = base::isp() {
        return format!("AS{}", i.asn);
    }
    match direct_ip().and_then(|ip| ip.rsplit_once('.').map(|(net, _)| net.to_string())) {
        Some(net) => format!("lan:{net}"),
        None => "unknown".into(),
    }
}

pub fn log_event(state: &AppState, ev: HealEvent) {
    let mut h = state.heal_log.lk();
    h.push_front(ev);
    h.truncate(HISTORY_CAP);
    write_json(&state.data_dir.join(HISTORY_FILE), &*h);
}

// ---------------------------------------------------------------- память между запусками

const HISTORY_FILE: &str = "history.json";
const LEARNED_FILE: &str = "learned.json";
/// Сколько сетей помним.
const LEARNED_NETS: usize = 30;

fn write_json<T: Serialize>(path: &Path, v: &T) {
    let tmp = path.with_extension("tmp");
    if let Ok(text) = serde_json::to_vec(v) {
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn read_json<T: for<'a> Deserialize<'a> + Default>(path: &Path) -> T {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn load_history(dir: &Path) -> VecDeque<HealEvent> {
    read_json(&dir.join(HISTORY_FILE))
}

pub fn load_learned(dir: &Path) -> HashMap<String, Vec<Learned>> {
    read_json(&dir.join(LEARNED_FILE))
}

/// Сохранить, чему «Живой обход» научился в текущей сети.
pub fn save_learned(state: &AppState) {
    if !state.settings.lk().live {
        return;
    }
    let now = state.engine.lk().learned();
    let mut l = state.learned.lk();
    let (net, all) = &mut *l;
    if net.is_empty() || all.get(net).map_or(now.is_empty(), |old| *old == now) {
        return;
    }
    if all.len() >= LEARNED_NETS && !all.contains_key(net) {
        all.clear();
    }
    all.insert(net.clone(), now);
    write_json(&state.data_dir.join(LEARNED_FILE), all);
}

/// Сеть сменилась (или только что определилась) — берём память этой сети.
fn switch_net(state: &AppState) {
    let net = net_key();
    if state.learned.lk().0 == net {
        return;
    }
    save_learned(state);
    let list = {
        let mut l = state.learned.lk();
        l.0 = net.clone();
        l.1.get(&net).cloned().unwrap_or_default()
    };
    state.engine.lk().restore_learned(&list);
}

// ---------------------------------------------------------------- подбор

/// Пока это значение живо, идёт подбор. Снимается само, даже если подбор упал с ошибкой:
/// иначе кнопка «Подобрать» и самолечение не работали бы до перезапуска программы.
pub struct Busy<'a>(&'a AppState);

impl<'a> Busy<'a> {
    pub fn take(state: &'a AppState) -> Result<Busy<'a>, String> {
        if state.autotune_running.swap(true, Ordering::SeqCst) {
            return Err("Подбор уже идёт".into());
        }
        Ok(Busy(state))
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.engine.lk().set_trial(None);
        self.0.autotune_running.store(false, Ordering::SeqCst);
    }
}

pub fn current_strategy(settings: &Settings, preset: &str) -> Option<String> {
    settings
        .strategy_override
        .iter()
        .find(|(p, _)| p == preset)
        .map(|(_, s)| s.clone())
        .or_else(|| base::presets().into_iter().find(|p| p.id == preset).and_then(|p| p.strategies.first().cloned()))
}

/// Проба на ходу: стратегия меняется в работающем движке только для одного пресета.
struct LiveTrial<'a> {
    state: &'a AppState,
    settings: &'a Settings,
}

impl Trial for LiveTrial<'_> {
    fn apply(&mut self, preset_id: &str, sid: Option<&str>) -> Result<(), String> {
        let strategy = match sid {
            Some(id) => Some(base::strategies().into_iter().find(|s| s.id == id).ok_or("неизвестная стратегия")?),
            None => None,
        };
        self.state.engine.lk().set_trial(RunConfig::trial_rule(self.settings, preset_id, strategy));
        Ok(())
    }
    fn apply_new(&mut self, preset_id: &str, s: &Strategy) -> Result<(), String> {
        self.state.engine.lk().set_trial(RunConfig::trial_rule(self.settings, preset_id, Some(s.clone())));
        Ok(())
    }
}

/// Подобрать стратегию и, если нашлась, сохранить её (и запомнить для этой сети).
/// `site` — подобрать только для одного сайта из «Своих доменов», остальные не трогая.
/// Вызывающий держит [`Busy`].
pub fn run_tune(app: &AppHandle, preset: &str, site: Option<&str>, source: &'static str) -> Result<Outcome, String> {
    let state = app.state::<AppState>();
    let rivals = procs::rivals();
    if let Some(r) = rivals.first() {
        return Err(format!("Сначала остановите {}: пока он работает, результат подбора будет неверным.", r.name));
    }
    let mut settings = state.settings.lk().clone();
    if let Some(site) = site {
        settings.custom_domains = vec![site.to_string()];
        settings.site_strategy.clear();
    }
    let net = net_key();
    let prefer: Vec<String> = settings.good_for(&net, preset).map(String::from).into_iter().collect();
    let progress = |p: &Progress| {
        if source == "manual" {
            let _ = app.emit("autotune", p);
        }
    };
    let live = is_running(&state) && settings.enabled_presets.iter().any(|p| p == preset);
    // Самолечение сравнивает с текущей стратегией: пресет не остаётся без обхода во время проверки.
    let current = (source == "heal").then(|| current_strategy(&settings, preset)).flatten();
    let res = if live {
        let mut t = LiveTrial { state: &state, settings: &settings };
        let res = autotune::run(preset, &settings, &prefer, current.as_deref(), &mut t, progress);
        state.engine.lk().set_trial(None);
        res
    } else {
        let was_running = is_running(&state);
        state.engine.lk().pause();
        let mut own = OwnEngine::new(&settings);
        let res = autotune::run(preset, &settings, &prefer, current.as_deref(), &mut own, progress);
        drop(own);
        if was_running {
            start_engine(&state);
        }
        res
    };
    if let Some((best, made)) = res.as_ref().ok().and_then(|o| Some((o.best.clone()?, o.made.clone()))) {
        {
            let mut s = state.settings.lk();
            if let Some(made) = made {
                s.keep_live(preset, made);
                base::set_live(&s.live_strategies);
            }
            if let Some(site) = site {
                s.site_strategy.retain(|(d, _)| d != site);
                s.site_strategy.push((site.to_string(), best.clone()));
            } else {
                s.strategy_override.retain(|(p, _)| p != preset);
                s.strategy_override.push((preset.to_string(), best.clone()));
                s.remember_good(&net, preset, &best);
            }
            let _ = s.save(&state.settings_path);
        }
        if live {
            start_engine(&state);
        }
    }
    res
}

/// Подбор, который не может уронить поток: ошибка внутри него превращается в сообщение.
fn run_tune_safe(app: &AppHandle, preset: &str, site: Option<&str>, source: &'static str) -> Result<Outcome, String> {
    catch_unwind(AssertUnwindSafe(|| run_tune(app, preset, site, source)))
        .unwrap_or_else(|_| Err("Внутренняя ошибка подбора. Соберите отчёт в «Диагностике» — она уже записана.".into()))
}

#[derive(Serialize, Clone)]
struct TuneDone {
    /// "manual" — кнопка, "heal" — самолечение.
    source: &'static str,
    result: Result<Outcome, String>,
}

/// Запустить автоподбор в фоне. Прогресс — события "autotune", итог — "autotune-done".
#[tauri::command]
pub fn autotune_start(app: AppHandle, preset: String, site: Option<String>) -> Result<(), String> {
    if app.state::<AppState>().autotune_running.load(Ordering::SeqCst) {
        return Err("Подбор уже идёт".into());
    }
    if let Some(r) = procs::rivals().first() {
        return Err(format!("Сначала остановите {}: пока он работает, результат подбора будет неверным.", r.name));
    }
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let busy = match Busy::take(&state) {
            Ok(b) => b,
            Err(e) => {
                let _ = app.emit("autotune-done", TuneDone { source: "manual", result: Err(e) });
                return;
            }
        };
        let from = current_strategy(&state.settings.lk(), &preset);
        let result = run_tune_safe(&app, &preset, site.as_deref(), "manual");
        drop(busy);
        let to = result.as_ref().ok().and_then(|o| o.best.clone());
        log_event(&app.state::<AppState>(), HealEvent {
            at: now_secs(), preset: preset.clone(), reason: "manual".into(),
            result: if to.is_some() { "fixed" } else { "not_found" }.into(), from, to,
        });
        let _ = app.emit("autotune-done", TuneDone { source: "manual", result });
    });
    Ok(())
}

#[tauri::command]
pub fn heal_history(state: State<AppState>) -> Vec<HealEvent> {
    state.heal_log.lk().iter().cloned().collect()
}

#[tauri::command]
pub fn preset_health(state: State<AppState>) -> HashMap<String, PresetHealth> {
    state.watch.lk().clone()
}

#[derive(Serialize)]
pub struct SpeedReport {
    /// Скорость «как у видео YouTube» и скорость канала, байт/с.
    youtube: Option<u64>,
    reference: Option<u64>,
    slow: bool,
    /// SoundCloud: открылось адресов из скольких и за сколько мс (самый медленный).
    soundcloud_ok: usize,
    soundcloud_of: usize,
    soundcloud_ms: u64,
}

/// Кнопка «Измерить скорость» в «Диагностике»: как сейчас грузится видео и музыка.
#[tauri::command]
pub async fn speed_test() -> SpeedReport {
    tauri::async_runtime::spawn_blocking(|| {
        let iface = direct_ip();
        let iface = iface.as_deref();
        let probe = autotune::speed_probe("youtube").expect("youtube probe");
        let sc = autotune::test_urls("soundcloud");
        std::thread::scope(|s| {
            let yt = s.spawn(|| autotune::speed_check(&probe, iface));
            let reference = s.spawn(|| autotune::speed_check(&autotune::REF_SPEED, iface));
            let (ok, _, checks) = autotune::check_all(&sc, iface);
            let ms = checks.iter().filter(|c| c.ok).map(|c| c.ms).max().unwrap_or(0);
            let (youtube, reference) = (yt.join().ok().flatten(), reference.join().ok().flatten());
            SpeedReport {
                youtube,
                reference,
                slow: autotune::is_slow(youtube, reference),
                soundcloud_ok: ok,
                soundcloud_of: sc.len(),
                soundcloud_ms: ms,
            }
        })
    })
    .await
    .expect("speed_test")
}

/// Проверка пресета сторожем: адреса и (для YouTube, если `speed`) скорость видео.
fn probe_preset(preset: &str, settings: &Settings, speed: bool) -> Option<PresetHealth> {
    let urls = autotune::urls_for(preset, settings);
    if urls.is_empty() {
        return None;
    }
    let iface = direct_ip();
    let iface = iface.as_deref();
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let probe = speed.then(|| autotune::speed_probe(preset)).flatten();
    let (ok, checks, speed, ref_speed) = std::thread::scope(|s| {
        let sp = probe.as_ref().map(|p| s.spawn(move || autotune::speed_check(p, iface)));
        let rf = probe.as_ref().map(|_| s.spawn(move || autotune::speed_check(&autotune::REF_SPEED, iface)));
        let (ok, _, checks) = autotune::check_all(&urls, iface);
        (ok, checks, sp.and_then(|j| j.join().ok().flatten()), rf.and_then(|j| j.join().ok().flatten()))
    });
    let blocked = checks
        .iter()
        .filter(|c| c.reason == "ip" || c.reason == "dns")
        .map(|c| (c.url.split('/').nth(2).unwrap_or("").to_string(), c.reason.clone()))
        .collect();
    Some(PresetHealth { ok, of: urls.len(), blocked, speed, ref_speed, slow: autotune::is_slow(speed, ref_speed), at: now_secs() })
}

/// Сломан ли пресет: не всё открылось или видео тормозит. Сайты, закрытые по IP, не считаем:
/// раньше из-за Instagram самолечение каждые 10 минут без толку перебирало стратегии.
fn broken(h: &PresetHealth) -> Option<&'static str> {
    if h.ok + h.blocked.len() < h.of {
        Some("watch")
    } else if h.slow {
        Some("slow")
    } else {
        None
    }
}

/// Сторож: проверить включённые пресеты и запомнить результат. Возвращает сломанные.
fn watch_presets(state: &AppState, settings: &Settings, speed: bool) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    for p in &settings.enabled_presets {
        let Some(h) = probe_preset(p, settings, speed) else { continue };
        // Скорость без нового замера берём из прошлого: пометка «Медленно» не должна мигать.
        let h = match (speed, state.watch.lk().get(p)) {
            (false, Some(old)) if old.speed.is_some() => PresetHealth { speed: old.speed, ref_speed: old.ref_speed, slow: old.slow, ..h },
            _ => h,
        };
        if let Some(reason) = broken(&h) {
            out.push((p.clone(), reason));
        }
        state.watch.lk().insert(p.clone(), h);
    }
    out
}

/// Перед лечением перепроверяем: одна неудачная проверка бывает и на рабочей стратегии
/// (просела сеть, сайт моргнул). Лечим, только если сломано оба раза.
fn confirm_broken(preset: &str, settings: &Settings) -> bool {
    for i in 0..2 {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(3));
        }
        match probe_preset(preset, settings, true) {
            Some(h) if broken(&h).is_none() => return false,
            None => return false,
            _ => {}
        }
    }
    true
}

/// Сеть сменилась: заново определяем провайдера и включаем то, что в этой сети уже работало.
fn on_network_change(app: &AppHandle) {
    // Даём сети подняться.
    std::thread::sleep(Duration::from_secs(4));
    // Интернет мог ещё не появиться: пробуем несколько раз, а не узнали — оставляем прежнего
    // провайдера (раньше он стирался, и обход переходил на стратегии «для всех»).
    for i in 0..3 {
        if i > 0 {
            std::thread::sleep(Duration::from_secs(10));
        }
        if let Some(isp) = base::detect_isp() {
            set_isp_and_apply(app, isp);
            return;
        }
    }
    apply_known(app);
}

/// Записать провайдера и применить то, что из этого следует: его стратегии из базы
/// и стратегии, которые уже работали в его сети.
fn set_isp_and_apply(app: &AppHandle, isp: base::Isp) {
    let before = base::presets();
    base::set_isp(Some(isp));
    let _ = app.emit("base-updated", crate::isp_info());
    let state = app.state::<AppState>();
    if base::presets() != before && is_running(&state) && !state.autotune_running.load(Ordering::SeqCst) {
        let _ = app.emit("status", start_engine(&state));
    }
    apply_known(app);
}

/// Номера адаптеров VPN-туннелей. После обрыва связи VPN поднимает туннель заново,
/// часто с новым номером, а исключён из перехвата был старый.
fn tunnel_ids() -> Vec<u32> {
    #[cfg(windows)]
    return proryv_core::platform::windivert::tunnel_interfaces().into_iter().map(|(i, _)| i).collect();
    #[cfg(not(windows))]
    Vec::new()
}

/// Если в текущей сети для включённых пресетов уже что-то работало — включить это сразу.
pub fn apply_known(app: &AppHandle) {
    let state = app.state::<AppState>();
    switch_net(&state);
    let net = net_key();
    let mut switched = Vec::new();
    {
        let mut s = state.settings.lk();
        let presets = s.enabled_presets.clone();
        for p in presets {
            let Some(good) = s.good_for(&net, &p).map(String::from) else { continue };
            let cur = current_strategy(&s, &p);
            if cur.as_deref() != Some(good.as_str()) {
                s.strategy_override.retain(|(id, _)| *id != p);
                s.strategy_override.push((p.clone(), good.clone()));
                switched.push((p, cur, good));
            }
        }
        if !switched.is_empty() {
            let _ = s.save(&state.settings_path);
        }
    }
    if switched.is_empty() {
        return;
    }
    if is_running(&state) {
        let _ = app.emit("status", start_engine(&state));
    }
    let en = is_en(&state);
    let names: Vec<String> = switched.iter().map(|(p, _, _)| preset_title(p, en)).collect();
    notify(
        app,
        ("Сеть сменилась", "Network changed"),
        (
            format!("Включили стратегии, которые уже работали в этой сети: {}.", names.join(", ")),
            format!("Switched to strategies that already worked on this network: {}.", names.join(", ")),
        ),
    );
    for (p, from, to) in switched {
        log_event(&state, HealEvent { at: now_secs(), preset: p, reason: "network".into(), result: "known".into(), from, to: Some(to) });
    }
    let _ = app.emit("heal-log", ());
    let _ = app.emit("overrides-changed", ());
}

/// Самолечение: раз в 20 с смотрим долю повторных ClientHello по пресетам.
/// Сторож: раз в 5 минут сам открывает адреса проверки (раз в 15 — ещё и мерит скорость
/// видео), так что поломка и торможение находятся, даже если сайтом сейчас никто не пользуется.
pub fn spawn_healer(app: AppHandle) {
    let _ = std::thread::Builder::new().name("healer".into()).spawn(move || loop {
        // Ошибка внутри не должна тихо лишить человека самолечения до перезапуска программы.
        let _ = catch_unwind(AssertUnwindSafe(|| healer(&app)));
        std::thread::sleep(Duration::from_secs(20));
    });
}

/// «Починить» в трее: проверить включённые пресеты и подобрать заново то, что сломано.
pub fn fix_now(app: &AppHandle) {
    let state = app.state::<AppState>();
    let say = |ru: String, en: String| notify(app, ("Починить", "Fix"), (ru, en));
    if !is_running(&state) {
        let st = crate::start_engine_notify(app);
        let _ = app.emit("status", &st);
        if st.state != EngineState::Running {
            return;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    if !autotune::internet_ok(direct_ip().as_deref()) {
        return say("Нет интернета: обход тут ни при чём.".into(), "No internet connection — the bypass is not the cause.".into());
    }
    let busy = match Busy::take(&state) {
        Ok(b) => b,
        Err(_) => return say("Подбор уже идёт.".into(), "Tuning is already running.".into()),
    };
    say("Проверяем сайты — это займёт до пары минут.".into(), "Checking sites — this may take a couple of minutes.".into());
    let settings = state.settings.lk().clone();
    let bad = watch_presets(&state, &settings, true);
    let _ = app.emit("preset-health", ());
    let (en, mut fixed, mut left) = (is_en(&state), Vec::new(), Vec::new());
    for (preset, reason) in bad {
        let from = current_strategy(&settings, &preset);
        let result = run_tune_safe(app, &preset, None, "heal");
        let to = result.as_ref().ok().and_then(|o| o.best.clone());
        if to.is_some() { &mut fixed } else { &mut left }.push(preset_title(&preset, en));
        log_event(&state, HealEvent {
            at: now_secs(), preset: preset.clone(), reason: reason.into(),
            result: if to.is_some() { "fixed" } else { "not_found" }.into(), from, to,
        });
        state.watch.lk().remove(&preset);
        let _ = app.emit("autotune-done", TuneDone { source: "heal", result });
        let _ = app.emit("heal-log", ());
    }
    drop(busy);
    let (fixed, left) = (fixed.join(", "), left.join(", "));
    match (fixed.is_empty(), left.is_empty()) {
        (true, true) => say("Всё открывается, чинить нечего.".into(), "Everything opens, nothing to fix.".into()),
        (false, true) => say(format!("Починили: {fixed}."), format!("Fixed: {fixed}.")),
        (true, false) => say(format!("Не получилось: {left}. Соберите отчёт в «Диагностике»."), format!("Could not fix: {left}. Collect a report in Diagnostics.")),
        (false, false) => say(format!("Починили: {fixed}. Не получилось: {left}."), format!("Fixed: {fixed}. Could not fix: {left}.")),
    }
}

fn healer(app: &AppHandle) {
    let mut prev: HashMap<String, (u64, u64)> = HashMap::new();
    let mut last_heal: HashMap<String, Instant> = HashMap::new();
    let mut last_fail_note: HashMap<String, Instant> = HashMap::new();
    let mut last_watch = Instant::now();
    // Первый замер скорости — через минуту. Вычитать из `Instant` нельзя: пока ПК работает меньше
    // 15 минут, это паника, и после автозапуска самолечение не работало совсем.
    let mut next_speed = Instant::now() + Duration::from_secs(60);
    let mut last_ip = direct_ip();
    let mut tick = 0u64;
    let mut restarts = Restarts::default();
    let mut tunnels = tunnel_ids();
    switch_net(&app.state::<AppState>());
    loop {
        std::thread::sleep(Duration::from_secs(20));
        tick += 1;
        let state = app.state::<AppState>();
        revive(app, &state, &mut restarts);
        if tick.is_multiple_of(15) {
            save_learned(&state);
        }
        if tick.is_multiple_of(3) {
            let now = tunnel_ids();
            if now != tunnels {
                tunnels = now;
                if is_running(&state) && !state.autotune_running.load(Ordering::SeqCst) {
                    let _ = app.emit("status", start_engine(&state));
                }
            }
        }
        // Провайдер не определился (запустились без интернета) — пробуем снова раз в 5 минут.
        if tick.is_multiple_of(15) && base::isp().is_none() {
            if let Some(isp) = base::detect_isp() {
                set_isp_and_apply(app, isp);
            }
        }
        let settings = state.settings.lk().clone();
        if !settings.auto_heal || state.autotune_running.load(Ordering::SeqCst) || !is_running(&state)
            // Рядом другой обход: он ломает проверку, и мы запомнили бы неверную стратегию.
            || !procs::rivals().is_empty()
        {
            prev.clear();
            continue;
        }
        // Сеть проверяем раз в минуту.
        let ip = if tick.is_multiple_of(3) { direct_ip() } else { last_ip.clone() };
        if ip != last_ip {
            last_ip = ip.clone();
            prev.clear();
            if ip.is_some() {
                on_network_change(app);
            }
            continue;
        }
        let cooled = |p: &str| last_heal.get(p).is_none_or(|t| t.elapsed() > COOLDOWN);
        let now_h = state.engine.lk().health();
        let mut target: Option<(String, &'static str)> = None;
        for (preset, (d, r)) in &now_h {
            let (pd, pr) = prev.get(preset).copied().unwrap_or((0, 0));
            let (dd, dr) = (d.saturating_sub(pd), r.saturating_sub(pr));
            // ≥4 повторов и не меньше трети всех соединений за окно (даже после спасения запасной).
            if dr >= 4 && dr * 3 >= dd && cooled(preset) && !autotune::urls_for(preset, &settings).is_empty() {
                target = Some((preset.clone(), "retrans"));
                break;
            }
        }
        prev = now_h;
        if target.is_none() && last_watch.elapsed() > WATCH_EVERY {
            last_watch = Instant::now();
            let speed = Instant::now() >= next_speed;
            if speed {
                next_speed = Instant::now() + SPEED_EVERY;
            }
            target = watch_presets(&state, &settings, speed).into_iter().find(|(p, _)| cooled(p));
            let _ = app.emit("preset-health", ());
        }
        let Some((preset, reason)) = target else { continue };
        // Нет сети вообще — обход не виноват, подбирать нечего.
        if !autotune::internet_ok(direct_ip().as_deref()) {
            prev.clear();
            continue;
        }
        last_heal.insert(preset.clone(), Instant::now());
        let from = current_strategy(&settings, &preset);
        if !confirm_broken(&preset, &settings) {
            log_event(&state, HealEvent { at: now_secs(), preset, reason: reason.into(), result: "false_alarm".into(), from, to: None });
            let _ = app.emit("heal-log", ());
            prev.clear();
            continue;
        }
        let Ok(busy) = Busy::take(&state) else { continue };
        let _ = app.emit("heal-start", &preset);
        let result = run_tune_safe(app, &preset, None, "heal");
        drop(busy);
        let to = result.as_ref().ok().and_then(|o| o.best.clone());
        let en = is_en(&state);
        let name = crate::preset_title(&preset, en);
        match result.as_ref().ok().and_then(|o| o.best.as_ref().map(|b| (b, &o.best_name))) {
            Some((id, ru_name)) => notify(
                app,
                ("Самолечение", "Self-healing"),
                (
                    format!("{name}: {} — переключили на «{}». Остальное в это время работало.", reason_ru(reason), ru_name.as_deref().unwrap_or(id)),
                    format!("{name}: {} — switched to strategy {id}. Everything else kept working.", reason_en(reason)),
                ),
            ),
            None if last_fail_note.get(&preset).is_none_or(|t| t.elapsed() > FAIL_NOTIFY_EVERY) => {
                last_fail_note.insert(preset.clone(), Instant::now());
                notify(
                    app,
                    ("Самолечение", "Self-healing"),
                    (
                        format!("{name}: {}, а лучшей стратегии не нашлось. Попробуйте автоподбор или «Диагностику».", reason_ru(reason)),
                        format!("{name}: {}, and no better strategy was found. Try auto-tune or Diagnostics.", reason_en(reason)),
                    ),
                );
            }
            None => {}
        }
        log_event(&state, HealEvent {
            at: now_secs(), preset: preset.clone(), reason: reason.into(),
            result: if to.is_some() { "fixed" } else { "not_found" }.into(), from, to,
        });
        // Лечение могло заодно починить пресет — пусть сторож перепроверит его в следующий раз.
        state.watch.lk().remove(&preset);
        let _ = app.emit("autotune-done", TuneDone { source: "heal", result });
        let _ = app.emit("heal-log", ());
        prev.clear();
    }
}

/// Сколько подряд не удалось включить обход и когда пробовали в последний раз.
#[derive(Default)]
struct Restarts {
    failed: u32,
    last: Option<Instant>,
    /// Не включаемся, потому что рядом работает другой обход.
    waiting: bool,
}

impl Restarts {
    /// Раз в минуту, а после трёх неудач подряд — раз в 10 минут (драйвер заблокирован и т.п.).
    fn due(&self) -> bool {
        let wait = if self.failed >= 3 { Duration::from_secs(600) } else { Duration::from_secs(60) };
        self.last.is_none_or(|t| t.elapsed() >= wait)
    }
}

/// Обход должен работать, а движок остановился (ошибка драйвера, сон ПК, сбой) — включаем снова.
/// Раньше он так и оставался выключенным, пока человек сам не нажмёт кнопку.
fn revive(app: &AppHandle, state: &AppState, r: &mut Restarts) {
    if !state.want_on.load(Ordering::SeqCst) || state.autotune_running.load(Ordering::SeqCst) || is_running(state) {
        r.failed = 0;
        return;
    }
    // Ждём, пока закроют другой обход: о нём уже сказано, и писать в историю каждую минуту незачем.
    if !crate::blocking_rivals(state).is_empty() {
        r.waiting = true;
        return;
    }
    if r.waiting {
        r.waiting = false;
        let st = start_engine(state);
        let _ = app.emit("status", &st);
        if st.state == EngineState::Running {
            notify(app, ("Обход включён", "Bypass is on"), ("Другой обход закрыт — Proryv включился.".into(), "The other bypass is closed — Proryv is on.".into()));
        }
        return;
    }
    if !r.due() {
        return;
    }
    r.last = Some(Instant::now());
    let why = state.engine.lk().status().message;
    let st = start_engine(state);
    let ok = st.state == EngineState::Running;
    r.failed = if ok { 0 } else { r.failed + 1 };
    let _ = app.emit("status", &st);
    log_event(state, HealEvent {
        at: now_secs(), preset: "engine".into(), reason: "stopped".into(),
        result: if ok { "restarted" } else { "restart_failed" }.into(), from: why, to: None,
    });
    let _ = app.emit("heal-log", ());
    if ok && r.failed == 0 {
        notify(app, ("Обход перезапущен", "Bypass restarted"), ("Обход неожиданно остановился — включили его снова.".into(), "The bypass stopped unexpectedly — turned it back on.".into()));
    } else if r.failed == 3 {
        let msg = st.message.unwrap_or_default();
        notify(app, ("Обход не включается", "Bypass won't start"), (msg.clone(), msg));
    }
}

fn reason_ru(r: &str) -> &'static str {
    match r {
        "slow" => "видео тормозит",
        "retrans" => "соединения перестали проходить",
        _ => "перестал открываться",
    }
}

fn reason_en(r: &str) -> &'static str {
    match r {
        "slow" => "video is slow",
        "retrans" => "connections stopped going through",
        _ => "stopped opening",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(ok: usize, of: usize, blocked: usize) -> PresetHealth {
        let blocked = (0..blocked).map(|i| (format!("s{i}"), "ip".to_string())).collect();
        PresetHealth { ok, of, blocked, speed: None, ref_speed: None, slow: false, at: 0 }
    }

    #[test]
    fn ip_blocked_sites_do_not_trigger_healing() {
        assert_eq!(broken(&health(3, 3, 0)), None);
        assert_eq!(broken(&health(1, 3, 2)), None, "Instagram и Facebook закрыты по IP");
        assert_eq!(broken(&health(0, 3, 3)), None);
        assert_eq!(broken(&health(1, 3, 1)), Some("watch"));
    }

    #[test]
    fn history_survives_restart() {
        let dir = std::env::temp_dir().join(format!("proryv-heal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ev = HealEvent { at: 5, preset: "youtube".into(), reason: "slow".into(), result: "fixed".into(), from: None, to: Some("alt11".into()) };
        write_json(&dir.join(HISTORY_FILE), &VecDeque::from([ev.clone()]));
        assert_eq!(load_history(&dir), [ev]);
        std::fs::write(dir.join(HISTORY_FILE), "{битый").unwrap();
        assert!(load_history(&dir).is_empty() && load_learned(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
