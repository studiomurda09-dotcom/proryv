//! Оболочка Tauri: окно, трей, автозапуск, команды для интерфейса.

mod access;
mod guard;
mod heal;

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

use proryv_core::{
    autotune::{self, Diagnosis},
    base,
    config::Settings,
    engine::{Engine, EngineState, RunConfig, Status, Trace},
    live::Learned,
    platform::{self, procs},
    presets::{self, Preset},
    strategy::{self, Plan, Strategy},
    tls,
};
use serde::Serialize;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    window::{Effect, EffectsBuilder},
    AppHandle, Emitter, Manager, RunEvent, State, WindowEvent, Wry,
};

struct AppState {
    engine: Mutex<Engine>,
    settings: Mutex<Settings>,
    settings_path: PathBuf,
    /// Папка для того, что ведёт сама программа: память сайтов, история, журнал падений.
    data_dir: PathBuf,
    /// Маршрут и доступ с телефона.
    access: Mutex<access::Access>,
    /// Чему «Живой обход» научился в каждой сети и какая сеть сейчас.
    learned: Mutex<(String, HashMap<String, Vec<Learned>>)>,
    autotune_running: AtomicBool,
    /// Обход включён человеком (а не выключен им): если движок упал, сторож включит его снова.
    want_on: AtomicBool,
    tg: Mutex<Option<proryv_tg::TgProxy>>,
    tg_error: Mutex<Option<String>>,
    /// Журнал движка для вкладки «Разработчик» (пишется, только когда режим включён).
    trace: Trace,
    /// История самолечения и подборов (новые сверху).
    heal_log: Mutex<VecDeque<heal::HealEvent>>,
    /// Последняя проверка сторожа по пресетам.
    watch: Mutex<HashMap<String, heal::PresetHealth>>,
}

