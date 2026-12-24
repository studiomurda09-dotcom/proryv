//! «Живой обход»: память о том, что работает для каждого сайта, и сборка новых стратегий.
//!
//! Две части:
//! - [`Memory`] — движок видит, ответил ли сервер на ClientHello, и запоминает для сайта
//!   стратегию, которая прошла. Следующее соединение сразу идёт с ней;
//! - [`Gene`] — стратегия как набор приёмов. Если готовые не помогли, автоподбор пробует
//!   приёмы по одному, а потом скрещивает те, на которые блокировка не среагировала.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::strategy::{Anchor, Desync, FakeSni, Fooling, Pos, Strategy};

// ---------------------------------------------------------------- память

/// Сколько неудач подряд нужно, чтобы уйти с основной стратегии: одна бывает и от плохой связи.
const FAILS_TO_LEAVE: u32 = 2;
/// Через столько неудачи забываются: провайдер мог всё вернуть, основную стоит попробовать снова.
const FORGET_FAILS: Duration = Duration::from_secs(30 * 60);
const MAX_SITES: usize = 2000;

#[derive(Clone, Copy, Debug)]
struct Score {
    ok: u32,
    fails_in_row: u32,
    at: Instant,
}

/// Сайт и стратегия, которая для него прошла вместо основной.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Learned {
    pub site: String,
    pub strategy: String,
}

#[derive(Default, Debug)]
pub struct Memory {
    sites: HashMap<String, HashMap<String, Score>>,
    /// Что выбрали вместо основной.
    picked: HashMap<String, String>,
}

impl Memory {
    fn score(&mut self, site: &str, strategy: &str, now: Instant) -> &mut Score {
        if self.sites.len() >= MAX_SITES && !self.sites.contains_key(site) {
            self.sites.clear();
        }
        self.sites
            .entry(site.to_string())
            .or_default()
            .entry(strategy.to_string())
            .or_insert(Score { ok: 0, fails_in_row: 0, at: now })
    }

    pub fn succeeded(&mut self, site: &str, strategy: &str, now: Instant) {
        let s = self.score(site, strategy, now);
        s.ok = s.ok.saturating_add(1);
        s.fails_in_row = 0;
        s.at = now;
    }

    pub fn failed(&mut self, site: &str, strategy: &str, now: Instant) {
        let s = self.score(site, strategy, now);
        s.fails_in_row = s.fails_in_row.saturating_add(1);
        s.at = now;
    }

    fn broken(&self, site: &str, strategy: &str, now: Instant) -> bool {
        self.sites
            .get(site)
            .and_then(|m| m.get(strategy))
            .is_some_and(|s| s.fails_in_row >= FAILS_TO_LEAVE && now.saturating_duration_since(s.at) < FORGET_FAILS)
    }

    /// Номер стратегии для нового соединения: `candidates[0]` — основная, её меняем,
    /// только если она подвела несколько раз подряд, а другая для этого сайта уже прошла.
    pub fn pick(&mut self, site: &str, candidates: &[&str], now: Instant) -> usize {
        // Выбранную раньше держим, пока она работает: иначе сайт скакал бы между стратегиями.
        if let Some(i) = self.picked.get(site).and_then(|p| candidates.iter().position(|c| c == p)) {
            if !self.broken(site, candidates[i], now) {
                return i;
            }
            self.picked.remove(site);
        }
        let Some(first) = candidates.first() else { return 0 };
        if !self.broken(site, first, now) {
            return 0;
        }
        let Some(scores) = self.sites.get(site) else { return 0 };
        let best = candidates
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(i, c)| scores.get(*c).filter(|s| s.ok > 0 && s.fails_in_row < FAILS_TO_LEAVE).map(|s| (i, s.ok)))
            .max_by_key(|(i, ok)| (*ok, std::cmp::Reverse(*i)))
            .map(|(i, _)| i);
        match best {
            Some(i) => {
                self.picked.insert(site.to_string(), candidates[i].to_string());
                i
            }
            None => 0,
        }
    }

    /// Чему научились — чтобы сохранить до следующего запуска.
    pub fn learned(&self) -> Vec<Learned> {
        let mut v: Vec<Learned> = self.picked.iter().map(|(s, p)| Learned { site: s.clone(), strategy: p.clone() }).collect();
        v.sort_by(|a, b| a.site.cmp(&b.site));
        v
    }

    /// Вернуть сохранённое (или начать с чистого листа в новой сети).
    pub fn restore(&mut self, list: &[Learned]) {
        self.sites.clear();
        self.picked = list.iter().take(MAX_SITES).map(|l| (l.site.clone(), l.strategy.clone())).collect();
    }
}

// ---------------------------------------------------------------- сборка стратегий

