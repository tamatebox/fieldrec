'use strict';
// fieldrec の管理画面。録音と写真を分割してアップロードし、音の分類・タグ・場所を付ける。
// 音声と写真はどちらが先でもよい（片方だけで登録し、もう片方は「編集」で足す）。
// 写真はここ（ブラウザ）で縮小して JPEG にする。サーバーは画像を処理しない。
// 写真の位置（EXIF の GPS）と撮った日もここで読み、録音の位置と録音日に使う。
// 画面は「新しく足す」（#/new）「未公開」（#/pending）「公開中」（#/published）「編集」（#/edit/<ID>）。
// 編集は「情報」と「音」に分ける（同じフォームの中で、出す半分を替える。替えても入れかけの値は残る）。
// 公開ページの「編集」は /admin/?edit=<ID> で来る（Access のログインを通っても消えないように、# ではなくクエリ）。

const CHUNK = 32 * 1024 * 1024; // Cloudflare の上限（100MB）より小さく
const LARGE = 1600;
// サムネイルを出す枠は、どれも横長で真ん中を切り抜いて埋める（object-fit: cover）。形は 4:3（公開ページの一覧
// 96×72・詳細の 64×48・管理画面）から 200:130（地図の点）まで。サムネイルはこの形の範囲からはみ出す分だけ
// 真ん中で切り（縦長や正方形は 4:3 に、それより横長は 200:130 に）、高さ 300 にする（幅 400〜462）。
// どの枠でも見える所は切らないときと同じで、地図の点の枠を 2 倍の画面で（400×260）、一覧の枠を 3 倍の画面で
// （288×216）埋められる
const SMALL_H = 300;
const SMALL_RATIO = [4 / 3, 200 / 130];
const PHOTOS_MAX = 10;
const STYLE = 'https://tiles.openfreemap.org/styles/positron';
const ID = /^\d{8}-[0-9a-f]{6}$/; // records::is_id と同じ形

// 待ちの録音に足りないもの（「音声待ち」「位置待ち」「音声と位置待ち」）
function waitingFor(r) {
  const need = [!r.original && '音声', r.lat == null && '位置'].filter(Boolean);
  return need.length ? `${need.join('と')}待ち` : '待ち';
}

const $ = (sel, root = document) => root.querySelector(sel);

// 状態の印。一度公開したものは、やり直し中も、やり直しに失敗した後も、前の MP3 で公開を続ける。
// 公開をやめたもの（hidden）は「非公開」を添える。一覧では「公開中」は出さない（タブと同じなので）
function statusBadges(r, { list = false } = {}) {
  const badge = (cls, text) => el('span', { class: `status ${cls}` }, text);
  const hidden = r.hidden ? [badge('hidden', '非公開')] : [];
  if (r.status === 'waiting') return [badge('waiting', waitingFor(r))];
  if (r.status === 'processing') return [...hidden, badge('processing', r.published ? '作り直し中' : '処理中')];
  if (r.status === 'failed') return [...hidden, badge('failed', r.published ? '作り直しに失敗' : '失敗')];
  if (r.hidden) return hidden;
  return list ? [] : [badge('ready', '公開中')];
}

// 公開ページに出ている（一度でも MP3 ができ、公開をやめていない）
const isPublic = (r) => r.published && !r.hidden;

// 「2026年12月5日」
function longDate(d) {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(d || '');
  return m ? `${m[1]}年${Number(m[2])}月${Number(m[3])}日` : d || '';
}

// 「1:05」（録音の長さ。切った後の MP3 の長さ）
function clock(sec) {
  if (!(sec > 0)) return '';
  const s = Math.round(sec);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}

function el(tag, attrs = {}, ...children) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v == null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'class') e.className = v;
    else e.setAttribute(k, v === true ? '' : v);
  }
  for (const c of children.flat()) {
    if (c != null && c !== false) e.append(c instanceof Node ? c : String(c));
  }
  return e;
}

const form = $('#form');
const inputs = form.elements; // inputs.title はフォーム自身の title 属性になるので、入力欄はここから取る
let defs = null; // 分類・項目・マスタリングの型の定義（サーバーの sources.rs から）
let sources = []; // 音の分類のキー。先頭が主な音
let details = {};
let enDetails = {}; // 言葉の項目（生き物の名前など）の英語。キー → 文
let point = null; // { lat, lon }
let photos = []; // まだ送っていない写真 { file, large: { blob, w, h }, small: { blob }, url, gps }
let editing = null; // 直している録音の ID
let editingRec = null; // 直している録音（サーバーが返した形。マスタリングの欄が読む）
let map = null;
let marker = null;
let busy = false;
let refreshTimer = null;
let preparing = 0; // 読んで縮小している写真の数。10 枚の枠に数え、終わるまで送らない
let formGen = 0; // フォームを空にするたびに増やす（読み終えた写真が、空にした後のフォームに入らないように）
let dateFrom = null; // 録音日を入れた元（'audio'・'photo'・'hand'）。新しく足すときだけ、ファイルから入れる
let items = []; // 録音の一覧（サーバーが返した形）
let itemsJson = ''; // 描いた一覧（変わっていなければ描き直さない。再生中のプレーヤーを止めない）
let lastList = 'published'; // 編集から戻る一覧
let shownHash = ''; // 出している画面の #
let planBaseline = null; // マスタリングの欄を描いたときの値（直しかけかどうかを比べる）
let stopAt = null; // 原本をここ（秒）で止める（頭の「切る部分を聴く」）

let messageTimer = 0;

// 知らせは画面の下に出す（長い編集画面の下のほうで押しても見える）。エラーと、途中経過や読んで動いて
// もらう知らせ（keep）は、次の知らせか「×」まで残す。ほかは 10 秒で隠す
function message(text, isError = false, keep = isError) {
  const m = $('#message');
  clearTimeout(messageTimer);
  $('#message-text').textContent = text;
  m.classList.toggle('error', isError);
  m.hidden = !text;
  if (text && !keep) messageTimer = setTimeout(() => { m.hidden = true; }, 10000);
}
$('#message-close').addEventListener('click', () => {
  clearTimeout(messageTimer);
  $('#message').hidden = true;
});

// 入力の誤りは、知らせではなく、その欄のすぐ下に出す（どの欄を直すかが分かるように）。
// target は直す欄（入力欄、主な音の欄、タグの欄など）
class FieldError extends Error {
  constructor(text, target) {
    super(text);
    this.target = target;
  }
}

function clearFieldErrors() {
  for (const p of form.querySelectorAll('.field-error')) p.remove();
  for (const e of form.querySelectorAll('[aria-invalid]')) e.removeAttribute('aria-invalid');
}

function showFieldError(target, text, { scroll = true } = {}) {
  clearFieldErrors();
  if (!target) { message(text, true); return; }
  // 隠れているタブの欄なら、そのタブを出してから示す。たたんだ欄の中なら開く
  const panel = target.closest('.tab');
  if (editing && panel?.hidden) showTab(panel.id === 'tab-info' ? 'info' : 'sound');
  const fold = target.closest('details');
  if (fold) fold.open = true;
  const p = el('p', { class: 'field-error', role: 'alert' }, text);
  // 入力欄はラベルの中にあるので、欄の後ろ（ラベルの中）に出す
  target.after(p);
  if (target.matches('input, textarea')) target.setAttribute('aria-invalid', 'true');
  if (scroll) {
    target.scrollIntoView({ block: 'center' });
    if (target.matches('input, textarea')) target.focus({ preventScroll: true });
  }
}

function loginExpired(res) {
  // Access のログインが切れると、ログイン画面へのリダイレクトになる
  return res.type === 'opaqueredirect' || res.status === 401 || res.status === 403;
}

async function api(path, opts = {}) {
  const res = await fetch(`api/${path}`, { credentials: 'same-origin', redirect: 'manual', ...opts });
  if (loginExpired(res)) throw new Error('ログインが切れました。ページを読み込み直してください');
  let body = null;
  try { body = await res.json(); } catch { /* 空の応答 */ }
  if (!res.ok) {
    throw Object.assign(new Error(body?.error || `${res.status} ${res.statusText}`), { status: res.status });
  }
  return body;
}

function sendJson(method, path, data) {
  return api(path, { method, headers: { 'content-type': 'application/json' }, body: JSON.stringify(data) });
}

