'use strict';
// fieldrec の公開ページ。静的ファイル（data/*.json・MP3・写真）だけで動く。
// 地球儀を回して探し、点を押すと写真と音が出る。一覧は開いたときだけ出す。
// 地図を描くのは見る人のブラウザ（MapLibre GL）。タイルは OpenFreeMap から直接読む。
// 英語のページ（en/index.html、<html lang="en">）も、この JS が言葉だけを替えて動かす。

const STYLE = 'https://tiles.openfreemap.org/styles/positron';
const LIST_ALL_BELOW_ZOOM = 2.5; // これより引いているときは、全件を一覧に出す
const EN = document.documentElement.lang === 'en';
// data・MP3・写真は、この JS の置き場所（公開ディレクトリの一番上）から読む。英語のページは 1 つ下にある
const ROOT = new URL('.', document.currentScript.src);
const at = (rel) => new URL(rel, ROOT).href;
// 下のプレーヤーの「戻す」「進める」の秒数（広告を飛ばすわけではないので、左右同じ長さ）。
// ロック画面の戻す・進めるは、OS が渡す秒数に従う
const SKIP = 15;

const T = EN ? {
  all: 'All', clearTag: 'Clear the tag filter', list: 'List', listN: (n) => `List (${n})`,
  none: 'No recordings yet', count: (n) => `${n} recording${n === 1 ? '' : 's'}`,
  emptyHere: 'No recordings in this area', photo: 'Show this photo', toList: '← List', toMap: 'Back to the map',
  edit: 'Edit', failed: (m) => `Could not load (${m})`, sep: ', ', versions: 'Which sound to play',
  play: 'Play', pause: 'Pause', stop: 'Stop playing', openRec: 'Show the details', player: 'Now playing',
  back: `Back ${SKIP} seconds`, fwd: `Forward ${SKIP} seconds`, seek: 'Position',
} : {
  all: 'すべて', clearTag: 'タグの絞り込みを外す', list: '一覧', listN: (n) => `一覧（${n} 件）`,
  none: 'まだ録音がありません', count: (n) => `${n} 件の録音`,
  emptyHere: 'この範囲に録音はありません', photo: '写真を切り替える', toList: '← 一覧へ', toMap: '地図へ戻る',
  edit: '編集', failed: (m) => `読み込めませんでした（${m}）`, sep: '、', versions: 'どちらの音を聴くか',
  play: '再生', pause: '一時停止', stop: '再生をやめる', openRec: '詳細を開く', player: '再生中の録音',
  back: `${SKIP}秒戻す`, fwd: `${SKIP}秒進める`, seek: '再生位置',
};
const MONTHS = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September',
  'October', 'November', 'December'];

const $ = (sel, root = document) => root.querySelector(sel);
// 管理画面を開いたことのあるブラウザ（印がある）にだけ、隅の「録音を足す」と詳細の「編集」を出す。
// 印は見た目だけのもので、/admin は Access が守る。サーバーには何も聞かない
const ADMIN = (() => {
  try { return localStorage.getItem('fieldrec-admin') === '1'; } catch { return false; } // 読めなければ出さない
})();
// 一覧と詳細を下のシートに出す幅（style.css の @media (max-width: 720px) と同じ）
const NARROW = matchMedia('(max-width: 720px)');
const TAP_WAIT = 300; // 地図を 1 回たたいたと決めるまで待つ（ms）。2 回目が来れば、たたいて寄る操作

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

// replaceChildren は null を文字の "null" として入れるので、空のものを除いてから入れる
function fill(node, ...children) {
  node.replaceChildren(...children.flat().filter((c) => c != null && c !== false));
}

let defs = { order: [], sources: {}, shared: [] };
let all = [];
let byId = new Map();
let sourceFilter = 'all';
let tagFilter = null;
let selected = null;
let listOpen = false; // 一覧を開いているか（詳細を閉じると、この状態に戻る）
let map = null;
let peek = null; // 点に乗せたときの小さな表示（マウスのある端末だけ）
let spinning = !matchMedia('(prefers-reduced-motion: reduce)').matches;
let lastListKey = '';
// 音。録音ごとに 1 つの <audio> と、Edited / Original のどちらを鳴らしているかを持つ（track）。
// playing は最後に鳴らし始めた録音（同時に鳴るのは 1 つだけ）、shown は詳細に出している録音。
// 鳴っている途中で詳細を閉じても止めず、<audio> を下の小さなプレーヤー（#dock）へ移して鳴らし続ける
let playing = null;
let shown = null;