/// Имена для фейков: разрешённые сайты, которые блокировка пропускает.
const SNI: [&str; 4] = ["www.google.com", "4pda.to", "vk.com", "ya.ru"];
const OVERLAPS: [u16; 5] = [0, 1, 568, 652, 681];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cut {
    None,
    First,
    SniExt,
    FirstAndSniExt,
    Domain,
    FirstAndDomain,
    AroundHost,
}
const CUTS: [Cut; 7] = [Cut::None, Cut::First, Cut::SniExt, Cut::FirstAndSniExt, Cut::Domain, Cut::FirstAndDomain, Cut::AroundHost];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Wrap {
    None,
    Zeros,
    HostName,
}

/// Чем отличить фейк от настоящего для сервера. TTL сюда не входит: нужное число
/// хопов у всех разное, а промах портит соединение.
const FOOL: [Fooling; 4] = [Fooling::Ts, Fooling::BadSeq, Fooling::DataNoAck, Fooling::BadSum];

/// Стратегия как набор независимых приёмов — их и скрещиваем.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Gene {
    /// Фейков перед данными (0 — без них).
    pub fakes: u8,
    pub fool: u8,
    pub sni: u8,
    pub cut: Cut,
    pub overlap: u16,
    pub disorder: bool,
    pub wrap: Wrap,
}

fn rnd(seed: &mut u64, n: usize) -> usize {
    let mut x = *seed | 1;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *seed = x;
    ((x >> 16) % n as u64) as usize
}

impl Gene {
    const PLAIN: Gene = Gene { fakes: 0, fool: 0, sni: 0, cut: Cut::None, overlap: 0, disorder: false, wrap: Wrap::None };

    /// Разведка: каждый приём отдельно — видно, на что блокировка реагирует.
    pub fn primitives() -> Vec<Gene> {
        let p = Gene::PLAIN;
        vec![
            Gene { cut: Cut::Domain, ..p },
            Gene { cut: Cut::FirstAndDomain, disorder: true, ..p },
            Gene { fakes: 6, fool: 0, ..p },
            Gene { fakes: 6, fool: 1, ..p },
            Gene { fakes: 6, fool: 2, ..p },
            Gene { cut: Cut::First, overlap: 681, ..p },
            Gene { cut: Cut::First, overlap: 568, sni: 1, ..p },
            Gene { cut: Cut::Domain, wrap: Wrap::Zeros, ..p },
            Gene { cut: Cut::AroundHost, wrap: Wrap::HostName, ..p },
        ]
    }

    /// Убрать бессмысленные сочетания, чтобы не проверять одно и то же дважды.
    fn tidy(mut self) -> Gene {
        if self.wrap == Wrap::HostName {
            self.cut = Cut::AroundHost;
        }
        if self.overlap > 0 && self.cut == Cut::None {
            self.cut = Cut::First;
        }
        if self.wrap == Wrap::Zeros && matches!(self.cut, Cut::None | Cut::AroundHost) {
            self.cut = Cut::Domain;
        }
        if self.cut == Cut::None {
            self.disorder = false;
        }
        if self.fakes == 0 && self.overlap == 0 {
            self.sni = 0;
        }
        if self.fakes == 0 && self.wrap == Wrap::None {
            self.fool = 0;
        }
        self
    }

    /// Взять каждый приём у одного из родителей.
    pub fn cross(a: Gene, b: Gene, seed: &mut u64) -> Gene {
        let mut from_a = || rnd(seed, 2) == 0;
        let fake = if from_a() { a } else { b };
        Gene {
            fakes: fake.fakes,
            fool: fake.fool,
            sni: if from_a() { a.sni } else { b.sni },
            cut: if from_a() { a.cut } else { b.cut },
            overlap: if from_a() { a.overlap } else { b.overlap },
            disorder: if from_a() { a.disorder } else { b.disorder },
            wrap: if from_a() { a.wrap } else { b.wrap },
        }
        .tidy()
    }

    /// Соединить приёмы обоих: разведка часто показывает, что по отдельности помогает лишь часть.
    pub fn union(a: Gene, b: Gene) -> Gene {
        let fake = if a.fakes >= b.fakes { a } else { b };
        Gene {
            fakes: fake.fakes,
            fool: fake.fool,
            sni: a.sni.max(b.sni),
            cut: if a.cut == Cut::None { b.cut } else { a.cut },
            overlap: a.overlap.max(b.overlap),
            disorder: a.disorder || b.disorder,
            wrap: if a.wrap == Wrap::None { b.wrap } else { a.wrap },
        }
        .tidy()
    }

