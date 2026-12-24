//! Запасной маршрут (сайты, закрытые по IP, — через прокси пользователя) и доступ с телефона.

use proryv_core::{
    route::{self, PacServer},
    share::PhoneProxy,
};
use serde::Serialize;
use tauri::State;
use windows_sys::Win32::Networking::WinInet::{
    InternetQueryOptionW, InternetSetOptionW, INTERNET_OPTION_PER_CONNECTION_OPTION, INTERNET_OPTION_REFRESH,
    INTERNET_OPTION_SETTINGS_CHANGED, INTERNET_PER_CONN_AUTOCONFIG_URL, INTERNET_PER_CONN_FLAGS, INTERNET_PER_CONN_OPTIONW,
    INTERNET_PER_CONN_OPTIONW_0, INTERNET_PER_CONN_OPTION_LISTW, PROXY_TYPE_AUTO_PROXY_URL, PROXY_TYPE_PROXY,
};

use crate::{hidden_cmd, AppState, Lock};

// ---------------------------------------------------------------- прокси Windows

const PAC_NAME: &str = "/proryv.pac";

/// Настройка прокси Windows: флаги и адрес файла автонастройки.
fn proxy_get() -> Option<(u32, String)> {
    unsafe {
        let mut opts = [
            INTERNET_PER_CONN_OPTIONW { dwOption: INTERNET_PER_CONN_FLAGS, Value: std::mem::zeroed() },
            INTERNET_PER_CONN_OPTIONW { dwOption: INTERNET_PER_CONN_AUTOCONFIG_URL, Value: std::mem::zeroed() },
        ];
        let mut list = INTERNET_PER_CONN_OPTION_LISTW {
            dwSize: size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
            pszConnection: std::ptr::null_mut(),
            dwOptionCount: opts.len() as u32,
            dwOptionError: 0,
            pOptions: opts.as_mut_ptr(),
        };
        let mut len = list.dwSize;
        let list_ptr = (&mut list as *mut INTERNET_PER_CONN_OPTION_LISTW).cast();
        if InternetQueryOptionW(std::ptr::null(), INTERNET_OPTION_PER_CONNECTION_OPTION, list_ptr, &mut len) == 0 {
            return None;
        }
        let p = opts[1].Value.pszValue;
        let mut url = String::new();
        if !p.is_null() {
            let n = (0..).take_while(|i| *p.add(*i) != 0).count();
            url = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            windows_sys::Win32::Foundation::GlobalFree(p.cast());
        }
        Some((opts[0].Value.dwValue, url))
    }
}

fn proxy_set(flags: u32, url: &str) -> bool {
    let mut wide: Vec<u16> = url.encode_utf16().chain([0]).collect();
    unsafe {
        let mut opts = [
            INTERNET_PER_CONN_OPTIONW { dwOption: INTERNET_PER_CONN_FLAGS, Value: INTERNET_PER_CONN_OPTIONW_0 { dwValue: flags } },
            INTERNET_PER_CONN_OPTIONW { dwOption: INTERNET_PER_CONN_AUTOCONFIG_URL, Value: INTERNET_PER_CONN_OPTIONW_0 { pszValue: wide.as_mut_ptr() } },
        ];
        let list = INTERNET_PER_CONN_OPTION_LISTW {
            dwSize: size_of::<INTERNET_PER_CONN_OPTION_LISTW>() as u32,
            pszConnection: std::ptr::null_mut(),
            dwOptionCount: opts.len() as u32,
            dwOptionError: 0,
            pOptions: opts.as_mut_ptr(),
        };
        let ok = InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_PER_CONNECTION_OPTION, (&list as *const INTERNET_PER_CONN_OPTION_LISTW).cast(), list.dwSize) != 0;
        InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_SETTINGS_CHANGED, std::ptr::null(), 0);
        InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_REFRESH, std::ptr::null(), 0);
        ok
    }
}

