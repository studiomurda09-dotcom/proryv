//! Запасной маршрут: сайты, закрытые по IP, идут через прокси или VPN пользователя,
//! остальное — напрямую. Правило отдаётся Windows файлом автонастройки прокси (PAC).

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{Arc, RwLock},
    time::Duration,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    pub socks: bool,
    pub host: String,
    pub port: u16,
}

/// "socks5://127.0.0.1:10808", "http://127.0.0.1:10809" или просто "127.0.0.1:10808" (SOCKS5).
pub fn parse_proxy(s: &str) -> Result<Proxy, String> {
    let bad = || "Адрес прокси выглядит так: socks5://127.0.0.1:10808 или http://127.0.0.1:10809".to_string();
    let s = s.trim().trim_end_matches('/');
    let (scheme, addr) = s.split_once("://").unwrap_or(("socks5", s));
    let socks = match scheme.to_ascii_lowercase().as_str() {
        "socks5" | "socks5h" | "socks" => true,
        "http" => false,
        _ => return Err(bad()),
    };
    if addr.contains('@') {
        return Err("Прокси с логином и паролем Windows так не поддерживает. Подойдёт программа, которая открывает прокси на вашем ПК.".into());
    }
    let (host, port) = addr.rsplit_once(':').ok_or_else(bad)?;
    let ok = !host.is_empty() && host.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-');
    let port = port.parse().ok().filter(|p| *p != 0).ok_or_else(bad)?;
    ok.then(|| Proxy { socks, host: host.to_string(), port }).ok_or_else(bad)
}

/// Файл автонастройки. Прямого запасного пути у этих сайтов нет: напрямую они всё равно закрыты.
pub fn pac(p: &Proxy, domains: &[String]) -> String {
    let list = crate::engine::parse_list(domains).0;
    let list = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
    let at = format!("{}:{}", p.host, p.port);
    let via = if p.socks { format!("SOCKS5 {at}; SOCKS {at}") } else { format!("PROXY {at}") };
    format!(
        "function FindProxyForURL(url, host) {{\n  host = host.toLowerCase();\n  var d = {list};\n  for (var i = 0; i < d.length; i++) {{\n    if (host == d[i] || host.slice(-d[i].length - 1) == '.' + d[i]) return \"{via}\";\n  }}\n  return \"DIRECT\";\n}}\n"
    )
}

/// Отвечает ли прокси по этому адресу: SOCKS5 — приветствием, HTTP — на CONNECT.
pub fn alive(p: &Proxy) -> bool {
    let Some(addr) = (p.host.as_str(), p.port).to_socket_addrs().ok().and_then(|mut a| a.next()) else { return false };
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(700)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 12];
    if p.socks {
        s.write_all(&[5, 1, 0]).is_ok() && s.read_exact(&mut buf[..2]).is_ok() && buf[..2] == [5, 0]
    } else {
        s.write_all(b"CONNECT www.gstatic.com:443 HTTP/1.1\r\nHost: www.gstatic.com:443\r\n\r\n").is_ok()
            && s.read_exact(&mut buf).is_ok()
            && buf.starts_with(b"HTTP/1.")
            && &buf[9..12] == b"200"
    }
}

/// Порты, на которых VPN-программы обычно открывают прокси на самом ПК
/// (Happ, v2rayN, NekoBox, Hiddify, Clash…).
const LOCAL_PORTS: [u16; 11] = [10808, 10809, 2080, 2081, 12334, 7890, 7891, 7897, 20170, 1080, 1081];

pub fn find_local() -> Vec<Proxy> {
    std::thread::scope(|s| {
        let jobs: Vec<_> = LOCAL_PORTS
            .iter()
            .map(|port| {
                s.spawn(move || {
                    [true, false].into_iter().map(|socks| Proxy { socks, host: "127.0.0.1".into(), port: *port }).find(alive)
                })
            })
            .collect();
        jobs.into_iter().filter_map(|j| j.join().ok().flatten()).collect()
    })
}

/// Маленький сервер на самом ПК, с которого Windows и браузеры берут правило.
pub struct PacServer {
    port: u16,
    text: Arc<RwLock<String>>,
}

impl PacServer {
    pub fn start(port: u16, text: String) -> Result<PacServer, String> {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("Порт {port} занят: {e}"))?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        let text = Arc::new(RwLock::new(text));
        let weak = Arc::downgrade(&text);
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Some(text) = weak.upgrade() else { return };
                let Ok(mut s) = s else { continue };
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                let mut head = [0u8; 2048];
                let _ = s.read(&mut head);
                let body = text.read().unwrap_or_else(|e| e.into_inner()).clone();
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/x-ns-proxy-autoconfig\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Ok(PacServer { port, text })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn set(&self, text: String) {
        *self.text.write().unwrap_or_else(|e| e.into_inner()) = text;
    }
}

impl Drop for PacServer {
    fn drop(&mut self) {
        self.text = Arc::default();
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_address() {
        assert_eq!(parse_proxy("127.0.0.1:10808"), Ok(Proxy { socks: true, host: "127.0.0.1".into(), port: 10808 }));
        assert_eq!(parse_proxy(" http://localhost:10809/ "), Ok(Proxy { socks: false, host: "localhost".into(), port: 10809 }));
        for bad in ["", "127.0.0.1", "ftp://a:1", "socks5://a\"; evil:1", "socks5://u:p@h:1", "a:0", "a:70000"] {
            assert!(parse_proxy(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pac_lists_only_clean_domains() {
        let p = parse_proxy("socks5://127.0.0.1:10808").unwrap();
        let t = pac(&p, &["https://www.instagram.com/x".into(), "bad\"];alert(1)//.com".into(), "сайт.рф".into()]);
        assert!(t.contains(r#""instagram.com""#) && t.contains("xn--80aswg.xn--p1ai"), "{t}");
        assert!(t.contains("return \"SOCKS5 127.0.0.1:10808; SOCKS 127.0.0.1:10808\"") && t.contains("return \"DIRECT\""));
        assert!(!t.contains("\"];alert"), "{t}");
    }

    #[test]
    fn pac_server_serves_updates_and_frees_port() {
        let get = |port| {
            let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            s.write_all(b"GET /proxy.pac HTTP/1.1\r\n\r\n").unwrap();
            let mut o = String::new();
            let _ = s.read_to_string(&mut o);
            o
        };
        let s = PacServer::start(0, "one".into()).unwrap();
        assert!(get(s.port()).ends_with("one"));
        s.set("two".into());
        assert!(get(s.port()).ends_with("two"));
        let port = s.port();
        drop(s);
        std::thread::sleep(Duration::from_millis(200));
        TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("порт освобождён");
    }

    #[test]
    fn dead_proxy_is_not_alive() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!alive(&Proxy { socks: true, host: "127.0.0.1".into(), port }));
    }
}