/// Блокировка, которая переживает панику другого потока: иначе одна ошибка
/// «отравляет» мьютекс и все следующие команды тоже падают до перезапуска.
trait Lock<T> {
    fn lk(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> Lock<T> for Mutex<T> {
    fn lk(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

// ---------------------------------------------------------------- Telegram

fn sync_tg(state: &AppState) {
    let mut s = state.settings.lk();
    let mut tg = state.tg.lk();
    if !s.telegram {
        if let Some(mut p) = tg.take() {
            p.stop();
        }
        *state.tg_error.lk() = None;
        return;
    }
    if s.telegram_secret.len() != 32 {
        s.telegram_secret = proryv_tg::gen_secret();
        let _ = s.save(&state.settings_path);
    }
    if tg.as_ref().is_some_and(|p| p.port() != s.telegram_port) {
        if let Some(mut p) = tg.take() {
            p.stop();
        }
    }
    if tg.is_none() {
        match proryv_tg::TgProxy::start(s.telegram_port, &s.telegram_secret) {
            Ok(p) => {
                *tg = Some(p);
                *state.tg_error.lk() = None;
            }
            Err(e) => *state.tg_error.lk() = Some(e),
        }
    }
}

#[derive(Serialize)]
struct TgInfo {
    enabled: bool,
    running: bool,
    link: String,
    error: Option<String>,
    stats: Option<proryv_tg::TgStatsView>,
}

#[tauri::command(async)]
fn tg_info(state: State<AppState>) -> TgInfo {
    let s = state.settings.lk();
    let tg = state.tg.lk();
    TgInfo {
        enabled: s.telegram,
        running: tg.is_some(),
        link: proryv_tg::link(s.telegram_port, &s.telegram_secret),
        error: state.tg_error.lk().clone(),
        stats: tg.as_ref().map(|p| p.stats()),
    }
}

/// Путь к Telegram.exe: из обработчика tg:// в реестре или стандартная папка.
fn telegram_exe() -> Option<PathBuf> {
    for key in [r"HKCU\Software\Classes\tg\shell\open\command", r"HKCR\tg\shell\open\command"] {
        if let Ok(out) = hidden_cmd("reg").args(["query", key, "/ve"]).output() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(start) = text.find('"') {
                if let Some(len) = text[start + 1..].find('"') {
                    let p = PathBuf::from(&text[start + 1..start + 1 + len]);
                    if p.exists() {
                        return Some(p);
                    }
                }
            }
        }
    }
    let p = PathBuf::from(std::env::var("APPDATA").ok()?).join("Telegram Desktop").join("Telegram.exe");
    p.exists().then_some(p)
}

fn telegram_running() -> bool {
    procs::process_names().iter().any(|n| n == "telegram.exe")
}

/// Добавить прокси в Telegram Desktop. Ссылку передаём прямо в Telegram.exe
/// (как это делает сам обработчик tg://): у многих протокол tg:// в Windows
/// зарегистрирован не полностью, и открытие ссылки молча не срабатывает.
#[tauri::command(async)]
fn tg_open(state: State<AppState>) -> Result<(), String> {
    let link = {
        let s = state.settings.lk();
        proryv_tg::link(s.telegram_port, &s.telegram_secret)
    };
    let exe = telegram_exe().ok_or("Telegram Desktop не найден. Скопируйте ссылку и откройте её в Telegram вручную.")?;
    if !telegram_running() {
        // Запускаем через explorer — тогда Telegram стартует от имени пользователя, а не администратора.
        let _ = std::process::Command::new("explorer.exe").arg(&exe).spawn();
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            if telegram_running() {
                break;
            }
        }
        // Запуск ниже идёт от нас, то есть от администратора. Если Telegram ещё не поднялся,
        // он так и останется запущенным от администратора — лучше попросить открыть ссылку вручную.
        if !telegram_running() {
            return Err("Telegram запускается слишком долго. Дождитесь его окна и нажмите кнопку ещё раз.".into());
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    hidden_cmd(&exe.to_string_lossy()).arg("--").arg(link).spawn().map_err(|e| e.to_string())?;
    Ok(())
}

/// Проверить, что через прокси отвечают DC2 и DC4.
#[tauri::command]
async fn tg_test(app: AppHandle) -> Vec<(i16, Result<u128, String>)> {
    let (port, secret) = {
        let st = app.state::<AppState>();
        let s = st.settings.lk();
        (s.telegram_port, s.telegram_secret.clone())
    };
    tauri::async_runtime::spawn_blocking(move || {
        [2i16, 4, 1].into_iter().map(|dc| (dc, proryv_tg::self_test(port, &secret, dc))).collect()
    })
    .await
    .unwrap_or_default()
}

#[derive(Serialize)]
struct Bootstrap {
    version: &'static str,
    presets: Vec<Preset>,
    strategies: Vec<Strategy>,
    settings: Settings,
}

#[derive(Serialize)]
struct Conflict {
    process: String,
    name: String,
    /// Другой обход DPI (а не VPN): с ним Proryv не включаем без согласия.
    rival: bool,
}

// ---------------------------------------------------------------- язык и уведомления

/// Английский ли интерфейс: по настройке, а для «Как в системе» — по языку Windows.
fn is_en(state: &AppState) -> bool {
    match state.settings.lk().language.as_str() {
        "en" => true,
        "ru" => false,
        _ => !system_is_russian(),
    }
}

#[cfg(windows)]
fn system_is_russian() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // Основной язык: русский, украинский, белорусский, казахский.
    matches!(unsafe { GetUserDefaultUILanguage() } & 0x3ff, 0x19 | 0x22 | 0x23 | 0x3f)
}
#[cfg(not(windows))]
fn system_is_russian() -> bool {
    true
}

fn notify(app: &AppHandle, title: (&str, &str), body: (String, String)) {
    use tauri_plugin_notification::NotificationExt;
    let state = app.state::<AppState>();
    if !state.settings.lk().notifications {
        return;
    }
    let en = is_en(&state);
    let _ = app
        .notification()
        .builder()
        .title(if en { title.1 } else { title.0 })
        .body(if en { body.1 } else { body.0 })
        .show();
}

fn preset_title(id: &str, en: bool) -> String {
    let en_name = match id {
        "general" => Some("Other blocked sites"),
        "social" => Some("Social networks"),
        "universal" => Some("Custom domains"),
        _ => None,
    };
    match (en, en_name) {
        (true, Some(n)) => n.to_string(),
        _ => presets::builtin_presets().into_iter().find(|p| p.id == id).map(|p| p.name).unwrap_or_else(|| id.to_string()),
    }
}

/// Включить обход не из окна (трей, запуск) — если не вышло, сказать уведомлением.
fn start_engine_notify(app: &AppHandle) -> Status {
    let st = start_engine(&app.state::<AppState>());
    if st.state == EngineState::Error {
        let msg = st.message.clone().unwrap_or_default();
        notify(app, ("Обход не включился", "Bypass failed to start"), (msg.clone(), msg));
    }
    st
}

// ---------------------------------------------------------------- движок

/// Работающие рядом другие обходы, если человек не разрешил включаться вместе с ними.
fn blocking_rivals(state: &AppState) -> Vec<String> {
    if state.settings.lk().ignore_conflicts {
        return vec![];
    }
    let mut names: Vec<String> = procs::rivals().into_iter().map(|c| c.name).collect();
    names.dedup();
    names
}

fn start_engine(state: &AppState) -> Status {
    state.want_on.store(true, Ordering::SeqCst);
    // Два обхода сразу портят пакеты друг другу: сайты не открываются ни с одним.
    let rivals = if is_running(state) { vec![] } else { blocking_rivals(state) };
    let mut engine = state.engine.lk();
    if !rivals.is_empty() {
        let names = rivals.join(", ");
        engine.fail(if is_en(state) {
            format!("{names} is already running. Two bypass tools at once break each other — stop it, and Proryv will turn on by itself.")
        } else {
            format!("Уже работает {names}. Два обхода сразу ломают друг друга — остановите его, и Proryv включится сам.")
        });
        return engine.status();
    }
    let settings = state.settings.lk();
    engine.trace = settings.dev_mode.then(|| state.trace.clone());
    let cfg = RunConfig::from_settings(&settings);
    drop(settings);
    match platform::open_default(&cfg.filter()) {
        Ok(io) => engine.start(cfg, io),
        Err(e) => engine.fail(e.to_string()),
    }
    engine.status()
}

fn stop_engine(state: &AppState) -> Status {
    state.want_on.store(false, Ordering::SeqCst);
    heal::save_learned(state);
    let mut engine = state.engine.lk();
    engine.stop();
    engine.status()
}

fn is_running(state: &AppState) -> bool {
    state.engine.lk().status().state == EngineState::Running
}

// ---------------------------------------------------------------- команды

#[tauri::command]
fn get_bootstrap(state: State<AppState>) -> Bootstrap {
    Bootstrap {
        version: proryv_core::APP_VERSION,
        presets: base::presets(),
        strategies: base::strategies(),
        settings: state.settings.lk().clone(),
    }
}

#[tauri::command(async)]
fn save_settings(state: State<AppState>, mut settings: Settings) -> Result<(), String> {
    let (old_autostart, old_secret, known_good, live, old_override) = {
        let s = state.settings.lk();
        (s.autostart, s.telegram_secret.clone(), s.known_good.clone(), s.live_strategies.clone(), s.strategy_override.clone())
    };
    // Секрет Telegram создаётся на стороне приложения — интерфейс мог прислать старый пустой.
    if settings.telegram_secret.len() != 32 {
        settings.telegram_secret = old_secret;
    }
    // Рабочие стратегии по сетям ведёт самолечение — у интерфейса может быть старый список.
    settings.known_good = known_good;
    settings.live_strategies = live;
    // Сайт убрали из «Своих доменов» — отдельная стратегия ему больше не нужна.
    let sites = proryv_core::engine::parse_list(&settings.custom_domains).0;
    settings.site_strategy.retain(|(site, _)| sites.contains(site));
    let same_bypass = state.settings.lk().same_bypass(&settings);
    // Стратегию выбрали вручную — это и есть рабочая для текущей сети (иначе при смене сети
    // или перезапуске память сетей вернула бы старую). Вернули «Авто» — забываем.
    let net = heal::net_key();
    let pick = |v: &[(String, String)], p: &str| v.iter().find(|(id, _)| id == p).map(|(_, s)| s.clone());
    for p in settings.enabled_presets.clone() {
        let new = pick(&settings.strategy_override, &p);
        if new == pick(&old_override, &p) {
            continue;
        }
        match new {
            Some(sid) => settings.remember_good(&net, &p, &sid),
            None => settings.known_good.retain(|k| !(k.net == net && k.preset == p)),
        }
    }
    settings.save(&state.settings_path).map_err(|e| e.to_string())?;
    let autostart = settings.autostart;
    base::set_custom(&settings.custom_strategies);
    base::set_live(&settings.live_strategies);
    let (route_changed, phone_changed) = {
        let mut s = state.settings.lk();
        let r = (s.route, &s.route_proxy, &s.route_domains) != (settings.route, &settings.route_proxy, &settings.route_domains);
        let p = (s.phone, s.phone_port) != (settings.phone, settings.phone_port);
        *s = settings;
        (r, p)
    };
    if autostart != old_autostart {
        set_autostart(autostart)?;
    }
    // Обход включён и поменялось что-то для перехвата — перезапускаем движок, чтобы новое применилось сразу.
    // Тема, фон, язык и т.п. перехват не трогают: раньше каждое движение ползунка рвало соединения.
    if !same_bypass && is_running(&state) {
        start_engine(&state);
    }
    sync_tg(&state);
    if route_changed {
        access::sync_route(&state);
    }
    if phone_changed {
        access::sync_phone(&state);
    }
    Ok(())
}

#[tauri::command]
fn default_settings() -> Settings {
    Settings::default()
}

#[tauri::command(async)]
fn get_status(state: State<AppState>) -> Status {
    state.engine.lk().status()
}

#[tauri::command(async)]
fn set_enabled(state: State<AppState>, enabled: bool) -> Status {
    if enabled {
        start_engine(&state)
    } else {
        stop_engine(&state)
    }
}

#[tauri::command]
fn preview_plan(host: String, strategy_id: String) -> Result<Plan, String> {
    let strategy = base::strategies()
        .into_iter()
        .find(|s| s.id == strategy_id)
        .ok_or("неизвестная стратегия")?;
    let host = if host.trim().is_empty() { "www.youtube.com".to_string() } else { host.trim().to_string() };
    let seed = host.bytes().fold(0x9e37_79b9_u64, |a, b| a.rotate_left(5) ^ b as u64);
    Ok(strategy::plan(&tls::build_client_hello(&host), &strategy, seed))
}

/// Ищем запущенные программы, которые будут мешать (другие обходы и VPN).
#[tauri::command(async)]
fn check_conflicts() -> Vec<Conflict> {
    procs::conflicts().into_iter().map(|c| Conflict { rival: c.rival(), process: c.process, name: c.name }).collect()
}

/// Остановить другие обходы. Вызывается только кнопкой в окне, где сказано, что именно остановим.
/// Список берём сами, а не из интерфейса. Файлы программ не трогаем: службу можно включить снова.
#[tauri::command(async)]
fn stop_rivals() -> Result<(), String> {
    for c in procs::rivals() {
        if c.service {
            // Иначе служба вернётся после перезагрузки.
            let _ = hidden_cmd("sc").args(["config", &c.process, "start=", "demand"]).output();
            let _ = hidden_cmd("sc").args(["stop", &c.process]).output();
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(700));
    for c in procs::rivals().iter().filter(|c| !c.service) {
        let _ = hidden_cmd("taskkill").args(["/F", "/IM", &c.process]).output();
    }
    for _ in 0..10 {
        if procs::rivals().is_empty() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let left: Vec<String> = procs::rivals().into_iter().map(|c| c.name).collect();
    Err(format!("Не удалось остановить: {}. Закройте программу вручную.", left.join(", ")))
}

#[tauri::command(async)]
fn tunnel_interfaces() -> Vec<String> {
    #[cfg(windows)]
    return platform::windivert::tunnel_interfaces()
        .into_iter()
        .map(|(_, d)| d)
        .filter(|d| !d.to_lowercase().contains("wan miniport"))
        .collect();
    #[cfg(not(windows))]
    vec![]
}

#[tauri::command]
async fn diagnose(host: String) -> Diagnosis {
    tauri::async_runtime::spawn_blocking(move || autotune::diagnose(&host)).await.expect("diagnose")
}

#[derive(Serialize)]
struct SystemInfo {
    elevated: bool,
    driver_found: bool,
}

#[tauri::command(async)]
fn system_info() -> SystemInfo {
    #[cfg(windows)]
    let driver_found = platform::windivert::find_dll().is_some();
    #[cfg(not(windows))]
    let driver_found = false;
    SystemInfo { elevated: is_elevated(), driver_found }
}

#[cfg(windows)]
fn is_elevated() -> bool {
    #[link(name = "shell32")]
    extern "system" {
        fn IsUserAnAdmin() -> i32;
    }
    unsafe { IsUserAnAdmin() != 0 }
}
#[cfg(not(windows))]
fn is_elevated() -> bool {
    false
}

#[tauri::command]
fn relaunch_as_admin(app: AppHandle) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // Новая копия дождётся, пока закроется эта: вторую сразу закрыла бы защита от двух копий.
    let status = hidden_cmd("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command"])
        .arg(format!(
            "Start-Process -FilePath '{}' -ArgumentList '--wait-pid','{}' -Verb RunAs",
            exe.display().to_string().replace('\'', "''"),
            std::process::id()
        ))
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("Запуск от имени администратора отменён".into());
    }
    app.exit(0);
    Ok(())
}

fn hidden_cmd(program: &str) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Задача автозапуска. У `schtasks /SC ONLOGON` нельзя поменять настройки по умолчанию,
/// а они ломают обход: задачу снимают через 3 дня работы, от батареи она не стартует
/// и идёт с пониженным приоритетом (7). Поэтому описываем задачу целиком.
fn autostart_task_xml(exe: &str) -> String {
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => format!("{d}\\{u}"),
        (_, Ok(u)) => u,
        _ => String::new(),
    };
    let user = xml_escape(&user);
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>"{}"</Command><Arguments>--autostart</Arguments></Exec></Actions>
</Task>"#,
        xml_escape(exe)
    )
}