fn is_ours(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:") && url.ends_with(PAC_NAME)
}

/// Настройка уже занята другой программой: её не трогаем.
fn taken(flags: u32, url: &str) -> bool {
    flags & PROXY_TYPE_PROXY != 0 || (flags & PROXY_TYPE_AUTO_PROXY_URL != 0 && !url.is_empty() && !is_ours(url))
}

/// Убрать нашу настройку (и ту, что осталась после аварийного закрытия). Чужую не трогаем.
pub fn restore_proxy() {
    if let Some((flags, url)) = proxy_get() {
        if is_ours(&url) {
            proxy_set(flags & !PROXY_TYPE_AUTO_PROXY_URL, "");
        }
    }
}

// ---------------------------------------------------------------- маршрут

#[derive(Default)]
pub struct Access {
    pac: Option<PacServer>,
    route_error: Option<String>,
    phone: Option<PhoneProxy>,
    phone_error: Option<String>,
}

pub fn sync_route(state: &AppState) {
    let (on, addr, domains) = {
        let s = state.settings.lk();
        (s.route, s.route_proxy.clone(), s.route_domains.clone())
    };
    let mut a = state.access.lk();
    if !on {
        a.route_error = None;
        a.pac = None;
        restore_proxy();
        return;
    }
    let mut enable = || -> Result<(), String> {
        let proxy = route::parse_proxy(&addr)?;
        let text = route::pac(&proxy, &domains);
        let (flags, url) = proxy_get().ok_or("Не удалось прочитать настройки прокси Windows")?;
        if taken(flags, &url) {
            return Err("Прокси в Windows уже настроила другая программа (скорее всего, ваш VPN). Эти сайты и так идут через неё.".into());
        }
        match &a.pac {
            Some(p) => p.set(text),
            None => a.pac = Some(PacServer::start(0, text)?),
        }
        let port = a.pac.as_ref().map_or(0, PacServer::port);
        // Метка в адресе меняется вместе со списком: браузеры помнят файл по адресу.
        let tag = format!("{addr}{domains:?}").bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ b as u32);
        proxy_set(flags | PROXY_TYPE_AUTO_PROXY_URL, &format!("http://127.0.0.1:{port}/{tag:x}{PAC_NAME}"))
            .then_some(())
            .ok_or_else(|| "Windows не приняла настройку прокси".into())
    };
    let res = enable();
    if res.is_err() {
        a.pac = None;
        restore_proxy();
    }
    a.route_error = res.err();
}

#[derive(Serialize)]
pub struct RouteInfo {
    active: bool,
    error: Option<String>,
}

#[tauri::command(async)]
pub fn route_info(state: State<AppState>) -> RouteInfo {
    let a = state.access.lk();
    RouteInfo { active: a.pac.is_some(), error: a.route_error.clone() }
}

/// Найти прокси, который уже открыла VPN-программа на этом ПК.
#[tauri::command(async)]
pub fn route_find() -> Vec<String> {
    route::find_local().into_iter().map(|p| format!("{}://{}:{}", if p.socks { "socks5" } else { "http" }, p.host, p.port)).collect()
}

/// Открывается ли сайт через этот прокси.
#[tauri::command(async)]
pub fn route_test(proxy: String) -> Result<(), String> {
    let p = route::parse_proxy(&proxy)?;
    if !route::alive(&p) {
        return Err("Прокси не отвечает. Проверьте, что VPN-программа запущена, и адрес верный.".into());
    }
    let at = format!("{}://{}:{}", if p.socks { "socks5h" } else { "http" }, p.host, p.port);
    let out = hidden_cmd("curl.exe")
        .args(["-s", "-o", "NUL", "-w", "%{http_code}", "-m", "12", "-x", &at, "https://www.instagram.com/"])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err("Прокси отвечает, но Instagram через него не открылся.".into())
    }
}

// ---------------------------------------------------------------- телефон