function today() {
  const d = new Date();
  const pad = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}`;
}

// ---- 録音日（ファイル名と写真から） ----

// YYYY-MM-DD で、実在する日付か（2026-02-30 や 2026-13-01 は違う）
function validDate(d) {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(d)) return false;
  const t = new Date(`${d}T00:00:00Z`);
  return !Number.isNaN(t.getTime()) && t.toISOString().slice(0, 10) === d;
}

// ファイル名の頭の日付。X6 の既定は「YYMMDD_連番.WAV」、ほかに「YYYYMMDD_」。
// 「00」で始まるのはレコーダーの時計が合っていないので使わない
function dateFromName(name) {
  const m = name.match(/^(\d{8}|\d{6})(?=[_\-\s.])/);
  if (!m) return null;
  const s = m[1].length === 6 ? `20${m[1]}` : m[1];
  if (s.startsWith('2000')) return null;
  const d = `${s.slice(0, 4)}-${s.slice(4, 6)}-${s.slice(6, 8)}`;
  return validDate(d) ? d : null;
}

// 新しく足すときだけ入れる。手で直した日は変えない。写真の日は、まだ何も入れていないときだけ（音声を先に使う）
function prefillDate(date, from) {
  if (editing || !date || dateFrom === 'hand' || (from === 'photo' && dateFrom)) return;
  inputs.recorded_on.value = date;
  dateFrom = from;
}

inputs.recorded_on.addEventListener('input', () => { dateFrom = 'hand'; });
inputs.audio.addEventListener('change', () => {
  const f = inputs.audio.files[0];
  if (f) prefillDate(dateFromName(f.name), 'audio');
  showAudioName();
});

// 選んだ音声のファイル名を、選ぶ欄に出す
function showAudioName() {
  const f = inputs.audio.files[0];
  $('#audio-name').textContent = f ? f.name : 'ファイル名の頭の日付を録音日に入れる';
  $('#audio-field').classList.toggle('chosen', Boolean(f));
}

// ---- 音の分類と選択肢 ----

// 主な音を 1 つと、ほかに聞こえる音をいくつでも。主な音を替えると、前の主な音は外れる
function renderSources() {
  const main = sources[0];
  const pick = (next) => { sources = next; clearFieldErrors(); renderSources(); renderFields(); };
  $('#main-source').replaceChildren(
    el('legend', {}, '主な音'),
    ...defs.order.map((key) => {
      const s = defs.sources[key];
      return el('button', {
        type: 'button', class: `source${main === key ? ' on' : ''}`, style: `--c:${s.color}`,
        'aria-pressed': String(main === key),
        onclick: () => pick([key, ...sources.slice(1).filter((k) => k !== key)]),
      }, el('span', { class: 'dot', style: `--c:${s.color}` }), s.label);
    }),
  );
  $('#other-sources').hidden = !main;
  $('#other-sources').replaceChildren(
    el('legend', {}, 'ほかに聞こえる音'),
    ...defs.order.filter((key) => key !== main).map((key) => {
      const s = defs.sources[key];
      const on = sources.includes(key);
      return el('button', {
        type: 'button', class: `chip${on ? ' on' : ''}`, 'aria-pressed': String(on),
        onclick: () => pick(on ? sources.filter((k) => k !== key) : [...sources, key]),
      }, el('span', { class: 'dot', style: `--c:${s.color}` }), s.label);
    }),
  );
}

// 出す項目：共通の項目と、選んだ分類の項目（分類の並びの順）
const fieldsFor = (list) => [...defs.shared, ...list.flatMap((k) => defs.sources[k]?.fields || [])];
// そのうち英語も入れる言葉の項目（sources.rs の translate。周波数や時刻は入れない）
const translatedFor = (list) => fieldsFor(list).filter((f) => f.translate);

function renderFields() {
  renderEnFields();
  const box = $('#fields');
  if (!sources.length) { box.replaceChildren(); return; }
  box.replaceChildren(...fieldsFor(sources).map((f) => {
    if (f.type === 'text') {
      return el('label', {}, f.label, el('input', {
        value: details[f.key] || '', maxlength: 200, autocomplete: 'off', placeholder: f.hint || null,
        oninput: (e) => { details[f.key] = e.target.value; },
      }));
    }
    const current = details[f.key];
    return el('fieldset', { class: 'chips' }, el('legend', {}, f.label), f.options.map((o) => {
      const on = f.type === 'multi' ? (current || []).includes(o) : current === o;
      return el('button', {
        type: 'button',
        class: `chip${on ? ' on' : ''}`,
        onclick: () => {
          if (f.type === 'multi') {
            const cur = details[f.key] || [];
            details[f.key] = on ? cur.filter((x) => x !== o) : [...cur, o];
          } else {
            details[f.key] = on ? undefined : o;
          }
          renderFields();
        },
      }, o);
    }));
  }));
}

// ---- 英語（英語のページ /en/ に出す文。英語の無い項目は、英語のページでも日本語のまま出る） ----

// 言葉の項目の英語の欄。選んだ分類の項目に合わせ、入れた値は分類を替えても残す（送るのは出している分だけ）。
// 英語の長さの上限は日本語の 3 倍（records::EN_FACTOR。英訳は文字が多くなる）
function renderEnFields() {
  $('#en-fields').replaceChildren(...translatedFor(sources).map((f) => el('label', {}, `${f.label}（英語）`,
    el('input', {
      value: enDetails[f.key] || '', maxlength: 600, autocomplete: 'off', lang: 'en', 'data-key': f.key,
      oninput: (e) => { enDetails[f.key] = e.target.value; },
    }))));
  showEnState();
}

// フォームの英語（空は除く）
function formEnglish() {
  const out = {};
  const put = (key, v) => { const t = String(v ?? '').trim(); if (t) out[key] = t; };
  put('title', inputs.title_en.value);
  put('place', inputs.place_en.value);
  put('note', inputs.note_en.value);
  for (const f of translatedFor(sources)) put(f.key, enDetails[f.key]);
  return out;
}

// 英語を入れる項目：タイトル・場所の名前・メモと、言葉の項目。[キー, 名前, 日本語] の並び
const englishItems = (r) => [
  ['title', 'タイトル', r.title], ['place', '場所の名前', r.place], ['note', 'メモ', r.note],
  ...translatedFor(r.sources || []).map((f) => [f.key, f.label, r.details?.[f.key]]),
].map(([key, label, ja]) => [key, label, String(ja ?? '').trim()]);

// 日本語があって英語が無い項目の名前
const enMissing = (r) => englishItems(r).filter(([key, , ja]) => ja && !r.en?.[key]).map(([, label]) => label);

// 英語の足りない録音の印：何も訳していなければ「英語なし」、一部なら「英語なし：メモ」
function enMark(r) {
  const missing = enMissing(r);
  if (!missing.length) return '';
  return Object.keys(r.en || {}).length ? `英語なし：${missing.join('、')}` : '英語なし';
}

const formRecord = () => ({
  title: inputs.title.value, place: inputs.place.value, note: inputs.note.value, sources, details, en: formEnglish(),
});

// たたんだ「英語」の見出しに、足りない項目を出す
function showEnState() {
  if (!defs) return; // 定義を読む前（読めなかったとき）は、項目がわからない
  const r = formRecord();
  const mark = enMark(r);
  const done = !mark && Object.keys(r.en).length > 0;
  $('#en-state').textContent = mark || (done ? '入れてある' : '');
  $('#en-state').classList.toggle('done', done);
}
form.addEventListener('input', showEnState);
// 欄を直し始めたら、誤りの表示を消す。先に（capture で）消すので、タグの欄が入力で出した誤りは残る
form.addEventListener('input', clearFieldErrors, true);

function enResult(text, isError = false) {
  const p = $('#en-result');
  p.textContent = text;
  p.classList.toggle('error', isError);
}

// 英訳を頼む文：訳す日本語を JSON で渡し、同じキーの JSON を ```json のコードブロックで返してもらう
// （チャットのコピーのボタンでそのまま取れる）。分類と選んだ選択肢の英語の名前を、訳の手がかりに添える
function enRequest() {
  const items = englishItems(formRecord()).filter(([, , ja]) => ja);
  if (!items.length) throw new Error('訳す日本語がありません（タイトルなどを先に入れてください）');
  const chosen = fieldsFor(sources).filter((f) => f.type !== 'text').map((f) => {
    const names = [].concat(details[f.key] ?? []).map((v) => f.options_en[f.options.indexOf(v)]).filter(Boolean);
    return names.length ? `${f.label_en}: ${names.join(', ')}` : null;
  }).filter(Boolean);
  const context = [sources.map((k) => defs.sources[k]?.label_en).filter(Boolean).join(', '), ...chosen];
  return [
    'フィールド録音を地図から探して聴けるサイトの、英語のページに載せる文です。次の JSON の値を英語にしてください。',
    '',
    '- 元の文に無いことは足さない。長さと調子は元に合わせる',
    '- 地名・生きもの・行事・団体などの名前は、英語で通っている名前があればそれを使い、無ければローマ字で書く',
    '- 答えは、同じキーのまま値を英語にした JSON だけを ```json のコードブロックに入れて返す（説明は付けない）',
    '',
    `録音の分類と様子：${context.join(' / ')}`,
    'キーの意味：',
    ...items.map(([key, label]) => `- ${key}：${label}`),
    '',
    JSON.stringify(Object.fromEntries(items.map(([key, , ja]) => [key, ja])), null, 2),
  ].join('\n');
}

$('#en-copy').addEventListener('click', async () => {
  const box = $('#en-prompt');
  let text;
  try {
    text = enRequest();
  } catch (e) {
    enResult(e.message, true);
    return;
  }
  try {
    await navigator.clipboard.writeText(text);
    box.hidden = true;
    enResult('英訳を頼む文をコピーしました。Claude などに貼り、返ってきた JSON を「英訳を貼る」に貼ってください');
  } catch {
    // コピーできないとき（ブラウザが断ったとき）は、文を出して自分で選んでもらう
    box.value = text;
    box.hidden = false;
    box.select();
    enResult('コピーできませんでした。下の文を選んでコピーしてください', true);
  }
});

// 返ってきた JSON を読む。コードブロックや前後の文が付いていても、最初の { から最後の } までを読む
function readEnglish(text) {
  const from = text.indexOf('{');
  const to = text.lastIndexOf('}');
  if (from < 0 || to < from) throw new Error('JSON が見つかりません（{ から } までを貼ってください）');
  let v;
  try {
    v = JSON.parse(text.slice(from, to + 1));
  } catch {
    throw new Error('JSON として読めません。返ってきた答えをそのまま貼ってください');
  }
  if (!v || typeof v !== 'object' || Array.isArray(v)) throw new Error('JSON のオブジェクト（{ … }）を貼ってください');
  return v;
}

// 英訳を英語の欄に入れ、入れた項目の名前を返す。出していない項目のキーと、文字でない値は使わない
function fillEnglish(v) {
  const filled = [];
  const take = (key, label, set) => {
    if (typeof v[key] !== 'string' || !v[key].trim()) return;
    set(v[key].trim());
    filled.push(label);
  };
  take('title', 'タイトル', (t) => { inputs.title_en.value = t; });
  take('place', '場所の名前', (t) => { inputs.place_en.value = t; });
  take('note', 'メモ', (t) => { inputs.note_en.value = t; });
  for (const f of translatedFor(sources)) take(f.key, f.label, (t) => { enDetails[f.key] = t; });
  renderEnFields();
  return filled;
}

$('#en-paste').addEventListener('input', (e) => {
  const text = e.target.value.trim();
  if (!text) {
    enResult('');
    return;
  }
  try {
    const filled = fillEnglish(readEnglish(text));
    if (!filled.length) throw new Error('入れられる項目がありません（キーは title・place・note などのまま返してもらってください）');
    enResult(`入れました：${filled.join('、')}。確かめて直し、保存してください`);
  } catch (err) {
    enResult(err.message, true);
  }
});

// ---- タグ（1 つずつ入れる。前に使ったタグを候補に出し、同じタグは前の書き方にそろえる） ----

const TAG_MAX = 40; // records::TAG_MAX と同じ
const TAGS_MAX = 20; // records::TAGS_MAX と同じ
const tagInput = $('#tag-input');
let tags = []; // 付けるタグ
let suggestions = []; // 出している候補 { tag, count }
let active = -1; // 矢印で選んでいる候補