// 音の分類。録音には主な音（先頭）と、ほかに聞こえる音が付いている。点の色は主な音で決まる
const sourceOf = (key) => defs.sources[key] || { label: key, color: '#888', fields: [] };
const mainOf = (r) => sourceOf(r.sources[0]);
// 分類・項目の名前（英語のページは英語の名前）
const nameOf = (o) => (EN && o.label_en) || o.label;
// 選択肢の値（保存するのは日本語）を、英語のページでは英語の名前にする
const optionName = (f, v) => (EN && f.options_en?.[f.options.indexOf(v)]) || v;

// 録音の文。英語のページでは英語を出し、英語が無ければ日本語のまま lang="ja" を付けて出す
// （読み上げと、漢字の字形のため）。日本語のページは日本語だけ
// 訳さないタグも、英語のページでは日本語の文字を含むものに lang="ja" を付ける
const KANA_KANJI = /[\u3040-\u30ff\u3400-\u9fff]/;
const tagLang = (t) => (EN && KANA_KANJI.test(t) ? 'ja' : null);

function words(r, key, ja) {
  if (!EN) return ja;
  const en = r.en?.[key];
  if (en) return en;
  return ja ? el('span', { lang: 'ja' }, ja) : ja;
}

function fmtDuration(sec) {
  const s = Math.round(sec);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const ss = String(s % 60).padStart(2, '0');
  return h ? `${h}:${String(m).padStart(2, '0')}:${ss}` : `${m}:${ss}`;
}

// 読み上げ用の長さ（シークバーの aria-valuetext）。「1:23」ではなく「1分23秒」と読ませる
function fmtSpoken(sec) {
  const s = Math.max(0, Math.round(sec));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const ss = s % 60;
  if (!EN) return (h ? `${h}時間` : '') + (h || m ? `${m}分` : '') + `${ss}秒`;
  const unit = (n, w) => `${n} ${w}${n === 1 ? '' : 's'}`;
  return [h ? unit(h, 'hour') : null, h || m ? unit(m, 'minute') : null, unit(ss, 'second')].filter(Boolean).join(' ');
}

function fmtDate(d) {
  const [y, m, day] = d.split('-');
  return EN ? `${Number(day)} ${MONTHS[Number(m) - 1]} ${y}` : `${y}年${Number(m)}月${Number(day)}日`;
}

// 分類の絞り込みは、主な音でもほかに聞こえる音でも、どれかに当たれば出す
function filtered() {
  return all.filter((r) => (sourceFilter === 'all' || r.sources.includes(sourceFilter))
    && (!tagFilter || r.tags.includes(tagFilter)));
}

function toGeoJSON(list) {
  return {
    type: 'FeatureCollection',
    features: list.map((r) => ({
      type: 'Feature',
      geometry: { type: 'Point', coordinates: [r.lon, r.lat] },
      properties: { id: r.id, main: r.sources[0] },
    })),
  };
}

// ---- 地図 ----

function colorExpression() {
  const pairs = defs.order.flatMap((k) => [k, defs.sources[k].color]);
  return pairs.length ? ['match', ['get', 'main'], ...pairs, '#888'] : '#888';
}

function highlight() {
  if (!map?.getLayer('points')) return;
  const isSel = ['==', ['get', 'id'], selected || ''];
  map.setPaintProperty('points', 'circle-radius', ['case', isSel, 11, 7]);
  map.setPaintProperty('points', 'circle-stroke-width', ['case', isSel, 3, 2]);
}

function addLayers() {
  map.addSource('rec', {
    type: 'geojson', data: toGeoJSON(filtered()), cluster: true, clusterRadius: 36, clusterMaxZoom: 11,
  });
  map.addLayer({
    id: 'clusters', type: 'circle', source: 'rec', filter: ['has', 'point_count'],
    paint: {
      'circle-color': '#1f2328', 'circle-opacity': 0.85,
      'circle-radius': ['step', ['get', 'point_count'], 13, 10, 17, 50, 22],
      'circle-stroke-width': 2, 'circle-stroke-color': '#fff',
    },
  });
  map.addLayer({
    id: 'cluster-count', type: 'symbol', source: 'rec', filter: ['has', 'point_count'],
    layout: {
      'text-field': ['get', 'point_count_abbreviated'], 'text-font': ['Noto Sans Bold'],
      'text-size': 12, 'text-allow-overlap': true,
    },
    paint: { 'text-color': '#fff' },
  });
  map.addLayer({
    id: 'points', type: 'circle', source: 'rec', filter: ['!', ['has', 'point_count']],
    paint: {
      'circle-color': colorExpression(), 'circle-radius': 7,
      'circle-stroke-width': 2, 'circle-stroke-color': '#fff',
    },
  });
  highlight();
}

