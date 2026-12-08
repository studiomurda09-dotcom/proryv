// Сбор базы провайдеров из отчётов «Поделиться» в GitHub Issues.
//
//   node tools/collect-isp.mjs           — показать, что предлагается (ничего не меняет)
//   node tools/collect-isp.mjs --write   — записать в data/base.json и поднять версию
//
// В базу попадает стратегия, за которую у этого провайдера проголосовали минимум MIN_VOTES
// разных человек и которая набрала больше голосов, чем любая другая. Одиночный отчёт мог быть
// случайной удачей, а ошибка в базе сломает обход сразу всем абонентам провайдера.
// После --write посмотрите git diff и запустите `cargo test -p proryv-core` (он проверяет базу).
// Нужен gh, вошедший в GitHub.
import { execFileSync } from 'node:child_process';
import { readFileSync, writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { join } from 'node:path';

const REPO = 'studiomurda09-dotcom/proryv';
const MIN_VOTES = 2;
const root = join(fileURLToPath(new URL('.', import.meta.url)), '..');
const basePath = join(root, 'data', 'base.json');

// Какие стратегии и пресеты вообще бывают — чтобы опечатка из отчёта не попала в базу.
const presetsRs = readFileSync(join(root, 'crates/proryv-core/src/presets.rs'), 'utf8');
const base = JSON.parse(readFileSync(basePath, 'utf8'));
const strategyIds = new Set([...presetsRs.matchAll(/\bs\("([a-z0-9_-]+)"/g)].map((m) => m[1]).concat(base.strategies.map((s) => s.id)));
const presetIds = new Set([...presetsRs.matchAll(/id: "([a-z0-9_-]+)"\.into\(\)/g)].map((m) => m[1]));

const issues = JSON.parse(execFileSync('gh', ['issue', 'list', '-R', REPO, '--state', 'all', '--limit', '1000', '--json', 'number,title,body,author'], { encoding: 'utf8' }));

/** (asn, имя, пресет, стратегия) из отчёта. Два формата: результат автоподбора и «Поделиться стратегиями». */
function votesOf(issue) {
  const asn = Number((/AS(\d+)/.exec(issue.title) || /^AS:\s*(\d+)/m.exec(issue.body || '') || [])[1]);
  if (!asn) return [];
  const name = (/^Провайдер:\s*(.+)$/m.exec(issue.body || '') || [])[1]?.trim() || `AS${asn}`;
  const out = [];
  const one = /^Пресет:\s*(\S+)[\s\S]*?^Лучшая стратегия:\s*(\S+)/m.exec(issue.body || '');
  if (one) out.push([one[1], one[2]]);
  for (const m of (issue.body || '').matchAll(/^- ([a-z0-9_-]+): ([a-z0-9_-]+)(?: \(по умолчанию\))?\s*$/gm)) out.push([m[1], m[2]]);
  return out.filter(([p, s]) => presetIds.has(p) && strategyIds.has(s)).map(([preset, strategy]) => ({ asn, name, preset, strategy }));
}

// asn → пресет → стратегия → множество авторов (один человек — один голос).
const tally = new Map();
const names = new Map();
let reports = 0;
for (const issue of issues) {
  const votes = votesOf(issue);
  if (votes.length) reports++;
  for (const v of votes) {
    names.set(v.asn, v.name);
    const byPreset = tally.get(v.asn) ?? tally.set(v.asn, new Map()).get(v.asn);
    const byStrategy = byPreset.get(v.preset) ?? byPreset.set(v.preset, new Map()).get(v.preset);
    (byStrategy.get(v.strategy) ?? byStrategy.set(v.strategy, new Set()).get(v.strategy)).add(issue.author?.login ?? issue.number);
  }
}

console.log(`Отчётов с провайдером: ${reports} из ${issues.length} issues.`);
const proposals = [];
for (const [asn, byPreset] of tally) {
  for (const [preset, byStrategy] of byPreset) {
    const ranked = [...byStrategy].map(([s, who]) => [s, who.size]).sort((a, b) => b[1] - a[1]);
    const [top, second] = ranked;
    const line = ranked.map(([s, n]) => `${s}×${n}`).join(', ');
    const ok = top[1] >= MIN_VOTES && (!second || top[1] > second[1]);
    console.log(`${ok ? '✔' : '·'} AS${asn} ${names.get(asn)} · ${preset}: ${line}${ok ? '' : '  (мало голосов или ничья)'}`);
    if (ok) proposals.push({ asn, preset, strategy: top[0] });
  }
}

if (!process.argv.includes('--write')) {
  console.log(proposals.length ? `\nК записи: ${proposals.length}. Запустите с --write.` : '\nЗаписывать нечего.');
  process.exit(0);
}
let changed = 0;
for (const p of proposals) {
  let e = base.isp.find((x) => x.asn === p.asn);
  if (!e) base.isp.push((e = { asn: p.asn, name: names.get(p.asn), strategies: {} }));
  if (e.strategies[p.preset] !== p.strategy) {
    e.strategies[p.preset] = p.strategy;
    changed++;
  }
}
if (!changed) {
  console.log('База уже совпадает с отчётами.');
  process.exit(0);
}
base.isp.sort((a, b) => a.asn - b.asn);
base.version += 1;
writeFileSync(basePath, JSON.stringify(base, null, 2) + '\n');
console.log(`Записано изменений: ${changed}, версия базы ${base.version}. Проверьте git diff и cargo test -p proryv-core.`);