// 全角半角をそろえ、頭の # を外し、続くスペースを 1 つにする（スペースはタグの中に残す：「dawn chorus」）
const cleanTag = (t) => t.normalize('NFKC').replace(/^[#\s]+/, '').trim().split(/\s+/).join(' ');

// 前に使ったタグ。重なりを見る形（fold：大文字小文字、カタカナとひらがなを区別しない）ごとに、
// いちばん多く使った書き方と、使った録音の数
function pastTags() {
  const byKey = new Map();
  for (const r of items) {
    for (const t of r.tags) {
      const k = fold(t);
      const e = byKey.get(k) || { spellings: new Map(), count: 0 };
      e.count += 1;
      e.spellings.set(t, (e.spellings.get(t) || 0) + 1);
      byKey.set(k, e);
    }
  }
  const out = new Map();
  for (const [k, e] of byKey) {
    const [tag] = [...e.spellings].sort((a, b) => b[1] - a[1])[0];
    out.set(k, { tag, count: e.count });
  }
  return out;
}

// タグを 1 つ足す。前に使ったタグと同じなら、その書き方にする。だめなら理由を返す
function addTag(text) {
  const t = cleanTag(text);
  if (!t) return '';
  const k = fold(t);
  if (tags.some((x) => fold(x) === k)) return ''; // もう付いている
  if (tags.length >= TAGS_MAX) return `タグは ${TAGS_MAX} 個までです`;
  const tag = pastTags().get(k)?.tag || t;
  if ([...tag].length > TAG_MAX) return `タグは 1 つ ${TAG_MAX} 文字までです`;
  tags.push(tag);
  renderTags();
  return '';
}

function renderTags() {
  for (const c of $('#tag-box').querySelectorAll('.tag-chip')) c.remove();
  tagInput.before(...tags.map((t, i) => el('span', { class: 'tag-chip' }, t,
    el('button', {
      type: 'button', title: '外す', 'aria-label': `${t} を外す`,
      onclick: () => { tags.splice(i, 1); renderTags(); tagInput.focus(); },
    }, '×'))));
}

// 候補：入れかけの文字で始まるもの、次に含むもの。それぞれ使った数の多い順に 8 つまで。空なら多い順
function showSuggestions() {
  const q = fold(cleanTag(tagInput.value));
  const have = new Set(tags.map(fold));
  const rank = (k) => (k.startsWith(q) ? 0 : k.includes(q) ? 1 : 2);
  suggestions = [...pastTags()]
    .filter(([k]) => !have.has(k) && rank(k) < 2)
    .sort(([ka, a], [kb, b]) => rank(ka) - rank(kb) || b.count - a.count)
    .slice(0, 8)
    .map(([, e]) => e);
  active = -1;
  renderSuggestions();
}

function renderSuggestions() {
  const list = $('#tag-suggest');
  const open = suggestions.length > 0 && document.activeElement === tagInput;
  list.hidden = !open;
  tagInput.setAttribute('aria-expanded', String(open));
  list.replaceChildren(...suggestions.map((e, i) => el('li', {
    id: `tag-opt-${i}`, role: 'option', class: i === active ? 'on' : null, 'aria-selected': String(i === active),
    // 押しても入力欄から外れないように（外れると候補が閉じる）
    onmousedown: (ev) => { ev.preventDefault(); pickTag(e.tag); },
  }, e.tag, el('span', { class: 'n' }, String(e.count)))));
  if (active >= 0) tagInput.setAttribute('aria-activedescendant', `tag-opt-${active}`);
  else tagInput.removeAttribute('aria-activedescendant');
}

function pickTag(text) {
  const err = addTag(text);
  if (err) showFieldError($('#tag-box'), err, { scroll: false });
  else tagInput.value = '';
  showSuggestions();
}

// カンマ（、，も）で確定する。変換中は待ち、確定したときに見る
function splitTyped() {
  const parts = tagInput.value.split(/[,、，]/);
  const rest = parts.pop();
  let i = 0;
  for (; i < parts.length; i++) {
    const err = addTag(parts[i]);
    if (err) { showFieldError($('#tag-box'), err, { scroll: false }); break; }
  }
  if (parts.length) tagInput.value = [...parts.slice(i), rest].join(',');
  showSuggestions();
}

tagInput.addEventListener('input', (e) => { if (!e.isComposing) splitTyped(); });
tagInput.addEventListener('compositionend', splitTyped);
tagInput.addEventListener('focus', showSuggestions);
tagInput.addEventListener('blur', renderSuggestions);
tagInput.addEventListener('keydown', (e) => {
  if (e.isComposing || e.keyCode === 229) return; // 変換中の Enter は変換の確定
  const n = suggestions.length;
  if ((e.key === 'ArrowDown' || e.key === 'ArrowUp') && n) {
    e.preventDefault();
    active = e.key === 'ArrowDown' ? (active + 1) % n : (active <= 0 ? n - 1 : active - 1);
    renderSuggestions();
  } else if (e.key === 'Enter') {
    e.preventDefault(); // フォームを送らない
    pickTag(suggestions[active]?.tag ?? tagInput.value);
  } else if (e.key === 'Escape' && n) {
    suggestions = [];
    active = -1; // 閉じた候補を Enter で選ばないように
    renderSuggestions();
  } else if (e.key === 'Backspace' && tagInput.value === '' && tags.length) {
    tags.pop();
    renderTags();
    showSuggestions();
  }
});
$('#tag-box').addEventListener('click', (e) => { if (e.target === e.currentTarget) tagInput.focus(); });

// ---- 場所 ----

const validPoint = (lat, lon) => Number.isFinite(lat) && Number.isFinite(lon)
  && Math.abs(lat) <= 90 && Math.abs(lon) <= 180;

// 保存した位置は直せるが消せない（records::apply_patch）ので、位置のある録音では「位置を消す」を出さない
function showPoint() {
  $('#point').textContent = point ? `${point.lat}, ${point.lon}` : '位置はまだ決めていません';
  $('#clear-point').hidden = !point || (editing && editingRec?.lat != null);
}

function setPoint(lat, lon, { fly = false, zoom = 11 } = {}) {
  if (!validPoint(lat, lon)) return;
  point = { lat: Math.round(lat * 1e6) / 1e6, lon: Math.round(lon * 1e6) / 1e6 };
  showPoint();
  if (!map) return;
  if (!marker) {
    marker = new maplibregl.Marker({ draggable: true }).setLngLat([point.lon, point.lat]).addTo(map);
    marker.on('dragend', () => { const p = marker.getLngLat(); setPoint(p.lat, p.lng); });
  } else {
    marker.setLngLat([point.lon, point.lat]);
  }
  if (fly) map.flyTo({ center: [point.lon, point.lat], zoom: Math.max(map.getZoom(), zoom) });
}

function clearPoint() {
  point = null;
  showPoint();
  marker?.remove();
  marker = null;
}

// 地名は日本語の名前があればそれを、無ければ元の表示を出す
function japaneseLabels() {
  for (const layer of map.getStyle().layers) {
    const field = layer.layout?.['text-field'];
    if (field && JSON.stringify(field).includes('"name')) {
      map.setLayoutProperty(layer.id, 'text-field', ['coalesce', ['get', 'name:ja'], field]);
    }
  }
}

function initMap() {
  map = new maplibregl.Map({
    container: 'pick-map', style: STYLE, center: [120, 25], zoom: 1.5,
    attributionControl: { compact: true },
  });
  map.addControl(new maplibregl.NavigationControl({ showCompass: false }));
  map.on('style.load', japaneseLabels);
  map.on('click', (e) => setPoint(e.lngLat.lat, e.lngLat.lng));
}

// ---- 場所を名前で探す ----
// ブラウザから直接 Nominatim（OpenStreetMap）に聞き、見つからないかつながらなければ Photon に聞く。
// Nominatim の規約：1 秒に 1 回まで、打つそばからの検索は禁止、出典を出す
// https://operations.osmfoundation.org/policies/nominatim/

const FIND_MAX = 5;
const FIND_GAP = 1100; // Nominatim に続けて聞くときにあける時間（ms）
const FIND_TIMEOUT = 10000;
const NEAR_ZOOM = 5; // 地図をこれ以上に拡大していれば、見えている範囲を優先する
const NEAR_MIN = 0.2; // その範囲は、中心から上下左右に少なくともこの度数（約 20km）。候補を選んだ直後の拡大した地図では狭すぎる
const foundCache = new Map(); // 言葉と範囲 → 候補 [{ name, detail, lat, lon }]
let finding = null; // 今の検索の AbortController
let nextAsk = 0; // 次に Nominatim に聞いてよい時刻
let foundName = null; // 選んだ候補から「場所の名前」に入れた名前

const distinct = (name, parts) => [...new Set(parts.filter((p) => p && p !== name))].join(', ');

async function getJson(url, signal) {
  const res = await fetch(url, { signal });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  return res.json();
}

async function askNominatim(q, near, signal) {
  await new Promise((done) => { setTimeout(done, Math.max(0, nextAsk - Date.now())); });
  signal.throwIfAborted(); // 待つ間に捨てた検索は送らない（送る検索はいつも 1 つなので、間隔は送る直前に数える）
  nextAsk = Date.now() + FIND_GAP;
  const params = new URLSearchParams({
    q, format: 'jsonv2', addressdetails: 1, limit: FIND_MAX, 'accept-language': 'ja,en',
  });
  if (near) params.set('viewbox', near.box.join());
  const list = await getJson(`https://nominatim.openstreetmap.org/search?${params}`, signal);
  return list.map((r) => {
    const a = r.address || {};
    const name = r.name || r.display_name.split(',')[0];
    return {
      name, lat: Number(r.lat), lon: Number(r.lon),
      detail: distinct(name, [a.suburb, a.city || a.town || a.village || a.municipality || a.county,
        a.province || a.state, a.country]),
    };
  });
}

async function askPhoton(q, near, signal) {
  const params = new URLSearchParams({ q, limit: FIND_MAX });
  if (near) { params.set('lat', near.lat); params.set('lon', near.lon); }
  const { features } = await getJson(`https://photon.komoot.io/api/?${params}`, signal);
  return features.map(({ properties: p, geometry }) => {
    const name = p.name || [p.street, p.housenumber].filter(Boolean).join(' ') || p.city || q;
    const [lon, lat] = geometry.coordinates;
    return { name, lat, lon, detail: distinct(name, [p.district, p.city || p.county, p.state, p.country]) };
  });
}

// 地図を拡大していれば、見えている範囲（狭ければ NEAR_MIN まで広げる。小数 2 桁）。世界全体を見ているときは null
function nearMap() {
  if (!map || map.getZoom() < NEAR_ZOOM) return null;
  const b = map.getBounds();
  const c = map.getCenter().wrap();
  const r = (n) => Math.round(n * 100) / 100;
  const x = Math.max((b.getEast() - b.getWest()) / 2, NEAR_MIN);
  const y = Math.max((b.getNorth() - b.getSouth()) / 2, NEAR_MIN);
  return { box: [c.lng - x, c.lat + y, c.lng + x, c.lat - y].map(r), lat: r(c.lat), lon: r(c.lng) };
}

async function findPlaces(q, near, signal) {
  const key = JSON.stringify([q, near?.box]);
  if (foundCache.has(key)) return foundCache.get(key);
  let list = [];
  let failed = null;
  for (const ask of [askNominatim, askPhoton]) {
    try {
      const limit = AbortSignal.any([signal, AbortSignal.timeout(FIND_TIMEOUT)]);
      list = (await ask(q, near, limit)).filter((r) => validPoint(r.lat, r.lon));
    } catch (e) {
      if (signal.aborted) throw e;
      failed = e;
    }
    if (list.length) break;
  }
  if (!list.length && failed) throw failed; // 片方でも聞けなかったら「無い」とは言わない
  if (!failed) foundCache.set(key, list); // 一時的につながらなかったときの答えは使い回さない
  return list;
}

function closeFound(text = '') {
  finding?.abort();
  finding = null;
  $('#found').hidden = true;
  $('#found-list').replaceChildren();
  $('#find-state').textContent = text;
}

function pickFound(r) {
  closeFound();
  setPoint(r.lat, r.lon, { fly: true, zoom: 15 });
  // 手で入れた名前は変えない（前に選んだ候補の名前のままなら入れ替える）
  if (!inputs.place.value.trim() || inputs.place.value === foundName) {
    foundName = r.name.slice(0, inputs.place.maxLength);
    inputs.place.value = foundName;
    showEnState();
  }
  $('#point').focus({ preventScroll: true }); // 押したボタンは消えるので、決まった位置へ移す
}

// 「35.0116, 135.7681」の形（Google マップでコピーできる形）なら位置に入れて true。範囲の外なら誤りを出す
function takeCoords() {
  const m = inputs.find.value.normalize('NFKC')
    .match(/^\s*\(?\s*(-?\d+(?:\.\d+)?)\s*[,、\s]\s*(-?\d+(?:\.\d+)?)\s*\)?\s*$/);
  if (!m) return false;
  closeFound();
  const [lat, lon] = [parseFloat(m[1]), parseFloat(m[2])];
  if (validPoint(lat, lon)) {
    inputs.find.value = ''; // 決まった位置は地図の下に出る
    setPoint(lat, lon, { fly: true });
  } else {
    showFieldError(inputs.find, '位置は「緯度, 経度」の順で入れてください（例：35.0116, 135.7681）', { scroll: false });
  }
  return true;
}

async function find() {
  if (takeCoords()) return;
  const q = inputs.find.value.trim();
  closeFound();
  if (!q) return;
  const mine = new AbortController();
  finding = mine;
  $('#find-state').textContent = '探しています…';
  const near = nearMap();
  try {
    const list = await findPlaces(q, near, mine.signal);
    if (finding !== mine) return; // 待つ間に、別の検索をしたか、別の録音に移った
    const wider = near ? '今の地図の周りを優先しています。ほかの地域は、地図を縮小して探してください' : '';
    if (!list.length) {
      closeFound('見つかりません。別の書き方（正式な名前、現地の言葉、英語）で探すか、地図を押してください');
      return;
    }
    $('#found-list').replaceChildren(...list.map((r) => el('li', {},
      el('button', { type: 'button', onclick: () => pickFound(r) }, el('span', {}, r.name), el('small', {}, r.detail)))));
    $('#found').hidden = false;
    $('#find-state').textContent = `${list.length} 件見つかりました。${wider}`;
  } catch {
    if (finding === mine) closeFound('検索できませんでした。時間をおいて探し直すか、地図を押してください');
  }
}

$('#find-go').addEventListener('click', find);
inputs.find.addEventListener('keydown', (e) => {
  if (e.key !== 'Enter' || e.isComposing || e.keyCode === 229) return; // 変換中の Enter は変換の確定
  e.preventDefault(); // フォームを送らない
  if (!e.repeat) find();
});
inputs.find.addEventListener('change', takeCoords); // 貼っただけで「探す」を押さなくても位置に入る
$('#clear-point').addEventListener('click', () => { clearPoint(); $('#point').focus({ preventScroll: true }); });

$('#photo-pos').addEventListener('click', () => {
  const gps = photos.find((p) => p.gps)?.gps;
  if (gps) setPoint(gps.lat, gps.lon, { fly: true });
});

$('#here').addEventListener('click', () => {
  if (!navigator.geolocation) { message('このブラウザでは現在地が取れません', true); return; }
  navigator.geolocation.getCurrentPosition(
    (p) => setPoint(p.coords.latitude, p.coords.longitude, { fly: true }),
    (err) => message(`現在地が取れません：${err.message}`, true),
    { enableHighAccuracy: true, timeout: 15000 },
  );
});

// ---- 写真の位置（EXIF の GPS）。JPEG と HEIC から読む ----

const fourcc = (v, o) => String.fromCharCode(v.getUint8(o), v.getUint8(o + 1), v.getUint8(o + 2), v.getUint8(o + 3));

// JPEG：APP1 の "Exif\0\0" の後ろが TIFF
function jpegExif(v) {
  let o = 2;
  while (o + 4 <= v.byteLength) {
    const marker = v.getUint16(o);
    if ((marker & 0xff00) !== 0xff00 || marker === 0xffda) return null; // 画像の本体まで来たら無い
    if (marker === 0xffe1 && o + 10 <= v.byteLength && fourcc(v, o + 4) === 'Exif') return { view: v, start: o + 10 };
    o += 2 + v.getUint16(o + 2);
  }
  return null;
}

// ISOBMFF（HEIC）の箱を並べる：{ type, start（中身の先頭）, end }
function boxes(v, from, to) {
  const out = [];
  let o = from;
  while (o + 8 <= to) {
    let size = v.getUint32(o);
    let head = 8;
    if (size === 1) { size = Number(v.getBigUint64(o + 8)); head = 16; } else if (size === 0) size = to - o;
    if (size < head) break;
    out.push({ type: fourcc(v, o + 4), start: o + head, end: Math.min(o + size, to) });
    o += size;
  }
  return out;
}

// HEIC：meta の iinf で Exif の項目を探し、iloc でファイルの中の位置を引く
async function heifExif(file, v) {
  const meta = boxes(v, 0, v.byteLength).find((b) => b.type === 'meta');
  if (!meta) return null;
  const inner = boxes(v, meta.start + 4, meta.end); // meta は version と flags の 4 バイトで始まる
  const iinf = inner.find((b) => b.type === 'iinf');
  const iloc = inner.find((b) => b.type === 'iloc');
  if (!iinf || !iloc) return null;
  let id = null;
  for (const infe of boxes(v, iinf.start + (v.getUint8(iinf.start) === 0 ? 6 : 8), iinf.end)) {
    const ver = v.getUint8(infe.start);
    if (infe.type !== 'infe' || ver < 2) continue;
    const idSize = ver === 2 ? 2 : 4;
    if (fourcc(v, infe.start + 4 + idSize + 2) === 'Exif') {
      id = ver === 2 ? v.getUint16(infe.start + 4) : v.getUint32(infe.start + 4);
      break;
    }
  }
  if (id == null) return null;
  const ver = v.getUint8(iloc.start);
  const num = (at, n) => (n === 0 ? 0 : n === 4 ? v.getUint32(at) : n === 8 ? Number(v.getBigUint64(at)) : NaN);
  let p = iloc.start + 4;
  const sizes = v.getUint16(p);
  p += 2;
  const [offSize, lenSize, baseSize] = [sizes >> 12, (sizes >> 8) & 15, (sizes >> 4) & 15];
  const idxSize = ver === 1 || ver === 2 ? sizes & 15 : 0;
  const idSize = ver < 2 ? 2 : 4;
  const count = idSize === 2 ? v.getUint16(p) : v.getUint32(p);
  p += idSize;
  for (let i = 0; i < count; i++) {
    const itemId = idSize === 2 ? v.getUint16(p) : v.getUint32(p);
    p += idSize;
    let method = 0;
    if (ver === 1 || ver === 2) { method = v.getUint16(p) & 15; p += 2; }
    p += 2; // data_reference_index
    const base = num(p, baseSize);
    p += baseSize;
    const extents = v.getUint16(p);
    p += 2;
    let first = null;
    for (let e = 0; e < extents; e++) {
      p += idxSize;
      const off = num(p, offSize);
      const len = num(p + offSize, lenSize);
      p += offSize + lenSize;
      if (e === 0) first = { off: base + off, len };
    }
    if (itemId !== id) continue;
    // ファイルの中の位置で持っているもの（method 0）だけ読む
    if (method !== 0 || !first || !Number.isFinite(first.off) || !Number.isFinite(first.len)) return null;
    const end = first.len ? first.off + Math.min(first.len, 1 << 20) : file.size;
    const data = new DataView(await file.slice(first.off, end).arrayBuffer());
    return { view: data, start: 4 + data.getUint32(0) }; // 先頭 4 バイトは TIFF までの長さ
  }
  return null;
}

// TIFF の IFD0 から、GPS の IFD の緯度・経度（度・分・秒の分数）と、Exif の IFD の撮った日（DateTimeOriginal）を読む。
// 片方が読めなくても、もう片方は返す
function exifFromTiff(v, t) {
  const order = v.getUint16(t);
  if (order !== 0x4949 && order !== 0x4d4d) return { gps: null, date: null };
  const le = order === 0x4949;
  const u16 = (o) => v.getUint16(t + o, le);
  const u32 = (o) => v.getUint32(t + o, le);
  const entry = (ifd, tag) => {
    const n = u16(ifd);
    for (let i = 0; i < n; i++) if (u16(ifd + 2 + i * 12) === tag) return ifd + 2 + i * 12;
    return null;
  };
  const attempt = (f) => { try { return f(); } catch { return null; } };
  const ifd0 = u32(4);
  const gps = attempt(() => {
    const gpsEntry = entry(ifd0, 0x8825);
    if (gpsEntry == null) return null;
    const ifd = u32(gpsEntry + 8);
    const ref = (tag) => { const e = entry(ifd, tag); return e == null ? '' : String.fromCharCode(v.getUint8(t + e + 8)); };
    const degrees = (tag) => {
      const e = entry(ifd, tag);
      if (e == null) return NaN;
      const at = u32(e + 8);
      const part = (k) => u32(at + k * 8) / u32(at + k * 8 + 4);
      return part(0) + part(1) / 60 + part(2) / 3600;
    };
    const lat = degrees(2) * (ref(1) === 'S' ? -1 : 1);
    const lon = degrees(4) * (ref(3) === 'W' ? -1 : 1);
    return validPoint(lat, lon) && !(lat === 0 && lon === 0) ? { lat, lon } : null;
  });
  const date = attempt(() => {
    const exifEntry = entry(ifd0, 0x8769);
    if (exifEntry == null) return null;
    const e = entry(u32(exifEntry + 8), 0x9003); // 「YYYY:MM:DD HH:MM:SS」（20 バイトなので、値は別の場所にある）
    if (e == null || u32(e + 4) < 11) return null;
    const at = u32(e + 8);
    const text = Array.from({ length: 10 }, (_, k) => String.fromCharCode(v.getUint8(t + at + k))).join('');
    const d = text.replace(/^(\d{4}):(\d{2}):(\d{2})$/, '$1-$2-$3');
    return validDate(d) ? d : null;
  });
  return { gps, date };
}

// 写真の位置と撮った日。読めないものは無いとして扱う
async function readExif(file) {
  try {
    const head = new DataView(await file.slice(0, 256 * 1024).arrayBuffer());
    let tiff = null;
    if (head.byteLength > 4 && head.getUint16(0) === 0xffd8) tiff = jpegExif(head);
    else if (head.byteLength > 12 && fourcc(head, 4) === 'ftyp') tiff = await heifExif(file, head);
    return tiff ? exifFromTiff(tiff.view, tiff.start) : { gps: null, date: null };
  } catch {
    return { gps: null, date: null };
  }
}

// 写真に位置があれば「写真の位置」を出し、まだ位置が無ければそこを入れる
function usePhotoGps({ added }) {
  const gps = photos.find((p) => p.gps)?.gps;
  $('#photo-pos').hidden = !gps;
  if (!added || point) return;
  if (gps) {
    setPoint(gps.lat, gps.lon, { fly: true });
    message('写真の位置を入れました（地図で直せます）');
  } else {
    message('写真に位置情報がありませんでした。iPhone では、写真を選ぶ画面の「オプション」で位置情報をオンにします', false, true);
  }
}

// ---- 写真（ブラウザで縮小する） ----

// 長い辺を edge 以下に縮める（切らない）
function shrink(bitmap, edge, quality) {
  const scale = Math.min(1, edge / Math.max(bitmap.width, bitmap.height));
  return draw(bitmap, { x: 0, y: 0, w: bitmap.width, h: bitmap.height }, scale, quality);
}

// サムネイル：形を SMALL_RATIO の範囲に収めるよう真ん中で切り、高さ SMALL_H に縮める
// （元が小さければ、切るだけで大きくはしない）
function thumbnail(bitmap, quality) {
  const [lo, hi] = SMALL_RATIO;
  const ratio = Math.min(hi, Math.max(lo, bitmap.width / bitmap.height));
  const sw = Math.min(bitmap.width, bitmap.height * ratio);
  const sh = sw / ratio;
  const src = { x: (bitmap.width - sw) / 2, y: (bitmap.height - sh) / 2, w: sw, h: sh };
  return draw(bitmap, src, Math.min(1, SMALL_H / sh), quality);
}

// 元の src の範囲を scale 倍にして JPEG にする
async function draw(bitmap, src, scale, quality) {
  const w = Math.max(1, Math.round(src.w * scale));
  const h = Math.max(1, Math.round(src.h * scale));
  const canvas = document.createElement('canvas');
  canvas.width = w;
  canvas.height = h;
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = '#fff'; // 透明な部分を白に
  ctx.fillRect(0, 0, w, h);
  ctx.imageSmoothingQuality = 'high';
  ctx.drawImage(bitmap, src.x, src.y, src.w, src.h, 0, 0, w, h);
  const blob = await new Promise((ok, ng) => {
    canvas.toBlob((b) => (b ? ok(b) : ng(new Error('JPEG にできません'))), 'image/jpeg', quality);
  });
  return { blob, w, h };
}

async function preparePhoto(file) {
  let bitmap;
  try {
    // 向き（EXIF）は読むときに直る。縮小版には EXIF（位置や機種）が入らない
    bitmap = await createImageBitmap(file);
  } catch {
    throw new Error(`${file.name} はこのブラウザで読めません（HEIC なら Safari で開いてください）`);
  }
  try {
    const large = await shrink(bitmap, LARGE, 0.82);
    const small = await thumbnail(bitmap, 0.75);
    return { file, large, small, url: URL.createObjectURL(small.blob) };
  } finally {
    bitmap.close();
  }
}

// 「編集」のときに、もう登録してある写真（「×」で、確かめてからすぐ消す）
const savedPhotos = () => (editing && editingRec?.photos) || [];

function renderPreviews() {
  const saved = savedPhotos().map((p) => el('figure', { class: 'saved' },
    el('img', { src: p.thumb, alt: '' }),
    el('button', {
      type: 'button', title: '消す', 'aria-label': '登録したこの写真を消す',
      disabled: busy, onclick: () => deleteSavedPhoto(p),
    }, '×'),
  ));
  $('#previews').replaceChildren(...saved, ...photos.map((p, i) => el('figure', { class: 'new' },
    el('img', { src: p.url, alt: '' }),
    el('button', {
      type: 'button', title: '外す', 'aria-label': 'この写真を外す',
      disabled: busy, // 送っている間は外せない（送る写真と ID の並びがずれる）
      onclick: () => {
        URL.revokeObjectURL(p.url);
        photos.splice(i, 1);
        renderPreviews();
        usePhotoGps({ added: false });
      },
    }, '×'),
  )));
}

// 登録した写真を 1 枚消す。「情報を保存」を待たずに消し、入れかけの値とまだ送っていない写真には触らない
async function deleteSavedPhoto(p) {
  const r = editingRec;
  if (busy || !r) return;
  if (!confirm('この写真を消しますか？\n公開から外れます。原本はサーバーに残ります。')) return;
  try {
    setBusy(true);
    const view = await api(`recordings/${r.id}/photos/${p.position}`, { method: 'DELETE' });
    // ほかで rev が変わっていたら、写真だけを替えて rev は古いまま残す（公開をやめるときと同じ）
    if (editing === r.id) showEditState(view.rev === r.rev ? view : { ...r, photos: view.photos });
    message('写真を消しました（Cloudflare のキャッシュに残った分は、しばらく見えることがあります）');
    await refresh();
  } catch (e) {
    message(e.message, true);
    // サーバーでは消えていることがある（応答が途中で切れた、ほかの画面で先に消した）ので、写真を読み直す
    try {
      await refresh();
      const x = items.find((i) => i.id === r.id);
      if (x && editing === r.id) showEditState(x.rev === r.rev ? x : { ...r, photos: x.photos });
    } catch { /* 読み直せなければ、上の知らせだけを出す */ }
  } finally {
    setBusy(false);
  }
}

inputs.photos.addEventListener('change', async () => {
  const files = [...inputs.photos.files];
  inputs.photos.value = '';
  const gen = formGen;
  // 読み始める前に枠を取る。続けて選ぶと前の分の縮小がまだ進んでいるので、それも数える
  const room = Math.max(0, PHOTOS_MAX - savedPhotos().length - photos.length - preparing);
  const take = files.slice(0, room);
  if (take.length < files.length) showFieldError($('#files .files'), `写真は合わせて ${PHOTOS_MAX} 枚までです`, { scroll: false });
  preparing += take.length;
  let added = false;
  for (const f of take) {
    try {
      const { gps, date } = await readExif(f);
      const ready = await preparePhoto(f);
      // 読んでいる間にフォームを空にした（やめた・消した）なら、捨てる
      if (gen !== formGen) { URL.revokeObjectURL(ready.url); continue; }
      photos.push({ ...ready, gps });
      prefillDate(date, 'photo');
      added = true;
      renderPreviews();
    } catch (e) {
      if (gen === formGen) showFieldError($('#files .files'), e.message, { scroll: false });
    } finally {
      if (gen === formGen) preparing -= 1;
    }
  }
  if (added && gen === formGen) usePhotoGps({ added });
});

// ---- アップロード（分割して送り、切れたら続きから） ----

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const uploaded = new WeakMap(); // Blob → アップロード ID（登録に失敗しても送り直さない）

async function uploadBlob(blob, onProgress) {
  let id = uploaded.get(blob);
  let offset = 0;
  if (id) {
    offset = (await api(`uploads/${id}`)).size;
  } else {
    id = crypto.randomUUID();
    uploaded.set(blob, id);
  }
  let failures = 0;
  while (offset < blob.size) {
    const end = Math.min(offset + CHUNK, blob.size);
    try {
      const res = await fetch(`api/uploads/${id}?offset=${offset}`, {
        method: 'PUT', body: blob.slice(offset, end), credentials: 'same-origin', redirect: 'manual',
      });
      if (loginExpired(res)) throw Object.assign(new Error('ログインが切れました。ページを読み込み直してください'), { fatal: true });
      if (res.status === 413) throw Object.assign(new Error('ファイルが大きすぎます'), { fatal: true });
      if (!res.ok && res.status !== 409) throw new Error(`アップロードに失敗しました（${res.status}）`);
      offset = (await res.json()).size; // 409 のときも、届いている大きさが返る
      failures = 0;
    } catch (e) {
      if (e.fatal || ++failures > 8) throw e;
      await sleep(Math.min(30000, 1000 * 2 ** failures));
      // どこまで届いたかを聞き直して続ける
      try { offset = (await api(`uploads/${id}`)).size; } catch { /* 次の試しで聞き直す */ }
    }
    onProgress(offset);
  }
  return id;
}

function showProgress(ratio) {
  const p = $('#progress');
  p.hidden = false;
  p.value = ratio;
  message(`アップロード中… ${Math.floor(ratio * 100)}%`, false, true);
}

// 順に送り、アップロード ID の並びを返す
async function uploadAll(blobs) {
  const total = blobs.reduce((s, b) => s + b.size, 0);
  let done = 0;
  const ids = [];
  for (const b of blobs) {
    ids.push(await uploadBlob(b, (n) => showProgress((done + n) / total)));
    done += b.size;
  }
  return ids;
}

// 送る写真 1 枚につき 3 つ（原本・大・小）。ids は uploadAll の先頭から同じ並び。
// 送り始めたときの写真の並び（list）で作る。送っている間に欄が変わっても、ずれない
const photoBlobs = (list) => list.flatMap((p) => [p.file, p.large.blob, p.small.blob]);
const photoRefs = (list, ids) => list.map((p, i) => ({
  original: { upload: ids[i * 3], name: p.file.name },
  large: { upload: ids[i * 3 + 1] },
  small: { upload: ids[i * 3 + 2] },
  w: p.large.w,
  h: p.large.h,
}));

function clearPhotos() {
  for (const p of photos) URL.revokeObjectURL(p.url);
  photos = [];
}

// 登録できた写真を欄から外す
function forgetPhotos(sent) {
  for (const p of sent) URL.revokeObjectURL(p.url);
  photos = photos.filter((p) => !sent.includes(p));
}

// ---- フォーム ----

function collectMeta() {
  if (!sources.length) throw new FieldError('主な音を選んでください', $('#main-source'));
  const title = inputs.title.value.trim();
  if (!title) throw new FieldError('タイトルを入れてください', inputs.title);
  if (!inputs.recorded_on.value) throw new FieldError('録音日を入れてください', inputs.recorded_on);
  // 出している項目の、選択肢にある値だけを送る（外した分類の項目や、前の形の値は送らない）
  const d = {};
  for (const f of fieldsFor(sources)) {
    let v = details[f.key];
    if (f.type === 'multi') v = (Array.isArray(v) ? v : []).filter((x) => f.options.includes(x));
    else if (f.type === 'single') v = f.options.includes(v) ? v : null;
    else v = typeof v === 'string' ? v.trim() : '';
    if (v == null || v === '' || (Array.isArray(v) && v.length === 0)) continue;
    d[f.key] = v;
  }
  // 入れかけのタグも付ける（Enter を押し忘れても消えない）
  if (tagInput.value.trim()) {
    const err = addTag(tagInput.value);
    if (err) throw new FieldError(err, $('#tag-box'));
    tagInput.value = '';
  }
  const meta = {
    title, sources, details: d,
    tags, note: inputs.note.value, place: inputs.place.value.trim(),
    recorded_on: inputs.recorded_on.value,
    en: formEnglish(), // 出している項目の英語（編集では、これで全部を置き換える）
  };
  // 位置は後からでもよい（音声と位置がそろうと公開する）
  if (point) Object.assign(meta, { lat: point.lat, lon: point.lon });
  return meta;
}

function setBusy(on) {
  busy = on;
  for (const id of ['#submit', '#cancel', '#plan-save', '#master-upload', '#delete', '#retry', '#visibility-toggle']) {
    $(id).disabled = on;
  }
  // 送っている間は、送るファイルを変えさせない
  inputs.audio.disabled = on;
  inputs.photos.disabled = on;
  for (const b of $('#previews').querySelectorAll('button')) b.disabled = on;
  if (!on) $('#progress').hidden = true;
}

// ---- 編集の「情報」と「音」 ----

let tab = 'info';

function showTab(name) {
  tab = name;
  for (const b of document.querySelectorAll('#edit-tabs [role=tab]')) {
    const on = b.dataset.tab === name;
    b.setAttribute('aria-selected', String(on));
    b.tabIndex = on ? 0 : -1;
  }
  $('#tab-info').hidden = name !== 'info';
  $('#tab-sound').hidden = name !== 'sound';
  if (name === 'info') map?.resize(); // 隠れている間は地図の大きさが測れない
  syncSavebar();
}

for (const b of document.querySelectorAll('#edit-tabs [role=tab]')) {
  b.addEventListener('click', () => showTab(b.dataset.tab));
  // 左右の矢印でも替える（タブの並びの決まった動き）
  b.addEventListener('keydown', (e) => {
    if (e.key !== 'ArrowLeft' && e.key !== 'ArrowRight') return;
    const next = tab === 'info' ? 'sound' : 'info';
    showTab(next);
    $(`#tab-${next}-button`).focus();
  });
}

// 「情報」「音」をタブの中身として読み上げるのは、タブのある編集のときだけ
function setTabPanels(on) {
  for (const id of ['info', 'sound']) {
    const panel = $(`#tab-${id}`);
    if (on) {
      panel.setAttribute('role', 'tabpanel');
      panel.setAttribute('aria-labelledby', `tab-${id}-button`);
    } else {
      panel.removeAttribute('role');
      panel.removeAttribute('aria-labelledby');
    }
  }
}

// 下の帯に出す主のボタン：新しく足すは「アップロード」、編集の「情報」は「情報を保存」、
// 「音」は「保存してやり直す」（音声と位置がそろうまでは、音で保存するものが無いので帯ごと出さない）
function syncSavebar() {
  const sound = Boolean(editing) && tab === 'sound';
  const plan = sound && !$('#mastering').hidden;
  $('#submit').hidden = sound;
  $('#cancel').hidden = !editing || sound;
  $('#plan-save').hidden = !plan;
  $('#savebar-hint').hidden = !plan || !(editingRec && isPublic(editingRec));
  $('#savebar').hidden = sound && !plan;
}

// 知らせを、下に留めた保存の帯の上に出す（帯の高さは、幅と出しているものによって変わる）
new ResizeObserver(() => {
  document.body.style.setProperty('--savebar-h', `${$('#savebar').offsetHeight}px`);
}).observe($('#savebar'));

function resetForm() {
  editing = null;
  formGen += 1;
  preparing = 0; // 読んでいる途中の写真は、読み終えても捨てる（formGen で見分ける）
  form.reset();
  clearFieldErrors();
  sources = [];
  details = {};
  enDetails = {};
  for (const d of form.querySelectorAll('details.more')) d.open = false; // 前の録音で開いた欄を残さない
  $('#en-prompt').hidden = true;
  enResult('');
  tags = [];
  renderTags();
  clearPhotos();
  clearPoint();
  closeFound();
  foundName = null;
  $('#photo-pos').hidden = true;
  inputs.recorded_on.value = today();
  dateFrom = null;
  form.classList.remove('editing');
  setTabPanels(false);
  $('#new-head').hidden = false;
  $('#record-head').hidden = true;
  $('#edit-tabs').hidden = true;
  $('#danger-zone').hidden = true;
  $('#visibility').hidden = true;
  $('#audio-field').hidden = false;
  $('#files-title').textContent = 'ファイル';
  $('#photo-label').textContent = '写真を選ぶ';
  $('#files-hint').hidden = false;
  $('#waiting').hidden = true;
  $('#back').hidden = true;
  $('#see-public').hidden = true;
  $('#submit').textContent = 'アップロード';
  showAudioName();
  renderMastering(null);
  renderSources();
  renderFields();
  renderPreviews();
  showTab('info');
}

function startEdit(r) {
  resetForm();
  editing = r.id;
  sources = [...(r.sources || [])];
  details = structuredClone(r.details || {});
  inputs.title.value = r.title;
  inputs.recorded_on.value = r.recorded_on;
  inputs.place.value = r.place;
  tags = [...r.tags];
  renderTags();
  inputs.note.value = r.note;
  const en = r.en || {};
  inputs.title_en.value = en.title || '';
  inputs.place_en.value = en.place || '';
  inputs.note_en.value = en.note || '';
  enDetails = structuredClone(en);
  setPoint(r.lat, r.lon, { fly: true });
  form.classList.add('editing');
  setTabPanels(true);
  $('#new-head').hidden = true;
  $('#record-head').hidden = false;
  $('#edit-tabs').hidden = false;
  $('#danger-zone').hidden = false;
  $('#back').hidden = false;
  $('#photo-label').textContent = '＋ 写真を足す';
  $('#submit').textContent = '情報を保存';
  renderMastering(r);
  showEditState(r);
  renderSources();
  renderFields();
  showTab('info');
  window.scrollTo(0, 0);
}

// 編集の見出し：写真・タイトル・分類・状態・録音日・場所・長さ（保存した値。入れかけの値ではない）
function renderHead(r) {
  const thumb = r.photos[0]?.thumb;
  $('#head-photo').replaceChildren(thumb
    ? el('img', { src: thumb, alt: '' })
    : el('div', { class: 'noimg' }, '写真なし'));
  $('#form-title').textContent = r.title;
  $('#head-tags').replaceChildren(...sourceTags(r), ...statusBadges(r));
  $('#head-meta').replaceChildren(...[longDate(r.recorded_on), r.place, clock(r.duration)]
    .filter(Boolean).map((t) => el('span', {}, t)));
}

// 編集している録音の状態（見出し、待ちの表示、音声の欄、登録した写真、マスタリングの記録）を描き直す。
// 入れかけの値には触らない。保存の途中で、登録できた分を映すのにも使う
function showEditState(r) {
  renderRecord(r);
  $('#mastering').hidden = r.status === 'waiting';
  // 音声は無ければ足せる（差し替えは、消して足し直す）。写真は足せる
  $('#audio-field').hidden = Boolean(r.original);
  $('#files-title').textContent = r.original ? '写真' : '音声と写真';
  $('#files-hint').hidden = true;
  const wait = `${waitingFor(r)}：音声と位置がそろうと、マスタリングして公開します`;
  $('#waiting').hidden = r.status !== 'waiting';
  $('#waiting').textContent = wait;
  $('#sound-waiting').hidden = r.status !== 'waiting';
  $('#sound-waiting').textContent = wait;
  renderPreviews();
  syncSavebar();
}

// やめる：入れかけの値を捨てて、来た一覧へ戻る
$('#cancel').addEventListener('click', () => { resetForm(); message(''); go(`#/${lastList}`); });

form.addEventListener('submit', async (e) => {
  e.preventDefault();
  if (busy) return;
  clearFieldErrors();
  try {
    if (preparing) throw new Error('写真を読み込んでいます。終わってから押してください');
    const meta = collectMeta();
    const audio = inputs.audio.files[0];
    const sending = photos.slice(); // 送る写真（送り始めたときの並び）
    const id = editing;
    if (id) {
      // 情報の保存は「音」の欄を送らず、一覧へ戻る。直しかけの値があれば確かめる
      if (planEdited() && !confirm('「音」の変更は、まだ保存していません（「保存してやり直す」で保存します）。\n情報だけ保存しますか？')) return;
      const was = editingRec;
      setBusy(true);
      // 先にファイルを送り切ってから、情報 → 写真 → 音声の順に登録する。途中で失敗しても、
      // 登録できた写真と音声は欄から外し、登録済みとして出すので、もう一度押したときに同じものを足さない
      const ids = await uploadAll([...photoBlobs(sending), ...(audio ? [audio] : [])]);
      message('登録しています…', false, true);
      let view = await sendJson('PATCH', `recordings/${id}`, meta);
      showEditState(view);
      if (sending.length) {
        view = await sendJson('POST', `recordings/${id}/photos`, { photos: photoRefs(sending, ids) });
        forgetPhotos(sending);
        showEditState(view);
      }
      if (audio) {
        view = await sendJson('POST', `recordings/${id}/audio`, { upload: ids[ids.length - 1], name: audio.name });
        inputs.audio.value = '';
        showAudioName();
        showEditState(view);
      }
      resetForm();
      go(`#/${lastList}`);
      if (view.status === 'waiting') message(`保存しました（${waitingFor(view)}）`);
      else if (was?.status === 'waiting') message('保存しました。音声と位置がそろったので、マスタリングして公開します');
      else message('保存しました');
    } else {
      if (!audio && !sending.length) throw new FieldError('音声ファイルか写真を選んでください', $('#files .files'));
      setBusy(true);
      const ids = await uploadAll([...photoBlobs(sending), ...(audio ? [audio] : [])]);
      message('登録しています…', false, true);
      const view = await sendJson('POST', 'recordings', {
        ...meta,
        audio: audio ? { upload: ids[ids.length - 1], name: audio.name } : null,
        photos: photoRefs(sending, ids),
      });
      resetForm();
      message(view.status === 'waiting'
        ? `登録しました（${waitingFor(view)}）。音声と位置がそろうと、マスタリングして公開します`
        : 'アップロードしました。マスタリングが終わると公開されます');
    }
    await refresh();
  } catch (err) {
    if (err instanceof FieldError) showFieldError(err.target, err.message);
    else message(err.message, true);
  } finally {
    setBusy(false);
  }
});

window.addEventListener('beforeunload', (e) => {
  if (busy) e.preventDefault();
});

// ---- マスタリングの記録（サーバーが残した受領書を読むだけ） ----

const num = (x, unit, digits = 1) => (x == null ? '—' : `${Number(x).toFixed(digits)} ${unit}`);
const profileLabel = (key) => defs.profiles.find((p) => p.key === key)?.label || key;
const signed = (x) => (x == null ? '—' : `${x > 0 ? '+' : ''}${Number(x).toFixed(1)} dB`);
const secs = (x) => `${Number(x || 0).toFixed(2)} 秒`;

// 記録の行（「音」の「マスタリングの記録」の中身）。前の形の記録（ゲインだけ）は読まない
function recordLines(m) {
  if (!m || !m.output) return null;
  if (m.source === 'master') {
    return [
      el('p', {}, `仕上げ版（${m.master}）を、音に手を入れずに MP3 にした`,
        m.copied ? '（MP3 の音声をそのまま写した）' : '',
        `。出力 ${num(m.output.i, 'LUFS')}・ピーク ${num(m.output.tp, 'dBTP', 2)}`),
      ...(m.warnings || []).map((w) => el('p', { class: 'warn' }, w)),
    ];
  }
  const p = m.plan || {};
  const s = m.suggestion;
  const lines = [
    el('p', {},
      `入力 ${num(m.measured?.i, 'LUFS')}・ピーク ${num(m.measured?.tp, 'dBTP')} → `,
      `ゲイン ${signed(m.gain_db)}`,
      m.limit_db > 0 ? `（リミッターで約 ${num(m.limit_db, 'dB')} 削る）` : '（リミッターはほぼ効かない）',
      ` → 出力 ${num(m.output.i, 'LUFS')}・ピーク ${num(m.output.tp, 'dBTP', 2)}`,
      m.correction_db ? `（MP3 のはみ出しを ${signed(m.correction_db)} で直した）` : ''),
    el('p', {}, p.profile ? `型：${profileLabel(p.profile)}・` : '', `目標 ${num(p.target_lufs, 'LUFS')}・リミッターの上限 ${p.max_limit_db == null ? 'なし' : num(p.max_limit_db, 'dB')}・切った長さ：頭 ${secs(p.trim_start)}・終わり ${secs(p.trim_end)}`),
  ];
  if (s) {
    lines.push(el('p', { class: 'suggestion' },
      `切る候補：頭 ${s.trim_start == null ? 'なし' : secs(s.trim_start)}・終わり ${s.trim_end == null ? 'なし' : secs(s.trim_end)}。${s.note}`));
  }
  for (const w of m.warnings || []) lines.push(el('p', { class: 'warn' }, w));
  return lines;
}

// 記録の要約（たたんだ見出しの横に出す）
function recordSummary(m) {
  if (!m || !m.output) return ['まだ無い'];
  const head = m.source === 'master'
    ? `仕上げ版・出力 ${num(m.output.i, 'LUFS')}`
    : `ゲイン ${signed(m.gain_db)}・出力 ${num(m.output.i, 'LUFS')}`;
  return [head, m.warnings?.length ? el('span', { class: 'warn' }, '・警告あり') : ''];
}

// ---- マスタリングの上書き（「編集」のときだけ出す） ----

const OVERRIDES = ['trim_start', 'trim_end', 'target_lufs', 'max_limit_db'];

// 型の選択肢は定義から一度だけ作る。値 '' は「おすすめに従う」（型を選ばない）。
// おすすめの印は記録ごとに付け替える（renderRecord）
function buildProfiles() {
  $('#profiles').append(
    el('label', { class: 'radio' }, el('input', { type: 'radio', name: 'profile', value: '' }), ' おすすめに従う'),
    ...defs.profiles.map((p) => el('label', { class: 'radio' },
      el('input', { type: 'radio', name: 'profile', value: p.key }), ` ${p.label}`,
      el('span', { class: 'recommended', 'data-key': p.key, hidden: true }, 'おすすめ'))),
  );
  for (const radio of form.querySelectorAll('input[name=profile]')) radio.addEventListener('change', syncDefaults);
}

// 選んでいる型（'' は「おすすめに従う」）。RadioNodeList の value に '' を入れても Chromium は
// 選び直さない（前の選択が残る）ので、checked で読み書きする
const chosenProfile = () => form.querySelector('input[name=profile]:checked')?.value ?? '';
function chooseProfile(key) {
  for (const radio of form.querySelectorAll('input[name=profile]')) radio.checked = radio.value === key;
}

// 空欄のときに使う値（使う型の既定）を、欄の薄い字で出す
function syncDefaults() {
  const key = chosenProfile() || editingRec?.recommended;
  const d = defs.profiles.find((p) => p.key === key) || {};
  inputs.target_lufs.placeholder = d.target_lufs == null ? '' : `既定 ${d.target_lufs}`;
  inputs.max_limit_db.placeholder = d.max_limit_db == null ? '既定：上限なし' : `既定 ${d.max_limit_db}`;
  syncPlanSum();
}

// 「詳しい設定」の要約（たたんだ見出しの横）：作り方・型・目標の音量・リミッターの上限。入れかけの値で出す
function syncPlanSum() {
  if (!editingRec) return;
  if (inputs.source.value === 'master') {
    $('#plan-sum').textContent = '仕上げ版をそのまま公開';
    return;
  }
  const key = chosenProfile();
  const d = defs.profiles.find((p) => p.key === (key || editingRec.recommended)) || {};
  const target = inputs.target_lufs.value.trim() || d.target_lufs;
  const limit = inputs.max_limit_db.value.trim() || d.max_limit_db;
  $('#plan-sum').textContent = [
    key ? profileLabel(key) : `おすすめ（${profileLabel(editingRec.recommended)}）`,
    target == null ? null : `${target} LUFS`,
    limit == null ? 'リミッターの上限なし' : `リミッター ${limit} dB まで`,
  ].filter(Boolean).join('・');
}
$('#plan-more').addEventListener('input', syncPlanSum);

function syncSource() {
  const master = inputs.source.value === 'master';
  for (const k of OVERRIDES) inputs[k].disabled = master;
  for (const radio of form.querySelectorAll('input[name=profile]')) radio.disabled = master;
  // 仕上げ版を使うときは切らないので、切る欄のボタンも使わない
  for (const id of ['#use-suggestion', '#set-start', '#set-end']) $(id).disabled = master;
  syncCutButtons();
  syncPlanSum();
}

// 「切る部分を聴く」は、切る長さが 0 より大きいときだけ押せる（空や 0 なら切る部分が無い）。
// 押してから知らせで断るより、押せない形で見せるほうが分かりやすいので、押せなくする。
// 欄の値を JS で入れたとき（input が起きない）も呼ぶ
function syncCutButtons() {
  const master = inputs.source.value === 'master';
  for (const [k, id] of [['trim_start', '#play-cut-start'], ['trim_end', '#play-cut-end']]) {
    $(id).disabled = master || !(Number(inputs[k].value.trim()) > 0);
  }
}
for (const k of ['trim_start', 'trim_end']) inputs[k].addEventListener('input', syncCutButtons);

// 切る候補に、切る長さがあるか（短い録音では、山があっても切る長さが出ない）
const hasCut = (s) => Boolean(s && (s.trim_start != null || s.trim_end != null));

// 記録と、記録で決まるもの（見出し、ボタン、試聴、失敗の知らせ、ダウンロード）だけを描く（入れかけの値には触らない）
function renderRecord(r) {
  editingRec = r;
  showPoint();
  renderListen(r);
  if (!r) return;
  renderHead(r);
  $('#mastering-record').replaceChildren(
    ...(recordLines(r.mastering) || [el('p', {}, 'まだマスタリングの記録がありません')]));
  $('#record-sum').replaceChildren(...recordSummary(r.mastering));
  $('#master-sum').textContent = r.masters.length ? `上げたもの ${r.masters.length} 件` : 'まだ無い';
  form.querySelector('input[name=source][value=master]').disabled = !r.masters.length;
  for (const mark of form.querySelectorAll('#profiles .recommended')) mark.hidden = mark.dataset.key !== r.recommended;
  syncDefaults(); // 「おすすめに従う」のときは、おすすめが変わると既定の値も変わる
  $('#use-suggestion').hidden = !hasCut(r.suggestion);
  $('#failed').hidden = r.status !== 'failed';
  $('#failed-text').textContent = `マスタリングに失敗しました${r.error ? `：${r.error}` : ''}`
    + (isPublic(r) ? '（前の MP3 で公開を続けています）' : '');
  renderVisibility(r);
  renderDownloads(r);
  syncSavebar();
}

// 公開をやめる・戻す（「情報」のいちばん下）。一度でも MP3 ができた録音だけ
function renderVisibility(r) {
  $('#visibility').hidden = !r.published;
  // 公開ページに出ている録音だけ、公開ページでその録音を開く入り口を出す（/#<ID> で開く）。
  // ここで出し分けるので、開いている間に処理が終わって公開されたときにも出る
  $('#see-public').hidden = !isPublic(r);
  $('#see-public').href = `/#${encodeURIComponent(r.id)}`;
  $('#visibility-text').textContent = r.hidden
    ? '公開をやめています。地図と一覧に出ず、MP3 と写真もアドレスから開けません。公開すると、今の MP3 と写真で戻ります'
    : '公開をやめると、地図と一覧から外し、MP3 と写真もアドレスから開けなくします。いつでも戻せます（Cloudflare のキャッシュに残った分は、しばらく見えることがあります）';
  $('#visibility-toggle').textContent = r.hidden ? '公開する' : '公開をやめる';
}

$('#visibility-toggle').addEventListener('click', async () => {
  const r = editingRec;
  if (busy || !r) return;
  const hide = !r.hidden;
  try {
    setBusy(true);
    const view = await sendJson('PUT', `recordings/${r.id}/visibility`, { hidden: hide });
    // 入れかけの値には触らず、状態だけ描き直す。その間にほかの画面か処理で rev が変わっていたら、
    // 公開の印だけを替えて rev は古いまま残す（新しい rev を取り込むと、古い欄のまま「保存してやり直す」が
    // 通ってしまう。「やり直す」と同じく、保存のときにサーバーに断らせる）
    if (editing === r.id) showEditState(view.rev === r.rev ? view : { ...r, hidden: view.hidden });
    message(hide ? `「${r.title}」の公開をやめました` : `「${r.title}」を公開しました`);
    await refresh();
  } catch (e) {
    message(e.message, true);
  } finally {
    setBusy(false);
  }
});

function renderMastering(r) {
  // 音声と位置がそろうまでは、マスタリングの欄を出さない（サーバーも受けない）
  $('#mastering').hidden = !r || r.status === 'waiting';
  renderRecord(r);
  $('#suggested-hint').hidden = true;
  planBaseline = null;
  if (!r) { syncSavebar(); return; }
  const p = r.plan || {};
  for (const radio of form.querySelectorAll('input[name=source]')) {
    radio.checked = radio.value === (p.use_master ? 'master' : 'auto');
  }
  for (const k of OVERRIDES) inputs[k].value = p[k] ?? '';
  // 切る長さを保存していなければ、原本を測って出した候補を入れておく。保存するまでは使わない
  // （自動では切らない。操作音らしい山でも、残したい音のことがある）
  const s = r.suggestion;
  if (!p.use_master && hasCut(s)) {
    let filled = false;
    for (const k of ['trim_start', 'trim_end']) {
      if (p[k] == null && s[k] != null) { inputs[k].value = s[k]; filled = true; }
    }
    // なぜ候補が出たかも出す（「マスタリングの記録」はたたんであるので）
    $('#suggested-hint').textContent = `切る候補を入れました（まだ使っていません）。${s.note}。`
      + '「切る部分を聴く」で確かめ、よければ「保存してやり直す」。切らないなら欄を空にして保存';
    $('#suggested-hint').hidden = !filled;
  }
  // 型を選んでいなければ「おすすめに従う」（おすすめの型で作る）
  chooseProfile(p.profile ?? '');
  inputs.trim_start.placeholder = '既定 0';
  inputs.trim_end.placeholder = '既定 0';
  syncDefaults();
  syncSource();
  planBaseline = planSnapshot();
  syncSavebar();
}

// マスタリングの欄の今の値（数でないものが入っていたら null）
function planSnapshot() {
  try {
    return JSON.stringify(readOverrides());
  } catch {
    return null;
  }
}

// マスタリングの欄が、描いたときの値（入れた候補を含む）から変わっているか
function planEdited() {
  if (!editingRec || editingRec.status === 'waiting') return false;
  const now = planSnapshot();
  return now === null || now !== planBaseline;
}

function readOverrides() {
  const plan = {};
  if (inputs.source.value === 'master') plan.use_master = true;
  // 選んだ型をそのまま送る。「おすすめに従う」なら送らない（分類を直すと、おすすめに合わせて変わる）
  if (chosenProfile()) plan.profile = chosenProfile();
  for (const k of OVERRIDES) {
    const t = inputs[k].value.trim();
    if (t === '') continue;
    const v = Number(t);
    if (!Number.isFinite(v)) throw new FieldError('数で入れてください', inputs[k]);
    plan[k] = v;
  }
  return plan;
}

for (const radio of form.querySelectorAll('input[name=source]')) radio.addEventListener('change', syncSource);

// 「音」の欄で Enter を押しても、外側のフォーム（情報を保存）を送らない。送ると欄の値が消える
$('#tab-sound').addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && !e.isComposing && e.target.matches('input:not([type=file])')) e.preventDefault();
});