function spin() {
  if (!spinning || !map || map.getZoom() > 3 || document.hidden) return;
  const c = map.getCenter();
  c.lng -= 8;
  map.easeTo({ center: c, duration: 2500, easing: (t) => t });
}

function stopSpin() {
  spinning = false;
}

// 地名はページの言葉（日本語か英語）の名前があればそれを、無ければ元の表示（ラテン文字と現地の文字）を出す
function localLabels() {
  const name = EN ? 'name:en' : 'name:ja';
  for (const layer of map.getStyle().layers) {
    const field = layer.layout?.['text-field'];
    if (field && JSON.stringify(field).includes('"name')) {
      map.setLayoutProperty(layer.id, 'text-field', ['coalesce', ['get', name], field]);
    }
  }
}

function showPeek(e) {
  const f = e.features[0];
  const r = byId.get(f.properties.id);
  if (!r) return;
  const g = mainOf(r);
  const place = words(r, 'place', r.place);
  peek.setLngLat(f.geometry.coordinates).setDOMContent(el('div', { class: 'peek-body' },
    r.photos[0] ? el('img', { src: r.photos[0].thumb, alt: '' }) : null,
    el('strong', {}, words(r, 'title', r.title)),
    el('span', { class: 'card-meta' }, el('span', { class: 'dot', style: `--c:${g.color}` }), nameOf(g),
      place ? [' · ', place] : ''),
  )).addTo(map);
}

function initMap() {
  map = new maplibregl.Map({
    container: 'map', style: STYLE, center: [110, 20], zoom: 1.6, minZoom: 0.6, attributionControl: false,
  });
  // 出典は一覧に隠れない左下に。幅 640px 以下だけ、最初に見せてから 5 秒たつか地図を動かすとたたむ
  // （compact を渡さないと幅で切り替わる。引数なしの既定は、広い画面でもたためる設定になる）
  map.addControl(new maplibregl.AttributionControl({ compact: undefined }), 'bottom-left');
  map.addControl(new maplibregl.NavigationControl({ showCompass: false }), 'bottom-left');
  map.on('style.load', () => {
    map.setProjection({ type: 'globe' });
    localLabels();
    addLayers();
  });
  map.on('load', () => {
    spin();
    setTimeout(() => {
      map.getContainer().querySelector('.maplibregl-compact-show')?.classList.remove('maplibregl-compact-show');
    }, 5000);
  });
  map.on('moveend', () => {
    renderList();
    spin();
  });
  for (const ev of ['mousedown', 'touchstart', 'wheel', 'dragstart']) map.on(ev, stopSpin);
  document.addEventListener('visibilitychange', () => { if (!document.hidden) spin(); });

  // スマホ（シートが地図の下半分を覆う）では、点の無い所を押すと詳細と一覧を閉じて地図だけにする（× と同じ。
  // 再生は続ける）。点やまとまりを押したときは下の動き。引いて動かしたときは click にならない。
  // 点やまとまりの動き（詳細を開く・地図を動かす）より先に決める（動きを減らす設定では easeTo がすぐ動き、
  // 押した所から点がずれるので、後で見ると点の無い所に見えて、開いた詳細を閉じてしまう）。
  // 閉じるのは TAP_WAIT 待ってから。その間に次に触れたり地図が動き出したりしたら（2 回たたいて寄る・
  // たたいてから引いて寄る・指 2 本で寄る）、閉じない（スマホの OS の 1 回タップと同じ考え方）
  let tapTimer = 0;
  const cancelTap = () => { clearTimeout(tapTimer); tapTimer = 0; };
  map.on('click', (e) => {
    cancelTap();
    if (!NARROW.matches || $('#panel').hidden) return;
    if (map.queryRenderedFeatures(e.point, { layers: ['clusters', 'points'] }).length) return;
    tapTimer = setTimeout(() => {
      tapTimer = 0;
      if (!$('#panel').hidden) toMap();
    }, TAP_WAIT);
  });
  for (const ev of ['touchstart', 'mousedown', 'movestart', 'zoomstart']) map.on(ev, cancelTap);
  map.on('click', 'clusters', async (e) => {
    const f = e.features[0];
    const zoom = await map.getSource('rec').getClusterExpansionZoom(f.properties.cluster_id);
    map.easeTo({ center: f.geometry.coordinates, zoom });
  });
  map.on('click', 'points', (e) => open(e.features[0].properties.id, { fly: false }));
  for (const layer of ['clusters', 'points']) {
    map.on('mouseenter', layer, () => { map.getCanvas().style.cursor = 'pointer'; });
    map.on('mouseleave', layer, () => { map.getCanvas().style.cursor = ''; });
  }
  if (matchMedia('(hover: hover)').matches) {
    peek = new maplibregl.Popup({ closeButton: false, closeOnClick: false, offset: 12, className: 'peek' });
    map.on('mouseenter', 'points', showPeek);
    map.on('mouseleave', 'points', () => peek.remove());
  }
}

