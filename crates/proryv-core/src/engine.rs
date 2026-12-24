//! Движок: поток, который читает перехваченные пакеты, находит первые
//! пакеты соединений к нужным сайтам и заменяет их на план стратегии.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    config::Settings,
    http,
    live::{Learned, Memory},
    packet::{self, TcpInfo},
    platform::{Filter, Net, PacketIo, PlatformError},
    presets,
    strategy::{self, Desync, FakeSni, SegKind, Segment, Strategy},
    tls,
};

/// Максимальный размер данных в одном отправляемом сегменте (запас до MTU 1500).
const MAX_SEG: usize = 1360;
/// Сколько держим первый кусок ClientHello, ожидая второй.
const HOLD_TIMEOUT: Duration = Duration::from_millis(400);

/// Правило: какие домены обрабатывать и какой стратегией.
#[derive(Clone, Debug)]
pub struct Rule {
    pub preset_id: String,
    /// Пусто — все сайты.
    pub domains: Vec<String>,
    pub strategy: Strategy,
    pub ip_id_zero: bool,
    /// Запасные стратегии пресета: ими повторяем ClientHello, если первый не прошёл.
    pub fallbacks: Vec<Strategy>,
}

/// Пробная стратегия одного пресета: автоподбор меняет её на ходу, а остальные пресеты
/// продолжают работать. `strategy: None` — сайты пресета идут без обхода (замер «как есть»).
#[derive(Clone, Debug)]
pub struct TrialRule {
    pub preset_id: String,
    pub domains: Vec<String>,
    pub ip_id_zero: bool,
    pub strategy: Option<Strategy>,
}

pub type Trial = Arc<Mutex<Option<TrialRule>>>;

/// Сколько запасных стратегий пробуем для одного соединения.
const MAX_FALLBACKS: usize = 3;
/// «Живой обход» запоминает удачные, поэтому ему есть смысл пробовать больше.
const MAX_FALLBACKS_LIVE: usize = 6;
/// Обрыв, пришедший позже, уже не про ClientHello.
const PENDING_TTL: Duration = Duration::from_secs(10);
/// Сколько поддельных обрывов одного соединения отбрасываем самое большее.
const MAX_FAKE_RESETS: u8 = 4;
/// Сколько помним адрес, к которому шёл обход, чтобы резать к нему QUIC.
const QUIC_IP_TTL: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Default)]
pub struct RunConfig {
    pub rules: Vec<Rule>,
    /// Исключения пользователя: эти сайты не трогаем никогда.
    pub excluded: Vec<String>,
    /// Исключения пользователя по адресам (IP и диапазоны).
    pub excluded_nets: Vec<Net>,
    /// Встроенные исключения (банки, Госуслуги…): уступают «Своим доменам» — их человек вписал сам.
    pub builtin_excluded: Vec<String>,
    pub custom: Vec<String>,
    pub tcp_ports: Vec<u16>,
    pub random_fakes: bool,
    pub block_quic: bool,
    /// Голос Discord: UDP-порты, где перед discord/stun шлём фейки.
    pub voice_ports: Vec<(u16, u16)>,
    pub game_tcp: bool,
    pub game_udp: bool,
    pub game_nets: Vec<Net>,
    /// «Живой обход»: смотреть на ответы серверов и запоминать, что работает.
    pub live: bool,
    /// Не резать QUIC, а слать перед ним фейки.
    pub quic_fake: bool,
}

pub const DISCORD_VOICE_PORTS: [(u16, u16); 2] = [(19294, 19344), (50000, 50100)];
/// Сколько первых пакетов UDP-потока (или TCP для Game Filter) обрабатывать (cutoff в zapret).
const UDP_CUTOFF: u32 = 2;
const VOICE_REPEATS: usize = 6;
const GAME_UDP_REPEATS: usize = 12;
const GAME_TCP_REPEATS: usize = 6;

fn norm_domain(d: &str) -> String {
    d.trim().trim_start_matches("*.").trim_start_matches('.').to_ascii_lowercase()
}

/// Строки списков, как их вписывают люди: «https://www.site.ru/path», «a.ru, b.ru», «сайт.рф»,
/// «1.2.3.4» или «10.0.0.0/8» → (домены, адреса). Что не похоже ни на то, ни на другое, пропускаем.
pub fn parse_list(lines: &[String]) -> (Vec<String>, Vec<Net>) {
    let (mut domains, mut nets) = (Vec::new(), Vec::new());
    for item in lines.iter().flat_map(|l| l.split([',', ';', ' ', '\t'])) {
        let item = item.trim();
        if item.is_empty() || item.starts_with('#') {
            continue;
        }
        if let Some(n) = crate::platform::parse_cidr(item.trim_start_matches('[').trim_end_matches(']')) {
            nets.push(n);
            continue;
        }
        let rest = item.split_once("://").map_or(item, |(_, r)| r);
        let rest = rest.rsplit_once('@').map_or(rest, |(_, r)| r);
        let host = rest.split(['/', '?', '#', ':']).next().unwrap_or("");
        let host = host.trim_start_matches("*.").trim_start_matches('.').trim_end_matches('.');
        let host = host.strip_prefix("www.").unwrap_or(host);
        // Кириллические домены в пакетах записаны punycode: сайт.рф → xn--80aswg.xn--p1ai.
        let Ok(host) = idna::domain_to_ascii(host) else { continue };
        if host.contains('.') && !domains.contains(&host) {
            domains.push(host);
        }
    }
    (domains, nets)
}