$('#use-suggestion').addEventListener('click', () => {
  const s = editingRec?.suggestion;
  if (!s) return;
  if (s.trim_start != null) inputs.trim_start.value = s.trim_start;
  if (s.trim_end != null) inputs.trim_end.value = s.trim_end;
  syncCutButtons();
});

$('#plan-reset').addEventListener('click', () => {
  for (const k of OVERRIDES) inputs[k].value = '';
  chooseProfile('');
  syncDefaults();
  syncCutButtons();
  $('#suggested-hint').hidden = true;
});

$('#plan-save').addEventListener('click', async () => {
  if (busy || !editingRec) return;
  try {
    const plan = readOverrides();
    // 切る候補があるのに欄を空で保存するのは、聴いて「切らない」と決めたこと。0 を残し、
    // 次に開いたときや保存の直後に候補を入れ直さない（入れ直すと、後でほかの値だけ直して保存したときに切ってしまう）
    const s = editingRec.suggestion;
    if (!plan.use_master && s) {
      for (const k of ['trim_start', 'trim_end']) if (plan[k] == null && s[k] != null) plan[k] = 0;
    }
    setBusy(true);
    // 読んだときの rev を送る。その後にほかの画面か処理が変えていたら、サーバーが断る
    renderMastering(await sendJson('PUT', `recordings/${editingRec.id}/plan`, { rev: editingRec.rev, plan }));
    message('マスタリングをやり直します。公開中なら、終わるまでは前の MP3 で公開を続けます');
    await refresh();
  } catch (e) {
    if (e instanceof FieldError) showFieldError(e.target, e.message);
    else if (e.status === 409) await reloadSound();
    else message(e.message, true);
  } finally {
    setBusy(false);
  }
});