    /// Поменять один приём наугад.
    pub fn mutate(mut self, seed: &mut u64) -> Gene {
        match rnd(seed, 7) {
            0 => self.fakes = [0, 1, 3, 6, 8, 11][rnd(seed, 6)],
            1 => self.fool = rnd(seed, FOOL.len()) as u8,
            2 => self.sni = rnd(seed, SNI.len()) as u8,
            3 => self.cut = CUTS[rnd(seed, CUTS.len())],
            4 => self.overlap = OVERLAPS[rnd(seed, OVERLAPS.len())],
            5 => self.disorder = !self.disorder,
            _ => self.wrap = [Wrap::None, Wrap::Zeros, Wrap::HostName][rnd(seed, 3)],
        }
        self.tidy()
    }

    /// Есть ли тут вообще обход (или это «отправить как есть»).
    pub fn is_plain(self) -> bool {
        self.tidy() == Gene::PLAIN
    }

    pub fn strategy(self) -> Strategy {
        let g = self.tidy();
        let sni = SNI[g.sni as usize % SNI.len()].to_string();
        let fool = FOOL[g.fool as usize % FOOL.len()];
        let mut steps = Vec::new();
        let mut words = Vec::new();
        if g.fakes > 0 {
            steps.push(Desync::Fake { ttl: 0, fooling: vec![fool], sni: FakeSni::Fixed(sni.clone()), repeats: g.fakes });
            words.push(format!("{} фейк. ({fool:?})", g.fakes));
        }
        let domain = Pos::at(Anchor::Midsld);
        let ext = Pos { anchor: Anchor::SniExt, add: 1 };
        let cuts = match g.cut {
            Cut::None | Cut::AroundHost => vec![],
            Cut::First => vec![Pos::abs(1)],
            Cut::SniExt => vec![ext],
            Cut::FirstAndSniExt => vec![Pos::abs(2), ext],
            Cut::Domain => vec![domain],
            Cut::FirstAndDomain => vec![Pos::abs(1), domain],
        };
        match g.wrap {
            Wrap::HostName => {
                steps.push(Desync::HostFakeSplit { ttl: 0, fooling: vec![fool] });
                words.push("чужое имя вокруг сайта".into());
            }
            Wrap::Zeros => {
                // Первый разрез несёт обёртку, остальные — обычные.
                steps.push(Desync::FakedSplit { at: cuts[0], ttl: 0, fooling: vec![fool], disorder: g.disorder });
                words.push("разрез в фейках".into());
            }
            Wrap::None => {}
        }
        let rest: Vec<Pos> = match (g.wrap, g.cut) {
            (Wrap::Zeros, _) => cuts[1..].to_vec(),
            (Wrap::None, Cut::AroundHost) => vec![Pos::at(Anchor::HostStart), Pos::at(Anchor::HostEnd)],
            _ => cuts,
        };
        if !rest.is_empty() {
            words.push(format!("разрезов: {}{}", rest.len(), if g.disorder { ", задом наперёд" } else { "" }));
            steps.push(if g.disorder { Desync::MultiDisorder { at: rest } } else { Desync::MultiSplit { at: rest } });
        }
        if g.overlap > 0 {
            words.push(format!("наложение {} Б", g.overlap));
            steps.push(Desync::SeqOverlap { len: g.overlap, sni });
        }
        let code = g.code();
        Strategy {
            id: format!("live_{code}"),
            name: format!("Живая {}", code.to_uppercase()),
            description: format!("Собрана под вашу сеть: {}.", if words.is_empty() { "без изменений".into() } else { words.join(", ") }),
            steps,
        }
    }

    /// Короткое имя, одинаковое для одинаковых наборов приёмов.
    fn code(self) -> String {
        let at = |list: &[Cut]| list.iter().position(|c| *c == self.cut).unwrap_or(0);
        format!(
            "{:x}{}{}{}{}{}{}",
            self.fakes,
            self.fool,
            self.sni,
            at(&CUTS),
            OVERLAPS.iter().position(|o| *o == self.overlap).unwrap_or(0),
            self.disorder as u8,
            self.wrap as u8
        )
    }
}

/// Второй круг разведки: каждый вид фейка с каждым видом разреза. Сложную блокировку приёмы
/// по одному не берут вовсе, и по таким нулям не понять, что скрещивать, — поэтому пары
/// проверяем все, начиная с тех, чьи половины показали себя лучше.
/// `scored` — итоги первого круга: (открылось сайтов, приём).
pub fn pairs(scored: &[(usize, Gene)], seen: &mut std::collections::HashSet<Gene>) -> Vec<Gene> {
    let mut all: Vec<(usize, Gene)> = Vec::new();
    for (sa, a) in scored.iter().filter(|(_, g)| g.fakes > 0) {
        for (sb, b) in scored.iter().filter(|(_, g)| g.fakes == 0) {
            let mut g = Gene::union(*a, *b);
            // Обёртка берёт тот же обман, что и фейк.
            g.fool = a.fool;
            all.push((sa + sb, g.tidy()));
        }
    }
    all.sort_by_key(|(s, _)| std::cmp::Reverse(*s));
    all.into_iter().map(|(_, g)| g).filter(|g| seen.insert(*g)).collect()
}

