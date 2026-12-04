'use strict';
// fieldrec の管理画面。録音と写真を分割してアップロードし、音の分類・タグ・場所を付ける。
// 音声と写真はどちらが先でもよい（片方だけで登録し、もう片方は「編集」で足す）。
// 写真はここ（ブラウザ）で縮小して JPEG にする。サーバーは画像を処理しない。
// 写真の位置（EXIF の GPS）と撮った日もここで読み、録音の位置と録音日に使う。

const CHUNK = 32 * 1024 * 1024; // Cloudflare の上限（100MB）より小さく
const LARGE = 1600;
const SMALL = 480;
const PHOTOS_MAX = 10;
const STYLE = 'https://tiles.openfreemap.org/styles/positron';
const STATUS = { processing: '処理中', ready: '公開中', failed: '失敗' };

// 待ちの録音に足りないもの（「音声待ち」「位置待ち」「音声と位置待ち」）
function waitingFor(r) {
  const need = [!r.original && '音声', r.lat == null && '位置'].filter(Boolean);
  return need.length ? `${need.join('と')}待ち` : '待ち';
}

const $ = (sel, root = document) => root.querySelector(sel);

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
let point = null; // { lat, lon }
let photos = []; // まだ送っていない写真 { file, large: { blob, w, h }, small: { blob }, url, gps }
let editing = null; // 直している録音の ID
let editingRec = null; // 直している録音（サーバーが返した形。マスタリングの欄が読む）
let map = null;
let marker = null;
let busy = false;
let refreshTimer = null;
let preparing = 0; // 縮小している写真の数（終わるまで送らない）
let dateFrom = null; // 録音日を入れた元（'audio'・'photo'・'hand'）。新しく足すときだけ、ファイルから入れる

function message(text, isError = false) {
  const m = $('#message');
  m.textContent = text;
  m.className = isError ? 'error' : '';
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
  if (!res.ok) throw new Error(body?.error || `${res.status} ${res.statusText}`);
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
});

// ---- 音の分類と選択肢 ----