// 保存を断られた（ほかの画面か処理が先に変えた）ときは、今の録音を「音」に読み直す。
// 「音」で入れかけた値はここで消える（古い値の上に保存しないように）。「情報」の入れかけには触らない
async function reloadSound() {
  const id = editingRec?.id;
  try {
    await refresh();
  } catch (e) {
    message(e.message, true);
    return;
  }
  const latest = items.find((x) => x.id === id);
  if (!latest || editing !== id) return;
  renderMastering(latest);
  message('ほかの画面か処理で変わっていたので、保存しませんでした。今の値を読み直したので、確かめてからもう一度保存してください', true);
}

$('#master-upload').addEventListener('click', async () => {
  if (busy || !editingRec) return;
  const file = inputs.master.files[0];
  if (!file) { showFieldError(inputs.master, '仕上げ版のファイルを選んでください'); return; }
  try {
    setBusy(true);
    const upload = await uploadBlob(file, (n) => showProgress(n / file.size));
    message('登録しています…', false, true);
    renderMastering(await sendJson('POST', `recordings/${editingRec.id}/masters`, { upload, name: file.name }));
    inputs.master.value = '';
    message('仕上げ版で公開し直します。公開中なら、終わるまでは前の MP3 で公開を続けます');
    await refresh();
  } catch (e) {
    message(e.message, true);
  } finally {
    setBusy(false);
  }
});