/// Следующее поколение: соединения лучших, их скрещивания и небольшие изменения.
/// `seen` — что уже проверяли; `ranked` — от лучшего к худшему.
pub fn next_generation(ranked: &[Gene], seen: &mut std::collections::HashSet<Gene>, size: usize, seed: &mut u64) -> Vec<Gene> {
    let mut out = Vec::new();
    let mut add = |g: Gene, out: &mut Vec<Gene>| {
        let g = g.tidy();
        if out.len() < size && !g.is_plain() && seen.insert(g) {
            out.push(g);
        }
    };
    let top = &ranked[..ranked.len().min(4)];
    for (i, a) in top.iter().enumerate() {
        for b in &top[i + 1..] {
            if out.len() * 2 < size {
                add(Gene::union(*a, *b), &mut out);
            }
        }
    }
    for _ in 0..size * 40 {
        if out.len() >= size || top.is_empty() {
            break;
        }
        let (a, b) = (top[rnd(seed, top.len())], top[rnd(seed, top.len())]);
        let g = Gene::cross(a, b, seed).mutate(seed);
        add(g, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{base::check_strategy, strategy, strategy::SegKind, tls};

    #[test]
    fn main_strategy_stays_until_it_fails_twice_and_another_works() {
        let (mut m, now) = (Memory::default(), Instant::now());
        let c = ["a", "b", "c"];
        assert_eq!(m.pick("x.com", &c, now), 0);
        m.failed("x.com", "a", now);
        m.succeeded("x.com", "c", now);
        assert_eq!(m.pick("x.com", &c, now), 0, "одна неудача — ещё не повод");
        m.failed("x.com", "a", now);
        assert_eq!(m.pick("x.com", &c, now), 2, "берём ту, что прошла");
        assert_eq!(m.pick("y.com", &c, now), 0, "другой сайт не затронут");
        assert_eq!(m.learned(), [Learned { site: "x.com".into(), strategy: "c".into() }]);
        m.failed("x.com", "c", now);
        m.failed("x.com", "c", now);
        assert_eq!(m.pick("x.com", &c, now), 0, "выученная сломалась — возвращаемся к основной");
    }

    #[test]
    fn failures_are_forgotten_and_memory_survives_restart() {
        let (mut m, now) = (Memory::default(), Instant::now());
        m.failed("x.com", "a", now);
        m.failed("x.com", "a", now);
        assert!(m.broken("x.com", "a", now));
        assert!(!m.broken("x.com", "a", now + FORGET_FAILS));
        m.restore(&[Learned { site: "x.com".into(), strategy: "b".into() }]);
        assert_eq!(m.pick("x.com", &["a", "b"], now), 1);
        assert_eq!(m.pick("x.com", &["a", "z"], now), 0, "стратегии больше нет в программе");
    }

    /// Любая собранная стратегия проходит лимиты и не портит настоящие данные.
    #[test]
    fn every_generated_strategy_is_valid_and_keeps_the_data() {
        let hello = tls::build_client_hello("www.youtube.com");
        let mut seed = 42;
        let mut seen = std::collections::HashSet::new();
        let mut pool = Gene::primitives();
        for _ in 0..60 {
            pool.extend(next_generation(&pool.clone(), &mut seen, 12, &mut seed));
            let n = pool.len();
            pool.rotate_left(n / 3);
        }
        assert!(pool.len() > 100, "мало вариантов: {}", pool.len());
        for g in &pool {
            let s = g.strategy();
            check_strategy(&s).unwrap_or_else(|e| panic!("{g:?}: {e}"));
            let plan = strategy::plan(&hello, &s, 7);
            let mut got = vec![None; hello.len()];
            for seg in plan.segments.iter().filter(|s| s.kind == SegKind::Real) {
                for (i, b) in seg.data.iter().enumerate() {
                    // Байты «из прошлого» (наложение) сервер отбрасывает.
                    let at = seg.seq_offset.wrapping_add(i as u32);
                    if (at as usize) < hello.len() {
                        got[at as usize] = Some(*b);
                    }
                }
            }
            assert_eq!(got.into_iter().collect::<Option<Vec<u8>>>().as_ref(), Some(&hello), "{g:?}");
            assert!(plan.segments.iter().filter(|s| s.kind == SegKind::Fake).all(|s| !s.fooling.is_empty()), "{g:?}: фейк дойдёт до сервера");
        }
    }

    #[test]
    fn same_tricks_give_same_id() {
        let a = Gene::primitives()[2];
        assert_eq!(a.strategy().id, a.strategy().id);
        let ids: std::collections::HashSet<_> = Gene::primitives().iter().map(|g| g.strategy().id).collect();
        assert_eq!(ids.len(), Gene::primitives().len());
    }
}