// ---- 絞り込み ----

function renderFilters() {
  const btn = (key, label, color) => el('button', {
    class: `filter${sourceFilter === key ? ' on' : ''}`,
    style: color ? `--c:${color}` : null,
    'aria-pressed': sourceFilter === key ? 'true' : 'false',
    onclick: () => { sourceFilter = key; renderFilters(); update(); },
  }, color ? el('span', { class: 'dot' }) : null, label);
  fill($('#filters'),
    btn('all', T.all),
    ...defs.order.map((k) => btn(k, nameOf(defs.sources[k]), defs.sources[k].color)),
    tagFilter ? el('button', { class: 'filter on tag-filter', title: T.clearTag, lang: tagLang(tagFilter), onclick: () => setTag(null) }, `#${tagFilter} ×`) : null,
  );
}

function setTag(tag) {
  tagFilter = tag;
  renderFilters();
  if (tag) close();
  update();
}

function update() {
  map?.getSource('rec')?.setData(toGeoJSON(filtered()));
  lastListKey = '';
  renderList();
}

// ---- 一覧 ----

function inView() {
  const list = filtered();
  if (!map || map.getZoom() < LIST_ALL_BELOW_ZOOM) return list;
  const b = map.getBounds();
  return list.filter((r) => b.contains([r.lon, r.lat]));
}

function card(r) {
  const g = mainOf(r);
  const p = r.photos[0];
  const place = words(r, 'place', r.place);
  return el('li', {}, el('button', { class: 'card', onclick: () => open(r.id, { fly: true }) },
    p ? el('img', { src: p.thumb, alt: '', loading: 'lazy', width: 96, height: 72 })
      : el('span', { class: 'noimg', style: `--c:${g.color}` }),
    el('span', { class: 'card-body' },
      el('span', { class: 'card-title' }, words(r, 'title', r.title)),
      el('span', { class: 'card-meta' }, el('span', { class: 'dot', style: `--c:${g.color}` }), nameOf(g),
        place ? [' · ', place] : ''),
      el('span', { class: 'card-meta' }, fmtDate(r.date), r.duration ? ` · ${fmtDuration(r.duration)}` : ''),
    ),
  ));
}

function renderList() {
  const items = inView();
  $('#list-toggle').textContent = all.length ? T.listN(items.length) : T.list;
  if (!listOpen || !$('#detail').hidden) return;
  const key = `${sourceFilter}|${tagFilter}|${items.map((r) => r.id).join(',')}`;
  if (key === lastListKey) return;
  lastListKey = key;
  $('#count').textContent = all.length === 0 ? T.none : items.length ? T.count(items.length) : T.emptyHere;
  $('#list').replaceChildren(...items.map(card));
}

// 一覧と詳細の出し入れ。どちらも閉じていれば、パネルごと隠して地図だけにする
function updatePanel() {
  const detailOpen = !$('#detail').hidden;
  $('#panel').hidden = !(listOpen || detailOpen);
  $('#panel-list').hidden = detailOpen || !listOpen;
  document.body.classList.toggle('panel-open', !$('#panel').hidden);
  $('#list-toggle').setAttribute('aria-expanded', String(listOpen));
}

function setListOpen(on) {
  listOpen = on;
  lastListKey = '';
  updatePanel();
  renderList();
}

$('#list-toggle').addEventListener('click', () => { close(); setListOpen(true); });
$('#list-close').addEventListener('click', () => setListOpen(false));

// ---- 詳細 ----

function gallery(photos) {
  const first = photos[0];
  const main = el('img', { class: 'photo', src: first.src, alt: '', width: first.w, height: first.h });
  const thumbs = photos.length > 1
    ? el('div', { class: 'thumbs' }, photos.map((p) => el('button', {
      'aria-label': T.photo,
      onclick: () => { main.src = p.src; main.width = p.w; main.height = p.h; },
    }, el('img', { src: p.thumb, alt: '' }))))
    : null;
  return el('figure', { class: 'gallery' }, main, thumbs);
}