// ---- 聴く（原本と公開中の MP3）。切る長さを、原本を聴きながら決める ----

const origAudio = $('#orig-audio');
const mp3Audio = $('#mp3-audio');
const round2 = (x) => Math.round(x * 100) / 100;

// 同じ音源なら入れ直さない（聴いている途中で止めない）。MP3 は作り直すと URL の ?v= が変わる
function setSrc(audio, src) {
  if ((audio.getAttribute('src') || null) === (src || null)) return;
  if (src) {
    audio.src = src;
  } else {
    audio.pause();
    audio.removeAttribute('src');
    audio.load();
  }
}

function renderListen(r) {
  setSrc(origAudio, r?.original);
  setSrc(mp3Audio, r?.preview_audio);
  $('#listen').hidden = !r?.original;
  $('#mp3-field').hidden = !r?.preview_audio;
  $('#mp3-label').textContent = r?.hidden ? '非公開の MP3' : '公開中の MP3';
}

// 原本の長さ。録音の duration は切った後の MP3 の長さなので使わない
const origDuration = () => (Number.isFinite(origAudio.duration) ? origAudio.duration : null);

// 切る欄の秒数（空なら 0）。数でないか負なら知らせて null
function trimValue(k) {
  const t = inputs[k].value.trim();
  const v = t === '' ? 0 : Number(t);
  if (Number.isFinite(v) && v >= 0) return v;
  showFieldError(inputs[k], '切る長さは 0 以上の数で入れてください');
  return null;
}