const RULE: &str = "Proryv: доступ с телефона";

/// Разрешить входящие подключения к порту — только из своей сети. Правило живёт, пока функция включена.
fn firewall(port: Option<u16>) -> bool {
    let name = format!("name={RULE}");
    let _ = hidden_cmd("netsh").args(["advfirewall", "firewall", "delete", "rule", &name]).output();
    let (Some(port), Ok(exe)) = (port, std::env::current_exe()) else { return true };
    hidden_cmd("netsh")
        .args(["advfirewall", "firewall", "add", "rule", &name, "dir=in", "action=allow", "protocol=TCP", "remoteip=localsubnet"])
        .args([format!("localport={port}"), format!("program={}", exe.display())])
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn sync_phone(state: &AppState) {
    let (on, port) = {
        let s = state.settings.lk();
        (s.phone, s.phone_port)
    };
    let mut a = state.access.lk();
    if !on {
        if a.phone.take().is_some() {
            firewall(None);
        }
        a.phone_error = None;
        return;
    }
    if a.phone.as_ref().is_some_and(|p| p.port() == port) {
        return;
    }
    a.phone = None;
    match PhoneProxy::start(port) {
        Ok(p) => {
            a.phone = Some(p);
            a.phone_error = (!firewall(Some(port))).then(|| "Не удалось разрешить подключения в брандмауэре Windows".into());
        }
        Err(e) => a.phone_error = Some(e),
    }
}

/// Закрыть всё, что меняло настройки Windows.
pub fn shutdown(state: &AppState) {
    let mut a = state.access.lk();
    if a.pac.take().is_some() {
        restore_proxy();
    }
    if a.phone.take().is_some() {
        firewall(None);
    }
}

#[derive(Serialize)]
pub struct PhoneInfo {
    running: bool,
    error: Option<String>,
    /// Адрес страницы с инструкцией — для QR-кода и ручного ввода.
    url: Option<String>,
    qr: Option<String>,
    active: usize,
}

fn qr_svg(url: &str) -> Option<String> {
    let code = qrcode::QrCode::new(url).ok()?;
    let svg = code.render::<qrcode::render::svg::Color>().min_dimensions(180, 180).build();
    // Без заголовка XML: код вставляется прямо в страницу.
    svg.find("<svg").map(|i| svg[i..].to_string())
}

#[tauri::command(async)]
pub fn phone_info(state: State<AppState>) -> PhoneInfo {
    let a = state.access.lk();
    let url = a.phone.as_ref().and_then(|p| Some(format!("http://{}:{}", proryv_core::platform::windivert::direct_source_ip()?, p.port())));
    PhoneInfo {
        running: a.phone.is_some(),
        error: a.phone_error.clone(),
        qr: url.as_deref().and_then(qr_svg),
        url,
        active: a.phone.as_ref().map_or(0, |p| p.active.load(std::sync::atomic::Ordering::SeqCst)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_proxy_is_never_touched() {
        let ours = format!("http://127.0.0.1:5000/ab{PAC_NAME}");
        assert!(is_ours(&ours));
        assert!(!is_ours("http://corp.example/proxy.pac") && !is_ours("http://127.0.0.1:10810/pac"));
        assert!(taken(PROXY_TYPE_PROXY, ""));
        assert!(taken(PROXY_TYPE_AUTO_PROXY_URL, "http://corp.example/proxy.pac"));
        assert!(!taken(PROXY_TYPE_AUTO_PROXY_URL, &ours), "осталось от нас после сбоя");
        assert!(!taken(1, "") && !taken(9, ""));
    }

    #[test]
    fn windows_proxy_settings_are_readable() {
        assert!(proxy_get().is_some());
    }

    #[test]
    fn qr_is_inline_svg() {
        let s = qr_svg("http://192.168.1.10:8118").unwrap();
        assert!(s.starts_with("<svg") && s.trim_end().ends_with("</svg>"));
    }
}