/// `schtasks /XML` читает только файл. Пока он открыт у нас без права записи для других,
/// подменить его между записью и чтением планировщиком нельзя.
fn create_task_from_xml(xml: &str) -> std::io::Result<std::process::Output> {
    use std::{io::Write, os::windows::fs::OpenOptionsExt};
    let path = std::env::temp_dir().join(format!("proryv-task-{}.xml", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).share_mode(0x1 /* FILE_SHARE_READ */).open(&path)?;
    let mut bytes = vec![0xFF, 0xFE]; // UTF-16 LE BOM
    bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
    f.write_all(&bytes)?;
    f.flush()?;
    let out = hidden_cmd("schtasks").args(["/Create", "/F", "/TN", "Proryv", "/XML"]).arg(&path).output();
    drop(f);
    let _ = std::fs::remove_file(&path);
    out
}

/// Автозапуск через Планировщик задач: только так программа с правами
/// администратора стартует при входе без окна UAC.
fn set_autostart(enabled: bool) -> Result<(), String> {
    let out = if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        create_task_from_xml(&autostart_task_xml(&exe.display().to_string()))
    } else {
        hidden_cmd("schtasks").args(["/Delete", "/F", "/TN", "Proryv"]).output()
    }
    .map_err(|e| e.to_string())?;
    if out.status.success() || !enabled {
        Ok(())
    } else {
        Err(format!("Не удалось настроить автозапуск: {}", String::from_utf8_lossy(&out.stderr).trim()))
    }
}

