'use strict';
// fieldrec の公開ページ。静的ファイル（data/*.json・MP3・写真）だけで動く。
// 地球儀を回して探し、点を押すと写真と音が出る。一覧は開いたときだけ出す。
// 地図を描くのは見る人のブラウザ（MapLibre GL）。タイルは OpenFreeMap から直接読む。

const STYLE = 'https://tiles.openfreemap.org/styles/positron';
const LIST_ALL_BELOW_ZOOM = 2.5; // これより引いているときは、全件を一覧に出す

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

// 音の分類。録音には主な音（先頭）と、ほかに聞こえる音が付いている。点の色は主な音で決まる
const sourceOf = (key) => defs.sources[key] || { label: key, color: '#888', fields: [] };
const mainOf = (r) => sourceOf(r.sources[0]);

function fmtDuration(sec) {
  const s = Math.round(sec);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const ss = String(s % 60).padStart(2, '0');
  return h ? `${h}:${String(m).padStart(2, '0')}:${ss}` : `${m}:${ss}`;
}

function fmtDate(d) {
  const [y, m, day] = d.split('-');
  return `${y}年${Number(m)}月${Number(day)}日`;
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

// 地名は日本語の名前があればそれを、無ければ元の表示（ラテン文字と現地の文字）を出す
function japaneseLabels() {
  for (const layer of map.getStyle().layers) {
    const field = layer.layout?.['text-field'];
    if (field && JSON.stringify(field).includes('"name')) {
      map.setLayoutProperty(layer.id, 'text-field', ['coalesce', ['get', 'name:ja'], field]);
    }
  }
}

function showPeek(e) {
  const f = e.features[0];
  const r = byId.get(f.properties.id);
  if (!r) return;
  const g = mainOf(r);
  peek.setLngLat(f.geometry.coordinates).setDOMContent(el('div', { class: 'peek-body' },
    r.photos[0] ? el('img', { src: r.photos[0].thumb, alt: '' }) : null,
    el('strong', {}, r.title),
    el('span', { class: 'card-meta' }, el('span', { class: 'dot', style: `--c:${g.color}` }), g.label,
      r.place ? ` · ${r.place}` : ''),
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
    japaneseLabels();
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
    btn('all', 'すべて'),
    ...defs.order.map((k) => btn(k, defs.sources[k].label, defs.sources[k].color)),
    tagFilter ? el('button', { class: 'filter on tag-filter', title: 'タグの絞り込みを外す', onclick: () => setTag(null) }, `#${tagFilter} ×`) : null,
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
  return el('li', {}, el('button', { class: 'card', onclick: () => open(r.id, { fly: true }) },
    p ? el('img', { src: p.thumb, alt: '', loading: 'lazy', width: 96, height: 72 })
      : el('span', { class: 'noimg', style: `--c:${g.color}` }),
    el('span', { class: 'card-body' },
      el('span', { class: 'card-title' }, r.title),
      el('span', { class: 'card-meta' }, el('span', { class: 'dot', style: `--c:${g.color}` }), g.label,
        r.place ? ` · ${r.place}` : ''),
      el('span', { class: 'card-meta' }, fmtDate(r.date), r.duration ? ` · ${fmtDuration(r.duration)}` : ''),
    ),
  ));
}

function renderList() {
  const items = inView();
  $('#list-toggle').textContent = all.length ? `一覧（${items.length} 件）` : '一覧';
  if (!listOpen || !$('#detail').hidden) return;
  const key = `${sourceFilter}|${tagFilter}|${items.map((r) => r.id).join(',')}`;
  if (key === lastListKey) return;
  lastListKey = key;
  $('#count').textContent = all.length === 0
    ? 'まだ録音がありません'
    : items.length ? `${items.length} 件の録音` : 'この範囲に録音はありません';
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
      'aria-label': '写真を切り替える',
      onclick: () => { main.src = p.src; main.width = p.w; main.height = p.h; },
    }, el('img', { src: p.thumb, alt: '' }))))
    : null;
  return el('figure', { class: 'gallery' }, main, thumbs);
}