pub fn host_matches(host: &str, domain: &str) -> bool {
    host == domain || (host.len() > domain.len() && host.ends_with(domain) && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

impl RunConfig {
    pub fn from_settings(s: &Settings) -> RunConfig {
        let custom = parse_list(&s.custom_domains).0;
        let (excluded, excluded_nets) = parse_list(&s.excluded_domains);
        let strategies = crate::base::strategies();
        let mut rules = Vec::new();
        let mut ports = Vec::new();
        for p in crate::base::presets() {
            if !s.enabled_presets.contains(&p.id) {
                continue;
            }
            let sid = s
                .strategy_override
                .iter()
                .find(|(pid, _)| *pid == p.id)
                .map(|(_, sid)| sid.clone())
                // Стратегии может уже не быть (импорт чужих настроек, старая «живая») — берём обычную,
                // иначе пресет молча остался бы без обхода.
                .filter(|sid| strategies.iter().any(|x| x.id == *sid))
                .unwrap_or_else(|| p.strategies[0].clone());
            let Some(strategy) = strategies.iter().find(|x| x.id == sid).cloned() else { continue };
            let mut domains: Vec<String> = p.domains.iter().map(|d| norm_domain(d)).collect();
            if p.id == "universal" {
                // Свои домены — только в своём пресете и с его стратегией (её и подбирает автоподбор).
                // Раньше они добавлялись ко всем пресетам, и срабатывала стратегия YouTube.
                domains = custom.clone();
                // Пустой список — не «все сайты подряд» (это ломало VPN и прочее), а ничего.
                if domains.is_empty() {
                    continue;
                }
            }
            ports.extend(p.tcp_ports.iter().copied());
            if p.id == "universal" {
                // Сайты, для которых стратегия подобрана отдельно, — перед общим правилом.
                for (site, sid) in &s.site_strategy {
                    let site = norm_domain(site);
                    if let (true, Some(own)) = (domains.contains(&site), strategies.iter().find(|x| x.id == *sid)) {
                        domains.retain(|d| *d != site);
                        rules.push(Rule {
                            preset_id: p.id.clone(), domains: vec![site], strategy: own.clone(), ip_id_zero: p.ip_id_zero,
                            fallbacks: vec![strategy.clone()],
                        });
                    }
                }
                if domains.is_empty() {
                    continue;
                }
            }
            let fallbacks = p
                .strategies
                .iter()
                .filter(|id| **id != sid)
                .filter_map(|id| strategies.iter().find(|x| x.id == *id).cloned())
                .take(if s.live { MAX_FALLBACKS_LIVE } else { MAX_FALLBACKS })
                .collect();
            rules.push(Rule { preset_id: p.id, domains, strategy, ip_id_zero: p.ip_id_zero, fallbacks });
        }
        // «Свои домены» — первыми: человек вписал сайт сам, значит, ему нужна именно эта стратегия.
        rules.sort_by_key(|r| (r.domains.is_empty(), r.preset_id != "universal"));
        ports.sort_unstable();
        ports.dedup();
        let builtin_excluded: Vec<String> = presets::BUILTIN_EXCLUDES.iter().map(|d| d.to_string()).collect();
        // Голос — часть пресета Discord: включён пресет — работает и голос.
        let voice_ports = if s.enabled_presets.iter().any(|p| p == "discord") {
            DISCORD_VOICE_PORTS.to_vec()
        } else {
            vec![]
        };
        let game_nets: Vec<Net> = s.game_ips.iter().filter_map(|c| crate::platform::parse_cidr(c)).collect();
        let gm = s.game_filter.as_str();
        RunConfig {
            rules,
            excluded,
            excluded_nets,
            builtin_excluded,
            custom,
            tcp_ports: ports,
            random_fakes: s.random_fakes,
            block_quic: s.block_quic,
            voice_ports,
            game_tcp: matches!(gm, "tcp" | "all") && !game_nets.is_empty(),
            game_udp: matches!(gm, "udp" | "all") && !game_nets.is_empty(),
            game_nets,
            live: s.live,
            quic_fake: s.quic_fake,
        }
    }

    pub fn filter(&self) -> Filter {
        Filter {
            tcp_ports: self.tcp_ports.clone(),
            block_quic: self.block_quic,
            exclude_ifs: vec![],
            udp_ranges: self.voice_ports.clone(),
            game_tcp: self.game_tcp,
            game_udp: self.game_udp,
            game_nets: self.game_nets.clone(),
            syn_ack: self.rules.iter().any(|r| r.strategy.steps.iter().any(|s| matches!(s, Desync::AutoTtl { .. }))),
            replies: self.live,
            quic_initial_only: self.quic_fake,
        }
    }

    /// Правило одного пресета для пробы на ходу (домены — как у обычного правила).
    pub fn trial_rule(s: &Settings, preset_id: &str, strategy: Option<Strategy>) -> Option<TrialRule> {
        let one = Settings { enabled_presets: vec![preset_id.to_string()], site_strategy: vec![], ..s.clone() };
        let r = RunConfig::from_settings(&one).rules.into_iter().find(|r| r.preset_id == preset_id)?;
        Some(TrialRule { preset_id: r.preset_id, domains: r.domains, ip_id_zero: r.ip_id_zero, strategy })
    }

    /// Сети Google: к ним QUIC режем всегда, даже если имя сайта не разобрать.
    fn is_google(&self, ip: Option<u128>) -> bool {
        ip.is_some_and(|ip| crate::platform::google_nets().iter().any(|n| n.contains(ip)))
    }

    fn in_game_nets(&self, ip: Option<u128>) -> bool {
        ip.is_some_and(|ip| self.game_nets.iter().any(|n| n.contains(ip)))
    }

    fn is_excluded(&self, host: &str) -> bool {
        let m = |list: &[String]| list.iter().any(|d| host_matches(host, d));
        m(&self.excluded) || (m(&self.builtin_excluded) && !m(&self.custom))
    }

    fn excluded_ip(&self, ip: Option<u128>) -> bool {
        ip.is_some_and(|ip| self.excluded_nets.iter().any(|n| n.contains(ip)))
    }

    fn rule_index(&self, host: &str) -> Option<usize> {
        let host = host.to_ascii_lowercase();
        if self.is_excluded(&host) {
            return None;
        }
        self.rules
            .iter()
            .position(|r| r.domains.is_empty() || r.domains.iter().any(|d| host_matches(&host, d)))
    }
}

#[derive(Default)]
pub struct Counters {
    pub connections: AtomicU64,
    pub desynced: AtomicU64,
    pub fakes_sent: AtomicU64,
    pub quic_blocked: AtomicU64,
    pub udp_desynced: AtomicU64,
    /// Соединения, которые спасли запасной стратегией после повтора ClientHello.
    pub rescued: AtomicU64,
    /// Поддельные обрывы соединения, которые не дошли до браузера.
    pub fake_resets: AtomicU64,
    pub last_host: Mutex<Option<String>>,
    /// По пресетам: (обработано ClientHello, из них повторных — признак, что не прошло).
    pub health: Mutex<HashMap<String, (u64, u64)>>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Stats {
    pub connections: u64,
    pub desynced: u64,
    pub fakes_sent: u64,
    pub uptime_secs: u64,
    pub last_host: Option<String>,
    #[serde(default)]
    pub quic_blocked: u64,
    #[serde(default)]
    pub rescued: u64,
    #[serde(default)]
    pub fake_resets: u64,
    /// Для скольких сайтов «Живой обход» нашёл стратегию лучше основной.
    #[serde(default)]
    pub learned: usize,
}

#[derive(Debug)]
pub struct Outgoing {
    pub data: Vec<u8>,
    pub addr: Vec<u8>,
    /// Пакет изменён нами — контрольные суммы посчитаны, драйвер не должен их трогать.
    pub modified: bool,
}

/// Первый кусок длинного ClientHello, который ждёт продолжения.
pub struct Held {
    packet: Vec<u8>,
    addr: Vec<u8>,
    info: TcpInfo,
    at: Instant,
    /// Данные всех кусков подряд: при маленьком MSS (PPPoE, VPN) и больших ClientHello
    /// с постквантовыми ключами SNI бывает только в третьем пакете.
    data: Vec<u8>,
    /// Следующие куски как пришли — их отпускаем как есть, если обход не применился.
    rest: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Сколько кусков ClientHello держим самое большее.
const MAX_HELD_PARTS: usize = 5;

impl Held {
    fn pass_all(&self, out: &mut Vec<Outgoing>) {
        out.push(pass(&self.packet, &self.addr));
        out.extend(self.rest.iter().map(|(p, a)| pass(p, a)));
    }
}

/// Длина TLS-записи вместе с заголовком.
fn tls_record_len(p: &[u8]) -> usize {
    5 + ((p[3] as usize) << 8 | p[4] as usize)
}

/// Общая с потоком-сторожем таблица удержанных кусков: (v6, sport, dport).
pub type HeldMap = Arc<Mutex<HashMap<(bool, u16, u16), Held>>>;

/// Отпустить куски, продолжение которых так и не пришло. Зовётся сторожем по таймеру,
/// чтобы соединение не висело до следующего перехваченного пакета.
pub fn release_expired(held: &HeldMap, io: &dyn PacketIo) {
    let now = Instant::now();
    let expired: Vec<Held> = {
        // Мьютекс мог отравиться паникой движка: сторож всё равно должен отпускать пакеты,
        // иначе соединения повиснут.
        let mut map = held.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<_> = map.iter().filter(|(_, h)| now - h.at > HOLD_TIMEOUT).map(|(k, _)| *k).collect();
        keys.into_iter().filter_map(|k| map.remove(&k)).collect()
    };
    for h in expired {
        let _ = io.send(&h.packet, &h.addr);
        for (p, a) in &h.rest {
            let _ = io.send(p, a);
        }
    }
}

/// ClientHello ушёл, ждём ответа сервера.
struct Pending {
    site: String,
    strategy: String,
    at: Instant,
    fake_resets: u8,
    /// Что уже пробовали в этом соединении.
    tried: Vec<String>,
}

pub type SharedMemory = Arc<Mutex<Memory>>;

pub struct Processor {
    cfg: RunConfig,
    memory: SharedMemory,
    /// (v6, наш порт, порт сервера, адрес сервера) → что отправили.
    pending: HashMap<(bool, u16, u16, u128), Pending>,
    stats: Arc<Counters>,
    held: HeldMap,
    /// Счётчик пакетов по потокам (UDP и Game Filter TCP): (proto, v6, sport, dport, dst_ip).
    flows: HashMap<(u8, bool, u16, u16, u128), (u32, Instant)>,
    /// Недавние ClientHello: (v6, sport, dport, seq) → (когда, сколько раз уже повторялся).
    recent: HashMap<(bool, u16, u16, u32), (Instant, u32)>,
    /// Адреса, к которым недавно шёл обход: QUIC к ним режем, даже если имя не разобрать.
    quic_ips: HashMap<u128, Instant>,
    trial: Trial,
    /// autottl: TTL из SYN-ACK по адресу сервера.
    server_ttl: HashMap<u128, (u8, Instant)>,
    packets: u64,
    seed: u64,
    pub trace: Option<Trace>,
}

/// Журнал движка: последние строки и номер первой из них, чтобы читать «с места».
#[derive(Default)]
pub struct TraceBuf {
    pub first: u64,
    pub lines: std::collections::VecDeque<String>,
}

impl TraceBuf {
    const CAP: usize = 1000;

    pub fn push(&mut self, line: String) {
        self.lines.push_back(line);
        if self.lines.len() > Self::CAP {
            self.lines.pop_front();
            self.first += 1;
        }
    }

    /// Строки начиная с номера `since` и номер, с которого читать в следующий раз.
    pub fn since(&self, since: u64) -> (u64, Vec<String>) {
        let skip = since.saturating_sub(self.first) as usize;
        (self.first + self.lines.len() as u64, self.lines.iter().skip(skip).cloned().collect())
    }
}

pub type Trace = Arc<Mutex<TraceBuf>>;

fn pass(data: &[u8], addr: &[u8]) -> Outgoing {
    Outgoing { data: data.to_vec(), addr: addr.to_vec(), modified: false }
}

/// Без «случайных фейков» все фейки идут к google.com.
fn fix_fakes(s: &mut Strategy) {
    for step in &mut s.steps {
        if let Desync::Fake { sni, .. } = step {
            *sni = FakeSni::Fixed("www.google.com".into());
        }
    }
}

impl Processor {
    pub fn new(mut cfg: RunConfig, stats: Arc<Counters>) -> Self {
        if !cfg.random_fakes {
            for r in &mut cfg.rules {
                fix_fakes(&mut r.strategy);
                r.fallbacks.iter_mut().for_each(fix_fakes);
            }
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let seed = now.as_nanos() as u64 ^ 0x2545_f491_4f6c_dd1d ^ std::process::id() as u64;
        Processor {
            cfg,
            memory: SharedMemory::default(),
            pending: HashMap::new(),
            stats,
            held: HeldMap::default(),
            flows: HashMap::new(),
            recent: HashMap::new(),
            quic_ips: HashMap::new(),
            trial: Trial::default(),
            server_ttl: HashMap::new(),
            packets: 0,
            seed,
            trace: None,
        }
    }

    fn flow_index(&mut self, key: (u8, bool, u16, u16, u128), now: Instant) -> u32 {
        let e = self.flows.entry(key).or_insert((0, now));
        if now - e.1 > Duration::from_secs(60) {
            *e = (0, now); // поток давно молчал — считаем новым
        }
        let i = e.0;
        e.0 = e.0.saturating_add(1);
        e.1 = now;
        i
    }

    fn housekeeping(&mut self, now: Instant) {
        self.packets += 1;
        if self.packets % 2048 == 0 {
            self.flows.retain(|_, v| now - v.1 < Duration::from_secs(120));
            self.recent.retain(|_, v| now - v.0 < Duration::from_secs(20));
            self.pending.retain(|_, v| now - v.at < PENDING_TTL * 2);
            self.quic_ips.retain(|_, t| now - *t < QUIC_IP_TTL);
            self.server_ttl.retain(|_, v| now - v.1 < Duration::from_secs(600));
        }
    }

    /// UDP: голос Discord и Game Filter — фейки перед первыми пакетами потока.
    fn handle_udp(&mut self, pkt: &[u8], addr: &[u8], info: packet::UdpInfo, now: Instant) -> Vec<Outgoing> {
        let payload = &pkt[info.payload_off()..];
        let dst = packet::dst_ip(pkt);
        let voice = self.cfg.voice_ports.iter().any(|(a, b)| info.dst_port >= *a && info.dst_port <= *b)
            && packet::is_discord_or_stun(payload);
        let game = self.cfg.game_udp && info.dst_port >= 1024 && self.cfg.in_game_nets(dst);
        let mut out = Vec::new();
        if voice || game {
            let key = (17, info.v6, info.src_port, info.dst_port, dst.unwrap_or(0));
            let idx = self.flow_index(key, now);
            if voice || idx < UDP_CUTOFF {
                let repeats = if voice { VOICE_REPEATS } else { GAME_UDP_REPEATS };
                // Фейк — настоящий QUIC Initial к google.com (как ACTIVE_DISCORD_UDP.bin в zapret).
                let mut rnd = [0u8; 64];
                for c in rnd.chunks_mut(8) {
                    self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    c.copy_from_slice(&self.seed.to_le_bytes());
                }
                let fake = crate::quic::build_initial("www.google.com", &rnd);
                for _ in 0..repeats {
                    out.push(Outgoing { data: packet::build_udp(pkt, &info, &fake), addr: addr.to_vec(), modified: true });
                }
                self.stats.fakes_sent.fetch_add(repeats as u64, Relaxed);
                self.stats.udp_desynced.fetch_add(1, Relaxed);
                self.log(|| format!("UDP {} port {} pkt#{idx}: {repeats} фейков", if voice { "voice" } else { "game" }, info.dst_port));
            }
        }
        out.push(pass(pkt, addr));
        out
    }

    /// Game Filter TCP: первые данные игрового соединения (не TLS/HTTP) — фейки с ts.
    fn game_tcp(&mut self, pkt: &[u8], addr: &[u8], info: &TcpInfo, now: Instant) -> Option<Vec<Outgoing>> {
        let dst = packet::dst_ip(pkt);
        if !(self.cfg.game_tcp && info.dst_port >= 1024 && self.cfg.in_game_nets(dst)) {
            return None;
        }
        let idx = self.flow_index((6, info.v6, info.src_port, info.dst_port, dst.unwrap_or(0)), now);
        if idx >= 1 {
            return None;
        }
        let fake = Segment {
            kind: SegKind::Fake,
            seq_offset: 0,
            data: vec![0u8; 64],
            ttl: None,
            fooling: vec![strategy::Fooling::Ts],
            label: String::new(),
        };
        let mut out: Vec<Outgoing> = (0..GAME_TCP_REPEATS)
            .map(|_| Outgoing { data: packet::build_segment(pkt, info, &fake), addr: addr.to_vec(), modified: true })
            .collect();
        self.stats.fakes_sent.fetch_add(GAME_TCP_REPEATS as u64, Relaxed);
        out.push(pass(pkt, addr));
        Some(out)
    }

    fn log(&self, msg: impl FnOnce() -> String) {
        if let Some(t) = &self.trace {
            t.lock().unwrap().push(msg());
        }
    }

    pub fn held(&self) -> HeldMap {
        self.held.clone()
    }

    /// Пробная стратегия, если сайт из пресета на пробе: (пресет, стратегия, ip_id_zero).
    fn trial_for(&self, host: &str) -> Option<(String, Option<Strategy>, bool)> {
        let host = host.to_ascii_lowercase();
        let t = self.trial.lock().unwrap();
        let t = t.as_ref()?;
        if self.cfg.is_excluded(&host) || !t.domains.iter().any(|d| host_matches(&host, d)) {
            return None;
        }
        let mut s = t.strategy.clone();
        if !self.cfg.random_fakes {
            s.iter_mut().for_each(fix_fakes);
        }
        Some((t.preset_id.clone(), s, t.ip_id_zero))
    }

    /// QUIC к нашим сайтам отбрасываем: браузер через мгновение перейдёт на TCP, где работает обход.
    /// Имя сайта берём из Initial (ключи выводятся из самого пакета), так что QUIC режется
    /// и к кэшам YouTube у провайдера, и к SoundCloud, а VPN на UDP 443 не трогаем.
    fn quic_should_drop(&mut self, pkt: &[u8], now: Instant) -> bool {
        let dst = packet::dst_ip(pkt);
        let host = packet::parse_udp(pkt).and_then(|u| crate::quic::initial_sni(&pkt[u.payload_off()..]));
        // Исключённый сайт не трогаем, даже если он на адресе Google или общего CDN.
        if host.as_deref().is_some_and(|h| self.cfg.is_excluded(&h.to_ascii_lowercase())) {
            return false;
        }
        if self.cfg.is_google(dst) || dst.is_some_and(|ip| self.quic_ips.get(&ip).is_some_and(|t| now - *t < QUIC_IP_TTL)) {
            return true;
        }
        let Some(host) = host else { return false };
        let hit = self.trial_for(&host).is_some() || self.cfg.rule_index(&host).is_some();
        if hit {
            if let Some(ip) = dst {
                self.quic_ips.insert(ip, now);
            }
            self.log(|| format!("QUIC {host} → отброшен, браузер уйдёт на TCP"));
        }
        hit
    }

    pub fn handle(&mut self, pkt: &[u8], addr: &[u8]) -> Vec<Outgoing> {
        let mut out = Vec::new();
        let now = Instant::now();
        if self.cfg.excluded_ip(packet::dst_ip(pkt)) {
            out.push(pass(pkt, addr));
            return out;
        }

        if self.cfg.block_quic && packet::is_quic(pkt) && self.quic_should_drop(pkt, now) {
            if self.cfg.quic_fake {
                return self.quic_with_fakes(pkt, addr, now);
            }
            self.stats.quic_blocked.fetch_add(1, Relaxed);
            return out;
        }
        self.housekeeping(now);
        // Входящий SYN-ACK перехватываем только ради autottl: запомнить TTL и отпустить.
        if let Some((ip, ttl)) = packet::syn_ack_ttl(pkt) {
            self.server_ttl.insert(ip, (ttl, now));
            out.push(pass(pkt, addr));
            return out;
        }
        if self.cfg.live {
            if let Some((kind, ip, ttl, info)) = packet::reply(pkt) {
                if self.on_reply(kind, ip, ttl, &info, now) {
                    out.push(pass(pkt, addr));
                }
                return out;
            }
        }
        if let Some(u) = packet::parse_udp(pkt) {
            out.extend(self.handle_udp(pkt, addr, u, now));
            return out;
        }

        let Some(info) = packet::parse_tcp(pkt) else {
            out.push(pass(pkt, addr));
            return out;
        };
        let key = (info.v6, info.src_port, info.dst_port);
        let payload = &pkt[info.payload_off()..];

        let held = self.held.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        if let Some(mut h) = held {
            let have = h.data.len();
            if info.seq == h.info.seq.wrapping_add(have as u32) {
                h.data.extend_from_slice(payload);
                h.rest.push((pkt.to_vec(), addr.to_vec()));
                let sni = tls::parse_sni(&h.data).map(|s| s.host);
                self.log(|| format!("combined {}+{} = {} B ({} parts), sni={:?}", have, payload.len(), h.data.len(), h.rest.len() + 1, sni));
                if let Some(res) = self.try_desync(&h.packet, &h.info, &h.data, &h.addr) {
                    out.extend(res);
                    return out;
                }
                // SNI ещё не дошёл, а запись не кончилась — ждём следующий кусок.
                if sni.is_none() && tls_record_len(&h.data) > h.data.len() && h.rest.len() + 1 < MAX_HELD_PARTS {
                    h.at = now;
                    self.held.lock().unwrap_or_else(|e| e.into_inner()).insert(key, h);
                    return out;
                }
                h.pass_all(&mut out);
                return out;
            }
            self.log(|| format!("held mismatch: seq {} != {}+{}", info.seq, h.info.seq, have));
            h.pass_all(&mut out);
        }

        let is_tls = tls::is_client_hello(payload);
        if is_tls || http::is_http_request(payload) {
            self.stats.connections.fetch_add(1, Relaxed);
            if let Some(res) = self.try_desync(pkt, &info, payload, addr) {
                out.extend(res);
                return out;
            }
            // SNI не попал в первый пакет (длинный ClientHello Chrome) — ждём продолжение.
            if is_tls && tls::parse_sni(payload).is_none() {
                let record_len = tls_record_len(payload);
                if record_len > payload.len() {
                    self.log(|| format!("hold: hello {} of {} B, no SNI yet (port {})", payload.len(), record_len, info.src_port));
                    let h = Held { packet: pkt.to_vec(), addr: addr.to_vec(), info, at: now, data: payload.to_vec(), rest: Vec::new() };
                    self.held.lock().unwrap_or_else(|e| e.into_inner()).insert(key, h);
                    return out;
                }
            }
            let host = tls::parse_sni(payload).map(|s| s.host).or_else(|| http::parse_host(payload).map(|h| h.host));
            self.log(|| format!("pass {:?} ({} B)", host, payload.len()));
        } else if let Some(res) = self.game_tcp(pkt, addr, &info, now) {
            out.extend(res);
            return out;
        }
        out.push(pass(pkt, addr));
        out
    }

    /// Ответ сервера на наш ClientHello. `false` — пакет поддельный, браузеру его не отдаём.
    fn on_reply(&mut self, kind: packet::Reply, ip: u128, ttl: u8, info: &TcpInfo, now: Instant) -> bool {
        let key = (info.v6, info.dst_port, info.src_port, ip);
        let Some(p) = self.pending.get_mut(&key) else { return true };
        if now - p.at > PENDING_TTL {
            self.pending.remove(&key);
            return true;
        }
        let mut memory = self.memory.lock().unwrap_or_else(|e| e.into_inner());
        if kind == packet::Reply::Hello {
            memory.succeeded(&p.site, &p.strategy, now);
            drop(memory);
            self.pending.remove(&key);
            return true;
        }
        // Обрыв вместо ответа. Настоящий идёт тем же путём, что и SYN-ACK этого сервера, — с тем же TTL.
        // Другой TTL — пакет вставил кто-то по дороге: не отдаём его, и повтор ClientHello уйдёт запасной стратегией.
        let forged = self.server_ttl.get(&ip).is_some_and(|(t, _)| t.abs_diff(ttl) >= 2);
        if forged && p.fake_resets < MAX_FAKE_RESETS {
            p.fake_resets += 1;
            let (site, n) = (p.site.clone(), p.fake_resets);
            drop(memory);
            self.stats.fake_resets.fetch_add(1, Relaxed);
            self.log(|| format!("{site}: поддельный обрыв №{n} отброшен (TTL {ttl})"));
            return false;
        }
        memory.failed(&p.site, &p.strategy, now);
        drop(memory);
        self.pending.remove(&key);
        true
    }

    /// QUIC к нашим сайтам пропускаем, но перед первыми пакетами шлём фейки к разрешённому имени.
    fn quic_with_fakes(&mut self, pkt: &[u8], addr: &[u8], now: Instant) -> Vec<Outgoing> {
        let mut out = Vec::new();
        if let Some(info) = packet::parse_udp(pkt) {
            let key = (17, info.v6, info.src_port, info.dst_port, packet::dst_ip(pkt).unwrap_or(0));
            if self.flow_index(key, now) < UDP_CUTOFF {
                let mut rnd = [0u8; 64];
                for c in rnd.chunks_mut(8) {
                    self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    c.copy_from_slice(&self.seed.to_le_bytes());
                }
                let fake = packet::build_udp(pkt, &info, &crate::quic::build_initial("www.google.com", &rnd));
                out.extend((0..VOICE_REPEATS).map(|_| Outgoing { data: fake.clone(), addr: addr.to_vec(), modified: true }));
                self.stats.fakes_sent.fetch_add(VOICE_REPEATS as u64, Relaxed);
            }
        }
        out.push(pass(pkt, addr));
        out
    }

    /// Сайт для памяти: домен из списка (rr3---sn-….googlevideo.com → googlevideo.com),
    /// чтобы выученное на одном сервере работало и для остальных.
    fn site_of(&self, rule: usize, host: &str) -> String {
        let host = host.to_ascii_lowercase();
        self.cfg.rules[rule].domains.iter().filter(|d| host_matches(&host, d)).max_by_key(|d| d.len()).cloned().unwrap_or(host)
    }

    /// Применить стратегию, если сайт из наших списков. `None` — не трогаем.
    fn try_desync(&mut self, pkt: &[u8], info: &TcpInfo, payload: &[u8], addr: &[u8]) -> Option<Vec<Outgoing>> {
        let host = tls::parse_sni(payload).map(|s| s.host).or_else(|| http::parse_host(payload).map(|h| h.host))?;
        let trial = self.trial_for(&host);
        let idx = match trial {
            Some(_) => None,
            None => Some(self.cfg.rule_index(&host)?),
        };
        if let Some((preset, None, _)) = &trial {
            self.log(|| format!("{host} → {preset} / проба без обхода"));
            return None;
        }
        let (preset_id, ip_id_zero) = match (&trial, idx) {
            (Some((p, _, z)), _) => (p.clone(), *z),
            (None, Some(i)) => (self.cfg.rules[i].preset_id.clone(), self.cfg.rules[i].ip_id_zero),
            _ => return None,
        };
        // Самолечение: тот же ClientHello (тот же seq) пришёл снова — значит, прошлый не прошёл.
        let tries = {
            let now = Instant::now();
            let rkey = (info.v6, info.src_port, info.dst_port, info.seq);
            let tries = self.recent.get(&rkey).filter(|(t, _)| now - *t < Duration::from_secs(15)).map_or(0, |(_, n)| n + 1);
            self.recent.insert(rkey, (now, tries));
            let mut h = self.stats.health.lock().unwrap();
            let e = h.entry(preset_id.clone()).or_insert((0, 0));
            e.0 += 1;
            if tries > 0 {
                e.1 += 1;
            }
            tries
        };
        let retrans = tries > 0;
        // Повтор спасаем сразу: шлём его следующей стратегией пресета, не дожидаясь переподбора.
        let (strategy, rescue) = match (trial, idx) {
            (Some((_, Some(s), _)), _) => (s, false),
            (None, Some(i)) => {
                let site = self.cfg.live.then(|| self.site_of(i, &host));
                let r = &self.cfg.rules[i];
                let mut first = 0;
                if let Some(site) = &site {
                    let now = Instant::now();
                    let mut memory = self.memory.lock().unwrap_or_else(|e| e.into_inner());
                    // Прошлая попытка этого же соединения осталась без ответа — засчитываем ей неудачу.
                    if retrans {
                        if let Some(p) = packet::dst_ip(pkt).and_then(|ip| self.pending.get(&(info.v6, info.src_port, info.dst_port, ip))) {
                            memory.failed(&p.site, &p.strategy, now);
                        }
                    }
                    let ids: Vec<&str> = std::iter::once(&r.strategy).chain(&r.fallbacks).map(|s| s.id.as_str()).collect();
                    first = memory.pick(site, &ids, now);
                }
                let all = 1 + r.fallbacks.len();
                let get = |n: usize| if n == 0 { &r.strategy } else { &r.fallbacks[n - 1] };
                let key = packet::dst_ip(pkt).map(|ip| (info.v6, info.src_port, info.dst_port, ip));
                // Повтор: сначала выбранная, потом остальные — но не то, что в этом соединении уже не прошло.
                let mut tried = match key.and_then(|k| self.pending.get(&k)) {
                    Some(p) if retrans => p.tried.clone(),
                    _ => vec![],
                };
                let n = if !retrans {
                    first
                } else if site.is_some() {
                    std::iter::once(first).chain(0..all).find(|n| !tried.contains(&get(*n).id)).unwrap_or(tries as usize % all)
                } else if all > 1 {
                    1 + (tries as usize - 1) % (all - 1)
                } else {
                    0
                };
                let s = get(n).clone();
                if let (Some(site), Some(key)) = (site, key) {
                    let fake_resets = if retrans { self.pending.get(&key).map_or(0, |p| p.fake_resets) } else { 0 };
                    tried.push(s.id.clone());
                    self.pending.insert(key, Pending { site, strategy: s.id.clone(), at: Instant::now(), fake_resets, tried });
                }
                (s, retrans && all > 1)
            }
            _ => return None,
        };
        if rescue {
            self.stats.rescued.fetch_add(1, Relaxed);
        }
        if let Some(ip) = packet::dst_ip(pkt) {
            self.quic_ips.insert(ip, Instant::now());
        }
        self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(info.seq as u64 | 1);
        let mut plan = strategy::plan(payload, &strategy, self.seed);
        let auto = strategy.steps.iter().find_map(|s| match s {
            Desync::AutoTtl { delta, min, max } => Some((*delta, *min, *max)),
            _ => None,
        });
        if let Some((delta, min, max)) = auto {
            let seen = packet::dst_ip(pkt).and_then(|ip| self.server_ttl.get(&ip)).map(|v| v.0);
            if let Some(observed) = seen {
                let ttl = strategy::auto_ttl(observed, delta, min, max);
                for s in plan.segments.iter_mut().filter(|s| s.kind == SegKind::Fake) {
                    s.ttl = Some(ttl);
                }
                self.log(|| format!("autottl: ответ с TTL {observed} → фейкам TTL {ttl}"));
            } else {
                self.log(|| "autottl: SYN-ACK не видели — фейки без поправки TTL".into());
            }
        }

        let segs = split_oversized(plan.segments);
        self.log(|| {
            let fakes = segs.iter().filter(|s| s.kind == SegKind::Fake).count();
            let fail = match (retrans, rescue) {
                (true, true) => " · ПОВТОР — прошлый не прошёл, спасаем запасной",
                (true, false) => " · ПОВТОР — прошлый не прошёл",
                _ => "",
            };
            let parts = segs.len() - fakes;
            format!(
                "{host} → {} / {} · {fakes} {} + {parts} {}{fail}",
                preset_id,
                strategy.name,
                ru_plural(fakes, ["фейк", "фейка", "фейков"]),
                ru_plural(parts, ["часть", "части", "частей"]),
            )
        });
        let mut out = Vec::new();
        for seg in segs {
            if seg.kind == SegKind::Fake {
                self.stats.fakes_sent.fetch_add(1, Relaxed);
            }
            out.push(Outgoing {
                data: packet::build_segment_ex(pkt, info, &seg, ip_id_zero),
                addr: addr.to_vec(),
                modified: true,
            });
        }
        self.stats.desynced.fetch_add(1, Relaxed);
        *self.stats.last_host.lock().unwrap() = Some(host);
        Some(out)
    }
}

fn ru_plural(n: usize, forms: [&'static str; 3]) -> &'static str {
    match (n % 10, n % 100) {
        (1, r) if r != 11 => forms[0],
        (2..=4, r) if !(12..=14).contains(&r) => forms[1],
        _ => forms[2],
    }
}

/// Сегменты больше MTU режем дальше; фейки просто укорачиваем.
fn split_oversized(segs: Vec<Segment>) -> Vec<Segment> {
    let mut out = Vec::new();
    for mut s in segs {
        if s.data.len() <= MAX_SEG {
            out.push(s);
        } else if s.kind == SegKind::Fake {
            s.data.truncate(MAX_SEG);
            out.push(s);
        } else {
            for (i, chunk) in s.data.chunks(MAX_SEG).enumerate() {
                out.push(Segment {
                    seq_offset: s.seq_offset.wrapping_add((i * MAX_SEG) as u32),
                    data: chunk.to_vec(),
                    ..s.clone()
                });
            }
        }
    }
    out
}

/// Главный цикл: читать → обработать → отправить. Возвращается после `shutdown`.
pub fn run_loop(io: &dyn PacketIo, proc: &mut Processor) -> Result<(), PlatformError> {
    let mut buf = vec![0u8; 0xffff];
    let mut addr = vec![0u8; io.addr_len()];
    loop {
        let n = match io.recv(&mut buf, &mut addr) {
            Ok(n) => n,
            Err(PlatformError::Shutdown) => return Ok(()),
            Err(e) => return Err(e),
        };
        for mut o in proc.handle(&buf[..n], &addr) {
            if o.modified {
                io.mark_checksums_valid(&mut o.addr);
            }
            let _ = io.send(&o.data, &o.addr);
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EngineState {
    Stopped,
    Running,
    Error,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Status {
    pub state: EngineState,
    pub presets: Vec<String>,
    pub message: Option<String>,
    pub stats: Stats,
    pub demo: bool,
}

#[derive(Default)]
pub struct Engine {
    io: Option<Arc<dyn PacketIo>>,
    thread: Option<JoinHandle<()>>,
    watchdog: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    presets: Vec<String>,
    started: Option<Instant>,
    stats: Arc<Counters>,
    error: Arc<Mutex<Option<String>>>,
    trial: Trial,
    pub trace: Option<Trace>,
    memory: SharedMemory,
}

impl Engine {
    /// Чему «Живой обход» научился — и как вернуть это после перезапуска.
    pub fn learned(&self) -> Vec<Learned> {
        self.memory.lock().unwrap_or_else(|e| e.into_inner()).learned()
    }
    pub fn restore_learned(&self, list: &[Learned]) {
        self.memory.lock().unwrap_or_else(|e| e.into_inner()).restore(list);
    }

    /// Поставить (или снять) пробную стратегию пресета прямо в работающем движке.
    pub fn set_trial(&self, t: Option<TrialRule>) {
        *self.trial.lock().unwrap() = t;
    }

    pub fn start(&mut self, cfg: RunConfig, io: Arc<dyn PacketIo>) {
        // Перезапуск с новыми настройками — продолжение той же сессии: время и счётчики не сбрасываем.
        let resumed = self.started.filter(|_| self.error.lock().unwrap().is_none());
        self.stop();
        *self.error.lock().unwrap() = None;
        if resumed.is_none() {
            self.stats = Arc::new(Counters::default());
        }
        self.presets = cfg.rules.iter().map(|r| r.preset_id.clone()).collect();
        self.presets.dedup();
        let mut proc = Processor::new(cfg, self.stats.clone());
        proc.trace = self.trace.clone();
        proc.trial = self.trial.clone();
        proc.memory = self.memory.clone();
        let (held, io3, stop) = (proc.held(), io.clone(), Arc::new(AtomicBool::new(false)));
        let stop2 = stop.clone();
        let watchdog = std::thread::Builder::new()
            .name("proryv-held".into())
            .spawn(move || {
                while !stop2.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    release_expired(&held, io3.as_ref());
                }
            })
            .expect("spawn watchdog");
        self.watchdog = Some((stop, watchdog));
        let (io2, err) = (io.clone(), self.error.clone());
        self.thread = Some(
            std::thread::Builder::new()
                .name("proryv-engine".into())
                .spawn(move || {
                    // Паника не должна тихо выключать обход: её видно как ошибку, и её перезапустит сторож.
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_loop(io2.as_ref(), &mut proc)));
                    let msg = match res {
                        Ok(Ok(())) => return,
                        Ok(Err(e)) => e.to_string(),
                        Err(p) => {
                            let why = p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned());
                            format!("Внутренняя ошибка движка: {}", why.unwrap_or_default())
                        }
                    };
                    // Мьютекс мог отравиться паникой — ошибку записываем всё равно.
                    *err.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                })
                .expect("spawn engine"),
        );
        self.io = Some(io);
        self.started = Some(resumed.unwrap_or_else(Instant::now));
    }

    /// Остановить на время (автоподбор): следующий `start` продолжит ту же сессию.
    pub fn pause(&mut self) {
        let started = self.started;
        self.stop();
        self.started = started;
    }

    pub fn fail(&mut self, message: String) {
        self.stop();
        *self.error.lock().unwrap() = Some(message);
    }

    /// По пресетам: (обработано ClientHello, повторов). Растущая доля повторов — стратегия перестала работать.
    pub fn health(&self) -> HashMap<String, (u64, u64)> {
        self.stats.health.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        if let Some(io) = self.io.take() {
            io.shutdown();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some((stop, t)) = self.watchdog.take() {
            stop.store(true, Relaxed);
            let _ = t.join();
        }
        self.started = None;
    }

    pub fn status(&self) -> Status {
        let error = self.error.lock().unwrap().clone();
        let running = self.thread.as_ref().is_some_and(|t| !t.is_finished());
        let state = if running { EngineState::Running } else if error.is_some() { EngineState::Error } else { EngineState::Stopped };
        Status {
            state,
            presets: self.presets.clone(),
            message: error,
            stats: Stats {
                connections: self.stats.connections.load(Relaxed),
                desynced: self.stats.desynced.load(Relaxed),
                fakes_sent: self.stats.fakes_sent.load(Relaxed),
                uptime_secs: if running { self.started.map(|t| t.elapsed().as_secs()).unwrap_or(0) } else { 0 },
                last_host: self.stats.last_host.lock().unwrap().clone(),
                quic_blocked: self.stats.quic_blocked.load(Relaxed),
                rescued: self.stats.rescued.load(Relaxed),
                fake_resets: self.stats.fake_resets.load(Relaxed),
                learned: self.memory.lock().unwrap_or_else(|e| e.into_inner()).learned().len(),
            },
            demo: false,
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::tests::make_v4;

    fn processor() -> Processor {
        // Стратегия с фейком (TTL 4) и разрезом — удобно проверять сборку обратно.
        let s = Settings {
            enabled_presets: vec!["youtube".into()],
            strategy_override: vec![("youtube".into(), "fake_ttl_split".into())],
            ..Default::default()
        };
        Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()))
    }

    fn reassemble(out: &[Outgoing]) -> Vec<u8> {
        let mut real: Vec<(u32, Vec<u8>)> = out
            .iter()
            .map(|o| (packet::parse_tcp(&o.data).unwrap(), &o.data))
            .filter(|(i, d)| d[8] != 4 && i.seq < 0x8000_0000) // без фейков (TTL 4)
            .map(|(i, d)| (i.seq, d[i.payload_off()..].to_vec()))
            .collect();
        real.sort();
        real.into_iter().flat_map(|(_, d)| d).collect()
    }

    #[test]
    fn domain_matching() {
        assert!(host_matches("rr3.googlevideo.com", "googlevideo.com"));
        assert!(host_matches("youtube.com", "youtube.com"));
        assert!(!host_matches("notyoutube.com", "youtube.com"));
    }

    #[test]
    fn youtube_hello_is_desynced_and_reassembles() {
        let hello = tls::build_client_hello("www.youtube.com");
        let pkt = make_v4(&hello, 1000);
        let mut p = processor();
        let out = p.handle(&pkt, &[0; 80]);
        assert!(out.len() > 2, "ожидали фейки + куски, получили {}", out.len());
        assert!(out.iter().all(|o| o.modified));
        assert_eq!(reassemble(&out), hello);
    }

    #[test]
    fn youtube_over_ipv6_is_desynced_and_reassembles() {
        use crate::packet::tests::{make_v6, v6_tcp_checksum_valid};
        let hello = tls::build_client_hello("www.youtube.com");
        let mut p = processor();
        let out = p.handle(&make_v6(&hello, 1000), &[0; 80]);
        assert!(out.len() > 2 && out.iter().all(|o| o.modified));
        assert!(out.iter().all(|o| o.data[0] >> 4 == 6 && v6_tcp_checksum_valid(&o.data)));
        let mut real: Vec<(u32, Vec<u8>)> = out
            .iter()
            .filter(|o| o.data[7] != 4)
            .map(|o| {
                let i = packet::parse_tcp(&o.data).unwrap();
                (i.seq, o.data[i.payload_off()..].to_vec())
            })
            .collect();
        real.sort();
        assert_eq!(real.into_iter().flat_map(|(_, d)| d).collect::<Vec<u8>>(), hello);
    }

    #[test]
    fn long_hello_over_ipv6_is_held_then_desynced() {
        use crate::packet::tests::make_v6;
        let hello = tls::build_client_hello("www.youtube.com");
        let (a, b) = hello.split_at(60);
        let mut p = processor();
        assert!(p.handle(&make_v6(a, 1000), &[0; 80]).is_empty());
        let out = p.handle(&make_v6(b, 1060), &[0; 80]);
        assert!(out.len() > 2 && out.iter().all(|o| o.modified));
    }

    #[test]
    fn alt7_layout() {
        let s = Settings {
            enabled_presets: vec!["youtube".into()],
            strategy_override: vec![("youtube".into(), "alt7".into())],
            ..Default::default()
        };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        let hello = tls::build_client_hello("rr1.googlevideo.com");
        let sni = tls::parse_sni(&hello).unwrap();
        let out = p.handle(&make_v4(&hello, 5000), &[0; 80]);
        let seqs: Vec<u32> = out.iter().map(|o| packet::parse_tcp(&o.data).unwrap().seq).collect();
        let sniext = (sni.offset - 9 + 1) as u32;
        assert_eq!(seqs, vec![5000u32.wrapping_sub(679), 5002, 5000 + sniext]);
        // первый пакет = 679 байт фейка + 2 настоящих байта
        let i = packet::parse_tcp(&out[0].data).unwrap();
        assert_eq!(out[0].data.len() - i.payload_off(), 681);
    }

    #[test]
    fn default_youtube_strategy_is_alt11() {
        let cfg = RunConfig::from_settings(&Settings { enabled_presets: vec!["youtube".into()], ..Default::default() });
        assert_eq!(cfg.rules[0].strategy.id, "alt11");
    }

    #[test]
    fn quic_is_dropped_and_google_gets_zero_ip_id() {
        let s = Settings { enabled_presets: vec!["youtube".into()], ..Default::default() };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        // QUIC к YouTube (142.250.x.x) — отбрасываем.
        let mut udp = vec![0x45, 0, 0, 36, 0, 1, 0, 0, 64, 17, 0, 0, 10, 0, 0, 1, 142, 250, 1, 1];
        udp.extend_from_slice(&[0xc3, 0x50, 0x01, 0xbb, 0, 16, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(p.handle(&udp, &[0; 80]).is_empty(), "QUIC к Google должен отбрасываться");
        // UDP 443 к любому другому серверу (например, VPN на Hysteria2) — пропускаем.
        let mut vpn = udp.clone();
        vpn[16..20].copy_from_slice(&[45, 12, 34, 56]);
        assert_eq!(p.handle(&vpn, &[0; 80]).len(), 1, "UDP 443 к VPN нельзя трогать");
        let out = p.handle(&make_v4(&tls::build_client_hello("jnn-pa.googleapis.com"), 9), &[0; 80]);
        assert!(out.iter().all(|o| o.modified && o.data[4] == 0 && o.data[5] == 0));
    }

    #[test]
    fn quic_to_google_over_ipv6_is_dropped_vpn_is_not() {
        use crate::packet::tests::make_udp6;
        let s = Settings { enabled_presets: vec!["youtube".into()], ..Default::default() };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        let quic = make_udp6(&[0xc3; 40], "2a00:1450:4010:c0e::5d", 443);
        assert!(p.handle(&quic, &[0; 80]).is_empty(), "QUIC к Google по IPv6 должен отбрасываться");
        let vpn = make_udp6(&[0xc3; 40], "2a01:4f8::1", 443);
        assert_eq!(p.handle(&vpn, &[0; 80]).len(), 1, "UDP 443 к VPN по IPv6 нельзя трогать");
    }

    #[test]
    fn game_filter_accepts_ipv6_ranges() {
        use crate::packet::tests::make_udp6;
        let s = Settings { enabled_presets: vec![], game_filter: "udp".into(), game_ips: vec!["2620:2b:e000::/40".into()], ..Default::default() };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        let game = make_udp6(&[1; 40], "2620:2b:e0aa::7", 55000);
        assert_eq!(p.handle(&game, &[0; 80]).len(), GAME_UDP_REPEATS + 1);
        assert_eq!(p.handle(&make_udp6(&[1; 40], "2620:2c::1", 55000), &[0; 80]).len(), 1, "чужая сеть");
    }

    #[test]
    fn builtin_excludes_apply() {
        // Свой домен снимает встроенное исключение только с себя, а не со всех банков.
        let s = Settings { enabled_presets: vec!["universal".into()], custom_domains: vec!["any.site".into()], ..Default::default() };
        let cfg = RunConfig::from_settings(&s);
        assert!(cfg.is_excluded("online.sberbank.ru") && !cfg.is_excluded("any.site"));
    }

    #[test]
    fn other_sites_pass_untouched() {
        let pkt = make_v4(&tls::build_client_hello("example.com"), 1);
        let out = processor().handle(&pkt, &[0; 80]);
        assert_eq!(out.len(), 1);
        assert!(!out[0].modified);
        assert_eq!(out[0].data, pkt);
    }

    #[test]
    fn excluded_wins() {
        let s = Settings {
            enabled_presets: vec!["universal".into()],
            custom_domains: vec!["bank.ru".into(), "any.site".into()],
            excluded_domains: vec!["bank.ru".into()],
            ..Default::default()
        };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        let out = p.handle(&make_v4(&tls::build_client_hello("online.bank.ru"), 1), &[0; 80]);
        assert!(!out[0].modified);
        let out = p.handle(&make_v4(&tls::build_client_hello("any.site"), 1), &[0; 80]);
        assert!(out[0].modified);
    }

    fn touched(p: &mut Processor, host: &str) -> bool {
        p.handle(&make_v4(&tls::build_client_hello(host), 1), &[0; 80]).iter().any(|o| o.modified)
    }

    #[test]
    fn exclusions_understand_how_people_write_them() {
        for ex in ["https://discord.com", "discord.com/", "https://discord.com/app?x=1", "www.discord.com", "discord.com.", "DISCORD.COM", "*.discord.com", "youtube.com, discord.com", "  discord.com:443 "] {
            let s = Settings { enabled_presets: vec!["discord".into()], excluded_domains: vec![ex.into()], ..Default::default() };
            let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
            assert!(!touched(&mut p, "cdn.discord.com"), "исключение «{ex}» не сработало");
            assert!(touched(&mut p, "discordapp.com"), "«{ex}» исключило лишнее");
        }
        let (d, n) = parse_list(&["сайт.рф".into(), "мусор".into(), "1.2.3.0/24".into(), "# заметка".into()]);
        assert_eq!(d, vec!["xn--80aswg.xn--p1ai".to_string()]);
        assert_eq!(n.len(), 1);
    }

    #[test]
    fn excluded_ip_is_never_touched() {
        use crate::packet::tests::make_udp4;
        // make_v4 шлёт на 142.250.74.46.
        let s = Settings { enabled_presets: vec!["youtube".into(), "discord".into()], excluded_domains: vec!["142.250.74.0/24".into(), "142.250.1.1".into()], ..Default::default() };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        assert!(!touched(&mut p, "www.youtube.com"));
        let quic = make_udp4(&crate::quic::build_initial("www.youtube.com", &[1; 64]), [142, 250, 1, 1], 443);
        assert_eq!(p.handle(&quic, &[0; 80]).len(), 1, "QUIC к исключённому адресу пропускаем");
    }

    #[test]
    fn quic_to_excluded_site_passes_even_on_google_address() {
        use crate::packet::tests::make_udp4;
        let s = Settings { enabled_presets: vec!["youtube".into()], excluded_domains: vec!["google.com".into()], ..Default::default() };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        let excluded = make_udp4(&crate::quic::build_initial("mail.google.com", &[1; 64]), [142, 250, 1, 1], 443);
        assert_eq!(p.handle(&excluded, &[0; 80]).len(), 1);
        let yt = make_udp4(&crate::quic::build_initial("www.youtube.com", &[1; 64]), [142, 250, 1, 1], 443);
        assert!(p.handle(&yt, &[0; 80]).is_empty(), "YouTube по QUIC по-прежнему режем");
    }

    #[test]
    fn custom_domains_use_their_own_tuned_strategy() {
        let s = Settings {
            enabled_presets: vec!["youtube".into(), "universal".into()],
            custom_domains: vec!["https://mysite.org/".into()],
            strategy_override: vec![("universal".into(), "disorder_1".into())],
            ..Default::default()
        };
        let cfg = RunConfig::from_settings(&s);
        let i = cfg.rule_index("mysite.org").unwrap();
        assert_eq!((cfg.rules[i].preset_id.as_str(), cfg.rules[i].strategy.id.as_str()), ("universal", "disorder_1"));
        let yt = cfg.rules.iter().find(|r| r.preset_id == "youtube").unwrap();
        assert!(!yt.domains.contains(&"mysite.org".to_string()), "свои домены не должны попадать в YouTube");
        // Пресет «Свои домены» выключен — свои сайты не трогаем.
        let off = Settings { enabled_presets: vec!["youtube".into()], ..s };
        assert!(RunConfig::from_settings(&off).rule_index("mysite.org").is_none());
    }

    #[test]
    fn own_domain_beats_builtin_exclusion_but_not_own_exclusion() {
        let s = Settings { enabled_presets: vec!["universal".into()], custom_domains: vec!["twitch.tv".into()], ..Default::default() };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        assert!(touched(&mut p, "www.twitch.tv"), "сам вписал twitch.tv — обрабатываем");
        assert!(!touched(&mut p, "online.sberbank.ru"));
        let s = Settings { excluded_domains: vec!["twitch.tv".into()], ..s };
        assert!(!touched(&mut Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default())), "www.twitch.tv"));
    }

    #[test]
    fn discord_voice_gets_udp_fakes() {
        use crate::packet::tests::make_udp4;
        let s = Settings { enabled_presets: vec!["discord".into()], ..Default::default() };
        let cfg = RunConfig::from_settings(&s);
        assert_eq!(cfg.voice_ports, DISCORD_VOICE_PORTS.to_vec());
        let mut p = Processor::new(cfg, Arc::new(Counters::default()));
        let mut disc = vec![0u8; 74];
        disc[..4].copy_from_slice(&[0, 1, 0, 0x46]);
        let out = p.handle(&make_udp4(&disc, [66, 22, 200, 1], 50010), &[0; 80]);
        assert_eq!(out.len(), VOICE_REPEATS + 1);
        assert!(!out.last().unwrap().modified, "оригинал уходит последним и без изменений");
        // Обычный голосовой трафик (не discovery/STUN) не трогаем.
        let out = p.handle(&make_udp4(&[0x90; 100], [66, 22, 200, 1], 50010), &[0; 80]);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn game_filter_modes() {
        use crate::packet::tests::make_udp4;
        let mk = |mode: &str| {
            let s = Settings { enabled_presets: vec![], game_filter: mode.into(), ..Default::default() };
            Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()))
        };
        // UDP к Roblox (128.116.x.x): фейки только на первых двух пакетах потока.
        let mut p = mk("udp");
        let pkt = make_udp4(&[1; 40], [128, 116, 5, 9], 55000);
        assert_eq!(p.handle(&pkt, &[0; 80]).len(), GAME_UDP_REPEATS + 1);
        assert_eq!(p.handle(&pkt, &[0; 80]).len(), GAME_UDP_REPEATS + 1);
        assert_eq!(p.handle(&pkt, &[0; 80]).len(), 1);
        assert_eq!(p.handle(&make_udp4(&[1; 40], [8, 8, 8, 8], 55000), &[0; 80]).len(), 1);
        assert_eq!(mk("off").handle(&pkt, &[0; 80]).len(), 1);
        // TCP-режим: первый пакет данных к игровому серверу получает ts-фейки.
        let mut p = mk("tcp");
        let mut t = make_v4(&[7; 30], 100);
        t[16..20].copy_from_slice(&[128, 116, 1, 1]);
        t[22..24].copy_from_slice(&40000u16.to_be_bytes());
        let info = packet::parse_tcp(&t).unwrap();
        packet::fix_checksums(&mut t, &info);
        assert_eq!(p.handle(&t, &[0; 80]).len(), GAME_TCP_REPEATS + 1);
        assert_eq!(p.handle(&t, &[0; 80]).len(), 1);
    }

    #[test]
    fn retransmitted_hello_counts_as_failure() {
        let s = Settings { enabled_presets: vec!["youtube".into()], ..Default::default() };
        let stats = Arc::new(Counters::default());
        let mut p = Processor::new(RunConfig::from_settings(&s), stats.clone());
        let pkt = make_v4(&tls::build_client_hello("www.youtube.com"), 777);
        p.handle(&pkt, &[0; 80]);
        p.handle(&pkt, &[0; 80]); // повтор того же seq
        assert_eq!(stats.health.lock().unwrap().get("youtube"), Some(&(2, 1)));
    }

    #[test]
    fn retransmit_is_rescued_with_fallback_strategy() {
        let s = Settings { enabled_presets: vec!["youtube".into()], ..Default::default() };
        let cfg = RunConfig::from_settings(&s);
        assert_eq!(cfg.rules[0].fallbacks.len(), MAX_FALLBACKS);
        assert!(cfg.rules[0].fallbacks.iter().all(|f| f.id != cfg.rules[0].strategy.id));
        let stats = Arc::new(Counters::default());
        let mut p = Processor::new(cfg, stats.clone());
        let pkt = make_v4(&tls::build_client_hello("rr2---sn-4g5e6nzz.googlevideo.com"), 4242);
        let first = p.handle(&pkt, &[0; 80]);
        let second = p.handle(&pkt, &[0; 80]);
        assert_eq!(stats.rescued.load(Relaxed), 1);
        assert_ne!(first.len(), second.len(), "повтор ушёл другой стратегией");
        // Настоящие данные в повторе те же самые.
        assert_eq!(reassemble(&second).len(), pkt.len() - packet::parse_tcp(&pkt).unwrap().payload_off());
    }

    /// Ответ сервера на пакет `out`: адреса и порты наоборот.
    fn answer(out: &[u8], flags: u8, ttl: u8, data: &[u8]) -> Vec<u8> {
        let i = packet::parse_tcp(out).unwrap();
        let mut p = out[..i.ip_hdr_len + 20].to_vec();
        p.extend_from_slice(data);
        let (src, dst): ([u8; 4], [u8; 4]) = (out[12..16].try_into().unwrap(), out[16..20].try_into().unwrap());
        p[12..16].copy_from_slice(&dst);
        p[16..20].copy_from_slice(&src);
        p[8] = ttl;
        let len = p.len() as u16;
        p[2..4].copy_from_slice(&len.to_be_bytes());
        let t = i.ip_hdr_len;
        p[t..t + 2].copy_from_slice(&i.dst_port.to_be_bytes());
        p[t + 2..t + 4].copy_from_slice(&i.src_port.to_be_bytes());
        p[t + 12] = 5 << 4;
        p[t + 13] = flags;
        p
    }
    const SERVER_HELLO: [u8; 9] = [22, 3, 3, 0, 80, 2, 0, 0, 76];

    fn live() -> (Processor, Settings) {
        let s = Settings { enabled_presets: vec!["youtube".into()], live: true, ..Default::default() };
        (Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default())), s)
    }

    #[test]
    fn live_mode_learns_from_replies_and_starts_with_what_worked() {
        let (mut p, _) = live();
        // Два соединения подряд: основная без ответа, повтор запасной — сервер отвечает.
        for seq in [1000, 2000] {
            let pkt = make_v4(&tls::build_client_hello("rr1---sn-aaa.googlevideo.com"), seq);
            p.handle(&pkt, &[0; 80]);
            p.handle(&pkt, &[0; 80]);
            let hello = answer(&pkt, 0x18, 57, &SERVER_HELLO);
            assert_eq!(p.handle(&hello, &[0; 80]).len(), 1, "ответ сервера доходит до браузера");
        }
        p.handle(&make_v4(&tls::build_client_hello("rr9---sn-bbb.googlevideo.com"), 9000), &[0; 80]);
        let learned = p.memory.lock().unwrap().learned();
        assert_eq!(learned.len(), 1);
        assert_eq!(learned[0].site, "googlevideo.com", "выученное действует на все серверы видео");
        assert_ne!(learned[0].strategy, p.cfg.rules[0].strategy.id);
    }

    #[test]
    fn forged_reset_is_dropped_but_real_one_passes() {
        let (mut p, _) = live();
        let pkt = make_v4(&tls::build_client_hello("www.youtube.com"), 1000);
        p.handle(&answer(&pkt, 0x12, 57, &[]), &[0; 80]); // SYN-ACK настоящего сервера
        p.handle(&pkt, &[0; 80]);
        assert!(p.handle(&answer(&pkt, 0x04, 121, &[]), &[0; 80]).is_empty(), "TTL не тот — подделка");
        assert_eq!(p.handle(&answer(&pkt, 0x04, 57, &[]), &[0; 80]).len(), 1, "обрыв от самого сервера не прячем");
        assert_eq!(p.stats.fake_resets.load(Relaxed), 1);
        // Чужое соединение не трогаем, какой бы TTL ни был.
        let other = make_v4(&tls::build_client_hello("example.org"), 5000);
        assert_eq!(p.handle(&answer(&other, 0x04, 200, &[]), &[0; 80]).len(), 1);
    }

    #[test]
    fn one_site_can_have_its_own_strategy() {
        let s = Settings {
            enabled_presets: vec!["universal".into()],
            custom_domains: vec!["a.org".into(), "b.org".into()],
            strategy_override: vec![("universal".into(), "alt11".into())],
            site_strategy: vec![("a.org".into(), "alt7".into()), ("removed.org".into(), "alt7".into())],
            ..Default::default()
        };
        let cfg = RunConfig::from_settings(&s);
        let sid = |h: &str| cfg.rule_index(h).map(|i| cfg.rules[i].strategy.id.clone());
        assert_eq!(sid("www.a.org").as_deref(), Some("alt7"));
        assert_eq!(sid("b.org").as_deref(), Some("alt11"));
        assert_eq!(sid("removed.org"), None, "сайт убрали из списка");
        let t = RunConfig::trial_rule(&s, "universal", None).unwrap();
        assert_eq!(t.domains, ["a.org", "b.org"], "общий подбор проверяет все сайты");
    }

    #[test]
    fn quic_goes_through_with_fakes_when_asked() {
        let s = Settings { enabled_presets: vec!["youtube".into()], quic_fake: true, ..Default::default() };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        let quic = crate::quic::build_initial("www.youtube.com", &[7; 64]);
        let pkt = packet::tests::make_udp4(&quic, [142, 250, 1, 1], 443);
        let out = p.handle(&pkt, &[0; 80]);
        assert_eq!(out.len(), VOICE_REPEATS + 1);
        assert_eq!(out.last().unwrap().data, pkt, "сам пакет уходит без изменений");
    }

    #[test]
    fn trial_strategy_changes_on_the_fly_and_other_presets_keep_working() {
        let s = Settings { enabled_presets: vec!["youtube".into(), "discord".into()], ..Default::default() };
        let cfg = RunConfig::from_settings(&s);
        let mut p = Processor::new(cfg, Arc::new(Counters::default()));
        let yt = make_v4(&tls::build_client_hello("www.youtube.com"), 10);
        let dc = make_v4(&tls::build_client_hello("discord.com"), 20);
        *p.trial.lock().unwrap() = RunConfig::trial_rule(&s, "youtube", None);
        let out = p.handle(&yt, &[0; 80]);
        assert!(out.len() == 1 && !out[0].modified, "проба «без обхода» пропускает YouTube как есть");
        assert!(p.handle(&dc, &[0; 80]).iter().all(|o| o.modified), "Discord в это время обрабатывается");
        let ttl = crate::base::strategies().into_iter().find(|x| x.id == "fake_ttl_split");
        *p.trial.lock().unwrap() = RunConfig::trial_rule(&s, "youtube", ttl);
        let out = p.handle(&make_v4(&tls::build_client_hello("www.youtube.com"), 30), &[0; 80]);
        assert!(out.iter().any(|o| o.data[8] == 4), "пробная стратегия (фейк с TTL 4) применилась");
    }

    #[test]
    fn quic_is_dropped_by_sni_to_any_address() {
        use crate::packet::tests::make_udp4;
        let s = Settings { enabled_presets: vec!["youtube".into()], ..Default::default() };
        let mut p = Processor::new(RunConfig::from_settings(&s), Arc::new(Counters::default()));
        // Кэш YouTube у провайдера: адрес не из сетей Google, но имя — googlevideo.
        let cache = [5, 6, 7, 8];
        let yt = make_udp4(&crate::quic::build_initial("rr1---sn-n8v7kn7k.googlevideo.com", &[3; 64]), cache, 443);
        assert!(p.handle(&yt, &[0; 80]).is_empty(), "QUIC к кэшу YouTube отбрасываем");
        assert!(p.handle(&make_udp4(&[0x40; 60], cache, 443), &[0; 80]).is_empty(), "и остальной QUIC к нему");
        let other = make_udp4(&crate::quic::build_initial("vpn.example.org", &[4; 64]), [9, 9, 9, 9], 443);
        assert_eq!(p.handle(&other, &[0; 80]).len(), 1, "QUIC к чужим сайтам и VPN не трогаем");
    }

    #[test]
    fn empty_universal_touches_nothing() {
        let s = Settings { enabled_presets: vec!["universal".into()], ..Default::default() };
        let cfg = RunConfig::from_settings(&s);
        assert!(cfg.rules.is_empty());
        let mut p = Processor::new(cfg, Arc::new(Counters::default()));
        let out = p.handle(&make_v4(&tls::build_client_hello("vpn-server.example"), 1), &[0; 80]);
        assert!(!out[0].modified);
    }

    #[test]
    fn split_client_hello_is_held_then_desynced() {
        // ClientHello, у которого SNI во втором TCP-пакете: подменяем запись так,
        // чтобы первые 60 байт ушли отдельно.
        let hello = tls::build_client_hello("www.youtube.com");
        let (a, b) = hello.split_at(60);
        let mut p = processor();
        let out1 = p.handle(&make_v4(a, 1000), &[0; 80]);
        assert!(out1.is_empty(), "первый кусок должен быть задержан");
        let out2 = p.handle(&make_v4(b, 1060), &[0; 80]);
        assert!(out2.iter().all(|o| o.modified));
        assert_eq!(reassemble(&out2), hello);
    }

    #[test]
    fn client_hello_in_three_pieces_is_held_then_desynced() {
        // Маленький MSS: SNI только в третьем куске.
        let hello = tls::build_client_hello("www.youtube.com");
        let (a, rest) = hello.split_at(30);
        let (b, c) = rest.split_at(20);
        let mut p = processor();
        assert!(p.handle(&make_v4(a, 1000), &[0; 80]).is_empty());
        assert!(p.handle(&make_v4(b, 1030), &[0; 80]).is_empty(), "второй кусок тоже ждёт: SNI ещё нет");
        let out = p.handle(&make_v4(c, 1050), &[0; 80]);
        assert!(out.iter().all(|o| o.modified));
        assert_eq!(reassemble(&out), hello);
    }

    #[test]
    fn held_pieces_of_unknown_site_go_out_unchanged_in_order() {
        let hello = tls::build_client_hello("example.com");
        let (a, rest) = hello.split_at(30);
        let (b, c) = rest.split_at(20);
        let (pa, pb, pc) = (make_v4(a, 1000), make_v4(b, 1030), make_v4(c, 1050));
        let mut p = processor();
        assert!(p.handle(&pa, &[0; 80]).is_empty());
        assert!(p.handle(&pb, &[0; 80]).is_empty());
        let out = p.handle(&pc, &[0; 80]);
        assert!(out.iter().all(|o| !o.modified));
        assert_eq!(out.into_iter().map(|o| o.data).collect::<Vec<_>>(), vec![pa, pb, pc]);
    }

    #[derive(Default)]
    struct RecordingIo(Mutex<Vec<Vec<u8>>>);
    impl PacketIo for RecordingIo {
        fn recv(&self, _: &mut [u8], _: &mut [u8]) -> Result<usize, crate::platform::PlatformError> {
            Err(crate::platform::PlatformError::Shutdown)
        }
        fn send(&self, packet: &[u8], _: &[u8]) -> Result<(), crate::platform::PlatformError> {
            self.0.lock().unwrap().push(packet.to_vec());
            Ok(())
        }
        fn shutdown(&self) {}
        fn addr_len(&self) -> usize {
            80
        }
    }

    struct PanickingIo;

    impl PacketIo for PanickingIo {
        fn recv(&self, _: &mut [u8], _: &mut [u8]) -> Result<usize, crate::platform::PlatformError> {
            panic!("сломанный пакет");
        }
        fn send(&self, _: &[u8], _: &[u8]) -> Result<(), crate::platform::PlatformError> {
            Ok(())
        }
        fn shutdown(&self) {}
        fn addr_len(&self) -> usize {
            80
        }
    }

    #[test]
    fn panic_in_engine_shows_as_error_not_silent_stop() {
        let s = Settings { enabled_presets: vec!["youtube".into()], ..Default::default() };
        let mut e = Engine::default();
        e.start(RunConfig::from_settings(&s), Arc::new(PanickingIo));
        let t0 = Instant::now();
        while e.status().state == EngineState::Running && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let st = e.status();
        assert_eq!(st.state, EngineState::Error);
        assert!(st.message.unwrap().contains("сломанный пакет"));
    }

    #[test]
    fn held_piece_is_released_without_next_packet() {
        let hello = tls::build_client_hello("www.youtube.com");
        let first = make_v4(&hello[..60], 1000);
        let mut p = processor();
        assert!(p.handle(&first, &[0; 80]).is_empty());
        let io = RecordingIo::default();
        release_expired(&p.held(), &io);
        assert!(io.0.lock().unwrap().is_empty(), "до таймаута кусок держим");
        std::thread::sleep(HOLD_TIMEOUT + Duration::from_millis(30));
        release_expired(&p.held(), &io);
        assert_eq!(*io.0.lock().unwrap(), vec![first]);
        assert!(p.held().lock().unwrap().is_empty());
    }
}