// Edited（手を入れた MP3）と Original（録ったままの MP3。ファイルとデータでは raw）を切り替える。
// raw がまだ無ければ出さない。鳴らしている途中で替えると、同じ場面から続ける
// （手を入れた MP3 は、原本の頭を rawOffset 秒切ってある）。
// 位置は src の #t= で渡す（読み込みを待ってから位置を入れて鳴らすと、iPhone では押した扱いにならず鳴らない）。
// 読み込みの間は位置が 0 に戻っているので、その間にまた押されたら、最後に頼んだ位置から替える
// どちらを鳴らしているかと最後に頼んだ位置は track に持つ（詳細を閉じて開き直しても、鳴らしている方のまま）
function versions(track) {
  const { r, audio } = track;
  if (!r.raw) return null;
  const buttons = [false, true].map((isRaw) => el('button', {
    type: 'button', 'aria-pressed': String(isRaw === track.raw), onclick: () => choose(isRaw),
  }, isRaw ? 'Original' : 'Edited'));
  function choose(toRaw) {
    if (toRaw === track.raw) return;
    const t = audio.readyState >= HTMLMediaElement.HAVE_METADATA ? audio.currentTime : track.asked;
    const wasPlaying = !audio.paused;
    track.raw = toRaw;
    buttons.forEach((b, i) => b.setAttribute('aria-pressed', String((i === 1) === track.raw)));
    const off = r.rawOffset || 0;
    track.asked = t > 0 ? (track.raw ? t + off : Math.max(0, t - off)) : 0;
    audio.src = (track.raw ? r.raw : r.audio) + (track.asked > 0 ? `#t=${track.asked.toFixed(2)}` : '');
    if (wasPlaying) audio.play().catch(() => {});
  }
  return el('div', { class: 'versions', role: 'group', 'aria-label': T.versions }, buttons);
}

function renderDetail(r) {
  const rows = [];
  // 共通の項目、続いて付いている分類の項目
  for (const f of [...defs.shared, ...r.sources.flatMap((k) => sourceOf(k).fields)]) {
    const v = r.details[f.key];
    if (v == null) continue;
    const value = f.type === 'text'
      ? (f.translate ? words(r, f.key, v) : v)
      : [].concat(v).map((x) => optionName(f, x)).join(T.sep);
    rows.push(el('dt', {}, nameOf(f)), el('dd', {}, value));
  }
  releaseShown();
  // 鳴らしている録音を開いたときは、その <audio> をプレーヤーから詳細へ戻して、鳴らしたまま見せる
  shown = playing?.r === r ? playing : newTrack(r);
  const { audio } = shown;
  const place = words(r, 'place', r.place);
  const note = words(r, 'note', r.note);
  fill($('#detail'),
    el('div', { class: 'detail-top' },
      // 一覧から来たときは一覧へ戻る。× は一覧も閉じて地図だけにする（地図の点から来たときは × だけ）
      listOpen ? el('button', { class: 'back', onclick: close }, T.toList) : null,
      el('span', { class: 'detail-actions' },
        ADMIN ? el('a', { class: 'admin-edit', href: `/admin/?edit=${encodeURIComponent(r.id)}` }, T.edit) : null,
        el('button', { class: 'close', 'aria-label': T.toMap, title: T.toMap, onclick: toMap }, '×'))),
    r.photos.length ? gallery(r.photos) : null,
    el('h2', {}, words(r, 'title', r.title)),
    // 主な音、続いてほかに聞こえる音。点と名前は折り返しで離さない
    el('p', { class: 'meta' }, r.sources.flatMap((k, i) => [i ? (EN ? ' · ' : '・') : null, el('span', { class: 'src' },
      el('span', { class: 'dot', style: `--c:${sourceOf(k).color}` }), nameOf(sourceOf(k)))])),
    el('p', { class: 'meta' }, fmtDate(r.date),
      place ? [' · ', place] : '', r.duration ? ` · ${fmtDuration(r.duration)}` : ''),
    versions(shown),
    audio,
    rows.length ? el('dl', { class: 'fields' }, rows) : null,
    note ? el('p', { class: 'note' }, note) : null,
    r.tags.length ? el('ul', { class: 'tags' }, r.tags.map((t) => el('li', {},
      el('button', { lang: tagLang(t), onclick: () => setTag(t) }, `#${t}`)))) : null,
  );
  $('#detail').hidden = false;
  updatePanel();
  renderDock();
  $('#panel').scrollTop = 0;
}