function play(at, until = null) {
  stopAt = until;
  origAudio.currentTime = Math.max(0, at);
  origAudio.play()
    .then(() => requestAnimationFrame(watchStop))
    .catch((e) => message(`原本を再生できません：${e.message}`, true));
}

$('#set-start').addEventListener('click', () => {
  inputs.trim_start.value = round2(origAudio.currentTime);
  syncCutButtons();
});

$('#set-end').addEventListener('click', () => {
  const d = origDuration();
  if (!d) { message('原本の長さがまだ分かりません。少し待つか、一度再生してください', true); return; }
  inputs.trim_end.value = round2(Math.max(0, d - origAudio.currentTime));
  syncCutButtons();
});

// 切り落とす部分そのものを聴く（操作音か、残したい音か）。頭は 0 秒から切る所まで。
// 切る長さが空や 0 のときは押せない（syncCutButtons）
$('#play-cut-start').addEventListener('click', () => {
  const v = trimValue('trim_start');
  if (v) play(0, v);
});

// 終わりは切る所から最後まで
$('#play-cut-end').addEventListener('click', () => {
  const d = origDuration();
  if (!d) { message('原本の長さがまだ分かりません。少し待つか、一度再生してください', true); return; }
  const v = trimValue('trim_end');
  if (v) play(d - v);
});

// 止める所を過ぎていたら止める
function reachedStop() {
  if (stopAt == null || origAudio.currentTime < stopAt) return false;
  origAudio.pause();
  return true;
}

// timeupdate は 4 回/秒ほどしか来ないので、止める所は描画のたびに見る。
// タブが隠れると描画が止まるので、timeupdate でも見る（行き過ぎても 0.25 秒ほど）
function watchStop() {
  if (stopAt == null || origAudio.paused || reachedStop()) return;
  requestAnimationFrame(watchStop);
}
origAudio.addEventListener('playing', () => requestAnimationFrame(watchStop));
origAudio.addEventListener('timeupdate', reachedStop);
origAudio.addEventListener('pause', () => { stopAt = null; });
origAudio.addEventListener('error', () => {
  if (origAudio.getAttribute('src')) message('このブラウザでは原本を再生できません。公開中の MP3 で確かめてください', true);
});

// ---- 一覧 ----