// 主な音を 1 つと、ほかに聞こえる音をいくつでも。主な音を替えると、前の主な音は外れる
function renderSources() {
  const main = sources[0];
  const pick = (next) => { sources = next; renderSources(); renderFields(); };
  $('#main-source').replaceChildren(
    el('legend', {}, '主な音'),
    ...defs.order.map((key) => {
      const s = defs.sources[key];
      return el('button', {
        type: 'button', class: `source${main === key ? ' on' : ''}`, style: `--c:${s.color}`,
        'aria-pressed': String(main === key),
        onclick: () => pick([key, ...sources.slice(1).filter((k) => k !== key)]),
      }, s.label);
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

function renderFields() {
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

// ---- 場所 ----

const validPoint = (lat, lon) => Number.isFinite(lat) && Number.isFinite(lon)
  && Math.abs(lat) <= 90 && Math.abs(lon) <= 180;

function setPoint(lat, lon, { fly = false } = {}) {
  if (!validPoint(lat, lon)) return;
  point = { lat: Math.round(lat * 1e6) / 1e6, lon: Math.round(lon * 1e6) / 1e6 };
  inputs.coords.value = `${point.lat}, ${point.lon}`;
  if (!map) return;
  if (!marker) {
    marker = new maplibregl.Marker({ draggable: true }).setLngLat([point.lon, point.lat]).addTo(map);
    marker.on('dragend', () => { const p = marker.getLngLat(); setPoint(p.lat, p.lng); });
  } else {
    marker.setLngLat([point.lon, point.lat]);
  }
  if (fly) map.flyTo({ center: [point.lon, point.lat], zoom: Math.max(map.getZoom(), 11) });
}

function clearPoint() {
  point = null;
  inputs.coords.value = '';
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

// 「35.0116, 135.7681」の形（Google マップでコピーできる形）を読む
inputs.coords.addEventListener('change', () => {
  const text = inputs.coords.value.trim();
  if (!text) { clearPoint(); return; }
  const m = text.match(/(-?\d+(?:\.\d+)?)\s*[,，\s]\s*(-?\d+(?:\.\d+)?)/);
  const [lat, lon] = m ? [parseFloat(m[1]), parseFloat(m[2])] : [NaN, NaN];
  if (!validPoint(lat, lon)) {
    message('位置は「緯度, 経度」の形で入れてください（例：35.0116, 135.7681）', true);
    return;
  }
  setPoint(lat, lon, { fly: true });
});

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
    message('写真に位置情報がありませんでした。iPhone では、写真を選ぶ画面の「オプション」で位置情報をオンにします');
  }
}

// ---- 写真（ブラウザで縮小する） ----

async function shrink(bitmap, edge, quality) {
  const scale = Math.min(1, edge / Math.max(bitmap.width, bitmap.height));
  const w = Math.max(1, Math.round(bitmap.width * scale));
  const h = Math.max(1, Math.round(bitmap.height * scale));
  const canvas = document.createElement('canvas');
  canvas.width = w;
  canvas.height = h;
  const ctx = canvas.getContext('2d');
  ctx.fillStyle = '#fff'; // 透明な部分を白に
  ctx.fillRect(0, 0, w, h);
  ctx.imageSmoothingQuality = 'high';
  ctx.drawImage(bitmap, 0, 0, w, h);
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
    const small = await shrink(bitmap, SMALL, 0.75);
    return { file, large, small, url: URL.createObjectURL(small.blob) };
  } finally {
    bitmap.close();
  }
}

// 「編集」のときに、もう登録してある写真（外せない）
const savedPhotos = () => (editing && editingRec?.photos) || [];

function renderPreviews() {
  const saved = savedPhotos().map((p) => el('figure', { class: 'saved', title: '登録済み' },
    el('img', { src: p.thumb, alt: '' })));
  $('#previews').replaceChildren(...saved, ...photos.map((p, i) => el('figure', {},
    el('img', { src: p.url, alt: '' }),
    el('button', {
      type: 'button', title: '外す', disabled: busy, // 送っている間は外せない（送る写真と ID の並びがずれる）
      onclick: () => {
        URL.revokeObjectURL(p.url);
        photos.splice(i, 1);
        renderPreviews();
        usePhotoGps({ added: false });
      },
    }, '×'),
  )));
}

inputs.photos.addEventListener('change', async () => {
  const files = [...inputs.photos.files];
  inputs.photos.value = '';
  let added = false;
  preparing += 1;
  try {
    for (const f of files) {
      // 1 枚ごとに数える（続けて選んだ分の縮小が、並んで進んでいることがある）
      if (savedPhotos().length + photos.length >= PHOTOS_MAX) {
        message(`写真は合わせて ${PHOTOS_MAX} 枚までです`, true);
        break;
      }
      try {
        const { gps, date } = await readExif(f);
        photos.push({ ...(await preparePhoto(f)), gps });
        prefillDate(date, 'photo');
        added = true;
        renderPreviews();
      } catch (e) {
        message(e.message, true);
      }
    }
  } finally {
    preparing -= 1;
  }
  if (added) usePhotoGps({ added });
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
  message(`アップロード中… ${Math.floor(ratio * 100)}%`);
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
  if (!sources.length) throw new Error('主な音を選んでください');
  const title = inputs.title.value.trim();
  if (!title) throw new Error('タイトルを入れてください');
  if (!inputs.recorded_on.value) throw new Error('録音日を入れてください');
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
  const meta = {
    title, sources, details: d,
    tags: inputs.tags.value, note: inputs.note.value, place: inputs.place.value.trim(),
    recorded_on: inputs.recorded_on.value,
  };
  // 位置は後からでもよい（音声と位置がそろうと公開する）
  if (point) Object.assign(meta, { lat: point.lat, lon: point.lon });
  return meta;
}

function setBusy(on) {
  busy = on;
  for (const id of ['#submit', '#cancel', '#plan-save', '#master-upload']) $(id).disabled = on;
  // 送っている間は、送るファイルを変えさせない
  inputs.audio.disabled = on;
  inputs.photos.disabled = on;
  for (const b of $('#previews').querySelectorAll('button')) b.disabled = on;
  if (!on) $('#progress').hidden = true;
}

function resetForm() {
  editing = null;
  form.reset();
  sources = [];
  details = {};
  clearPhotos();
  clearPoint();
  $('#photo-pos').hidden = true;
  inputs.recorded_on.value = today();
  dateFrom = null;
  $('#audio-field').hidden = false;
  $('#files-hint').hidden = false;
  $('#waiting').hidden = true;
  $('#cancel').hidden = true;
  $('#form-title').textContent = '録音を足す';
  $('#submit').textContent = 'アップロード';
  renderMastering(null);
  renderSources();
  renderFields();
  renderPreviews();
}

function startEdit(r) {
  resetForm();
  editing = r.id;
  sources = [...(r.sources || [])];
  details = structuredClone(r.details || {});
  inputs.title.value = r.title;
  inputs.recorded_on.value = r.recorded_on;
  inputs.place.value = r.place;
  inputs.tags.value = r.tags.join(' ');
  inputs.note.value = r.note;
  setPoint(r.lat, r.lon, { fly: true });
  $('#cancel').hidden = false;
  $('#form-title').textContent = `編集：${r.title}`;
  $('#submit').textContent = '情報を保存';
  renderMastering(r);
  showEditState(r);
  renderSources();
  renderFields();
  form.scrollIntoView({ behavior: 'smooth' });
}

// 編集している録音の状態（待ちの表示、音声の欄、登録した写真、マスタリングの記録）を描き直す。
// 入れかけの値には触らない。保存の途中で、登録できた分を映すのにも使う
function showEditState(r) {
  renderRecord(r);
  $('#mastering').hidden = r.status === 'waiting';
  // 音声は無ければ足せる（差し替えは、消して足し直す）。写真は足せる
  $('#audio-field').hidden = Boolean(r.original);
  $('#files-hint').hidden = true;
  $('#waiting').hidden = r.status !== 'waiting';
  $('#waiting').textContent = `${waitingFor(r)}：音声と位置がそろうと、マスタリングして公開します`;
  renderPreviews();
}

$('#cancel').addEventListener('click', () => { resetForm(); message(''); });

form.addEventListener('submit', async (e) => {
  e.preventDefault();
  if (busy) return;
  try {
    if (preparing) throw new Error('写真を読み込んでいます。終わってから押してください');
    const meta = collectMeta();
    const audio = inputs.audio.files[0];
    const sending = photos.slice(); // 送る写真（送り始めたときの並び）
    if (editing) {
      // 情報の保存はマスタリングの欄を送らず、フォームを閉じる。直しかけの値があれば確かめる
      if (planEdited() && !confirm('マスタリングの欄の変更は、まだ保存していません（「マスタリングを保存してやり直す」で保存します）。\n情報だけ保存しますか？')) return;
      const was = editingRec;
      setBusy(true);
      // 先にファイルを送り切ってから、情報 → 写真 → 音声の順に登録する。途中で失敗しても、
      // 登録できた写真と音声は欄から外し、登録済みとして出すので、もう一度押したときに同じものを足さない
      const ids = await uploadAll([...photoBlobs(sending), ...(audio ? [audio] : [])]);
      message('登録しています…');
      let view = await sendJson('PATCH', `recordings/${editing}`, meta);
      showEditState(view);
      if (sending.length) {
        view = await sendJson('POST', `recordings/${editing}/photos`, { photos: photoRefs(sending, ids) });
        forgetPhotos(sending);
        showEditState(view);
      }
      if (audio) {
        view = await sendJson('POST', `recordings/${editing}/audio`, { upload: ids[ids.length - 1], name: audio.name });
        inputs.audio.value = '';
        showEditState(view);
      }
      resetForm();
      if (view.status === 'waiting') message(`保存しました（${waitingFor(view)}）`);
      else if (was?.status === 'waiting') message('保存しました。音声と位置がそろったので、マスタリングして公開します');
      else message('保存しました');
    } else {
      if (!audio && !sending.length) throw new Error('音声ファイルか写真を選んでください');
      setBusy(true);
      const ids = await uploadAll([...photoBlobs(sending), ...(audio ? [audio] : [])]);
      message('登録しています…');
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
    message(err.message, true);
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

function masteringInfo(m, open = false) {
  if (!m || !m.output) return null; // 前の形の記録（ゲインだけ）
  if (m.source === 'master') {
    return el('details', { class: 'mastering', open },
      el('summary', {}, 'マスタリングの記録（自分のマスター）', m.warnings?.length ? '（警告あり）' : ''),
      el('p', {}, `自分のマスター（${m.master}）を、音に手を入れずに MP3 にした`,
        m.copied ? '（MP3 の音声をそのまま写した）' : '',
        `。出力 ${num(m.output.i, 'LUFS')}・ピーク ${num(m.output.tp, 'dBTP', 2)}`),
      (m.warnings || []).map((w) => el('p', { class: 'warn' }, w)));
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
  return el('details', { class: 'mastering', open },
    el('summary', {}, 'マスタリングの記録', s ? '（切る候補あり）' : '', m.warnings?.length ? '（警告あり）' : ''),
    lines);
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
}

function syncSource() {
  const master = inputs.source.value === 'master';
  for (const k of OVERRIDES) inputs[k].disabled = master;
  for (const radio of form.querySelectorAll('input[name=profile]')) radio.disabled = master;
  $('#use-suggestion').disabled = master;
}

// 記録と、記録で決まるボタンだけを描く（入れかけの値には触らない）
function renderRecord(r) {
  editingRec = r;
  if (!r) return;
  $('#mastering-record').replaceChildren(
    masteringInfo(r.mastering, true) || el('p', { class: 'hint' }, 'まだマスタリングの記録がありません'));
  form.querySelector('input[name=source][value=master]').disabled = !r.masters.length;
  for (const mark of form.querySelectorAll('#profiles .recommended')) mark.hidden = mark.dataset.key !== r.recommended;
  syncDefaults(); // 「おすすめに従う」のときは、おすすめが変わると既定の値も変わる
  const s = r.mastering?.suggestion;
  // 短い録音では、山があっても切る長さが出ない
  $('#use-suggestion').hidden = !(s && (s.trim_start != null || s.trim_end != null));
}

function renderMastering(r) {
  // 音声と位置がそろうまでは、マスタリングの欄を出さない（サーバーも受けない）
  $('#mastering').hidden = !r || r.status === 'waiting';
  renderRecord(r);
  if (!r) return;
  const p = r.plan || {};
  for (const radio of form.querySelectorAll('input[name=source]')) {
    radio.checked = radio.value === (p.use_master ? 'master' : 'auto');
  }
  for (const k of OVERRIDES) inputs[k].value = p[k] ?? '';
  // 型を選んでいなければ「おすすめに従う」（おすすめの型で作る）
  chooseProfile(p.profile ?? '');
  inputs.trim_start.placeholder = '既定 0';
  inputs.trim_end.placeholder = '既定 0';
  syncDefaults();
  syncSource();
}

// マスタリングの欄が、読んだときの値から変わっているか（数でないものが入っていたら、変わったとみなす）
function planEdited() {
  if (!editingRec) return false;
  const saved = editingRec.plan || {};
  let now;
  try {
    now = readOverrides();
  } catch {
    return true;
  }
  return ['use_master', 'profile', ...OVERRIDES].some((k) => (now[k] ?? null) !== (saved[k] ?? null));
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
    if (!Number.isFinite(v)) throw new Error('マスタリングの値は数で入れてください');
    plan[k] = v;
  }
  return plan;
}

for (const radio of form.querySelectorAll('input[name=source]')) radio.addEventListener('change', syncSource);

// マスタリングの欄で Enter を押しても、外側のフォーム（情報を保存）を送らない。送ると欄の値が消える
$('#mastering').addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && !e.isComposing && e.target.matches('input:not([type=file])')) e.preventDefault();
});

$('#use-suggestion').addEventListener('click', () => {
  const s = editingRec?.mastering?.suggestion;
  if (!s) return;
  if (s.trim_start != null) inputs.trim_start.value = s.trim_start;
  if (s.trim_end != null) inputs.trim_end.value = s.trim_end;
});

$('#plan-reset').addEventListener('click', () => {
  for (const k of OVERRIDES) inputs[k].value = '';
  chooseProfile('');
  syncDefaults();
});

$('#plan-save').addEventListener('click', async () => {
  if (busy || !editingRec) return;
  try {
    const plan = readOverrides();
    setBusy(true);
    // 読んだときの rev を送る。その後にほかの画面か処理が変えていたら、サーバーが断る
    renderMastering(await sendJson('PUT', `recordings/${editingRec.id}/plan`, { rev: editingRec.rev, plan }));
    message('マスタリングをやり直します。公開中なら、終わるまでは前の MP3 で公開を続けます');
    await refresh();
  } catch (e) {
    message(e.message, true);
  } finally {
    setBusy(false);
  }
});

$('#master-upload').addEventListener('click', async () => {
  if (busy || !editingRec) return;
  const file = inputs.master.files[0];
  if (!file) { message('自分のマスターのファイルを選んでください', true); return; }
  try {
    setBusy(true);
    const upload = await uploadBlob(file, (n) => showProgress(n / file.size));
    message('登録しています…');
    renderMastering(await sendJson('POST', `recordings/${editingRec.id}/masters`, { upload, name: file.name }));
    inputs.master.value = '';
    message('自分のマスターで公開し直します。公開中なら、終わるまでは前の MP3 で公開を続けます');
    await refresh();
  } catch (e) {
    message(e.message, true);
  } finally {
    setBusy(false);
  }
});

// ---- 一覧 ----

// ファイル名に使えない文字を _ にする（ダウンロードの名前）
const fileName = (s) => s.replace(/[/\\:*?"<>|\u0000-\u001f]/g, '_');

function downloads(r) {
  const links = [
    r.original ? el('a', { href: r.original, download: fileName(`${r.id}_${r.audio_name || r.original.split('/').pop()}`) }, '原本') : null,
    r.published ? el('a', { href: r.preview_audio, download: fileName(`${r.id}_${r.title}.mp3`) }, '公開中の MP3') : null,
    ...r.masters.map((m, i) => el('a', { href: m.url, download: fileName(`${r.id}_${m.name || m.file}`) },
      r.masters.length > 1 ? `自分のマスター ${i + 1}` : '自分のマスター')),
  ].filter(Boolean);
  return links.length ? el('div', { class: 'downloads' }, 'ダウンロード：', links) : null;
}

function item(r) {
  const main = defs.sources[r.sources[0]] || { color: '#888' };
  const labels = r.sources.map((k) => defs.sources[k]?.label || k).join('・');
  const thumb = r.photos[0]?.thumb;
  const own = r.mastering?.source === 'master' ? '（自分のマスター）' : '';
  const gain = r.published && r.gain_db != null ? `（${signed(r.gain_db)}）` : own;
  // 一度公開したものは、やり直し中も、やり直しに失敗した後も、前の MP3 で公開を続ける
  const still = r.published && r.status !== 'ready' ? '・前の MP3 で公開中' : '';
  return el('li', { class: 'item' },
    thumb ? el('img', { src: thumb, alt: '', loading: 'lazy' }) : el('div', { class: 'noimg', style: `--c:${main.color}` }),
    el('div', { class: 'body' },
      el('div', { class: 'title' }, r.title),
      el('div', { class: 'meta' }, [labels, r.recorded_on, r.place, r.photos.length ? '' : '写真なし'].filter(Boolean).join(' · ')),
      el('div', { class: `status ${r.status}` },
        r.status === 'waiting' ? waitingFor(r) : STATUS[r.status] || r.status, still, gain, r.error ? `：${r.error}` : ''),
      r.preview_audio ? el('audio', { controls: true, preload: 'metadata', src: r.preview_audio }) : null,
      masteringInfo(r.mastering),
      downloads(r),
    ),
    el('div', { class: 'buttons' },
      el('button', { type: 'button', onclick: () => startEdit(r) }, '編集'),
      r.status === 'failed' ? el('button', { type: 'button', onclick: () => retry(r.id) }, 'やり直す') : null,
      el('button', { type: 'button', class: 'danger', onclick: () => remove(r) }, '消す'),
    ),
  );
}

async function refresh() {
  clearTimeout(refreshTimer);
  const items = await api('recordings');
  $('#list').replaceChildren(...(items.length ? items.map(item) : [el('li', { class: 'empty' }, 'まだありません')]));
  // 直している録音の処理が終わったら、記録と切る候補を新しくする。rev が変わっていたら（ほかで直された）
  // そのままにして、保存のときにサーバーに断らせる
  const cur = editingRec && items.find((r) => r.id === editingRec.id && r.rev === editingRec.rev);
  if (cur && JSON.stringify(cur) !== JSON.stringify(editingRec)) renderRecord(cur);
  if (items.some((r) => r.status === 'processing')) {
    refreshTimer = setTimeout(() => refresh().catch((e) => message(e.message, true)), 4000);
  }
}

async function retry(id) {
  try {
    await api(`recordings/${id}/retry`, { method: 'POST' });
    await refresh();
  } catch (e) {
    message(e.message, true);
  }
}

async function remove(r) {
  if (!confirm(`「${r.title}」を消しますか？\n公開から外れます。原本はサーバーの _deleted に残ります。`)) return;
  try {
    await api(`recordings/${r.id}`, { method: 'DELETE' });
    if (editing === r.id) resetForm();
    await refresh();
  } catch (e) {
    message(e.message, true);
  }
}

// ---- 起動 ----

(async () => {
  try {
    defs = await api('definitions');
  } catch (e) {
    message(e.message, true);
    return;
  }
  buildProfiles();
  try {
    initMap();
  } catch {
    message('地図を読み込めません。位置を「緯度, 経度」の形で入れてください', true);
  }
  resetForm();
  refresh().catch((e) => message(e.message, true));
})();