// ---- 音とプレーヤー ----

function newTrack(r) {
  // 長さが出るように、先頭（メタデータ）だけ読んでおく
  const audio = el('audio', {
    controls: true, preload: 'metadata', src: r.audio, controlslist: 'nodownload noplaybackrate',
    oncontextmenu: (e) => e.preventDefault(),
  });
  const track = { r, audio, raw: false, asked: 0 }; // asked：最後に頼んだ位置（その src の読み込みが済むまで使う）
  audio.addEventListener('play', () => {
    // 別の録音を鳴らし始めたら、前に鳴らしていた録音（下のプレーヤーにある）は止めて外す
    if (playing && playing !== track) stopTrack(playing);
    playing = track;
    sessionMeta(track);
    renderDock();
  });
  // iOS は、鳴り始める前に登録したロック画面の操作を捨てることがあるので、鳴り始めるたびに登録し直す
  audio.addEventListener('playing', () => { if (track === playing) sessionActions(); });
  audio.addEventListener('pause', () => {
    if (track === playing && MS) MS.playbackState = 'paused';
    renderDock();
  });
  audio.addEventListener('timeupdate', dockTime);
  audio.addEventListener('loadedmetadata', dockTime);
  audio.addEventListener('durationchange', dockTime);
  for (const ev of ['play', 'loadedmetadata', 'durationchange', 'seeked', 'pause', 'ratechange']) {
    audio.addEventListener(ev, () => sessionPosition(track));
  }
  // プレーヤーで鳴らしていた録音が終わったら、プレーヤーを片付ける（詳細にあるときは、そのまま残す）
  audio.addEventListener('ended', () => { if (track !== shown) stopTrack(track); });
  return track;
}

function stopTrack(track) {
  track.audio.pause();
  track.audio.remove();
  if (playing === track) {
    playing = null;
    sessionClear();
  }
  renderDock();
}

// 位置を sec 秒動かす（0 と末尾で止める）。長さが分かるまでは動かさない
function skip(audio, sec) {
  if (!Number.isFinite(audio.duration)) return;
  audio.currentTime = Math.min(Math.max(audio.currentTime + sec, 0), audio.duration);
}

// 詳細から録音を外すとき（閉じる・別の録音を開く）。鳴っていれば止めずにプレーヤーへ移す。
// 鳴っていなければ、その録音の <audio> は捨てる（一時停止していた位置は残さない）
function releaseShown() {
  const track = shown;
  if (!track) return;
  shown = null;
  if (track === playing && !track.audio.paused) {
    dock().append(track.audio); // 同じ処理の中で移すので、ブラウザは止めない
    renderDock();
  } else if (track === playing) {
    stopTrack(track);
  } else {
    track.audio.pause();
  }
}

// 下の小さなプレーヤー。前の HTML がキャッシュに残っていても出せるよう、ここで作って body に足す。
// <audio> はこの中に隠して置く。上の段に戻す・再生／一時停止・進めると、タイトル（押すと詳細を開く）と ×、
// 下の段にシークバーと経過時間を出す
let scrubbing = false; // シークバーを動かしている途中（離すまで位置は入れず、時刻だけ替える）

function endScrub() {
  setTimeout(() => {
    if (!scrubbing) return;
    scrubbing = false;
    dockTime();
  });
}