function renderDetail(r) {
  const rows = [];
  // 共通の項目、続いて付いている分類の項目
  for (const f of [...defs.shared, ...r.sources.flatMap((k) => sourceOf(k).fields)]) {
    const v = r.details[f.key];
    if (v == null) continue;
    rows.push(el('dt', {}, f.label), el('dd', {}, [].concat(v).join('、')));
  }
  // 長さが出るように、先頭（メタデータ）だけ読んでおく
  const audio = el('audio', {
    controls: true, preload: 'metadata', src: r.audio, controlslist: 'nodownload noplaybackrate',
    oncontextmenu: (e) => e.preventDefault(),
  });
  // 管理画面を開いたことのあるブラウザ（印がある）にだけ、この録音の編集への入り口を出す。
  // 印は見た目だけのもので、/admin は Access が守る。サーバーには何も聞かない
  let admin = false;
  try { admin = localStorage.getItem('fieldrec-admin') === '1'; } catch { /* 読めなければ出さない */ }
  fill($('#detail'),
    el('div', { class: 'detail-top' },
      el('button', { class: 'back', onclick: close }, listOpen ? '← 一覧へ' : '← 地図へ'),
      admin ? el('a', { class: 'admin-edit', href: `/admin/?edit=${encodeURIComponent(r.id)}` }, '編集') : null),
    r.photos.length ? gallery(r.photos) : null,
    el('h2', {}, r.title),
    // 主な音、続いてほかに聞こえる音。点と名前は折り返しで離さない
    el('p', { class: 'meta' }, r.sources.flatMap((k, i) => [i ? '・' : null, el('span', { class: 'src' },
      el('span', { class: 'dot', style: `--c:${sourceOf(k).color}` }), sourceOf(k).label)])),
    el('p', { class: 'meta' }, fmtDate(r.date),
      r.place ? ` · ${r.place}` : '', r.duration ? ` · ${fmtDuration(r.duration)}` : ''),
    audio,
    rows.length ? el('dl', { class: 'fields' }, rows) : null,
    r.note ? el('p', { class: 'note' }, r.note) : null,
    r.tags.length ? el('ul', { class: 'tags' }, r.tags.map((t) => el('li', {},
      el('button', { onclick: () => setTag(t) }, `#${t}`)))) : null,
  );
  $('#detail').hidden = false;
  updatePanel();
  $('#panel').scrollTop = 0;
}

function open(id, { fly }) {
  const r = byId.get(id);
  if (!r) return;
  stopSpin();
  selected = id;
  highlight();
  if (location.hash !== `#${id}`) history.replaceState(null, '', `#${id}`);
  if (fly && map) map.flyTo({ center: [r.lon, r.lat], zoom: Math.max(map.getZoom(), 9), essential: true });
  renderDetail(r);
}

function close() {
  const d = $('#detail');
  if (d.hidden) return;
  d.querySelector('audio')?.pause();
  d.hidden = true;
  d.replaceChildren();
  updatePanel();
  selected = null;
  highlight();
  history.replaceState(null, '', location.pathname + location.search);
  lastListKey = '';
  renderList();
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

async function load() {
  const get = (path) => fetch(path, { cache: 'no-cache' }).then((r) => {
    if (!r.ok) throw new Error(`${path}: ${r.status}`);
    return r.json();
  });
  const [g, data] = await Promise.all([get('data/definitions.json'), get('data/recordings.json')]);
  defs = g;
  all = data.features.map((f) => ({
    ...f.properties, lon: f.geometry.coordinates[0], lat: f.geometry.coordinates[1],
  }));
  byId = new Map(all.map((r) => [r.id, r]));
}

(async () => {
  try {
    await load();
  } catch (e) {
    setListOpen(true);
    $('#count').textContent = `読み込めませんでした（${e.message}）`;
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
