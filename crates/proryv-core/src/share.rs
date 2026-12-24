//! Доступ с телефона: HTTP-прокси для устройств в той же домашней сети.
//!
//! Телефон отправляет соединение на ПК, ПК открывает его сам — и пакеты уходят через
//! перехват, как у обычного браузера. Прокси отвечает только адресам домашней сети и
//! не пускает к самому ПК, роутеру и другим устройствам в ней.

use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};

const MAX_CONNECTIONS: usize = 300;
const MAX_HEAD: usize = 16 * 1024;
const IDLE: Duration = Duration::from_secs(300);

/// Устройство из домашней сети (или сам ПК).
pub fn is_home(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local(),
        IpAddr::V6(a) => a.is_loopback() || (a.segments()[0] & 0xffc0) == 0xfe80 || (a.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Куда прокси соединяет: только адреса в интернете.
fn is_public(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if is_home(ip) || ip.is_unspecified() || ip.is_multicast() {
        return false;
    }
    match ip {
        // 100.64/10 — внутренняя сеть провайдера, 240/4 и broadcast — служебные.
        IpAddr::V4(a) => !(a.octets()[0] == 100 && a.octets()[1] & 0xc0 == 64) && a.octets()[0] != 0 && a.octets()[0] < 240,
        IpAddr::V6(_) => true,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Request {
    /// HTTPS: дальше просто переливаем байты.
    Connect { host: String, port: u16 },
    /// Обычный HTTP; `head` — запрос в том виде, в каком его ждёт сервер.
    Plain { host: String, port: u16, head: Vec<u8> },
    /// Открыли адрес прокси в браузере.
    Page(String),
}

fn split_host(s: &str, default: u16) -> Option<(String, u16)> {
    let (h, p) = match s.strip_prefix('[') {
        Some(rest) => {
            let (h, tail) = rest.split_once(']')?;
            (h, tail.strip_prefix(':'))
        }
        None => match s.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (s, None),
        },
    };
    let port = match p {
        Some(p) => p.parse().ok()?,
        None => default,
    };
    (!h.is_empty() && port != 0).then(|| (h.to_string(), port))
}

fn parse(head: &str) -> Option<Request> {
    let (line, rest) = head.split_once("\r\n")?;
    let mut it = line.split(' ');
    let (method, target, version) = (it.next()?, it.next()?, it.next()?);
    if method == "CONNECT" {
        let (host, port) = split_host(target, 443)?;
        return Some(Request::Connect { host, port });
    }
    if let Some(url) = target.strip_prefix("http://") {
        let cut = url.find('/').unwrap_or(url.len());
        let (host, port) = split_host(&url[..cut], 80)?;
        let path = if cut == url.len() { "/" } else { &url[cut..] };
        let mut out = format!("{method} {path} {version}\r\n");
        for l in rest.split("\r\n").filter(|l| !l.is_empty()) {
            let name = l.split(':').next().unwrap_or("").to_ascii_lowercase();
            // Одно соединение — один запрос: следующий может быть к другому сайту.
            if !matches!(name.as_str(), "proxy-connection" | "connection" | "proxy-authorization") {
                out.push_str(l);
                out.push_str("\r\n");
            }
        }
        out.push_str("Connection: close\r\n\r\n");
        return Some(Request::Plain { host, port, head: out.into_bytes() });
    }
    (method == "GET" && target.starts_with('/')).then(|| Request::Page(target.to_string()))
}

/// Прочитать заголовки; возвращает их и то, что пришло следом.
fn read_head(s: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(i + 4);
            return Some((String::from_utf8(buf).ok()?, rest));
        }
        if buf.len() > MAX_HEAD {
            return None;
        }
        match s.read(&mut chunk) {
            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
}

fn dial(host: &str, port: u16) -> Option<TcpStream> {
    let all: Vec<SocketAddr> = (host, port).to_socket_addrs().ok()?.filter(|a| is_public(a.ip())).collect();
    all.iter().find_map(|a| TcpStream::connect_timeout(a, Duration::from_secs(6)).ok())
}

fn pump(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(n) if n > 0 => {
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    let _ = to.shutdown(Shutdown::Write);
    let _ = from.shutdown(Shutdown::Read);
}

fn respond(s: &mut TcpStream, status: &str, kind: &str, body: &str) {
    let _ = write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// Настройка «Авто» на телефоне: адрес этого файла вместо ручного ввода.
fn phone_pac(me: &str) -> String {
    format!("function FindProxyForURL(url, host) {{ return \"PROXY {me}\"; }}\n")
}

fn page(me: &str) -> String {
    let (ip, port) = me.rsplit_once(':').unwrap_or((me, ""));
    format!(
        r#"<!doctype html><html lang="ru"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Proryv</title>
<style>body{{font:16px/1.5 system-ui;background:#1b1b1b;color:#eee;margin:0;padding:24px;max-width:560px}}h1{{font-size:24px}}h2{{font-size:18px;color:#7cc4e4;margin-top:28px}}code{{background:#ffffff14;padding:2px 8px;border-radius:6px;user-select:all;-webkit-user-select:all;word-break:break-all}}p{{color:#bbb}}</style>
<h1>Proryv на телефоне</h1><p>Работает, пока телефон в этой сети Wi-Fi, а на ПК включён обход.</p>
<h2>iPhone</h2><ol><li>Настройки → Wi-Fi → значок «i» у вашей сети<li>«Настройка прокси» → «Автоматически»<li>URL: <code>http://{me}/proxy.pac</code></ol>
<h2>Android</h2><ol><li>Настройки → Wi-Fi → ваша сеть → изменить → дополнительно<li>Прокси → «Вручную»<li>Имя узла: <code>{ip}</code>, порт: <code>{port}</code></ol>
<h2>Как выключить</h2><p>Там же выберите «Нет» или «Выкл.». Сделайте это, если интернет на телефоне пропал: значит, ПК или обход выключены.</p>
<p>Звонки и голосовые каналы через такой прокси не идут. Некоторые программы на Android его не используют.</p>
<hr><p>English: set this Wi-Fi network's proxy to <code>{me}</code> (or automatic: <code>http://{me}/proxy.pac</code>). Remove it when the PC is off.</p></html>"#
    )
}

fn serve(mut client: TcpStream) -> Option<()> {
    let _ = client.set_read_timeout(Some(Duration::from_secs(15)));
    let me = client.local_addr().ok()?;
    let me = format!("{}:{}", me.ip().to_canonical(), me.port());
    let (head, rest) = read_head(&mut client)?;
    let (mut server, first) = match parse(&head) {
        Some(Request::Page(path)) => {
            if path == "/proxy.pac" {
                respond(&mut client, "200 OK", "application/x-ns-proxy-autoconfig", &phone_pac(&me));
            } else {
                respond(&mut client, "200 OK", "text/html", &page(&me));
            }
            return None;
        }
        Some(Request::Connect { host, port }) => (dial(&host, port), None),
        Some(Request::Plain { host, port, head }) => (dial(&host, port), Some(head)),
        None => {
            respond(&mut client, "400 Bad Request", "text/plain", "bad request");
            return None;
        }
    };
    let Some(server) = server.as_mut() else {
        respond(&mut client, "502 Bad Gateway", "text/plain", "Proryv: no connection");
        return None;
    };
    // Мелкие пакеты не придерживаем: ClientHello должен уйти целиком и сразу.
    let _ = (server.set_nodelay(true), client.set_nodelay(true));
    let _ = (server.set_read_timeout(Some(IDLE)), client.set_read_timeout(Some(IDLE)));
    match first {
        None => client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").ok()?,
        Some(head) => server.write_all(&head).ok()?,
    }
    server.write_all(&rest).ok()?;
    let (c2, s2) = (client.try_clone().ok()?, server.try_clone().ok()?);
    let up = std::thread::spawn(move || pump(c2, s2));
    pump(server.try_clone().ok()?, client);
    let _ = up.join();
    Some(())
}

pub struct PhoneProxy {
    port: u16,
    stop: Arc<AtomicBool>,
    pub active: Arc<AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PhoneProxy {
    pub fn start(port: u16) -> Result<PhoneProxy, String> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).map_err(|e| format!("Порт {port} занят или недоступен: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let (stop, active) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let (stop2, active2) = (stop.clone(), active.clone());
        let thread = std::thread::Builder::new()
            .name("proryv-phone".into())
            .spawn(move || {
                for client in listener.incoming() {
                    if stop2.load(SeqCst) {
                        break;
                    }
                    let Ok(client) = client else {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    };
                    let home = client.peer_addr().is_ok_and(|a| is_home(a.ip()));
                    if !home || active2.load(SeqCst) >= MAX_CONNECTIONS {
                        continue;
                    }
                    active2.fetch_add(1, SeqCst);
                    let active = active2.clone();
                    std::thread::spawn(move || {
                        // Счётчик уменьшится, даже если обработка упадёт.
                        struct Done(Arc<AtomicUsize>);
                        impl Drop for Done {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, SeqCst);
                            }
                        }
                        let _done = Done(active);
                        serve(client);
                    });
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(PhoneProxy { port, stop, active, thread: Some(thread) })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for PhoneProxy {
    fn drop(&mut self) {
        self.stop.store(true, SeqCst);
        // Разбудить accept, чтобы поток увидел флаг и освободил порт.
        let _ = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, self.port)), Duration::from_millis(500));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_home_devices_in_and_only_internet_out() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for a in ["192.168.1.7", "10.0.0.2", "172.16.5.5", "127.0.0.1", "::ffff:192.168.1.7", "fe80::1"] {
            assert!(is_home(ip(a)) && !is_public(ip(a)), "{a}");
        }
        for a in ["8.8.8.8", "142.250.1.1", "2a00:1450::1"] {
            assert!(!is_home(ip(a)) && is_public(ip(a)), "{a}");
        }
        for a in ["0.0.0.0", "224.0.0.1", "255.255.255.255", "100.64.0.1", "::"] {
            assert!(!is_public(ip(a)), "{a}");
        }
    }

    #[test]
    fn requests_are_understood() {
        assert_eq!(parse("CONNECT www.youtube.com:443 HTTP/1.1\r\nHost: x\r\n\r\n"), Some(Request::Connect { host: "www.youtube.com".into(), port: 443 }));
        let Some(Request::Plain { host, port, head }) =
            parse("GET http://example.org:8080/a?b=1 HTTP/1.1\r\nHost: example.org:8080\r\nProxy-Connection: keep-alive\r\nAccept: */*\r\n\r\n")
        else {
            panic!()
        };
        assert_eq!((host.as_str(), port), ("example.org", 8080));
        assert_eq!(String::from_utf8(head).unwrap(), "GET /a?b=1 HTTP/1.1\r\nHost: example.org:8080\r\nAccept: */*\r\nConnection: close\r\n\r\n");
        assert_eq!(parse("GET / HTTP/1.1\r\n\r\n"), Some(Request::Page("/".into())));
        for bad in ["", "GET\r\n\r\n", "CONNECT :443 HTTP/1.1\r\n\r\n", "CONNECT a:99999 HTTP/1.1\r\n\r\n", "POST / HTTP/1.1\r\n\r\n"] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
    }

    fn ask(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    #[test]
    fn page_works_pc_is_closed_and_port_is_freed() {
        let p = PhoneProxy::start(0).unwrap();
        let port = p.port();
        assert!(ask(port, "GET / HTTP/1.1\r\n\r\n").contains(&format!("http://127.0.0.1:{port}/proxy.pac")));
        assert!(ask(port, "GET /proxy.pac HTTP/1.1\r\n\r\n").contains("PROXY 127.0.0.1:"));
        // Через прокси не попасть к службам самого ПК и к роутеру.
        for t in [format!("127.0.0.1:{port}"), format!("localhost:{port}"), "192.168.0.1:80".into()] {
            assert!(ask(port, &format!("CONNECT {t} HTTP/1.1\r\n\r\n")).starts_with("HTTP/1.1 502"), "{t}");
        }
        drop(p);
        TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).expect("порт освобождён");
    }
}