// ファイル名に使えない文字を _ にする（ダウンロードの名前）
const fileName = (s) => s.replace(/[/\\:*?"<>|\u0000-\u001f]/g, '_');

// 「音」のダウンロード：原本・公開中の MP3・仕上げ版を 1 件ずつ
function renderDownloads(r) {
  const links = [
    r.original ? el('a', { href: r.original, download: fileName(`${r.id}_${r.audio_name || r.original.split('/').pop()}`) }, '原本') : null,
    r.published ? el('a', { href: r.preview_audio, download: fileName(`${r.id}_${r.title}.mp3`) },
      r.hidden ? '非公開の MP3' : '公開中の MP3') : null,
    ...r.masters.map((m, i) => el('a', { href: m.url, download: fileName(`${r.id}_${m.name || m.file}`) },
      r.masters.length > 1 ? `仕上げ版 ${i + 1}` : '仕上げ版')),
  ].filter(Boolean);
  $('#downloads').replaceChildren(...links);
  $('#downloads-group').hidden = !links.length;
}

const sourceLabels = (r) => r.sources.map((k) => defs.sources[k]?.label || k);

// 分類の名前に、色の点を付けて並べる
const sourceTags = (r) => r.sources.map((k) => {
  const s = defs.sources[k] || { label: k, color: '#888' };
  return el('span', { class: 'src' }, el('span', { class: 'dot', style: `--c:${s.color}` }), s.label);
});

// 一覧で聴く：プレーヤーは 1 つだけにして、▶ で替える（行ごとにプレーヤーを置くと、行が重く見える）
const listAudio = new Audio();
listAudio.preload = 'none';
let listPlaying = null; // 一覧で鳴らしている録音の ID

const SVG = 'http://www.w3.org/2000/svg';
function playIcon(on) {
  const svg = document.createElementNS(SVG, 'svg');
  svg.setAttribute('viewBox', '0 0 16 16');
  svg.setAttribute('aria-hidden', 'true');
  const path = document.createElementNS(SVG, 'path');
  path.setAttribute('d', on ? 'M3.5 2h3v12h-3zM9.5 2h3v12h-3z' : 'M4 1.8v12.4L14 8z');
  path.setAttribute('fill', 'currentColor');
  svg.append(path);
  return svg;
}

function setPlayButton(b, on) {
  b.classList.toggle('on', on);
  b.setAttribute('aria-pressed', String(on));
  b.setAttribute('aria-label', `「${b.dataset.title}」を聴く`);
  b.replaceChildren(playIcon(on));
}

function syncPlayButtons() {
  for (const b of document.querySelectorAll('.item .play')) {
    setPlayButton(b, b.closest('.item').dataset.id === listPlaying && !listAudio.paused);
  }
}
for (const ev of ['play', 'pause', 'ended']) listAudio.addEventListener(ev, syncPlayButtons);
listAudio.addEventListener('error', () => {
  if (listAudio.getAttribute('src')) message('この MP3 を再生できません', true);
});

function togglePlay(r) {
  if (listPlaying === r.id && !listAudio.paused) {
    listAudio.pause();
    return;
  }
  if (listAudio.getAttribute('src') !== r.preview_audio) listAudio.src = r.preview_audio;
  listPlaying = r.id;
  listAudio.play().catch((e) => { if (e.name !== 'AbortError') message(`再生できません：${e.message}`, true); });
}

function item(r) {
  const thumb = r.photos[0]?.thumb;
  const en = enMark(r);
  // ▶ は公開中の一覧にだけ出す（公開をやめたものは未公開の一覧に入る）
  const playable = r.preview_audio && !r.hidden;
  const play = playable
    ? el('button', { type: 'button', class: 'play', 'data-title': r.title, onclick: () => togglePlay(r) })
    : el('span', {});
  if (playable) setPlayButton(play, listPlaying === r.id && !listAudio.paused);
  return el('li', { class: 'item', 'data-id': r.id, 'data-status': r.status },
    play,
    el('a', { class: 'item-link', href: `#/edit/${r.id}` },
      thumb ? el('img', { src: thumb, alt: '', loading: 'lazy' }) : el('div', { class: 'noimg' }, '写真なし'),
      el('div', {},
        el('div', { class: 'item-title' },
          el('span', { class: 'title' }, r.title), ...statusBadges(r, { list: true }),
          en ? el('span', { class: 'badge' }, en) : null),
        el('div', { class: 'meta' }, ...sourceTags(r),
          ...[r.recorded_on, r.place, r.mastering?.source === 'master' ? '仕上げ版' : '']
            .filter(Boolean).map((t) => el('span', {}, t))))));
}

// 探す文字の揺れをならす：全角半角（NFKC）、大文字小文字、カタカナとひらがな
const fold = (s) => String(s ?? '').normalize('NFKC').toLowerCase()
  .replace(/[ァ-ヶ]/g, (c) => String.fromCharCode(c.charCodeAt(0) - 0x60));

// 探す相手：タイトル・場所・メモ・タグ・項目の値・英語・分類の名前・ファイル名・ID・録音日
const haystack = (r) => fold([
  r.title, r.place, r.note, r.tags.join(' '), Object.values(r.details || {}).flat().join(' '),
  Object.values(r.en || {}).join(' '), sourceLabels(r).join(' '), r.audio_name, r.id, r.recorded_on,
].join('\n'));

const filterSources = new Set(); // 絞り込む分類（どれかが付いていれば出す。空ならすべて）

function buildSourceFilter() {
  $('#source-filter').replaceChildren(...defs.order.map((key) => {
    const s = defs.sources[key];
    return el('button', {
      type: 'button', class: 'chip', 'aria-pressed': 'false', 'data-key': key,
      onclick: (e) => {
        const on = !filterSources.has(key);
        if (on) filterSources.add(key); else filterSources.delete(key);
        e.currentTarget.setAttribute('aria-pressed', String(on));
        renderPublished();
      },
    }, el('span', { class: 'dot', style: `--c:${s.color}` }), s.label);
  }));
}

// 「写真なし」「英語なし」：押すたびに入り切りする
const pressed = (id) => $(id).getAttribute('aria-pressed') === 'true';
for (const id of ['#no-photo', '#no-en']) {
  $(id).addEventListener('click', () => {
    $(id).setAttribute('aria-pressed', String(!pressed(id)));
    renderPublished();
  });
}

const listOrEmpty = (list, empty) => (list.length ? list.map(item) : [el('li', { class: 'empty' }, empty)]);

function renderPublished() {
  const all = items.filter(isPublic);
  const terms = fold($('#search').value).split(/\s+/).filter(Boolean);
  const noPhoto = pressed('#no-photo');
  const noEn = pressed('#no-en');
  const shown = all.filter((r) => (!filterSources.size || r.sources.some((k) => filterSources.has(k)))
    && (!noPhoto || !r.photos.length)
    && (!noEn || enMissing(r).length > 0)
    && (!terms.length || ((h) => terms.every((t) => h.includes(t)))(haystack(r))));
  $('#published-count').textContent = shown.length === all.length ? `${all.length} 件` : `${shown.length} 件（全 ${all.length} 件）`;
  $('#published-list').replaceChildren(...listOrEmpty(shown, all.length ? '当てはまる録音はありません' : 'まだありません'));
}

// 未公開：待ち（音声か位置がまだ無い）と、まだ一度も公開できていないもの（処理中・失敗）と、公開をやめたもの
function renderLists() {
  const pending = items.filter((r) => !isPublic(r));
  $('#pending-list').replaceChildren(...listOrEmpty(pending, '未公開の録音はありません'));
  $('#count-pending').textContent = String(pending.length);
  $('#count-published').textContent = String(items.length - pending.length);
  renderPublished();
}

$('#search').addEventListener('input', renderPublished);

async function refresh() {
  clearTimeout(refreshTimer);
  const next = await api('recordings');
  items = next;
  const json = JSON.stringify(next);
  if (json !== itemsJson) {
    itemsJson = json;
    renderLists();
  }
  // 直している録音の処理が終わったら、記録と切る候補を新しくする。rev が変わっていたら（ほかで直された）
  // そのままにして、保存のときにサーバーに断らせる
  const cur = editingRec && next.find((r) => r.id === editingRec.id && r.rev === editingRec.rev);
  if (cur && JSON.stringify(cur) !== JSON.stringify(editingRec)) renderRecord(cur);
  if (next.some((r) => r.status === 'processing')) {
    refreshTimer = setTimeout(() => refresh().catch((e) => message(e.message, true)), 4000);
  }
}

// 失敗したマスタリングをやり直す（「音」の失敗の知らせから）
$('#retry').addEventListener('click', async () => {
  const r = editingRec;
  if (busy || !r) return;
  try {
    setBusy(true);
    await api(`recordings/${r.id}/retry`, { method: 'POST' });
    message('マスタリングをやり直します');
    await refresh();
    // やり直すと、サーバーは rev を 1 上げる（db::requeue）。refresh は読んだときと同じ rev の録音しか
    // 取り込まないので、ここで取り込む（取り込めば、処理が終わったときも refresh が映す）。
    // その間にほかの画面が保存したもの（型や切る長さ、仕上げ版が変わる）は取り込まず、保存のときに断らせる
    const x = items.find((it) => it.id === r.id && it.rev === r.rev + 1);
    if (x && editing === r.id && JSON.stringify(x.plan) === JSON.stringify(r.plan)
        && x.masters.length === r.masters.length) renderRecord(x);
  } catch (e) {
    message(e.message, true);
  } finally {
    setBusy(false);
  }
});

// この録音を消す（「情報」のいちばん下から）。消したら来た一覧へ戻る
$('#delete').addEventListener('click', async () => {
  const r = editingRec;
  if (busy || !r) return;
  if (!confirm(`「${r.title}」を消しますか？\n公開から外れます。原本はサーバーの _deleted に残ります。`)) return;
  try {
    await api(`recordings/${r.id}`, { method: 'DELETE' });
    resetForm();
    go(`#/${lastList}`);
    message(`「${r.title}」を消しました`);
    await refresh();
  } catch (e) {
    message(e.message, true);
  }
});

// ---- 画面の切り替え（# で選ぶ） ----

function parseHash() {
  const m = location.hash.match(/^#\/(?:(new|pending|published)|edit\/(.+))$/);
  if (m?.[1]) return { name: m[1] };
  if (m?.[2] && ID.test(m[2])) return { name: 'edit', id: m[2] };
  return { name: 'new' };
}

// 画面を移る（# を書き換えても hashchange は来ないので、ここで描く）
function go(hash) {
  if (location.hash !== hash) history.pushState(null, '', hash);
  route();
}

function showView(name) {
  const formView = name === 'new' || name === 'edit';
  $('#view-form').hidden = !formView;
  $('#view-pending').hidden = name !== 'pending';
  $('#view-published').hidden = name !== 'published';
  document.body.classList.toggle('form-view', formView); // 知らせを、下に留めた保存のボタンの上に出す
  for (const a of document.querySelectorAll('.tabs a')) {
    const on = a.dataset.view === name;
    a.classList.toggle('on', on);
    if (on) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  }
  // 隠れている間に作った地図は大きさが 0 なので、出したときに測り直す
  if (formView) map?.resize();
  // 隠れた画面のプレーヤー（編集の原本と MP3、一覧の ▶）が鳴り続けないように止める。
  // 一覧へ移ってもフォームは残し、編集へ移っても一覧は残すので
  for (const a of document.querySelectorAll('main > section[hidden] audio')) a.pause();
  if (name !== 'published') listAudio.pause(); // ▶ は公開中の一覧にだけある（未公開には止めるボタンが無い）
}

function route() {
  const want = parseHash();
  // フォームは 1 つなので、送っている間と写真を読んでいる間は、ほかの録音の編集や新しく足す画面へ移らない
  const target = want.name === 'edit' ? want.id : want.name === 'new' ? null : undefined;
  if (target !== undefined && target !== editing && (busy || preparing)) {
    message('送り終わる（写真を読み終わる）までは、ほかの録音を開けません', true);
    history.replaceState(null, '', shownHash || '#/new');
    return;
  }
  if (want.name === 'edit') {
    const r = items.find((x) => x.id === want.id);
    if (!r) {
      message('その録音は見つかりません（消したか、ID が違います）', true);
      history.replaceState(null, '', `#/${lastList}`);
      route();
      return;
    }
    showView('edit');
    // 同じ録音を開き直したとき（一覧を見て戻った）は、入れかけの値を残す
    if (editing !== r.id) startEdit(r);
  } else if (want.name === 'new') {
    if (editing) resetForm();
    showView('new');
  } else {
    lastList = want.name;
    $('#back').href = `#/${lastList}`;
    $('#back').textContent = `← ${lastList === 'pending' ? '未公開' : '公開中'}へ`;
    showView(want.name);
  }
  shownHash = location.hash || '#/new';
}

// ---- 起動 ----

(async () => {
  try {
    defs = await api('definitions');
  } catch (e) {
    message(e.message, true);
    return;
  }
  // 管理画面を開けた（Access のログインを通った）ブラウザに印を残す。公開ページは印があれば「録音を足す」と「編集」を出す
  try { localStorage.setItem('fieldrec-admin', '1'); } catch { /* 保存できないブラウザでは出さない */ }
  buildProfiles();
  buildSourceFilter();
  try {
    initMap();
  } catch {
    message('地図を読み込めません。位置は「場所を探す」で、名前か「緯度, 経度」で入れてください', true);
  }
  resetForm();
  // 公開ページの「編集」から来たとき（/admin/?edit=<ID>）は、その録音の編集を開く
  const want = new URLSearchParams(location.search).get('edit');
  if (want && ID.test(want)) history.replaceState(null, '', `${location.pathname}#/edit/${want}`);
  try {
    await refresh();
  } catch (e) {
    message(e.message, true);
  }
  // 画面を描けるのは定義と一覧を読んだ後なので、# の変化はここから受ける
  window.addEventListener('hashchange', () => { message(''); route(); });
  route();
})();
