//! Запущенные программы и службы — через WinAPI, без tasklist и sc: проверка идёт
//! при каждом включении обхода и не должна его задерживать.

use windows_sys::Win32::{
    Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS},
        Services::{
            CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
            SERVICE_RUNNING, SERVICE_STATUS,
        },
    },
};

use super::{is_rival, CONFLICT_SERVICES, KNOWN_CONFLICTS};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// Имя exe или службы.
    pub process: String,
    pub name: String,
    pub service: bool,
}

impl Conflict {
    /// Другой обход DPI (а не VPN): вместе с Proryv он ломает соединения.
    pub fn rival(&self) -> bool {
        is_rival(&self.name)
    }
}

/// Имена запущенных exe строчными буквами.
pub fn process_names() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            out.push(String::from_utf16_lossy(&e.szExeFile[..n]).to_lowercase());
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    out
}

pub fn service_running(name: &str) -> bool {
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        let mut running = false;
        if !svc.is_null() {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            running = QueryServiceStatus(svc, &mut st) != 0 && st.dwCurrentState == SERVICE_RUNNING;
            CloseServiceHandle(svc);
        }
        CloseServiceHandle(scm);
        running
    }
}

/// Другие обходы и VPN, которые сейчас работают.
pub fn conflicts() -> Vec<Conflict> {
    let names = process_names();
    let services = CONFLICT_SERVICES
        .iter()
        .filter(|(svc, _)| service_running(svc))
        .map(|(svc, name)| Conflict { process: svc.to_string(), name: name.to_string(), service: true });
    let processes = KNOWN_CONFLICTS
        .iter()
        .filter(|(exe, _)| names.iter().any(|n| n == exe))
        .map(|(exe, name)| Conflict { process: exe.to_string(), name: name.to_string(), service: false });
    processes.chain(services).collect()
}

pub fn rivals() -> Vec<Conflict> {
    conflicts().into_iter().filter(Conflict::rival).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sees_itself_and_services() {
        let me = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(process_names().contains(&me), "{me}");
        assert!(service_running("RpcSs"), "служба RPC работает в любой Windows");
        assert!(!service_running("proryv_no_such_service"));
    }

    #[test]
    fn vpn_is_not_a_rival() {
        let c = |name: &str| Conflict { process: String::new(), name: name.into(), service: false };
        assert!(c("zapret (служба)").rival() && c("GoodbyeDPI").rival());
        assert!(!c("Happ (VPN)").rival() && !c("AmneziaVPN").rival());
    }
}
