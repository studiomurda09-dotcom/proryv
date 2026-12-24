//! Журнал падений и единственный экземпляр: чтобы «вылетает» превращалось в строку отчёта.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering::SeqCst},
        OnceLock,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Security::{GetTokenInformation, TokenStatistics, TOKEN_QUERY, TOKEN_STATISTICS},
    System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND},
};

/// Папка журнала: та же, где Tauri держит настройки.
static DIR: OnceLock<PathBuf> = OnceLock::new();
/// Окно уже открылось: дальше об ошибках говорит интерфейс, а не системное сообщение.
static STARTED: AtomicBool = AtomicBool::new(false);
/// Прошлый запуск оборвался, а не закрылся.
static UNCLEAN: AtomicBool = AtomicBool::new(false);

const LOG_CAP: u64 = 256 * 1024;

pub fn message_box(text: &str) {
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("Proryv"));
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR | MB_SETFOREGROUND) };
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn write_log(dir: &Path, text: &str) {
    let path = dir.join("crash.log");
    // Журнал не растёт бесконечно: старое нам не поможет.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_CAP) {
        let _ = std::fs::rename(&path, dir.join("crash.old.log"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{text}");
    }
}

/// Имя пользователя Windows часто настоящее: в отчёт пути с ним не пускаем.
fn hide_user(text: &str, user: &str) -> String {
    if user.len() < 2 {
        text.to_string()
    } else {
        text.replace(&format!("\\{user}\\"), "\\…\\").replace(&format!("/{user}/"), "/…/")
    }
}

pub fn install(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    let _ = DIR.set(dir);
    let old = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "?".into());
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        if let Some(dir) = DIR.get() {
            write_log(dir, &format!("{} v{} [{thread}] {} ({at})", now(), proryv_core::APP_VERSION, msg.replace('\n', " ")));
        }
        old(info);
        if !STARTED.load(SeqCst) && thread == "main" {
            startup_failed(&msg);
        }
    }));
}

pub fn started() {
    STARTED.store(true, SeqCst);
}

pub fn startup_failed(why: &str) {
    let webview = why.to_lowercase().contains("webview");
    let hint = if webview {
        "\n\nНа этом компьютере нет Microsoft Edge WebView2 или он повреждён. Установите его с сайта Microsoft (WebView2 Runtime) и запустите Proryv снова.\nMicrosoft Edge WebView2 Runtime is missing or damaged. Install it from microsoft.com."
    } else {
        "\n\nОтправьте этот текст в наш Discord.\nPlease send this text to our Discord."
    };
    message_box(&format!("Proryv не смог запуститься / failed to start:\n\n{why}{hint}"));
}

/// Номер входа в Windows. Меняется после перезагрузки и выхода из системы — даже с «быстрым запуском».
fn logon_id() -> Option<u64> {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut st: TOKEN_STATISTICS = std::mem::zeroed();
        let mut len = 0u32;
        let ok = GetTokenInformation(token, TokenStatistics, (&mut st as *mut TOKEN_STATISTICS).cast(), size_of::<TOKEN_STATISTICS>() as u32, &mut len);
        CloseHandle(token);
        (ok != 0).then(|| (st.AuthenticationId.HighPart as u32 as u64) << 32 | st.AuthenticationId.LowPart as u64)
    }
}

/// Отметка «программа работает» осталась с прошлого раза, а вход в Windows тот же — значит,
/// прошлый запуск оборвался. Выключение ПК аварией не считаем.
fn was_unclean(mark: Option<&str>, logon: Option<u64>) -> bool {
    match (mark.and_then(|m| m.trim().parse::<u64>().ok()), logon) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

pub fn session_begin() {
    let Some(dir) = DIR.get() else { return };
    let mark = dir.join("running");
    let logon = logon_id();
    if was_unclean(std::fs::read_to_string(&mark).ok().as_deref(), logon) {
        UNCLEAN.store(true, SeqCst);
        write_log(dir, &format!("{} v{} прошлый запуск закрылся аварийно", now(), proryv_core::APP_VERSION));
    }
    if let Some(l) = logon {
        let _ = std::fs::write(mark, l.to_string());
    }
}

pub fn session_end() {
    if let Some(dir) = DIR.get() {
        let _ = std::fs::remove_file(dir.join("running"));
    }
}

/// Для отчёта: оборвался ли прошлый запуск и последняя записанная ошибка.
pub fn last_crash() -> (bool, Option<String>) {
    let last = DIR
        .get()
        .and_then(|d| std::fs::read_to_string(d.join("crash.log")).ok())
        .and_then(|t| t.lines().rev().find(|l| l.contains(" [")).map(String::from))
        .map(|l| {
            let (at, rest) = l.split_once(' ').unwrap_or(("", &l));
            let days = at.parse::<u64>().map_or(0, |a| now().saturating_sub(a) / 86400);
            let rest: String = hide_user(rest, &std::env::var("USERNAME").unwrap_or_default()).chars().take(300).collect();
            format!("{rest} · -{days} d")
        });
    (UNCLEAN.load(SeqCst), last)
}

/// `--wait-pid N`: дождаться, пока закроется прежняя копия, иначе защита от второй копии
/// закроет новую (так перезапускаемся с правами администратора).
pub fn wait_for_previous(args: &[String]) {
    let Some(pid) = args.iter().position(|a| a == "--wait-pid").and_then(|i| args.get(i + 1)).and_then(|p| p.parse::<u32>().ok()) else { return };
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !h.is_null() {
            WaitForSingleObject(h, 15_000);
            CloseHandle(h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclean_exit_is_not_a_reboot() {
        assert!(was_unclean(Some("42\n"), Some(42)));
        assert!(!was_unclean(Some("41"), Some(42)), "после перезагрузки вход другой");
        assert!(!was_unclean(None, Some(42)) && !was_unclean(Some("мусор"), Some(42)) && !was_unclean(Some("42"), None));
        assert_eq!(logon_id(), logon_id());
        assert!(logon_id().is_some());
    }

    #[test]
    fn report_has_no_user_name() {
        assert_eq!(hide_user(r"C:\Users\Ivan Petrov\x.rs:1", "Ivan Petrov"), r"C:\Users\…\x.rs:1");
        assert_eq!(hide_user("a", ""), "a");
    }
}