function dock() {
  let d = $('#dock');
  if (d) return d;
  const skipButton = (cls, label, sec, text) => el('button', {
    class: `dock-skip ${cls}`, type: 'button', 'aria-label': label, title: label,
    onclick: () => { if (playing) skip(playing.audio, sec); },
  }, text);
  d = el('div', { id: 'dock', class: 'dock', role: 'region', 'aria-label': T.player, hidden: true },
    el('div', { class: 'dock-row' },
      skipButton('dock-back', T.back, -SKIP, `−${SKIP}`),
      el('button', { class: 'dock-play', type: 'button', onclick: () => {
        const a = playing?.audio;
        if (!a) return;
        if (a.paused) a.play().catch(() => {}); else a.pause();
      } }),
      skipButton('dock-fwd', T.fwd, SKIP, `+${SKIP}`),
      el('button', { class: 'dock-title', type: 'button', title: T.openRec, onclick: () => {
        if (playing) open(playing.r.id, { fly: true });
      } }),
      el('button', { class: 'close dock-stop', type: 'button', 'aria-label': T.stop, title: T.stop, onclick: () => {
        if (playing) stopTrack(playing);
      } }, '×')),
    el('div', { class: 'dock-row' },
      // つまみは透明にして、黒丸（.dock-knob）は別に重ねて描く（下の style.css）。
      // 矢印キーでも動く（1 秒ずつ。input と change が続けて来る）。ドラッグは離したときに change が来る。
      // 動かし始めた値に戻して離すと change が来ないので、離したとき・外れたときにも動かしている途中を下ろす
      // （change が来るときは先に来て下ろしてあるので、何もしない）
      el('span', { class: 'dock-bar' }, el('input', {
        class: 'dock-seek', type: 'range', min: '0', max: '0', step: '1', value: '0', 'aria-label': T.seek,
        oninput: () => { scrubbing = true; dockTime(); },
        onchange: (e) => {
          scrubbing = false;
          const a = playing?.audio;
          if (a && Number.isFinite(a.duration)) a.currentTime = Math.min(Number(e.target.value), a.duration);
          dockTime();
        },
        onpointerup: endScrub, onpointercancel: endScrub, onblur: endScrub,
      }), el('span', { class: 'dock-knob' })),
      el('span', { class: 'dock-time' })));
  document.body.append(d);
  return d;
}

// プレーヤーは、鳴らした録音があり、それを詳細に出していないときだけ出す
function renderDock() {
  const d = dock();
  const on = Boolean(playing) && playing !== shown;
  d.hidden = !on;
  document.body.classList.toggle('dock-open', on);
  if (!on) {
    scrubbing = false;
    return;
  }
  const paused = playing.audio.paused;
  const b = $('.dock-play', d);
  b.textContent = paused ? '▶' : '❚❚';
  b.setAttribute('aria-label', paused ? T.play : T.pause);
  fill($('.dock-title', d), words(playing.r, 'title', playing.r.title));
  dockTime();
}

// 経過時間とシークバー。長さが分かるまで（読み込みの間）はシークバーを押せなくする
function dockTime() {
  const d = $('#dock');
  if (!d || d.hidden || !playing) return;
  const a = playing.audio;
  const known = Number.isFinite(a.duration) && a.duration > 0;
  const total = known ? a.duration : playing.r.duration;
  const seek = $('.dock-seek', d);
  seek.disabled = !known;
  if (!known) scrubbing = false;
  if (!scrubbing) {
    seek.max = known ? String(a.duration) : '0';
    seek.value = String(known ? a.currentTime : 0);
  }
  // 黒丸の位置（0〜1）。つまみと同じ所に置く
  const max = Number(seek.max);
  seek.parentNode.style.setProperty('--f', String(max > 0 ? Number(seek.value) / max : 0));
  const t = scrubbing ? Number(seek.value) : a.currentTime;
  $('.dock-time', d).textContent = fmtDuration(t) + (total ? ` / ${fmtDuration(total)}` : '');
  seek.setAttribute('aria-valuetext', fmtSpoken(t) + (total ? ` / ${fmtSpoken(total)}` : ''));
}

// ---- ロック画面・通知（Media Session） ----
// 鳴らしている録音（詳細の中でもプレーヤーでも）のタイトル・場所・1 枚目の写真を出し、
// 再生・一時停止・戻す・進める・位置の移動を受ける。前後の曲は無い（1 つずつ聴く）
const MS = 'mediaSession' in navigator ? navigator.mediaSession : null;

function sessionMeta(track) {
  if (!MS || typeof MediaMetadata === 'undefined') return;
  const { r } = track;
  try {
    MS.metadata = new MediaMetadata({
      title: (EN && r.en?.title) || r.title,
      artist: (EN && r.en?.place) || r.place || '',
      album: 'fieldrec',
      artwork: r.photos.length ? [{ src: r.photos[0].thumb, type: 'image/webp' }] : [],
    });
  } catch { /* 出せなくても鳴らすのは続ける */ }
  MS.playbackState = 'playing';
}

function sessionActions() {
  if (!MS) return;
  const set = (action, fn) => {
    try { MS.setActionHandler(action, fn); } catch { /* このブラウザに無い操作 */ }
  };
  set('play', () => playing?.audio.play().catch(() => {}));
  set('pause', () => playing?.audio.pause());
  set('seekbackward', (e) => { if (playing) skip(playing.audio, -(e.seekOffset || SKIP)); });
  set('seekforward', (e) => { if (playing) skip(playing.audio, e.seekOffset || SKIP); });
  set('seekto', (e) => {
    const a = playing?.audio;
    if (!a || !Number.isFinite(a.duration)) return;
    const t = Math.min(Math.max(e.seekTime, 0), a.duration);
    if (e.fastSeek && 'fastSeek' in a) a.fastSeek(t); else a.currentTime = t;
  });
  set('previoustrack', null);
  set('nexttrack', null);
}