fn apply_backdrop(window: &tauri::WebviewWindow, backdrop: &str) {
    let effect = match backdrop {
        "mica" => Effect::Mica,
        "acrylic" => Effect::Acrylic,
        _ => {
            let _ = window.set_effects(None);
            return;
        }
    };
    let _ = window.set_effects(EffectsBuilder::new().effect(effect).build());
}

#[tauri::command]
fn set_backdrop(window: tauri::WebviewWindow, backdrop: String) {
    apply_backdrop(&window, &backdrop);
}

/// Масштаб интерфейса, %.
#[tauri::command]
fn set_scale(window: tauri::WebviewWindow, scale: u16) {
    let _ = window.set_zoom(f64::from(scale.clamp(80, 150)) / 100.0);
}

// ---------------------------------------------------------------- режим разработчика

#[tauri::command]
fn zapret_parse(text: String) -> Result<Vec<proryv_core::zapret::Parsed>, String> {
    proryv_core::zapret::parse(&text)
}

#[tauri::command]
fn preview_strategy(host: String, strategy: Strategy) -> Plan {
    let host = if host.trim().is_empty() { "www.youtube.com".to_string() } else { host.trim().to_string() };
    strategy::plan(&tls::build_client_hello(&host), &strategy, 0x9e37_79b9)
}

/// Строки журнала начиная с `since` и номер для следующего запроса.
#[tauri::command]
fn dev_log(state: State<AppState>, since: u64) -> (u64, Vec<String>) {
    state.trace.lk().since(since)
}

/// Проверить стратегию (даже ещё не сохранённую) на адресах пресета, мимо VPN.
#[tauri::command(async)]
fn dev_check(state: State<AppState>, preset: String, strategy: Strategy) -> Result<(usize, usize), String> {
    base::check_strategy(&strategy)?;
    let _busy = heal::Busy::take(&state)?;
    let settings = state.settings.lk().clone();
    let mut custom = settings.custom_strategies.clone();
    custom.retain(|c| c.strategy.id != strategy.id);
    custom.push(proryv_core::config::CustomStrategy { strategy: strategy.clone(), zapret: String::new(), enabled: true, result: None });
    base::set_custom(&custom);
    let was_running = is_running(&state);
    state.engine.lk().pause();
    let res = autotune::check_one(&preset, &strategy.id, &settings);
    base::set_custom(&settings.custom_strategies);
    if was_running {
        start_engine(&state);
    }
    res
}

// ---------------------------------------------------------------- база и провайдер

#[derive(Serialize, Clone)]
struct IspInfo {
    isp: Option<base::Isp>,
    entry: Option<base::IspEntry>,
    base_version: u32,
    /// Определение провайдера уже закончилось (удачно или нет).
    done: bool,
}

static BASE_DONE: AtomicBool = AtomicBool::new(false);

#[tauri::command]
fn isp_info() -> IspInfo {
    IspInfo {
        isp: base::isp(),
        entry: base::isp_entry(),
        base_version: base::base().map_or(0, |b| b.version),
        done: BASE_DONE.load(Ordering::SeqCst),
    }
}

// ---------------------------------------------------------------- «Проверить всё»

#[derive(Serialize, Clone)]
struct HealthItem {
    preset: String,
    title: String,
    strategy: String,
    /// Стратегию выбрали вручную (иначе — автоматическая).
    manual: bool,
    opened: usize,
    total: usize,
    /// Что не открылось: сайт, код ошибки curl и причина ("ip" | "dns" | "dpi" | "other").
    failed: Vec<(String, i32, String)>,
    /// Только YouTube: видео грузится заметно медленнее канала.
    slow: bool,
    /// "ok" | "slow" | "partial" | "fail" | "none"
    verdict: &'static str,
}