// ロック画面のバーの長さと位置。位置が長さを越えると例外になるので詰める
function sessionPosition(track) {
  if (!MS?.setPositionState || track !== playing) return;
  const a = track.audio;
  if (!Number.isFinite(a.duration) || a.duration <= 0) return;
  try {
    MS.setPositionState({
      duration: a.duration, playbackRate: a.playbackRate || 1,
      position: Math.min(Math.max(a.currentTime, 0), a.duration),
    });
  } catch { /* 出せなくても鳴らすのは続ける */ }
}

function sessionClear() {
  if (!MS) return;
  MS.metadata = null;
  MS.playbackState = 'none';
  try { MS.setPositionState?.(); } catch { /* 消せなくても次に鳴らすときに上書きする */ }
}

// 言葉を替えるリンク（日本語 ⇄ English）。開いている録音を # で渡し、替えた先でも開く
function syncLang() {
  const a = $('#lang');
  if (!a) return; // キャッシュに残った前の HTML には無い
  a.href = a.getAttribute('href').split('#')[0] + (selected ? `#${encodeURIComponent(selected)}` : '');
}

function open(id, { fly }) {
  const r = byId.get(id);
  if (!r) return;
  stopSpin();
  selected = id;
  syncLang();
  highlight();
  if (location.hash !== `#${id}`) history.replaceState(null, '', `#${id}`);
  if (fly && map) map.flyTo({ center: [r.lon, r.lat], zoom: Math.max(map.getZoom(), 9), essential: true });
  // 狭い画面では詳細のシートが地図の下を覆うので、押した点がシートに隠れないよう地図の真ん中へ寄せる
  // （広い画面では、押した点はそのまま見えているので動かさない）
  else if (map && NARROW.matches) map.easeTo({ center: [r.lon, r.lat] });
  renderDetail(r);
}

function close() {
  const d = $('#detail');
  if (d.hidden) return;
  releaseShown();
  d.hidden = true;
  d.replaceChildren();
  updatePanel();
  selected = null;
  syncLang();
  highlight();
  history.replaceState(null, '', location.pathname + location.search);
  lastListKey = '';
  renderList();
  renderDock();
}

// 詳細の ×（スマホでは点の無い所の地図を押しても）：詳細も一覧も閉じて、地図だけに戻る
function toMap() {
  close();
  if (listOpen) setListOpen(false);
}

document.addEventListener('keydown', (e) => {
  if (e.key !== 'Escape') return;
  if (!$('#detail').hidden) close();
  else if (listOpen) setListOpen(false);
});
window.addEventListener('hashchange', () => {
  const id = decodeURIComponent(location.hash.slice(1));
  if (id) open(id, { fly: true });
});

// ---- 起動 ----

// キャッシュに残った前の HTML には「録音を足す」が無い
if (ADMIN && $('#admin-add')) $('#admin-add').hidden = false;

async function load() {
  const get = (path) => fetch(path, { cache: 'no-cache' }).then((r) => {
    if (!r.ok) throw new Error(`${path}: ${r.status}`);
    return r.json();
  });
  const [g, data] = await Promise.all([get(at('data/definitions.json')), get(at('data/recordings.json'))]);
  defs = g;
  all = data.features.map((f) => ({
    ...f.properties, lon: f.geometry.coordinates[0], lat: f.geometry.coordinates[1],
    audio: at(f.properties.audio),
    raw: f.properties.raw ? at(f.properties.raw) : null,
    rawOffset: f.properties.raw_offset || 0,
    photos: f.properties.photos.map((p) => ({ ...p, src: at(p.src), thumb: at(p.thumb) })),
  }));
  byId = new Map(all.map((r) => [r.id, r]));
}

(async () => {
  try {
    await load();
  } catch (e) {
    setListOpen(true);
    $('#count').textContent = T.failed(e.message);
    return;
  }
  renderFilters();
  try {
    initMap();
  } catch {
    // WebGL が使えないときも、一覧からは聴ける
    $('#map').classList.add('unavailable');
    listOpen = true;
    updatePanel();
  }
  renderList();
  const id = decodeURIComponent(location.hash.slice(1));
  if (id) open(id, { fly: true });
})();