#[derive(Serialize)]
struct Health {
    running: bool,
    elevated: bool,
    conflicts: Vec<String>,
    items: Vec<HealthItem>,
    /// Скорость видео YouTube и канала, байт/с — если YouTube включён.
    yt_speed: Option<(Option<u64>, Option<u64>)>,
}

/// Проверка всех включённых пресетов напрямую (мимо VPN). Пресеты проверяются параллельно.
/// `own_domains` — проверять ли «Свои домены» (для отчёта, который уходит в Discord, — нет).
fn check_health(state: &AppState, iface: Option<&str>, own_domains: bool) -> Health {
    let settings = state.settings.lk().clone();
    let running = state.engine.lk().status().state == proryv_core::engine::EngineState::Running;
    let en = is_en(state);
    let all = base::strategies();
    let presets = base::presets();
    let yt = settings.enabled_presets.iter().any(|p| p == "youtube");
    let (mut items, yt_speed) = std::thread::scope(|s| {
        let jobs: Vec<_> = settings
            .enabled_presets
            .iter()
            .map(|p| {
                let (settings, all, presets) = (&settings, &all, &presets);
                s.spawn(move || {
                    let chosen = settings.strategy_override.iter().find(|(id, _)| id == p).map(|(_, s)| s.clone());
                    let sid = chosen.clone().or_else(|| presets.iter().find(|x| &x.id == p).and_then(|x| x.strategies.first().cloned())).unwrap_or_default();
                    let strategy = all.iter().find(|s| s.id == sid).map_or(sid.clone(), |s| s.name.clone());
                    let urls = if p == "universal" && !own_domains { vec![] } else { autotune::urls_for(p, settings) };
                    let u: Vec<&str> = urls.iter().map(String::as_str).collect();
                    let (opened, _, checks) = if u.is_empty() { (0, 0, vec![]) } else { autotune::check_all(&u, iface) };
                    let failed = checks.iter().filter(|c| !c.ok).map(|c| (c.url.split('/').nth(2).unwrap_or("").to_string(), c.curl_error, c.reason.clone())).collect();
                    HealthItem { preset: p.clone(), title: preset_title(p, en), strategy, manual: chosen.is_some(), opened, total: u.len(), failed, slow: false, verdict: "none" }
                })
            })
            .collect();
        let items = jobs.into_iter().filter_map(|j| j.join().ok()).collect::<Vec<_>>();
        // Скорость — после проверки сайтов, чтобы параллельные запросы не занимали канал.
        let speed = yt.then(|| {
            let probe = autotune::speed_probe("youtube").expect("youtube probe");
            let v = s.spawn(move || autotune::speed_check(&probe, iface));
            let rf = autotune::speed_check(&autotune::REF_SPEED, iface);
            (v.join().ok().flatten(), rf)
        });
        (items, speed)
    });
    for i in &mut items {
        i.slow = i.preset == "youtube" && yt_speed.is_some_and(|(v, rf)| autotune::is_slow(v, rf));
        i.verdict = autotune::health_verdict(i.opened, i.total, i.slow);
    }
    Health { running, elevated: is_elevated(), conflicts: check_conflicts().into_iter().filter(|c| c.rival).map(|c| c.name).collect(), items, yt_speed }
}

/// Итог простыми словами — первые строки отчёта.
fn health_summary(h: &Health, en: bool) -> Vec<String> {
    let tr = |ru: &'static str, e: &'static str| if en { e } else { ru };
    let mut out = Vec::new();
    if !h.running {
        out.push(tr("✗ Обход выключен", "✗ Bypass is off").to_string());
    }
    if !h.elevated {
        out.push(tr("✗ Нет прав администратора", "✗ Not running as administrator").to_string());
    }
    if !h.conflicts.is_empty() {
        out.push(format!("✗ {}: {}", tr("Мешают другие программы обхода", "Other bypass tools interfere"), h.conflicts.join(", ")));
    }
    for i in &h.items {
        // Закрытое по IP обходом DPI не открыть — это не поломка стратегии.
        let by_ip = !i.failed.is_empty() && i.failed.iter().all(|(_, _, r)| r == "ip");
        let line = match i.verdict {
            "fail" | "partial" if by_ip => format!(
                "~ {}: {} {}/{} — {}", i.title, tr("открылось", "opened"), i.opened, i.total,
                tr("остальное закрыто по IP, нужен запасной маршрут или VPN", "the rest is blocked by IP, needs the fallback route or a VPN")
            ),
            "fail" => format!("✗ {}: {}", i.title, tr("не открывается", "does not open")),
            "partial" => format!("~ {}: {} {}/{}", i.title, tr("открывается частично", "partly opens"), i.opened, i.total),
            "slow" => format!("~ {}: {}", i.title, tr("видео тормозит", "video is slow")),
            _ => continue,
        };
        out.push(line);
    }
    if out.is_empty() {
        out.push(tr("✓ Всё работает", "✓ Everything works").to_string());
    }
    out.insert(0, tr("Итог:", "Summary:").to_string());
    out.push(String::new());
    out
}

/// «Проверить всё» на вкладке «Диагностика»: тут проверяются и свои домены — результат остаётся на ПК.
#[tauri::command(async)]
fn health_check(state: State<AppState>) -> Health {
    #[cfg(windows)]
    let iface = platform::windivert::direct_source_ip();
    #[cfg(not(windows))]
    let iface: Option<String> = None;
    check_health(&state, iface.as_deref(), true)
}

/// Отчёт для помощи в Discord: версия, система, провайдер, пресеты, ошибки и проверка сайтов.
/// Без личных данных: ни IP, ни своих доменов, ни имён адаптеров.
#[tauri::command(async)]
fn diag_report(state: State<AppState>) -> String {
    let settings = state.settings.lk().clone();
    let status = state.engine.lk().status();
    let en = is_en(&state);
    let tr = |ru: &'static str, e: &'static str| if en { e } else { ru };
    let winver = hidden_cmd("cmd").args(["/C", "ver"]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let mut r = vec![
        format!("Proryv {} · {winver}", proryv_core::APP_VERSION),
        format!("{}: {}", tr("Права администратора", "Administrator"), if is_elevated() { tr("да", "yes") } else { tr("нет", "no") }),
        match base::isp() {
            Some(i) => format!("{}: {} (AS{})", tr("Провайдер", "Provider"), i.name, i.asn),
            None => tr("Провайдер: не определён", "Provider: unknown").into(),
        },
        format!("{}: v{}", tr("База стратегий", "Strategy base"), base::base().map_or(0, |b| b.version)),
        format!("{}: {:?}{}", tr("Обход", "Bypass"), status.state, status.message.as_ref().map(|m| format!(" — {m}")).unwrap_or_default()),
        format!("{} {} · {} {} · {} {}", tr("Соединений:", "Connections:"), status.stats.connections, tr("обработано:", "processed:"), status.stats.desynced, tr("фейков:", "fakes:"), status.stats.fakes_sent),
        format!("{} {} · {} {}", tr("QUIC отброшено:", "QUIC dropped:"), status.stats.quic_blocked, tr("спасено запасной стратегией:", "rescued by fallback:"), status.stats.rescued),
        format!("{}: {} · QUIC: {} · Game Filter: {}", tr("Свои домены", "Custom domains"), settings.custom_domains.len(), settings.block_quic, settings.game_filter),
    ];
    let on = |v: bool| if v { tr("да", "yes") } else { tr("нет", "no") };
    r.push(format!(
        "{}: {} · {}: {} · {}: {} · {}: {}", tr("Живой обход", "Live bypass"), on(settings.live), tr("выучил сайтов", "sites learned"), status.stats.learned,
        tr("отбито поддельных обрывов", "fake resets dropped"), status.stats.fake_resets, tr("запасной маршрут", "fallback route"), on(settings.route)
    ));
    let (unclean, last) = guard::last_crash();
    r.push(format!("{}: {}{}", tr("Прошлый запуск закрылся аварийно", "Previous run ended abnormally"), on(unclean), last.map(|l| format!(" · {l}")).unwrap_or_default()));
    let conflicts = check_conflicts();
    r.push(format!("{}: {}", tr("Конфликты", "Conflicts"), if conflicts.is_empty() { tr("нет", "none").into() } else { conflicts.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ") }));
    r.push(format!("{}: {}", tr("VPN-туннелей", "VPN tunnels"), tunnel_interfaces().len()));
    #[cfg(windows)]
    let iface = platform::windivert::direct_source_ip();
    #[cfg(not(windows))]
    let iface: Option<String> = None;
    r.push(format!("{}: {}", tr("Проверка напрямую мимо VPN", "Direct check bypassing VPN"), if iface.is_some() { tr("да", "yes") } else { tr("нет", "no") }));
    // Свои домены пользователя в отчёт не попадают — их и не проверяем.
    let h = check_health(&state, iface.as_deref(), false);
    r.splice(1..1, health_summary(&h, en));
    for i in &h.items {
        let check = if i.total == 0 {
            String::new()
        } else {
            let fails: Vec<String> = i.failed.iter().map(|(host, e, r)| format!("{host} ({}, curl {e})", r.to_uppercase())).collect();
            format!(" · {} {}/{}{}", tr("открылось", "opened"), i.opened, i.total, if fails.is_empty() { String::new() } else { format!(" · {}: {}", tr("не открылись", "failed"), fails.join(", ")) })
        };
        r.push(format!("[{}] {}{}{check}", i.preset, i.strategy, if i.manual { "" } else { tr(" (авто)", " (auto)") }));
    }
    if let Some((v, rf)) = h.yt_speed {
        let kb = |x: Option<u64>| x.map_or("—".to_string(), |b| format!("{} KB/s", b / 1024));
        r.push(format!("{}: {} · {}: {}{}", tr("Скорость видео YouTube", "YouTube video speed"), kb(v), tr("канал", "line"), kb(rf),
            if autotune::is_slow(v, rf) { tr(" · МЕДЛЕННО", " · SLOW") } else { "" }));
    }
    // Сеть — только провайдер (AS), без адресов.
    let net = heal::net_key();
    r.push(format!("{}: {}", tr("Сеть для памяти стратегий", "Network for remembered strategies"), if net.starts_with("AS") { net.as_str() } else { tr("по подсети", "by subnet") }));
    let history = state.heal_log.lk().iter().take(6).cloned().collect::<Vec<_>>();
    if !history.is_empty() {
        r.push(tr("Самолечение (новые сверху):", "Self-healing (newest first):").into());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        for e in history {
            r.push(format!(
                "  -{} {} · [{}] {} · {} · {} → {}",
                (now.saturating_sub(e.at)) / 60,
                tr("мин", "min"),
                e.preset,
                e.reason,
                e.result,
                e.from.as_deref().unwrap_or("—"),
                e.to.as_deref().unwrap_or("—")
            ));
        }
    }
    r.join("
")
}

#[tauri::command]
fn open_github(path: String) -> Result<(), String> {
    if path.contains(['"', ' ', '\\']) {
        return Err("bad path".into());
    }
    let url = format!("https://github.com/studiomurda09-dotcom/proryv/{path}");
    hidden_cmd("explorer").arg(url).status().map_err(|e| e.to_string())?;
    Ok(())
}

/// Внешние ссылки, которые интерфейс может открыть: только из этого списка.
#[tauri::command]
fn open_link(kind: String) -> Result<(), String> {
    let url = match kind.as_str() {
        "discord" => "https://discord.gg/SzRm7GNyU9",
        "zapret_docs" => "https://github.com/bol-van/zapret/blob/master/docs/readme.md",
        _ => return Err("неизвестная ссылка".into()),
    };
    hidden_cmd("explorer").arg(url).status().map_err(|e| e.to_string())?;
    Ok(())
}

/// При запуске: база из кэша сразу, потом свежая с GitHub и провайдер.
fn spawn_base_loader(app: AppHandle, cache: PathBuf) {
    if let Some(b) = std::fs::read_to_string(&cache).ok().and_then(|s| base::parse(&s).ok()) {
        base::set_base(b);
    }
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let update = state.settings.lk().update_base;
        let before = (base::presets(), base::strategies());
        if update {
            let cached = base::base().map_or(0, |b| b.version);
            if let Some(fresh) = base::fetch().filter(|b| b.version >= cached) {
                if let Ok(text) = serde_json::to_string_pretty(&fresh) {
                    let _ = std::fs::write(&cache, text);
                }
                base::set_base(fresh);
            }
        }
        // Без интернета провайдера не узнать — сторож попробует ещё раз позже.
        if let Some(isp) = base::detect_isp() {
            base::set_isp(Some(isp));
        }
        BASE_DONE.store(true, Ordering::SeqCst);
        let _ = app.emit("base-updated", isp_info());
        // Запустились в другой сети, чем в прошлый раз, — берём то, что работало в этой.
        heal::apply_known(&app);
        // Пресеты поменялись (домены, стратегия провайдера) — применяем без перезапуска программы.
        if (base::presets(), base::strategies()) != before && is_running(&state) && !state.autotune_running.load(Ordering::SeqCst) {
            let _ = app.emit("status", start_engine(&state));
        }
    });
}

// ---------------------------------------------------------------- обновления

#[derive(Serialize)]
struct UpdateInfo {
    version: String,
    current: String,
    notes: Option<String>,
}

#[tauri::command]
async fn check_update(app: AppHandle) -> Result<Option<UpdateInfo>, String> {
    use tauri_plugin_updater::UpdaterExt;
    let update = app.updater().map_err(|e| e.to_string())?.check().await.map_err(|e| e.to_string())?;
    Ok(update.map(|u| UpdateInfo { version: u.version.clone(), current: u.current_version.clone(), notes: u.body.clone() }))
}

/// Скачать обновление, проверить подпись, поставить его и перезапуститься.
#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;
    let update = app
        .updater()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Обновлений нет")?;
    let mut done = 0usize;
    let progress = app.clone();
    let bytes = update
        .download(
            move |chunk, total| {
                done += chunk;
                let _ = progress.emit("update-progress", (done, total));
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;
    // Установщик заменит WinDivert64.sys — сначала отпускаем драйвер.
    let was_running = is_running(&app.state::<AppState>());
    shutdown(&app);
    let _ = hidden_cmd("sc").args(["stop", "WinDivert"]).status();
    if let Err(e) = update.install(bytes) {
        // Не поставилось — работаем дальше как раньше.
        guard::session_begin();
        let state = app.state::<AppState>();
        access::sync_route(&state);
        access::sync_phone(&state);
        if was_running {
            start_engine(&state);
        }
        return Err(e.to_string());
    }
    app.restart();
}

/// Перед выходом: остановить обход, вернуть настройки Windows и отметить, что закрылись сами.
fn shutdown(app: &AppHandle) {
    let state = app.state::<AppState>();
    stop_engine(&state);
    access::shutdown(&state);
    guard::session_end();
}

// ---------------------------------------------------------------- трей

/// Пункты меню, текст которых меняется.
struct TrayMenu {
    status: MenuItem<Wry>,
    show: MenuItem<Wry>,
    toggle: MenuItem<Wry>,
    fix: MenuItem<Wry>,
    quit: MenuItem<Wry>,
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let item = |id: &str, on: bool| MenuItem::with_id(app, id, "", on, None::<&str>);
    let m = TrayMenu { status: item("status", false)?, show: item("show", true)?, toggle: item("toggle", true)?, fix: item("fix", true)?, quit: item("quit", true)? };
    let menu = Menu::with_items(app, &[&m.status, &m.show, &m.toggle, &m.fix, &m.quit])?;
    app.manage(m);
    update_tray(app.handle(), EngineState::Stopped);
    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().cloned().expect("icon"))
        .tooltip("Proryv")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main(app),
            // Не в главном потоке: драйвер иногда включается несколько секунд, и окно бы замерло.
            "toggle" => {
                let app = app.clone();
                std::thread::spawn(move || {
                    let state = app.state::<AppState>();
                    let st = if is_running(&state) { stop_engine(&state) } else { start_engine_notify(&app) };
                    let _ = app.emit("status", st);
                });
            }
            "fix" => {
                let app = app.clone();
                std::thread::spawn(move || heal::fix_now(&app));
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// Значок в трее с цветной точкой: зелёная — обход работает, красная — ошибка, без точки — выключен.
fn tray_icon(base: &tauri::image::Image<'_>, state: EngineState) -> tauri::image::Image<'static> {
    let (w, h) = (base.width(), base.height());
    let mut rgba = base.rgba().to_vec();
    let color = match state {
        EngineState::Running => Some([0x6c, 0xcb, 0x5f]),
        EngineState::Error => Some([0xff, 0x5a, 0x5a]),
        _ => None,
    };
    if let Some(c) = color {
        let r = w.min(h) as f32 * 0.24;
        let (cx, cy) = (w as f32 - r - 0.5, h as f32 - r - 0.5);
        for y in 0..h {
            for x in 0..w {
                let d = ((x as f32 + 0.5 - cx).powi(2) + (y as f32 + 0.5 - cy).powi(2)).sqrt();
                let i = ((y * w + x) * 4) as usize;
                if d <= r {
                    rgba[i..i + 4].copy_from_slice(&[c[0], c[1], c[2], 255]);
                } else if d <= r + 1.5 * (w as f32 / 32.0).max(1.0) {
                    rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
                }
            }
        }
    }
    tauri::image::Image::new_owned(rgba, w, h)
}

fn update_tray(app: &AppHandle, st: EngineState) {
    let en = is_en(&app.state::<AppState>());
    let tip = match (st, en) {
        (EngineState::Running, false) => "Proryv — обход включён",
        (EngineState::Running, true) => "Proryv — bypass on",
        (EngineState::Error, false) => "Proryv — ошибка",
        (EngineState::Error, true) => "Proryv — error",
        (_, false) => "Proryv — выключен",
        (_, true) => "Proryv — off",
    };
    let m = app.state::<TrayMenu>();
    let tr = |ru: &'static str, en_s: &'static str| if en { en_s } else { ru };
    let _ = m.status.set_text(tip);
    let _ = m.show.set_text(tr("Открыть Proryv", "Open Proryv"));
    let _ = m.toggle.set_text(if st == EngineState::Running { tr("Выключить обход", "Turn bypass off") } else { tr("Включить обход", "Turn bypass on") });
    let _ = m.fix.set_text(tr("Починить: проверить и подобрать заново", "Fix: check and re-tune"));
    let _ = m.quit.set_text(tr("Выход", "Quit"));
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(tip));
    }
}

fn spawn_tray_watch(app: AppHandle) {
    std::thread::spawn(move || {
        let Some(base) = app.default_window_icon().cloned() else { return };
        let mut last = None;
        loop {
            let state = app.state::<AppState>();
            let now = (state.engine.lk().status().state, is_en(&state));
            if last != Some(now) {
                if let Some(tray) = app.tray_by_id("main") {
                    let _ = tray.set_icon(Some(tray_icon(&base, now.0)));
                }
                update_tray(&app, now.0);
                last = Some(now);
            }
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
    });
}

/// Настройки лежат рядом с Proryv.exe (их можно унести вместе с программой).
/// Старые из AppData переносятся один раз. Если в папку программы писать нельзя — остаёмся в AppData.
fn settings_location(app_dir: &std::path::Path) -> PathBuf {
    let legacy = app_dir.join("settings.json");
    let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(PathBuf::from)) else { return legacy };
    let local = dir.join("settings.json");
    if local.exists() {
        return local;
    }
    let data = std::fs::read(&legacy).unwrap_or_else(|_| serde_json::to_vec_pretty(&Settings::default()).expect("settings"));
    if std::fs::write(&local, data).is_ok() {
        local
    } else {
        legacy
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    let autostarted = args.iter().any(|a| a == "--autostart");
    guard::wait_for_previous(&args);
    // Папка та же, что у Tauri: журнал нужен раньше, чем Tauri запустится.
    if let Some(dir) = std::env::var_os("APPDATA") {
        guard::install(PathBuf::from(dir).join("dev.proryv.app"));
    }
    let app = tauri::Builder::default()
        // Первым: вторая копия должна закрыться, ничего не успев сделать. Раньше две копии
        // включали два обхода сразу, и сайты переставали открываться.
        .plugin(tauri_plugin_single_instance::init(|app, args, _| {
            if !args.iter().any(|a| a == "--autostart") {
                show_main(app);
            }
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_notification::init())
        .setup(move |app| {
            guard::session_begin();
            let data_dir = app.path().app_config_dir()?;
            let settings_path = settings_location(&data_dir);
            let settings = Settings::load(&settings_path);
            if let Some(window) = app.get_webview_window("main") {
                apply_backdrop(&window, &settings.backdrop);
                if autostarted && settings.start_minimized && settings.minimize_to_tray {
                    let _ = window.hide();
                }
            }
            let enable_now = settings.enable_on_launch;
            if settings.autostart {
                // Задачи прошлых версий создавались с лимитом в 3 дня и без запуска от батареи — пересоздаём.
                std::thread::spawn(|| drop(set_autostart(true)));
            }
            base::set_custom(&settings.custom_strategies);
            base::set_live(&settings.live_strategies);
            let (heal_log, learned) = (heal::load_history(&data_dir), heal::load_learned(&data_dir));
            app.manage(AppState {
                engine: Mutex::new(Engine::default()),
                settings: Mutex::new(settings),
                settings_path,
                data_dir: data_dir.clone(),
                access: Mutex::default(),
                learned: Mutex::new((String::new(), learned)),
                autotune_running: AtomicBool::new(false),
                want_on: AtomicBool::new(false),
                tg: Mutex::new(None),
                tg_error: Mutex::new(None),
                trace: Trace::default(),
                heal_log: Mutex::new(heal_log),
                watch: Mutex::new(HashMap::new()),
            });
            spawn_base_loader(app.handle().clone(), data_dir.join("base.json"));
            build_tray(app)?;
            // Драйвер, прокси и сеть — в фоне: окно открывается сразу, что бы с ними ни было.
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                let state = handle.state::<AppState>();
                if enable_now {
                    let _ = handle.emit("status", start_engine_notify(&handle));
                }
                sync_tg(&state);
                access::sync_route(&state);
                access::sync_phone(&state);
            });
            heal::spawn_healer(app.handle().clone());
            spawn_tray_watch(app.handle().clone());
            guard::started();
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                if state.settings.lk().minimize_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_bootstrap,
            save_settings,
            default_settings,
            get_status,
            set_enabled,
            preview_plan,
            check_conflicts,
            stop_rivals,
            set_scale,
            access::route_info,
            access::route_find,
            access::route_test,
            access::phone_info,
            tunnel_interfaces,
            diagnose,
            heal::autotune_start,
            heal::heal_history,
            heal::preset_health,
            heal::speed_test,
            set_backdrop,
            system_info,
            relaunch_as_admin,
            tg_info,
            tg_open,
            diag_report,
            health_check,
            tg_test,
            check_update,
            install_update,
            isp_info,
            open_github,
            open_link,
            zapret_parse,
            preview_strategy,
            dev_log,
            dev_check
        ])
        .build(tauri::generate_context!());
    match app {
        Ok(app) => app.run(|app, event| {
            if let RunEvent::Exit = event {
                shutdown(app);
            }
        }),
        Err(e) => guard::startup_failed(&e.to_string()),
    }
}
