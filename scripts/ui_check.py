"""画面の通しの確認：管理画面でアップロード（タグの札と候補、英訳を頼む文と貼った英訳を含む） → 公開ページの地球儀・詳細・
絞り込み・編集への入り口・英語のページ → スマホの幅 → 編集で聴く・マスタリングの上書き → 写真が先・音声が先の登録
・登録した写真を消す
→ 一覧の検索と絞り込み（英語なし）・切る候補 → 英語の無い録音の英語のページ。

scripts/ui-check.sh から呼ぶ。引数：サーバーの URL、素材のディレクトリ、スクリーンショットの置き場所。
失敗したら 0 以外で終わる。
"""

import base64
import re
import shutil
import struct
import subprocess
import sys
import time
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

from playwright.sync_api import Error as PlaywrightError
from playwright.sync_api import sync_playwright

BASE, WORK, SHOTS = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3])
SHOTS.mkdir(parents=True, exist_ok=True)
errors: list[str] = []
failures: list[str] = []
# 写真に入れる位置（Doi Suthep）と、撮った日の入った写真の位置（京都）
LAT, LON = 18.8048, 98.9216
KLAT, KLON = 35.0116, 135.7681


def check(ok: bool, what: str) -> None:
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        failures.append(what)


# 一覧の行（.item-link）を押して、編集の画面が開くまで待つ。開くのは hashchange が届いてからなので、
# 待たずに写真を選ぶなどすると、まだ出ている「新しく足す」のフォームに入ってしまう
def open_edit(link) -> None:
    page = link.page
    rid = link.get_attribute("href").split("/edit/")[-1]
    link.click()
    page.wait_for_function(f"editing === {rid!r} && !document.querySelector('#record-head').hidden", timeout=15000)


# 下のプレーヤー（#dock）が、sel のどれか（見えているもの）に重なっているか。
# 見えているかは計算したスタイルと幅で見る（position: fixed の要素は offsetParent が null なので使えない。
# 祖先が display: none なら幅が 0 になる）
DOCK_OVERLAP = """(sel) => { const d = document.querySelector('#dock').getBoundingClientRect();
  return [...document.querySelectorAll(sel)].filter((e) => {
    const s = getComputedStyle(e); return s.display !== 'none' && s.visibility !== 'hidden'; }).some((e) => {
    const r = e.getBoundingClientRect();
    return r.width && r.left < d.right && d.left < r.right && r.top < d.bottom && d.top < r.bottom; }); }"""

# 右下の隅のリンク（#corner：言葉を替える、録音を足す）が地図の出典に重なっていないか。
# "hidden"（出していない）、"clear"、"overlap"
LANG_CLEAR = """() => {
  const l = document.querySelector('#corner'), s = getComputedStyle(l);
  if (s.display === 'none' || s.visibility === 'hidden') return 'hidden';
  const a = l.getBoundingClientRect(), b = document.querySelector('.maplibregl-ctrl-attrib').getBoundingClientRect();
  return a.right <= b.left || b.right <= a.left || a.bottom <= b.top || b.bottom <= a.top ? 'clear' : 'overlap';
}"""


def watch(page, name: str) -> None:
    # 地図の移動やページの移動で取り消された読み込み（ERR_ABORTED）は失敗ではない。取り消されると
    # MapLibre もコンソールに「Failed to fetch (0): <URL>」と出すので、同じ URL の分は数えない
    aborted: set[str] = set()

    def on_console(m) -> None:
        url = re.search(r"Failed to fetch \(0\): (\S+)", m.text)
        if m.type == "error" and not (url and url[1] in aborted):
            errors.append(f"{name} console: {m.text}")

    def on_failed(r) -> None:
        if "ERR_ABORTED" in (r.failure or ""):
            aborted.add(r.url)
        else:
            errors.append(f"{name} requestfailed: {r.url} {r.failure}")

    page.on("console", on_console)
    page.on("pageerror", lambda e: errors.append(f"{name} pageerror: {e}"))
    page.on("requestfailed", on_failed)


def with_exif(jpeg: bytes, order: str, gps=None, date=None) -> bytes:
    """JPEG に EXIF（GPS の位置と、撮った日 DateTimeOriginal だけ）を足す。order は ">"（MM）か "<"（II）。"""

    def pack(fmt: str, *a) -> bytes:
        return struct.pack(order + fmt, *a)

    def dms(x: float) -> bytes:
        x = abs(x)
        d = int(x)
        m = int((x - d) * 60)
        s = round(((x - d) * 60 - m) * 60 * 10000)
        return pack("6I", d, 1, m, 1, s, 10000)

    def ascii_entry(tag: int, ch: str) -> bytes:
        return pack("HHI", tag, 2, 2) + ch.encode() + b"\0\0\0"

    count = (date is not None) + (gps is not None)
    at = 8 + 2 + 12 * count + 4  # IFD0 の後ろ
    entries, tail = b"", b""
    if date is not None:  # Exif の IFD（タグの小さい順に並べる）
        exif = pack("H", 1) + pack("HHII", 0x9003, 2, 20, at + 18) + pack("I", 0) + date.encode().ljust(20, b"\0")
        entries += pack("HHII", 0x8769, 4, 1, at)
        tail += exif
        at += len(exif)
    if gps is not None:
        lat, lon = gps
        ifd = pack("H", 4) + ascii_entry(1, "N" if lat >= 0 else "S")
        ifd += pack("HHII", 2, 5, 3, at + 54) + ascii_entry(3, "E" if lon >= 0 else "W")
        ifd += pack("HHII", 4, 5, 3, at + 78) + pack("I", 0)
        entries += pack("HHII", 0x8825, 4, 1, at)
        tail += ifd + dms(lat) + dms(lon)
    head = (b"MM\0\x2a" if order == ">" else b"II\x2a\0") + pack("I", 8)
    tiff = head + pack("H", count) + entries + pack("I", 0) + tail
    app1 = b"\xff\xe1" + struct.pack(">H", 8 + len(tiff)) + b"Exif\0\0" + tiff
    return jpeg[:2] + app1 + jpeg[2:]


def read_exif(page, path: Path):
    """管理画面の readExif で、ファイルから位置と撮った日を読む。"""
    b64 = base64.b64encode(path.read_bytes()).decode()
    return page.evaluate(
        """async ([b64, name]) => {
            const bin = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
            return await readExif(new File([bin], name));
        }""",
        [b64, path.name],
    )


# 欄の下に出した誤り（その欄のたたんだ欄が開いているか、出ている知らせの文も）
field_error = """(sel) => {
    const input = document.querySelector(sel), m = document.querySelector('#message');
    return { open: Boolean(input.closest('details')?.open), error: input.nextElementSibling?.matches('.field-error')
             ? input.nextElementSibling.textContent : null, message: m.hidden ? '' : m.textContent };
}"""


def at(page) -> str:
    """決まった位置（「緯度, 経度」。無ければ空）。画面に出ている文と、送る値がそろっていることも見る。"""
    text = page.inner_text("#point")
    sent = page.evaluate("point ? `${point.lat}, ${point.lon}` : ''")
    return sent if text == (sent or "位置はまだ決めていません") else f"食い違い：{text} / {sent}"


def near(got, lat: float, lon: float) -> bool:
    return bool(got) and abs(got["lat"] - lat) < 1e-5 and abs(got["lon"] - lon) < 1e-5


plain = (WORK / "in/IMG_1234.jpg").read_bytes()
gps_jpg = WORK / "in/IMG_GPS.jpg"
gps_jpg.write_bytes(with_exif(plain, ">", gps=(LAT, LON)))
gps_le = WORK / "in/IMG_GPS_LE.jpg"
gps_le.write_bytes(with_exif(plain, "<", gps=(-33.8568, -151.2153)))
# 撮った日と位置（スマホの写真）、撮った日だけ（リトルエンディアン）
dated_jpg = WORK / "in/IMG_DATED.jpg"
dated_jpg.write_bytes(with_exif(plain, ">", gps=(KLAT, KLON), date="2026:11:20 06:12:33"))
date_only = WORK / "in/IMG_DATE_ONLY.jpg"
date_only.write_bytes(with_exif(plain, "<", date="2026:11:21 18:00:00"))
# X6 の既定のファイル名（YYMMDD_連番）
x6_wav = WORK / "in/261203_0007.WAV"
shutil.copy(WORK / "in/ZOOM0042.WAV", x6_wav)
dated_heic = WORK / "in/IMG_DATED.heic"
if shutil.which("sips"):  # macOS だけ。HEIC の中の EXIF も読めるかを見る
    subprocess.run(["sips", "-s", "format", "heic", str(dated_jpg), "--out", str(dated_heic)], check=True,
                   capture_output=True)

with sync_playwright() as p:
    browser = p.chromium.launch(args=["--use-angle=swiftshader", "--enable-unsafe-swiftshader",
                                      "--autoplay-policy=no-user-gesture-required"])
    ctx = browser.new_context(viewport={"width": 1280, "height": 860}, locale="ja-JP",
                              permissions=["clipboard-read", "clipboard-write"])

    # ---- 管理画面 ----
    page = ctx.new_page()
    watch(page, "admin")
    page.goto(f"{BASE}/admin/")
    page.wait_for_selector("#main-source button")
    check(page.inner_text(".tabs a.on").startswith("新しく足す") and page.is_visible("#view-form")
          and page.is_hidden("#view-published") and page.is_hidden("#back"),
          "最初は「新しく足す」の画面（一覧は別の画面）")
    check(page.evaluate("localStorage.getItem('fieldrec-admin')") == "1", "管理画面を開くと、ブラウザに印を残す")
    check(page.evaluate("document.querySelector('#files').getBoundingClientRect().top"
                        " < document.querySelector('#main-source').getBoundingClientRect().top"),
          "「新しく足す」は、ファイルを選ぶ欄が「何の音か」より上にある")
    small = page.evaluate("""() => [...document.querySelectorAll(
        '#form input:not([type=file]):not([type=radio]), #form textarea, #search')]
        .filter((e) => parseFloat(getComputedStyle(e).fontSize) < 16).map((e) => e.name || e.id)""")
    check(not small, f"入力欄の文字は 16px 以上（iPhone で押しても画面が拡大しない）{small or ''}")
    main = page.locator("#main-source")
    other = page.locator("#other-sources")
    # 入力の誤りは、知らせではなく、その欄のすぐ下に出す
    page.get_by_role("button", name="アップロード").click()
    check(page.inner_text("#main-source + .field-error") == "主な音を選んでください" and page.is_hidden("#message"),
          "主な音を選ばずに送ると、主な音の欄の下にそう出る（知らせには出さない）")
    check(other.is_hidden(), "主な音を選ぶまでは、ほかに聞こえる音を出さない")
    main.get_by_role("button", name="ラジオ").click()
    check(page.locator(".field-error").count() == 0, "主な音を選ぶと、誤りの表示は消える")
    check(page.locator("input[placeholder*='kHz']").count() == 1, "ラジオに周波数の欄があり、例が出る")
    en_keys = "#en-fields input"
    check(page.locator(en_keys).evaluate_all("(l) => l.map((i) => i.dataset.key)") == ["station", "language", "receiver"],
          "英語の欄は言葉の項目だけ（周波数と時刻には無い）")
    main.get_by_role("button", name="生きもの").click()
    check(page.locator("input[placeholder*='kHz']").count() == 0, "主な音を替えると、前の主な音の欄は消える")
    check(other.get_by_role("button", name="生きもの").count() == 0, "主な音は、ほかに聞こえる音の選択肢に出ない")
    other.get_by_role("button", name="自然現象").click()
    check(other.get_by_role("button", name="自然現象").get_attribute("aria-pressed") == "true", "ほかに聞こえる音を足せる")
    for chip in ("森", "夜明け"):
        page.locator("#fields").get_by_role("button", name=chip, exact=True).click()
    page.fill("#fields input[placeholder*='オオルリ']", "オオルリ")
    page.fill("input[name=title]", "夜明けの森")
    page.fill("input[name=place]", "Doi Suthep, Chiang Mai")
    # タグは 1 つずつ：Enter かカンマで確定する。入れかけの分は送るときに付ける
    page.fill("#tag-input", "dawn")
    page.press("#tag-input", "Enter")
    page.fill("#tag-input", "鳥,")
    page.fill("#tag-input", "タイ")
    check(page.evaluate("tags") == ["dawn", "鳥"] and page.input_value("#tag-input") == "タイ",
          "タグは Enter かカンマで 1 つずつ札になる")
    page.fill("textarea[name=note]", "寺の上の森。\n5 時半ごろから鳥が増える。")

    # 英語：たたんだ欄。英訳を頼む文をコピーし、返ってきた JSON を貼ると英語の欄に入る
    check(page.locator(en_keys).evaluate_all("(l) => l.map((i) => i.dataset.key)") == ["species"]
          and page.inner_text("#en-state") == "英語なし", "主な音を替えると英語の欄も替わり、見出しに英語なしと出る")
    page.click("#english summary")
    page.get_by_role("button", name="英訳を頼む文をコピー").click()
    page.wait_for_function("document.querySelector('#en-result').textContent.includes('コピーしました')")
    asked_text = page.evaluate("navigator.clipboard.readText()")
    check('"title": "夜明けの森"' in asked_text and '"species": "オオルリ"' in asked_text and '"note": "寺の上の森。' in asked_text
          and "Wildlife, Elements" in asked_text and "Setting: Forest" in asked_text and "dawn" not in asked_text,
          "英訳を頼む文に、訳す日本語の JSON と分類・選択肢の英語の名前が入る（タグは入らない）")
    check("JSON だけを ```json のコードブロックに入れて返す" in asked_text,
          "英訳を頼む文で、答えを ```json のコードブロックで返すよう頼む")
    page.fill("#en-paste", "英訳です")
    check("JSON が見つかりません" in page.inner_text("#en-result"), "JSON でないものを貼ると、そう出る")
    page.fill("#en-paste", 'Here it is:\n```json\n{"title": "Dawn in the forest", "place": "Doi Suthep, Chiang Mai",'
              ' "species": "Blue-and-white flycatcher", "frequency": "9410 kHz"}\n```')
    check(page.input_value("input[name=title_en]") == "Dawn in the forest"
          and page.input_value("#en-fields input[data-key=species]") == "Blue-and-white flycatcher"
          and "入れました：タイトル、場所の名前、生き物の名前" in page.inner_text("#en-result"),
          "コードブロックに入った英訳を貼っても、英語の欄に入る（出していない項目は使わない）")
    check(page.inner_text("#en-state") == "英語なし：メモ", "英語の足りない項目が見出しに出る")
    page.screenshot(path=str(SHOTS / "admin-english.png"), full_page=True)
    page.wait_for_timeout(2500)
    page.locator("#pick-map canvas").click(position={"x": 420, "y": 140})
    check(at(page) != "", "地図をクリックすると位置が入る")
    page.fill("input[name=find]", "35.0116, 135.7681")
    page.locator("input[name=find]").dispatch_event("change")
    check(at(page) == "35.0116, 135.7681", "貼った「緯度, 経度」が入る")
    page.click("#clear-point")
    check(at(page) == "" and page.is_hidden("#clear-point"), "「位置を消す」で位置が外れる")

    # 場所を名前で探す。検索サービスの答えは差し替える（本物には聞かない）
    asked: list[str] = []
    asked_at: list[float] = []
    held = []  # 答えを止めている問い合わせ
    kiyomizu = {"lat": "34.994303", "lon": "135.7844389", "name": "清水寺", "display_name": "清水寺, 東山区, 日本",
                "address": {"suburb": "東山区", "city": "京都市", "province": "京都府", "country": "日本"}}
    miyama = {"lat": "33.1510535", "lon": "130.5254128", "name": "清水寺", "display_name": "清水寺, みやま市, 日本",
              "address": {"city": "みやま市", "province": "福岡県", "country": "日本"}}
    tower = {"lat": "34.9875", "lon": "135.7593", "name": "京都タワー", "display_name": "京都タワー, 日本", "address": {}}
    suthep = {"properties": {"name": "พระธาตุดอยสุเทพ", "city": "สุเทพ"}, "geometry": {"coordinates": [98.92159, 18.80496]}}

    def nominatim(route):
        q = parse_qs(urlsplit(route.request.url).query)
        box = [float(n) for n in q["viewbox"][0].split(",")] if "viewbox" in q else None
        wide = box and box[2] - box[0] >= 0.39 and box[1] - box[3] >= 0.39  # 拡大しきっていても約 40km 四方
        asked.append("N:" + q["q"][0] + ("+範囲" if wide else "+狭い範囲" if box else ""))
        asked_at.append(time.monotonic())
        if q["q"][0] == "遅い所":
            held.append(route)
            return
        if q["q"][0] == "止まった所":  # 送らずに失敗させる
            route.abort("aborted")
            return
        route.fulfill(json={"清水寺": [kiyomizu, miyama], "京都タワー": [tower], }.get(q["q"][0], []),
                      headers={"access-control-allow-origin": "*"})

    def photon(route):
        q = parse_qs(urlsplit(route.request.url).query)["q"][0]
        asked.append("P:" + q)
        if q == "どちらも止まった所":
            route.abort("aborted")
            return
        route.fulfill(json={"features": [suthep] if q in ("Wat Doi Suthep", "止まった所") else []},
                      headers={"access-control-allow-origin": "*"})

    ctx.route("https://nominatim.openstreetmap.org/**", nominatim)
    ctx.route("https://photon.komoot.io/**", photon)
    found = page.locator("#found-list button")
    state = page.locator("#find-state")

    def search(q: str, until: str) -> None:
        page.fill("input[name=find]", q)
        page.press("input[name=find]", "Enter")
        page.wait_for_function("(t) => document.querySelector('#find-state').textContent.includes(t)", arg=until)

    place = page.input_value("input[name=place]")
    page.evaluate("map.jumpTo({ center: [120, 25], zoom: 1.5 })")
    page.fill("input[name=find]", "清水寺")
    page.locator("input[name=find]").dispatch_event("keydown", {"key": "Enter", "isComposing": True})
    page.wait_for_timeout(300)
    check(asked == [], "打っただけ、変換を確定しただけでは探さない")
    search("清水寺", "2 件見つかりました")
    check(found.all_inner_texts()[0].split() == ["清水寺", "東山区,", "京都市,", "京都府,", "日本"] and asked == ["N:清水寺"]
          and page.is_visible("#found a[href*='openstreetmap.org/copyright']") and page.is_hidden("#message"),
          "名前で探すと、候補と出典が出る（世界全体を見ているときは範囲を付けない。フォームは送らない）")
    page.screenshot(path=str(SHOTS / "admin-find.png"), full_page=True)
    found.first.click()
    check(at(page) == "34.994303, 135.784439" and page.is_hidden("#found")
          and page.input_value("input[name=place]") == place, "候補を選ぶと位置が入り、手で入れた場所の名前は変えない")
    page.fill("input[name=place]", "")
    page.evaluate("map.jumpTo({ center: [120, 25], zoom: 1.5 })")
    search("清水寺", "2 件見つかりました")
    found.nth(1).click()
    check(asked == ["N:清水寺"] and at(page) == "33.151054, 130.525413"
          and page.input_value("input[name=place]") == "清水寺",
          "同じ検索は聞き直さない。場所の名前が空なら候補の名前を入れる")
    page.evaluate("map.jumpTo({ center: [135.76, 35], zoom: 15 })")
    page.fill("input[name=find]", "京都タワー")
    page.click("#find-go")
    page.wait_for_function("document.querySelector('#find-state').textContent.includes('今の地図の周りを優先')")
    found.first.click()
    check(asked[-1] == "N:京都タワー+範囲" and page.input_value("input[name=place]") == "京都タワー",
          "拡大していれば見えている範囲を優先する。前の候補の名前のままなら入れ替える")
    search("Wat Doi Suthep", "1 件見つかりました")
    check(asked[-2:] == ["N:Wat Doi Suthep+範囲", "P:Wat Doi Suthep"], "Nominatim で見つからなければ Photon に聞く")
    search("どこにも無い所", "見つかりません")
    check(page.is_hidden("#found"), "どちらにも無ければ、そう出る")
    search("止まった所", "1 件見つかりました")
    check(asked[-1] == "P:止まった所", "Nominatim につながらなければ Photon に聞く")
    search("止まった所", "1 件見つかりました")
    check(sum(a.startswith("N:止まった所") for a in asked) == 2,
          "Nominatim につながらなかったときの答えは使い回さず、次は聞き直す")
    search("どちらも止まった所", "検索できませんでした")
    page.fill("input[name=find]", "遅い所")
    for _ in range(5):  # 続けて押しても、待ちは積み上がらない
        page.press("input[name=find]", "Enter")
    for _ in range(30):
        if held:
            break
        page.wait_for_timeout(100)
    check(len(held) == 1, "続けて押しても、送る検索は 1 つで、すぐ送る")
    search("35.0116, 135.7681", "")
    try:
        held[0].fulfill(json=[tower], headers={"access-control-allow-origin": "*"})
    except PlaywrightError:
        pass  # 取り消した問い合わせには答えられないことがある
    page.wait_for_timeout(500)
    gaps = [b - a for a, b in zip(asked_at, asked_at[1:])]
    check(min(gaps) >= 0.95, f"Nominatim には 1 秒以上あけて聞く（いちばん短くて {min(gaps):.2f} 秒）")
    check(at(page) == "35.0116, 135.7681" and page.is_hidden("#found") and state.inner_text() == "",
          "探している間に「緯度, 経度」を入れると、前の検索の答えは捨てる")
    page.fill("input[name=find]", "135.7681, 35.0116")
    page.press("input[name=find]", "Enter")
    check("「緯度, 経度」の順" in page.inner_text(".field-error") and at(page) == "35.0116, 135.7681",
          "範囲の外の「緯度, 経度」は、欄の下に誤りを出し、位置を変えない")
    page.fill("input[name=find]", "")
    page.fill("input[name=place]", place)
    page.click("#clear-point")

    south_west = read_exif(page, gps_le)
    check(near(south_west["gps"], -33.8568, -151.2153) and south_west["date"] is None,
          "リトルエンディアンの EXIF から南・西の位置が読める")
    check(read_exif(page, WORK / "in/IMG_1234.jpg") == {"gps": None, "date": None}, "EXIF の無い写真からは何も読まない")
    dated = read_exif(page, dated_jpg)
    check(near(dated["gps"], KLAT, KLON) and dated["date"] == "2026-11-20", "撮った日と位置を両方読める")
    check(read_exif(page, date_only) == {"gps": None, "date": "2026-11-21"}, "リトルエンディアンの EXIF から撮った日が読める")

    # 写真は原本のまま送る。ブラウザで出せない写真（Safari 以外の HEIC など）は、見本の代わりに名前を出す
    odd = WORK / "in/IMG_ODD.heic"
    odd.write_bytes(b"\0\0\0\x18ftypheic not really")
    page.set_input_files("input[name=photos]", str(odd))
    page.wait_for_selector("#previews .noimg", timeout=10000)
    check(page.inner_text("#previews .noimg") == "IMG_ODD.heic", "ブラウザで出せない写真は、見本の代わりにファイル名を出す")
    page.click("#previews figure.new button")
    check(page.locator("#previews figure").count() == 0 and page.evaluate("photos.length") == 0, "「×」で外せる")
    if dated_heic.exists():
        heic = read_exif(page, dated_heic)
        check(near(heic["gps"], KLAT, KLON) and heic["date"] == "2026-11-20", "HEIC の写真から位置と撮った日が読める")
    else:
        print("skip HEIC（sips が無い）")

    page.set_input_files("input[name=audio]", str(WORK / "in/ZOOM0042.WAV"))
    page.set_input_files("input[name=photos]", str(gps_jpg))
    page.wait_for_selector("#previews img")
    check(page.inner_text("#audio-name") == "ZOOM0042.WAV", "選んだ音声のファイル名が、選ぶ欄に出る")
    check(at(page) == f"{LAT}, {LON}", "位置が空なら写真の位置が入る")
    check(page.is_visible("#photo-pos"), "「写真の位置」のボタンが出る")
    page.screenshot(path=str(SHOTS / "admin-form.png"), full_page=True)
    page.get_by_role("button", name="アップロード").click()
    page.wait_for_function(
        "document.querySelector('#message').textContent.includes('アップロードしました')", timeout=60000
    )
    check(page.is_visible("#view-form") and page.input_value("input[name=title]") == "",
          "アップロードしたら、新しく足す画面は空になって続けて足せる")
    page.wait_for_function("Number(document.querySelector('#count-pending').textContent)"
                           " + Number(document.querySelector('#count-published').textContent) === 1")
    check(True, "タブに未公開と公開中の数が出る")
    page.click(".tabs a[data-view=published]")
    check(page.url.endswith("#/published") and page.is_visible("#view-published") and page.is_hidden("#view-form"),
          "「公開中」のタブで一覧の画面になる")
    published = page.locator("#published-list")
    published.locator(".item[data-status=ready]").wait_for(timeout=90000)
    check(published.locator(".item .status").count() == 0,
          "マスタリングが終わると公開中に移る（一覧では、タブと同じ「公開中」の印は出さない）")
    check(page.inner_text("#count-published") == "1" and page.inner_text("#count-pending") == "0"
          and page.inner_text("#published-count") == "1 件", "公開すると数が「公開中」に移る")
    check(published.locator(".item .badge").inner_text() == "英語なし：メモ", "一覧に、英語の足りない項目の印が出る")
    page.screenshot(path=str(SHOTS / "admin-list.png"), full_page=True)
    rid = published.locator(".item").get_attribute("data-id")
    # 一覧の ▶ で公開中の MP3 を聴ける。もう一度押すと止まる
    published.locator(".item .play").click()
    page.wait_for_function("!listAudio.paused")
    check(published.locator(".item .play").get_attribute("aria-pressed") == "true", "一覧の ▶ で公開中の MP3 を聴ける")
    published.locator(".item .play").click()
    page.wait_for_function("listAudio.paused")
    check(published.locator(".item .play").get_attribute("aria-pressed") == "false", "もう一度押すと止まる")
    published.locator(".item .play").click()
    page.wait_for_function("!listAudio.paused")
    page.click(".tabs a[data-view=pending]")
    check(page.evaluate("listAudio.paused"), "▶ で鳴らしたまま「未公開」へ移ると止める（未公開には止めるボタンが無い）")
    page.click(".tabs a[data-view=published]")
    open_edit(published.locator(".item .item-link"))
    check(page.url.endswith(f"#/edit/{rid}") and page.is_visible("#view-form") and page.is_visible("#back")
          and page.inner_text("#form-title") == "夜明けの森" and "公開中" in page.inner_text("#head-tags"),
          "一覧の行を押すと、その録音の編集の画面になる（見出しにタイトルと状態、一覧へ戻るリンクがある）")
    check(page.is_visible("#tab-info") and page.is_hidden("#tab-sound")
          and page.get_attribute("#tab-info-button", "aria-selected") == "true", "編集は「情報」から開く")
    check(page.evaluate("""() => { const r = document.querySelector('#submit').getBoundingClientRect();
                                   return scrollY === 0 && r.top >= 0 && r.bottom <= innerHeight; }"""),
          "長い編集の画面でも、上を見ているときから「情報を保存」が画面の下に見えている")
    check(at(page) == f"{LAT}, {LON}", "編集のときに位置が戻る")
    check(page.is_hidden("#clear-point"), "保存した位置は消せないので、編集では「位置を消す」を出さない")
    check(page.evaluate("tags") == ["dawn", "鳥", "タイ"] and page.locator("#tag-box .tag-chip").count() == 3,
          "編集のときにタグが札で戻る（入れかけだったタグも付いている）")
    check(main.locator(".on").inner_text() == "生きもの"
          and other.get_by_role("button", name="自然現象").get_attribute("aria-pressed") == "true",
          "編集のときに主な音とほかに聞こえる音が戻る")
    check(page.input_value("input[name=title_en]") == "Dawn in the forest"
          and page.input_value("#en-fields input[data-key=species]") == "Blue-and-white flycatcher",
          "編集のときに英語が戻る")
    page.fill("input[name=title]", "朝の森")
    page.click("#english summary")
    page.fill("input[name=title_en]", "Morning forest")
    page.fill("textarea[name=note_en]", "The forest above the temple.\nMore birds from about 5:30.")
    check(page.inner_text("#en-state") == "入れてある", "英語がそろうと、見出しにそう出る")
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('保存しました')")
    check(page.url.endswith("#/published") and page.is_visible("#view-published"), "保存すると、来た一覧へ戻る")
    check(published.locator(".item .badge").count() == 0, "英語がそろうと、一覧の印が消える")

    # ---- 公開ページ ----
    # raw（録ったままの MP3。画面では Original）は、公開した後に作る。一覧に載るまで待ってから開く
    def raw_listed(offset=None):
        for _ in range(300):
            props = page.evaluate("fetch('/data/recordings.json', { cache: 'no-store' }).then((r) => r.json())"
                                  f".then((d) => d.features.find((f) => f.properties.id === '{rid}')?.properties)")
            if props and props["raw"] and (offset is None or props["raw_offset"] == offset):
                return props
            page.wait_for_timeout(200)
        return None

    props = raw_listed()
    check(bool(props) and props["raw"] == f"audio/{rid}.raw.mp3" and props["raw_offset"] == 0,
          f"公開した録音には raw ができ、一覧に載る（{props and props['raw']}）")

    # Edited と Original を切り替える。鳴らしている途中で替えると、原本での同じ場面から続ける
    # 押す直前の位置と、替えた後に鳴り始めた位置を返す（同じ評価の中で読んでから押す）
    def switch_to(label, want_raw):
        before = pub.evaluate(f"""() => {{ const t = document.querySelector('#detail audio').currentTime;
            [...document.querySelectorAll('#detail .versions button')].find((b) => b.textContent === '{label}').click();
            return t; }}""")
        pub.wait_for_function(
            f"""(() => {{ const a = document.querySelector('#detail audio');
                return a.getAttribute('src').includes('.raw.mp3') === {str(want_raw).lower()}
                    && !a.paused && a.currentTime > 0.5; }})()""", timeout=15000)
        return before, pub.evaluate("document.querySelector('#detail audio').currentTime")

    def play_from(t):
        pub.evaluate(f"""() => {{ const a = document.querySelector('#detail audio');
            a.muted = true; a.currentTime = {t}; return a.play(); }}""")

    pub = ctx.new_page()
    watch(pub, "public")
    pub.goto(f"{BASE}/")
    pub.wait_for_function("document.querySelector('#list-toggle').textContent.includes('1 件')", timeout=30000)
    pub.wait_for_timeout(4000)
    check(pub.is_hidden("#panel"), "最初は一覧を出さず、地図だけ")
    # CSS と JS は中身のハッシュ付きのアドレスで読む（変えたら、キャッシュに残った前のものと混ざらない）
    assets = pub.evaluate("""() => [document.querySelector('link[href*="style.css"]').href,
        document.querySelector('script[src*="app.js"]').src]""")
    check(re.search(r"/style\.css\?v=[0-9a-f]{10}$", assets[0]) is not None
          and re.search(r"/app\.js\?v=[0-9a-f]{10}$", assets[1]) is not None,
          f"公開ページは CSS と JS を中身のハッシュ付きで読む（{assets}）")
    check(pub.locator(".maplibregl-ctrl-attrib.maplibregl-compact").count() == 0, "広い画面では出典をたたまない")
    check(pub.evaluate("map.getProjection()?.type") == "globe", "地図は地球儀")
    check(
        pub.evaluate(
            "map.getStyle().layers.some((l) => JSON.stringify(l.layout?.['text-field'] ?? '')"
            ".startsWith('[\"coalesce\",[\"get\",\"name:ja\"]'))"
        ),
        "地名は日本語の名前を先に出す",
    )
    check("null" not in pub.inner_text(".top"), "絞り込みに余計な文字が出ない")
    check("\"main\"" in pub.evaluate("JSON.stringify(map.getPaintProperty('points', 'circle-color'))"),
          "点の色は主な音で決まる")
    check(pub.evaluate(LANG_CLEAR) == "clear", "言葉を替えるリンクは右下に出て、地図の出典にかからない")
    pub.screenshot(path=str(SHOTS / "public-globe.png"))

    # 点を押すと詳細だけが出る
    pub.evaluate(f"stopSpin(); map.jumpTo({{ center: [{LON}, {LAT}], zoom: 5 }})")
    pub.evaluate("new Promise((r) => { map.once('idle', r); setTimeout(r, 20000); })")
    x, y = pub.evaluate(f"(() => {{ const p = map.project([{LON}, {LAT}]); return [p.x, p.y]; }})()")
    pub.mouse.move(x, y)
    pub.wait_for_selector(".peek .peek-body img", timeout=5000)
    check("朝の森" in pub.inner_text(".peek"), "点に乗せると写真とタイトルが出る")
    pub.mouse.click(x, y)
    pub.wait_for_selector("#detail:not([hidden]) audio")
    check(pub.is_hidden("#panel-list"), "点を押すと詳細だけが出る（一覧は出ない）")
    detail = pub.inner_text("#detail")
    check("環境" in detail and "森" in detail and "夜明け" in detail and "オオルリ" in detail,
          "詳細に共通の項目と分類の項目が出る")
    check("生きもの・自然現象" in "".join(pub.inner_text("#detail .meta").split()), "詳細に主な音とほかに聞こえる音が出る")
    check(pub.locator("#detail .back").count() == 0, "地図の点から開いた詳細には、一覧へ戻るボタンを出さない")
    pub.get_by_role("button", name="地図へ戻る").click()
    check(pub.is_hidden("#panel"), "詳細の × で地図だけに戻る")

    # 一覧から開く
    pub.click("#list-toggle")
    check(pub.inner_text("#count") == "1 件の録音", "一覧を開くと 1 件出る")
    check(pub.evaluate(LANG_CLEAR) == "clear", "広い画面で一覧を開くと、言葉を替えるリンクはパネルの左に出て、出典にかからない")
    filters = pub.locator("#filters")
    filters.get_by_role("button", name="自然現象").click()
    check(pub.inner_text("#count") == "1 件の録音", "ほかに聞こえる音でも絞り込みに当たる")
    filters.get_by_role("button", name="人").click()
    check(pub.inner_text("#count") == "この範囲に録音はありません", "付いていない分類では出ない")
    filters.get_by_role("button", name="すべて").click()
    pub.click(".card")
    pub.wait_for_selector("#detail:not([hidden]) audio")
    pub.wait_for_timeout(3000)
    detail = pub.inner_text("#detail")
    check("朝の森" in detail and "#タイ" in detail, "詳細に編集したタイトルとタグが出る")
    check(pub.get_attribute("#detail audio", "controlslist") == "nodownload noplaybackrate", "ダウンロードの操作を出さない")
    check(pub.locator("a[href$='.mp3'], a[download]").count() == 0, "MP3 へのリンクが無い")
    duration = pub.evaluate(
        """() => new Promise(res => {
            const a = document.querySelector('#detail audio');
            if (a.readyState >= 1) return res(a.duration);
            a.addEventListener('loadedmetadata', () => res(a.duration), { once: true });
            a.addEventListener('error', () => res(-1), { once: true });
            setTimeout(() => res(-2), 20000);
        })"""
    )
    check(abs(duration - 20) < 0.5, f"再生の前に長さが読める（{duration} 秒）")
    versions = "[...document.querySelectorAll('#detail .versions button')].map((b) => [b.textContent, b.getAttribute('aria-pressed')])"
    check(pub.evaluate(versions) == [["Edited", "true"], ["Original", "false"]],
          "詳細に Edited と Original の切り替えがあり、最初は Edited")
    pub.screenshot(path=str(SHOTS / "public-detail.png"))
    play_from(5)
    before, t = switch_to("Original", True)
    # 位置は #t= に小数 2 桁で渡すので、0.02 秒までの丸めは許す
    check(before - 0.02 <= t < before + 0.8 and pub.evaluate(versions) == [["Edited", "false"], ["Original", "true"]],
          f"鳴らしている途中で Original に替えると、同じ場面から鳴り続ける（{before:.2f} → {t:.2f} 秒）")
    # 読み込みの間（位置が 0 に戻っている間）にまた替えても、0 秒からにはならない
    pub.evaluate("""() => { const b = [...document.querySelectorAll('#detail .versions button')];
        b[0].click(); b[1].click(); }""")
    pub.wait_for_function("(() => { const a = document.querySelector('#detail audio'); "
                          "return a.getAttribute('src').includes('.raw.mp3') && !a.paused && a.currentTime > 0.5; })()",
                          timeout=15000)
    quick = pub.evaluate("document.querySelector('#detail audio').currentTime")
    check(t - 0.02 <= quick < t + 2, f"読み込みの間に続けて替えても、同じ場面から鳴る（{t:.2f} → {quick:.2f} 秒）")
    # 鳴らしたまま詳細を閉じても止めず、下の小さなプレーヤーで鳴り続ける
    pub.get_by_role("button", name="← 一覧へ").click()
    check(pub.is_visible("#panel-list"), "一覧から開いた詳細を閉じると一覧に戻る")
    dock_audio = "document.querySelector('#dock audio')"
    check(pub.is_visible("#dock") and pub.inner_text("#dock .dock-title") == "朝の森"
          and pub.evaluate(f"!{dock_audio}.paused"), "鳴らしたまま一覧へ戻ると、下のプレーヤーで鳴り続ける")
    # ロック画面・通知（Media Session）に、鳴らしている録音のタイトルと 1 枚目の写真が出る
    session = pub.evaluate("""() => { const m = navigator.mediaSession; return m && m.metadata
        ? [m.metadata.title, m.metadata.artwork.map((w) => w.src), m.playbackState] : null; }""")
    thumb = pub.evaluate("byId.get(playing.r.id).photos[0].thumb")
    check(session is not None and session[0] == "朝の森" and session[1] == [thumb] and session[2] == "playing",
          f"ロック画面に鳴らしている録音のタイトルと写真が出る（{session}）")
    pub.click("#list-close")
    pub.wait_for_timeout(500)
    check(pub.is_hidden("#panel") and pub.is_visible("#dock") and pub.evaluate(f"!{dock_audio}.paused"),
          "一覧も閉じて地図だけにしても鳴り続ける")
    pub.screenshot(path=str(SHOTS / "public-dock.png"))
    pub.click("#dock .dock-title")
    pub.wait_for_selector("#detail:not([hidden]) audio")
    check(pub.is_hidden("#dock") and pub.evaluate("!document.querySelector('#detail audio').paused")
          and pub.get_attribute("#detail audio", "src").split("#")[0].endswith(".raw.mp3")
          and pub.evaluate(versions) == [["Edited", "false"], ["Original", "true"]],
          "プレーヤーのタイトルを押すと、鳴らしたままその録音の詳細に戻る（Original のまま）")
    pub.get_by_role("button", name="地図へ戻る").click()
    check(pub.is_hidden("#panel") and pub.is_visible("#dock") and pub.evaluate(f"!{dock_audio}.paused"),
          "詳細の × で地図に戻っても鳴り続ける")
    pub.click("#dock .dock-play")
    # paused はすぐ true になり、ボタンを替える pause のイベントは後から届くので、ボタンが替わるまで待つ
    pub.wait_for_function(f"{dock_audio}.paused && document.querySelector('#dock .dock-play').getAttribute('aria-label') === '再生'",
                          timeout=5000)
    check(pub.evaluate(f"{dock_audio}.paused"), "プレーヤーで一時停止できる")
    check(pub.evaluate("navigator.mediaSession.playbackState") == "paused", "一時停止すると、ロック画面も一時停止になる")
    # 15 秒の戻す・進める（0 で止まる）。末尾で止まるのは、鳴らし終えてプレーヤーが片付かないよう、関数だけで見る
    def seek_to(t: float) -> float:
        pub.evaluate(f"""() => new Promise((res) => {{ const a = {dock_audio};
            a.addEventListener('seeked', () => res(), {{ once: true }}); a.currentTime = {t}; }})""")
        return pub.evaluate(f"{dock_audio}.currentTime")

    def click_and_seeked(sel: str) -> float:
        pub.evaluate(f"""() => new Promise((res) => {{ const a = {dock_audio};
            a.addEventListener('seeked', () => res(), {{ once: true }});
            document.querySelector('{sel}').click(); }})""")
        return pub.evaluate(f"{dock_audio}.currentTime")

    seek_to(1)
    fwd = click_and_seeked("#dock .dock-fwd")
    back = click_and_seeked("#dock .dock-back")
    back0 = click_and_seeked("#dock .dock-back")
    check(abs(fwd - 16) < 0.3 and abs(back - 1) < 0.3 and back0 == 0,
          f"プレーヤーで 15 秒進める・戻す、0 で止まる（1 → {fwd:.2f} → {back:.2f} → {back0:.2f}）")
    ends = pub.evaluate("""() => { const a = { duration: 10, currentTime: 8 }; skip(a, 15);
        const b = { duration: NaN, currentTime: 3 }; skip(b, 15); return [a.currentTime, b.currentTime]; }""")
    check(ends == [10, 3], f"進めるは末尾で止まり、長さが分からないうちは動かない（{ends}）")
    # シークバー：動かしている間は時刻だけ替わり（鳴っている位置に引き戻されない）、離した位置へ動く
    pub.evaluate("""() => { const s = document.querySelector('#dock .dock-seek');
        s.value = '12'; s.dispatchEvent(new Event('input', { bubbles: true }));
        document.querySelector('#dock audio').dispatchEvent(new Event('timeupdate')); }""")
    held = pub.evaluate("[document.querySelector('#dock .dock-seek').value, "
                        "document.querySelector('#dock .dock-time').textContent, "
                        "document.querySelector('#dock .dock-seek').getAttribute('aria-valuetext')]")
    check(held[0] == "12" and held[1].startswith("0:12 / ") and held[2].startswith("12秒 / ")
          and held[2].endswith("秒"), f"シークバーを動かしている間は、その時刻を出し、読み上げは「秒」で言う（{held}）")
    pub.evaluate(f"""() => new Promise((res) => {{ const a = {dock_audio};
        a.addEventListener('seeked', () => res(), {{ once: true }});
        document.querySelector('#dock .dock-seek').dispatchEvent(new Event('change', {{ bubbles: true }})); }})""")
    moved = pub.evaluate(f"{dock_audio}.currentTime")
    check(abs(moved - 12) < 0.3 and not pub.is_disabled("#dock .dock-seek"),
          f"シークバーを離すと、その位置へ動く（{moved:.2f} 秒）")
    # 黒丸はつまみと同じ所に描く。つまみは透明（iPhone の Safari がつまみの枠に描く白地と影を見せない）：
    # 黒丸を隠して、つまみのある所と、つまみを端へ動かした後の同じ所を撮ると、同じ絵になる
    knob_at = pub.evaluate("""() => { const s = document.querySelector('#dock .dock-seek'), r = s.getBoundingClientRect();
        const k = document.querySelector('#dock .dock-knob').getBoundingClientRect();
        const f = Number(s.value) / Number(s.max);
        return [k.left + k.width / 2 - (r.left + 14 + f * (r.width - 28)), k.top + k.height / 2 - (r.top + r.height / 2),
                r.left + 14 + f * (r.width - 28), r.top + r.height / 2]; }""")
    clip = {"x": knob_at[2] - 14, "y": knob_at[3] - 22, "width": 28, "height": 44}
    pub.evaluate("document.querySelector('#dock .dock-knob').style.visibility = 'hidden'")
    with_thumb = pub.screenshot(clip=clip)
    pub.evaluate("document.querySelector('#dock .dock-seek').value = '0'")
    without_thumb = pub.screenshot(clip=clip)
    pub.evaluate("document.querySelector('#dock .dock-knob').style.visibility = ''")
    pub.evaluate("dockTime()")
    check(abs(knob_at[0]) < 1 and abs(knob_at[1]) < 1 and with_thumb == without_thumb,
          f"シークバーの黒丸はつまみの位置に出て（ずれ {knob_at[:2]}）、つまみ自体は何も描かない")
    pub.screenshot(path=str(SHOTS / "public-dock-seek.png"))
    # 動かし始めた値に戻して離すと change が来ない。それでも動かしている途中のままにならず、
    # 鳴っている位置に付いていく（つまみの真ん中から右へ動かして戻す）
    knob = pub.evaluate("""() => { const s = document.querySelector('#dock .dock-seek'), r = s.getBoundingClientRect();
        const f = Number(s.value) / Number(s.max); return [r.left + 14 + f * (r.width - 28), r.top + r.height / 2]; }""")
    pub.mouse.move(knob[0], knob[1])
    pub.mouse.down()
    pub.mouse.move(knob[0] + 40, knob[1], steps=5)
    pub.mouse.move(knob[0], knob[1], steps=5)
    pub.mouse.up()
    pub.wait_for_timeout(100)
    seek_to(3)
    pub.wait_for_timeout(100)
    follow = pub.evaluate("[scrubbing, document.querySelector('#dock .dock-seek').value, "
                          "document.querySelector('#dock .dock-time').textContent]")
    check(follow[0] is False and follow[1] == "3" and follow[2].startswith("0:03 / "),
          f"シークバーを動かし始めた値に戻して離しても、鳴っている位置に付いていく（{follow}）")
    pub.click("#dock .dock-stop")
    check(pub.is_hidden("#dock") and pub.locator("audio").count() == 0, "プレーヤーの × で止めて消える")
    check(pub.evaluate("navigator.mediaSession.metadata === null && navigator.mediaSession.playbackState === 'none'"),
          "× で止めると、ロック画面からも消える")
    # 鳴らしていない詳細を閉じても、プレーヤーは出ない
    pub.click("#list-toggle")
    pub.click(".card")
    pub.get_by_role("button", name="← 一覧へ").click()
    check(pub.is_hidden("#dock"), "鳴らしていない詳細を閉じても、プレーヤーは出ない")
    pub.click(".card")
    pub.get_by_role("button", name="#タイ").click()
    check("#タイ" in pub.inner_text("#filters"), "タグで絞り込める")

    # 管理画面を開いたブラウザでは、詳細から編集へ行ける
    pub.goto(f"{BASE}/#{rid}")
    pub.wait_for_selector("#detail:not([hidden]) .admin-edit")
    check(pub.get_attribute("#detail .admin-edit", "href") == f"/admin/?edit={rid}",
          "管理画面を開いたブラウザでは、公開ページの詳細に「編集」が出る")
    check(pub.is_visible("#admin-add") and pub.get_attribute("#admin-add", "href") == "/admin/",
          "管理画面を開いたブラウザでは、公開ページの隅に「録音を足す」が出る")
    # 「録音を足す」で隅の帯が広がっても、パネルを開いた狭めの幅（861〜900px）で出典にかからない
    pub.set_viewport_size({"width": 870, "height": 860})
    check(pub.evaluate(LANG_CLEAR) == "clear" and pub.is_hidden("#admin-add") and pub.is_visible("#lang"),
          "幅 870px でパネルを開いている間は「録音を足す」を隠し、言葉を替えるリンクは出典にかからない")
    pub.set_viewport_size({"width": 1280, "height": 860})

    # 英語のページ：開いている録音のまま移り、文と名前と日付が英語になる。タグはそのまま
    check(pub.get_attribute("#lang", "href") == f"en/#{rid}", "言葉を替えるリンクは、開いている録音を渡す")
    pub.click("#lang")
    pub.wait_for_selector("#detail:not([hidden]) audio")
    en_detail = pub.inner_text("#detail")
    en_assets = pub.evaluate("""() => [document.querySelector('link[href*="style.css"]').href,
        document.querySelector('script[src*="app.js"]').src]""")
    check(en_assets == assets, f"英語のページも同じアドレスで CSS と JS を読む（{en_assets}）")
    check(pub.url.endswith(f"/en/#{rid}") and pub.inner_text("#detail h2") == "Morning forest",
          "英語のページへ移っても、同じ録音が開いている")
    check(all(w in en_detail for w in ("Wildlife", "Elements", "Setting", "Forest", "Time of day", "Dawn",
                                       "Species", "Blue-and-white flycatcher", "Doi Suthep", "The forest above the temple.",
                                       "#dawn", "#鳥", "#タイ", "Edit"))
          and "オオルリ" not in en_detail and "寺の上" not in en_detail,
          "英語のページの詳細は、分類・項目・選択肢・文が英語で、タグはそのまま")
    check(pub.evaluate("[...document.querySelectorAll('#detail [lang=ja]')].filter((e) => !e.closest('.tags')).length")
          == 0, "英語のある録音には、日本語の文を出さない")
    check(pub.evaluate("[...document.querySelectorAll('#detail .tags button')].map((b) => [b.textContent, b.lang])")
          == [["#dawn", ""], ["#鳥", "ja"], ["#タイ", "ja"]], "英語のページでは、日本語の文字のタグにだけ lang=\"ja\" を付ける")
    check(re.search(r"\b\d{1,2} (January|February|March|April|May|June|July|August|September|October|November|December)"
                    r" \d{4}\b", en_detail) is not None, "英語のページの日付は英語")
    check(pub.get_attribute("#detail audio", "src").endswith(f"/audio/{rid}.mp3") and "/en/" not in
          pub.get_attribute("#detail audio", "src"), "英語のページも、MP3 は公開ディレクトリの一番上から読む")
    pub.wait_for_function("map?.isStyleLoaded()", timeout=30000)
    check(
        pub.evaluate(
            "map.getStyle().layers.some((l) => JSON.stringify(l.layout?.['text-field'] ?? '')"
            ".startsWith('[\"coalesce\",[\"get\",\"name:en\"]'))"
        ),
        "英語のページの地名は英語の名前を先に出す",
    )
    check(pub.inner_text("#list-toggle") == "List (1)" and "All" in pub.inner_text("#filters"),
          "英語のページの画面の言葉は英語")
    pub.screenshot(path=str(SHOTS / "public-en-detail.png"))
    check(pub.get_attribute("#lang", "href") == f"../#{rid}", "英語のページから日本語へのリンクも、開いている録音を渡す")
    pub.click("#lang")
    pub.wait_for_selector("#detail:not([hidden]) audio")
    check(pub.url.endswith(f"/#{rid}") and "/en/" not in pub.url and pub.inner_text("#detail h2") == "朝の森",
          "日本語のページへ戻っても、同じ録音が開いている")
    pub.goto(f"{BASE}/#{rid}")
    pub.wait_for_selector("#detail:not([hidden]) .admin-edit")
    pub.click("#detail .admin-edit")
    pub.wait_for_function("document.querySelector('#form-title')?.textContent === '朝の森'")
    check(pub.url.endswith(f"/admin/#/edit/{rid}") and pub.inner_text("#form-title") == "朝の森",
          "公開ページの「編集」から、その録音の編集を開く")
    check(pub.get_attribute(".top .to-public", "href") == "/", "管理画面のヘッダーから公開ページへ行ける")
    check(pub.is_visible("#see-public") and pub.get_attribute("#see-public", "href") == f"/#{rid}",
          "公開中の録音の編集には「公開ページで見る」が出る")
    pub.click("#see-public")
    pub.wait_for_selector("#detail:not([hidden]) audio")
    check(pub.url.endswith(f"/#{rid}") and pub.inner_text("#detail h2") == "朝の森",
          "「公開ページで見る」は、公開ページでその録音を開く")
    # 地図の読み込みを途中で打ち切って移ると、取り消した読み込みが画面のエラーに出る
    pub.wait_for_function("map?.isStyleLoaded()", timeout=30000)
    pub.click("#admin-add")
    pub.wait_for_selector("#main-source button")
    check(pub.url.endswith("/admin/") and pub.inner_text(".tabs a.on").startswith("新しく足す")
          and pub.is_hidden("#see-public"), "公開ページの「録音を足す」から、管理画面の「新しく足す」へ行く")
    pub.goto(f"{BASE}/admin/#/edit/20990101-abcdef")
    pub.wait_for_function("document.querySelector('#message').textContent.includes('見つかりません')")
    check(pub.url.endswith("#/published") and pub.is_visible("#view-published"), "無い録音の編集は、一覧へ回す")

    # タブレットの縦（iPad mini）：一覧を開くと、パネルの左では出典にかかるので、言葉を替えるリンクは出さない
    t = browser.new_context(viewport={"width": 744, "height": 1133}, locale="ja-JP")
    tp = t.new_page()
    watch(tp, "tablet")
    tp.goto(f"{BASE}/")
    # 地図は定義を読んだ後に作るので、まだ null のこともある（null のまま呼ぶと待たずに失敗する）
    tp.wait_for_function("map?.loaded()", timeout=30000)
    check(tp.evaluate(LANG_CLEAR) == "clear", "タブレットの幅でも、言葉を替えるリンクは地図の出典にかからない")
    tp.click("#list-toggle")
    tp.wait_for_selector(".card")
    check(tp.evaluate(LANG_CLEAR) == "hidden", "タブレットの幅で一覧を開くと、言葉を替えるリンクは出さない")
    # 鳴らしたまま一覧へ戻ると、プレーヤーはパネルの左に出て、地図の拡大・縮小のボタンと出典に重ならない
    tp.click(".card")
    tp.wait_for_selector("#detail:not([hidden]) audio")
    tp.evaluate("(() => { const a = document.querySelector('#detail audio'); a.muted = true; return a.play(); })()")
    tp.get_by_role("button", name="← 一覧へ").click()
    tp.wait_for_selector("#dock", state="visible")
    check(not tp.evaluate(DOCK_OVERLAP, ".maplibregl-ctrl-group, .maplibregl-ctrl-attrib, #panel"),
          "タブレットの幅で一覧を開いている間も、プレーヤーは拡大・縮小のボタン・出典・パネルに重ならない")
    tp.screenshot(path=str(SHOTS / "tablet-dock.png"))
    t.close()

    # ---- スマホの幅 ----
    m = browser.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2, is_mobile=True, has_touch=True)
    mp = m.new_page()
    watch(mp, "mobile")
    mp.goto(f"{BASE}/")
    # 狭い画面の出典は、たたまれる前（地図を読み終えて 5 秒まで）は開いている
    mp.wait_for_selector(".maplibregl-ctrl-attrib.maplibregl-compact", state="attached")
    check(mp.locator(".maplibregl-ctrl-attrib.maplibregl-compact-show").count() == 1, "スマホでも出典は最初に見せる")
    check(mp.evaluate(LANG_CLEAR) == "hidden", "スマホで出典を広げている間は、言葉を替えるリンクを出さない（出典にかかる）")
    mp.wait_for_function("document.querySelector('#list-toggle').textContent.includes('1 件')", timeout=30000)
    # 出典は地図を読み終えてから 5 秒見せる（ソフトウェアで描くここでは、読み終えるまで数秒かかる）
    mp.wait_for_function("map?.loaded()", timeout=30000)
    mp.wait_for_timeout(5500)
    check(mp.is_hidden("#panel") and mp.is_visible("#list-toggle"), "スマホでも最初は地図だけ")
    check(mp.locator(".maplibregl-ctrl-attrib.maplibregl-compact").count() == 1
          and mp.locator(".maplibregl-compact-show").count() == 0, "出典の表示は 5 秒でたたむ")
    check(mp.evaluate(LANG_CLEAR) == "clear", "出典をたたむと、言葉を替えるリンクが右下に出る")
    mp.screenshot(path=str(SHOTS / "mobile.png"))
    tops = mp.eval_on_selector_all("#filters .filter",
                                   "bs => bs.map((b) => Math.round(b.getBoundingClientRect().top))")
    check(len(tops) == 5 and len(set(tops)) == 1, "スマホでも分類のボタンは 1 段に並ぶ（入りきらなければ横に送る）")
    mp.click("#list-toggle")
    mp.wait_for_selector(".card")
    check(mp.evaluate("""() => document.querySelector('.maplibregl-ctrl-attrib').getBoundingClientRect().bottom
                               <= document.querySelector('#panel').getBoundingClientRect().top"""),
          "スマホで一覧を開いても、地図の出典はシートにかぶらない")
    mp.screenshot(path=str(SHOTS / "mobile-list.png"))
    mp.click(".card")
    mp.wait_for_selector("#detail:not([hidden]) audio")
    mp.wait_for_function("!map.isMoving()", timeout=30000)
    geo = mp.evaluate("""() => {
      const r = byId.get(selected), p = map.project([r.lon, r.lat]);
      return { point: document.querySelector('#map').getBoundingClientRect().top + p.y,
               sheet: document.querySelector('#panel').getBoundingClientRect().top,
               play: document.querySelector('#detail audio').getBoundingClientRect().bottom, h: innerHeight };
    }""")
    ok = geo["play"] <= geo["h"] and 0 < geo["point"] < geo["sheet"]
    check(ok, "スマホの詳細は、開いたときに再生ボタンまで見え、選んだ点はシートに隠れない" + ("" if ok else f" {geo}"))
    mp.screenshot(path=str(SHOTS / "mobile-detail.png"))
    check(mp.locator("#detail .admin-edit").count() == 0, "管理画面を開いていないブラウザには「編集」を出さない")
    check(mp.is_hidden("#admin-add"), "管理画面を開いていないブラウザには「録音を足す」を出さない")

    # 地図の点を押して開いたとき（地図だけの状態で、点が画面の下のほうにある）も、点はシートに隠れない。
    # 点を (95, 720) に置いてから押す（下の「一覧」のボタンと出典を避ける）
    lonlat = mp.evaluate("(() => { const r = byId.get(selected); return [r.lon, r.lat]; })()")
    # スマホでも、鳴らしたまま詳細の × で地図へ戻ると、下のプレーヤーで鳴り続ける。
    # プレーヤーは「一覧」のボタン・右下のリンク・シートに重ならない
    mp.evaluate("(() => { const a = document.querySelector('#detail audio'); a.muted = true; return a.play(); })()")
    mp.get_by_role("button", name="地図へ戻る").click()
    mp.wait_for_selector("#panel", state="hidden")
    mp.wait_for_timeout(5500)  # 地図の大きさが戻り、出典がたたまれるまで
    overlap = DOCK_OVERLAP
    check(mp.is_visible("#dock") and mp.evaluate("!document.querySelector('#dock audio').paused")
          and not mp.evaluate(overlap, "#list-toggle, .corner, .maplibregl-ctrl-attrib"),
          "スマホでも地図へ戻って鳴り続け、プレーヤーは「一覧」・右下のリンク・出典に重ならない")
    mp.screenshot(path=str(SHOTS / "mobile-dock.png"))
    seek_h = mp.evaluate("document.querySelector('#dock .dock-seek').getBoundingClientRect().height")
    check(seek_h >= 44, f"スマホでシークバーを押せる高さは 44px 以上（{seek_h}px）")
    # 出典を広げても（ⓘ を押す）、プレーヤーにかからない
    mp.click(".maplibregl-ctrl-attrib-button")
    mp.wait_for_selector(".maplibregl-compact-show")
    check(not mp.evaluate(overlap, ".maplibregl-ctrl-attrib"), "スマホで出典を広げても、プレーヤーに重ならない")
    mp.screenshot(path=str(SHOTS / "mobile-dock-attrib.png"))
    mp.click(".maplibregl-ctrl-attrib-button")
    mp.click("#list-toggle")
    mp.wait_for_selector(".card")
    mp.wait_for_timeout(500)
    check(mp.evaluate("""() => document.querySelector('#dock').getBoundingClientRect().bottom
                               <= document.querySelector('#panel').getBoundingClientRect().top""")
          and not mp.evaluate(overlap, ".maplibregl-ctrl-attrib"),
          "スマホで一覧を開いても、プレーヤーはシートと出典に重ならない")
    mp.screenshot(path=str(SHOTS / "mobile-dock-list.png"))
    mp.click("#dock .dock-stop")
    mp.click("#list-close")
    mp.wait_for_selector("#panel", state="hidden")
    # シートを閉じると地図が画面の高さに戻る（大きさが変わるのは少し後）。戻ってから点を動かす
    mp.wait_for_function("map.getCanvas().clientHeight === innerHeight")
    mp.evaluate("""([lon, lat]) => {
      map.jumpTo({ center: [lon, lat] });
      const w = map.getCanvas().clientWidth, h = map.getCanvas().clientHeight;
      map.jumpTo({ center: map.unproject([w / 2 + (w / 2 - 95), h / 2 - (720 - h / 2)]) });
    }""", lonlat)
    mp.wait_for_timeout(800)  # 動かした先で点を描き終えるまで（押した所の点を、描いた結果から探すので）
    tap = mp.evaluate("([lon, lat]) => { const p = map.project([lon, lat]); return { x: p.x, y: p.y }; }", lonlat)
    mp.touchscreen.tap(tap["x"], tap["y"])
    mp.wait_for_selector("#detail:not([hidden]) audio")
    mp.wait_for_timeout(100)
    mp.wait_for_function("!map.isMoving()", timeout=30000)
    geo = mp.evaluate("""([lon, lat]) => ({
      point: document.querySelector('#map').getBoundingClientRect().top + map.project([lon, lat]).y,
      sheet: document.querySelector('#panel').getBoundingClientRect().top })""", lonlat)
    ok = abs(tap["y"] - 720) < 2 and 0 < geo["point"] < geo["sheet"]
    check(ok, "スマホで地図の下のほうの点を押して開いても、点はシートに隠れない" + ("" if ok else f" {tap} {geo}"))
    # スマホで詳細や一覧が出ているとき、点の無い所の地図を押すと、地図だけに戻る
    empty = """() => { const r = document.querySelector('#map').getBoundingClientRect();
      for (let y = 120; y < r.height - 40; y += 20) for (let x = 40; x < r.width - 40; x += 40)
        if (!map.queryRenderedFeatures([x, y], { layers: ['clusters', 'points'] }).length) return { x, y: r.top + y };
      return null; }"""
    spot = mp.evaluate(empty)
    mp.touchscreen.tap(spot["x"], spot["y"])
    mp.wait_for_selector("#panel", state="hidden", timeout=5000)
    check(mp.is_hidden("#detail") and not mp.evaluate("listOpen"), "スマホで詳細が出ているとき、地図を押すと地図だけに戻る")
    mp.click("#list-toggle")
    mp.wait_for_selector(".card")
    mp.wait_for_function("map.getCanvas().clientHeight < innerHeight")
    mp.wait_for_timeout(500)
    spot = mp.evaluate(empty)
    mp.touchscreen.tap(spot["x"], spot["y"])
    mp.wait_for_selector("#panel", state="hidden", timeout=5000)
    check(not mp.evaluate("listOpen"), "スマホで一覧が出ているとき、地図を押すと地図だけに戻る")
    # 2 回たたいて寄るときは、一覧を閉じない（1 回たたいたと決めるまで待つ）
    mp.click("#list-toggle")
    mp.wait_for_selector(".card")
    mp.wait_for_function("map.getCanvas().clientHeight < innerHeight")
    mp.wait_for_timeout(500)
    spot = mp.evaluate(empty)
    zoom = mp.evaluate("map.getZoom()")
    mp.touchscreen.tap(spot["x"], spot["y"])
    mp.wait_for_timeout(60)
    mp.touchscreen.tap(spot["x"], spot["y"])
    mp.wait_for_timeout(1000)
    mp.wait_for_function("!map.isMoving()", timeout=10000)
    after = mp.evaluate("map.getZoom()")
    check(mp.evaluate("listOpen") and mp.is_visible("#panel") and after > zoom + 0.5,
          f"スマホで一覧が出ているとき、2 回たたいて寄っても一覧は閉じない（{zoom:.2f} → {after:.2f}）")
    mp.evaluate(f"map.jumpTo({{ zoom: {zoom} }})")
    mp.click("#list-close")
    mp.wait_for_selector("#panel", state="hidden")
    # 動きを減らす設定（地図はすぐ動く）でも、点を押すと詳細が開いたままになる。一覧が出ているときも同じ
    mp.emulate_media(reduced_motion="reduce")
    mp.wait_for_function("map.getCanvas().clientHeight === innerHeight")
    for listed in (False, True):
        if listed:
            mp.click("#list-toggle")
            mp.wait_for_selector(".card")
            mp.wait_for_function("map.getCanvas().clientHeight < innerHeight")
        mp.evaluate("""([lon, lat]) => {
          map.jumpTo({ center: [lon, lat] });
          const w = map.getCanvas().clientWidth;
          map.jumpTo({ center: map.unproject([w / 2 + (w / 2 - 95), map.getCanvas().clientHeight / 2 - 80]) });
        }""", lonlat)
        mp.wait_for_timeout(800)
        tap = mp.evaluate("""([lon, lat]) => { const p = map.project([lon, lat]);
          return { x: p.x, y: document.querySelector('#map').getBoundingClientRect().top + p.y }; }""", lonlat)
        mp.touchscreen.tap(tap["x"], tap["y"])
        mp.wait_for_timeout(800)
        check(mp.is_visible("#detail") and mp.evaluate("selected") is not None,
              f"動きを減らす設定でも、点を押すと詳細が開いたままになる（{'一覧から' if listed else '地図だけから'}）")
        mp.get_by_role("button", name="地図へ戻る").click()
        mp.wait_for_selector("#panel", state="hidden")
        mp.wait_for_function("map.getCanvas().clientHeight === innerHeight")
    mp.emulate_media(reduced_motion="no-preference")

    # 管理画面もスマホの幅で：主な音のボタンは 2 つずつ 2 行で、名前が途中で折れない。保存のボタンは下に見えている
    ma = m.new_page()
    watch(ma, "mobile-admin")
    ma.goto(f"{BASE}/admin/#/edit/{rid}")
    ma.wait_for_selector("#record-head:not([hidden])")
    boxes = ma.eval_on_selector_all("#main-source .source", """bs => bs.map((b) => {
        const r = b.getBoundingClientRect(); return [Math.round(r.top), r.height]; })""")
    check(len({t for t, _ in boxes}) == 2 and max(h for _, h in boxes) < 58,
          f"スマホでは主な音のボタンが 2 つずつ 2 行に並び、名前が折れない（{boxes}）")
    check(ma.evaluate("""() => { const r = document.querySelector('#submit').getBoundingClientRect();
                                 return r.top >= 0 && r.bottom <= innerHeight && r.width > innerWidth / 2; }"""),
          "スマホでも「情報を保存」は画面の下に、大きく見えている")
    ma.screenshot(path=str(SHOTS / "admin-mobile-edit.png"), full_page=True)
    ma.click("#tab-sound-button")
    ma.screenshot(path=str(SHOTS / "admin-mobile-sound.png"), full_page=True)
    ma.goto(f"{BASE}/admin/#/new")
    ma.wait_for_selector("#main-source button")
    ma.screenshot(path=str(SHOTS / "admin-mobile-new.png"), full_page=True)
    ma.close()

    # ---- 管理画面：編集の「音」で聴く・マスタリングの上書き・仕上げ版・ダウンロード ----
    open_edit(published.locator(".item .item-link"))
    check(page.is_hidden("#audio-field") and page.is_visible("#photo-field")
          and page.locator("#previews figure.saved").count() == 1,
          "音声があれば音声の欄は隠し、写真は足せる（登録した写真も出る）")
    # 縮小版はサーバーが原本（3000×2000）から作る：長い辺 1600 の WebP と、高さ 300 のサムネイル
    made = page.evaluate("""async () => {
      const img = document.querySelector('#previews figure.saved img');
      await img.decode();
      const big = await createImageBitmap(await (await fetch(img.src.replace('-s.webp', '.webp'))).blob());
      return { src: img.getAttribute('src'), thumb: [img.naturalWidth, img.naturalHeight], large: [big.width, big.height] };
    }""")
    check(made["src"].endswith("-0-v1-s.webp") and made["thumb"] == [450, 300] and made["large"] == [1600, 1067],
          f"写真の縮小版はサーバーが作る（WebP、長い辺 1600、サムネイルは高さ 300）{made}")
    page.click("#tab-sound-button")
    check(page.is_visible("#mastering") and page.is_hidden("#tab-info") and page.is_visible("#plan-save")
          and page.is_hidden("#submit") and page.is_visible("#savebar-hint"),
          "「音」に替えると、マスタリングの欄と「保存してやり直す」が出る（公開中なら、前の MP3 で続けると添える）")
    links = page.eval_on_selector_all("#downloads a",
                                      "as => as.map(a => [a.textContent, a.getAttribute('href'), a.download])")
    check(any(t == "原本" and h.startswith("originals/") and d.endswith("ZOOM0042.WAV") for t, h, d in links),
          "「音」に原本のダウンロードがあり、元のファイル名で保存する")
    check(any(t == "公開中の MP3" and d.endswith(".mp3") for t, h, d in links), "「音」に公開中の MP3 のダウンロードがある")
    info = page.text_content("#mastering-record") or ""
    check("入力" in info and "出力" in info and "dBTP" in info and "出力" in page.inner_text("#record-sum"),
          "マスタリングの記録（入力・ゲイン・出力）があり、たたんだ見出しの横に要約が出る")
    check(page.inner_text("#plan-sum").startswith("おすすめ（音量の変化を残す）・-23 LUFS"),
          f"たたんだ「詳しい設定」の横に、使う型と値が出る（{page.inner_text('#plan-sum')}）")
    page.click("#plan-more summary")
    check("既定 -23" in (page.get_attribute("input[name=target_lufs]", "placeholder") or ""), "空欄の既定の値を出す")
    check(page.is_checked("input[name=profile][value='']")
          and page.locator("#profiles .recommended:visible").count() == 1
          and page.is_visible("#profiles .recommended[data-key=keep]"),
          "「おすすめに従う」が選ばれ、おすすめの型（音量の変化を残す）に印が付く")
    check("型：音量の変化を残す" in (page.text_content("#mastering-record") or ""), "記録に使った型が出る")
    check(page.input_value("input[name=trim_start]") == "" and page.is_hidden("#suggested-hint")
          and page.is_hidden("#use-suggestion"), "切る候補が無ければ、切る欄は空のまま")
    check(page.is_disabled("#play-cut-start") and page.is_disabled("#play-cut-end"),
          "切る長さが空なら、「切る部分を聴く」は押せない（切る部分が無い）")

    # 原本と公開中の MP3 を聴ける。切る長さは原本を聴きながら入れる
    check(page.is_visible("#listen") and page.get_attribute("#orig-audio", "src").startswith(f"originals/{rid}/")
          and page.get_attribute("#mp3-audio", "src").startswith("preview/audio/"),
          "編集の画面で、原本と公開中の MP3 を聴ける")
    orig_len = page.evaluate("""() => new Promise((res) => {
        const a = document.querySelector('#orig-audio');
        if (a.readyState >= 1) return res(a.duration);
        a.addEventListener('loadedmetadata', () => res(a.duration), { once: true });
        a.addEventListener('error', () => res(-1), { once: true });
        setTimeout(() => res(-2), 20000);
    })""")
    check(abs(orig_len - 20) < 0.1, f"原本の長さが読める（{orig_len} 秒）")
    page.evaluate("document.querySelector('#orig-audio').currentTime = 2.5")
    page.click("#set-start")
    page.click("#set-end")
    check(page.input_value("input[name=trim_start]") == "2.5" and page.input_value("input[name=trim_end]") == "17.5",
          "「原本の今の位置を入れる」で、頭はその位置、終わりは長さからその位置を引いた秒数になる")
    page.fill("input[name=trim_end]", "1")
    page.fill("input[name=trim_start]", "3")
    # 「切る部分を聴く」は切り落とす音そのもの：頭は 0 秒から切る所（3 秒）まで、終わりは切る所（19 秒）から最後まで
    listen_from = """() => {
        const a = document.querySelector('#orig-audio');
        window.heard = {};
        a.addEventListener('playing', () => { heard.from = a.currentTime; }, { once: true });
        a.addEventListener('pause', () => { heard.to = a.currentTime; heard.ended = a.ended; }, { once: true });
    }"""
    page.evaluate(listen_from)
    page.click("#play-cut-start")
    page.wait_for_function("window.heard.to !== undefined", timeout=15000)
    heard = page.evaluate("window.heard")
    check(heard["from"] < 0.3 and 2.9 <= heard["to"] <= 3.15,
          f"頭の「切る部分を聴く」は、0 秒から切る所まで鳴らして止める（{heard['from']:.2f}〜{heard['to']:.2f} 秒）")
    page.evaluate(listen_from)
    page.click("#play-cut-end")
    page.wait_for_function("window.heard.to !== undefined", timeout=15000)
    heard = page.evaluate("window.heard")
    check(18.9 <= heard["from"] <= 19.2 and heard["ended"],
          f"終わりの「切る部分を聴く」は、切る所から最後まで鳴らす（{heard['from']:.2f} 秒から、最後まで：{heard['ended']}）")
    page.fill("input[name=trim_start]", "")
    check(page.is_disabled("#play-cut-start") and page.is_enabled("#play-cut-end"),
          "頭を切る長さを消すと、頭の「切る部分を聴く」だけ押せなくなる")
    page.click("#set-start")
    check(page.is_enabled("#play-cut-start"), "「原本の今の位置を入れる」で長さが入ると、また押せる")
    mp3_before = page.get_attribute("#mp3-audio", "src")
    page.check("input[name=profile][value=even]")
    check("既定 -18" in (page.get_attribute("input[name=target_lufs]", "placeholder") or ""),
          "型を替えると、空欄の既定の値も替わる")
    page.screenshot(path=str(SHOTS / "admin-profiles.png"), full_page=True)
    page.fill("input[name=trim_start]", "1")
    page.fill("input[name=trim_end]", "1")
    page.get_by_role("button", name="保存してやり直す").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('やり直します')")
    check(page.is_visible("#view-form") and page.is_visible("#tab-sound"),
          "マスタリングを保存しても、編集の「音」に残る（作り直した MP3 を聴ける）")
    page.wait_for_function("document.querySelector('#mastering-record').textContent.includes('頭 1.00 秒')", timeout=90000)
    check(True, "処理が終わると、直している欄の記録も新しくなる")
    check("型：音量をそろえる" in (page.text_content("#mastering-record") or ""), "選んだ型で作り直す")
    check(page.is_checked("input[name=profile][value=even]"), "選んだ型は、保存した後も選んだまま（おすすめに戻らない）")
    check(page.get_attribute("#mp3-audio", "src") != mp3_before, "作り直すと、公開中の MP3 のプレーヤーも新しい MP3 になる")
    # 頭を 1 秒切った MP3 は、raw より 1 秒遅れて始まる。切り替えるとその分ずらす
    check(bool(raw_listed(1)), "頭を切ると、Original とのずれ（1 秒）が一覧に載る")
    pub.goto(f"{BASE}/#{rid}")
    pub.wait_for_selector("#detail:not([hidden]) .versions")
    play_from(3)
    before, t = switch_to("Original", True)
    check(before + 0.98 <= t < before + 1.8,
          f"頭を 1 秒切った MP3 から Original に替えると、1 秒先の場面から鳴る（{before:.2f} → {t:.2f} 秒）")
    before, back = switch_to("Edited", False)
    check(before - 1.02 <= back < before - 0.2,
          f"Edited に戻すと、1 秒手前にずらして鳴る（Original {before:.2f} → {back:.2f} 秒）")
    pub.evaluate("document.querySelector('#detail audio').pause()")
    page.fill("input[name=target_lufs]", "-24")
    page.press("input[name=target_lufs]", "Enter")
    page.wait_for_timeout(500)
    check(page.is_visible("#mastering") and page.input_value("input[name=target_lufs]") == "-24",
          "マスタリングの欄で Enter を押しても、フォームを送らず値も消えない")
    asked = []
    page.once("dialog", lambda d: (asked.append(d.message), d.dismiss()))
    page.click("#tab-info-button")
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_timeout(500)
    page.click("#tab-sound-button")
    check(any("まだ保存していません" in m for m in asked) and page.input_value("input[name=target_lufs]") == "-24",
          "「音」を直しかけで情報を保存すると確かめ、やめれば値は残る")
    page.get_by_role("button", name="既定に戻す").click()
    check(page.is_checked("input[name=profile][value='']") and page.input_value("input[name=trim_start]") == ""
          and "既定 -23" in (page.get_attribute("input[name=target_lufs]", "placeholder") or ""),
          "既定に戻すと、型は「おすすめに従う」に、欄は空になる")
    check(page.is_disabled("#play-cut-start") and page.is_disabled("#play-cut-end"),
          "既定に戻すと、「切る部分を聴く」は押せない")
    # 「音」の入力の誤りも、その欄の下に出す。たたんだ欄の中なら開いて示す
    page.fill("input[name=target_lufs]", "abc")
    page.evaluate("document.querySelector('#plan-more').open = false")
    page.get_by_role("button", name="保存してやり直す").click()
    shown = page.evaluate(field_error, "input[name=target_lufs]")
    check(shown["open"] and shown["error"] == "数で入れてください" and shown["error"] not in shown["message"],
          f"「音」の数の欄に数でないものを入れて保存すると、たたんだ欄を開いて、その欄の下に出す（知らせには出さない）{shown}")
    page.fill("input[name=target_lufs]", "")
    check(page.locator(".field-error").count() == 0, "欄を直すと、誤りの表示は消える")
    check(page.inner_text("#master-sum") == "まだ無い", "仕上げ版がまだ無いと、たたんだ見出しの横にそう出る")
    page.click("#master-more summary")
    page.click("#master-upload")
    shown = page.evaluate(field_error, "input[name=master]")
    check(shown["error"] == "仕上げ版のファイルを選んでください" and shown["error"] not in shown["message"],
          f"仕上げ版のファイルを選ばずに「上げる」を押すと、その欄の下に出す（知らせには出さない）{shown}")
    page.set_input_files("input[name=master]", str(WORK / "in/ZOOM0042.WAV"))
    page.click("#master-upload")
    page.wait_for_function("document.querySelector('#message').textContent.includes('仕上げ版で公開し直します')", timeout=60000)
    check(page.evaluate("""() => { const r = document.querySelector('#message').getBoundingClientRect();
                                   const bar = document.querySelector('.savebar')?.getBoundingClientRect().top
                                     ?? innerHeight;
                                   return r.height > 0 && r.top >= 0 && r.bottom <= bar; }"""),
          "下のほうで押しても、知らせは画面の中（下に留めた保存のボタンの上）に出る")
    page.wait_for_function(
        "document.querySelector('#published-list .item .meta')?.textContent.includes('仕上げ版')", timeout=90000
    )
    check(page.is_enabled("input[name=source][value=master]") and page.is_checked("input[name=source][value=master]"),
          "仕上げ版を上げると、それを使う側になる")
    check(all(page.is_disabled(b) for b in ("#set-start", "#set-end", "#play-cut-start", "#play-cut-end")),
          "仕上げ版を使うときは、切る欄のボタンも使わない")
    page.wait_for_function(
        "document.querySelector('#mastering-record').textContent.includes('仕上げ版（')", timeout=10000
    )
    check(True, "仕上げ版で作り終えると、直している欄の記録もそれになる")
    check(page.locator("#downloads a", has_text="仕上げ版").count() == 1 and page.inner_text("#master-sum") == "上げたもの 1 件",
          "仕上げ版もダウンロードでき、上げた数が出る")
    page.screenshot(path=str(SHOTS / "admin-mastering.png"), full_page=True)

    # ---- 管理画面：音声と写真はどちらが先でもよい ----
    page.click("#tab-info-button")
    page.get_by_role("button", name="やめる", exact=True).click()
    check(page.url.endswith("#/published") and page.is_visible("#view-published"), "「やめる」で来た一覧へ戻る")
    page.click(".tabs a[data-view=new]")
    check(page.input_value("input[name=title]") == "" and page.is_hidden("#mastering"),
          "「新しく足す」に移ると、編集していた録音のフォームは空になる")
    # 写真が先（スマホから）：写真の位置と撮った日が入る。音声が無いので音声待ち
    main.get_by_role("button", name="生きもの").click()
    page.fill("input[name=title]", "写真が先")
    # タグの候補は前に使ったタグから。カタカナのタグを、ひらがなで探せる
    page.click("#tag-input")
    check(page.is_visible("#tag-suggest") and page.locator("#tag-suggest li").count() == 3,
          "タグの欄に入ると、前に使ったタグが候補に出る")
    page.fill("#tag-input", "た")
    check(page.locator("#tag-suggest li").first.inner_text().startswith("タイ"), "ひらがなで、カタカナのタグが候補に出る")
    page.press("#tag-input", "ArrowDown")
    page.press("#tag-input", "Enter")
    check(page.evaluate("tags") == ["タイ"] and page.input_value("#tag-input") == "", "矢印と Enter で候補を選べる")
    page.locator(".tag-chip", has_text="タイ").get_by_role("button").click()
    check(page.evaluate("tags") == [], "札の × で外せる")
    page.fill("#tag-input", "Dawn")
    page.press("#tag-input", "Enter")
    check(page.evaluate("tags") == ["dawn"], "前に使ったタグと大文字小文字だけ違えば、前の書き方にそろう")
    page.fill("#tag-input", "ｄａｗｎ　ｃｈｏｒｕｓ，")
    check(page.evaluate("tags") == ["dawn", "dawn chorus"], "全角は半角にそろい、スペースはタグの中に残る（全角のカンマでも確定）")
    page.fill("#tag-input", "たい")
    page.press("#tag-input", "Enter")
    check(page.evaluate("tags")[-1] == "タイ", "ひらがなで入れても、前に使ったカタカナの書き方にそろう")
    page.press("#tag-input", "Backspace")
    check(page.evaluate("tags") == ["dawn", "dawn chorus"], "空の欄で Backspace を押すと、最後のタグを外す")
    page.fill("#tag-input", "た")
    page.press("#tag-input", "ArrowDown")
    page.press("#tag-input", "Escape")
    check(page.is_hidden("#tag-suggest"), "Escape で候補を閉じる")
    page.press("#tag-input", "Enter")
    check(page.evaluate("tags") == ["dawn", "dawn chorus", "た"],
          "候補を選んでから Escape で閉じると、Enter は入れた文字をそのまま札にする")
    page.press("#tag-input", "Backspace")
    page.press("#tag-input", "Escape")
    page.screenshot(path=str(SHOTS / "admin-tags.png"), full_page=True)
    page.set_input_files("input[name=photos]", str(dated_jpg))
    page.wait_for_selector("#previews img")
    check(page.input_value("input[name=recorded_on]") == "2026-11-20", "写真の撮った日が録音日に入る")
    check(at(page) == f"{KLAT}, {KLON}", "写真だけでも写真の位置が入る")
    page.get_by_role("button", name="アップロード").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('登録しました（音声待ち）')",
                           timeout=60000)
    saved_tags = page.evaluate(
        "fetch('api/recordings').then((r) => r.json()).then((l) => l.find((r) => r.title === '写真が先').tags)")
    check(saved_tags == ["dawn", "dawn chorus"], f"札のタグがそのまま保存される（{saved_tags}）")
    page.click(".tabs a[data-view=pending]")
    item_a = page.locator("#pending-list .item", has_text="写真が先")
    check("音声待ち" in item_a.locator(".status").inner_text() and page.inner_text("#count-pending") == "1",
          "写真だけで登録すると、未公開の一覧に音声待ちと出る")
    check(item_a.locator(".play").count() == 0, "音声が無いうちは、一覧に ▶ を出さない")
    open_edit(item_a.locator(".item-link"))
    check(page.is_visible("#audio-field") and "音声待ち" in page.inner_text("#waiting")
          and "音声待ち" in page.inner_text("#head-tags"), "待ちの録音の編集では音声を足せ、見出しにも待ちと出る")
    page.click("#tab-sound-button")
    check(page.is_hidden("#mastering") and page.is_hidden("#listen") and page.is_hidden("#downloads-group")
          and page.is_visible("#sound-waiting") and page.is_hidden("#savebar"),
          "待ちの録音の「音」では、マスタリングの欄も試聴も保存のボタンも出さず、待ちだと出す")
    page.click("#tab-info-button")
    check(page.locator("#previews figure.saved").count() == 1, "編集のときに登録した写真が出る")
    check(page.is_hidden("#see-public"), "まだ公開していない録音の編集には「公開ページで見る」を出さない")
    page.wait_for_function(f"!map.isMoving() && Math.abs(map.getCenter().lat - {KLAT}) < 0.01", timeout=30000)
    check(True, "編集を開くと、地図が録音の位置へ動く")
    page.set_input_files("input[name=audio]", str(x6_wav))
    check(page.input_value("input[name=recorded_on]") == "2026-11-20", "編集では、音声のファイル名で録音日を変えない")
    page.screenshot(path=str(SHOTS / "admin-waiting.png"), full_page=True)
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('そろったので')", timeout=60000)
    check(page.url.endswith("#/pending"), "未公開から開いた編集を保存すると、未公開の一覧へ戻る")
    published.locator(".item[data-status=ready]", has_text="写真が先").wait_for(state="attached", timeout=90000)
    check(page.locator("#pending-list .item").count() == 0, "音声を足すと、マスタリングして公開する（未公開から公開中へ移る）")

    # 音声が先（PC から）：ファイル名の日付が入り、後から選んだ写真の日には変わらない。位置が無いので位置待ち
    page.click(".tabs a[data-view=new]")
    main.get_by_role("button", name="人").click()
    page.fill("input[name=title]", "音声が先")
    page.set_input_files("input[name=audio]", str(x6_wav))
    check(page.input_value("input[name=recorded_on]") == "2026-12-03", "X6 のファイル名（YYMMDD_）の日付が録音日に入る")
    page.set_input_files("input[name=photos]", str(date_only))
    page.wait_for_selector("#previews img")
    check(page.input_value("input[name=recorded_on]") == "2026-12-03" and at(page) == "",
          "音声のファイル名の日付は、写真の撮った日より先に使う")
    page.click("#previews figure button")
    page.get_by_role("button", name="アップロード").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('登録しました（位置待ち）')",
                           timeout=60000)
    page.click(".tabs a[data-view=pending]")
    item_b = page.locator("#pending-list .item", has_text="音声が先")
    check("位置待ち" in item_b.locator(".status").inner_text() and item_b.locator(".noimg").inner_text() == "写真なし",
          "音声だけで登録すると、未公開の一覧に位置待ちと出て、写真の所に「写真なし」の印が出る")
    open_edit(item_b.locator(".item-link"))
    check(page.is_hidden("#audio-field"), "音声があれば、待ちでも音声の欄は出さない")
    page.click("#tab-sound-button")
    check(page.is_hidden("#mastering") and page.is_visible("#listen") and page.is_hidden("#mp3-field"),
          "待ちでも、音声があれば「音」で原本を聴ける（MP3 はまだ無い）")
    page.click("#tab-info-button")
    page.set_input_files("input[name=photos]", str(gps_jpg))
    page.wait_for_selector("#previews img")
    check(at(page) == f"{LAT}, {LON}", "編集で足した写真の位置が入る")
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('そろったので')", timeout=60000)
    item_b = published.locator(".item", has_text="音声が先")
    published.locator(".item[data-status=ready]", has_text="音声が先").wait_for(state="attached", timeout=90000)
    page.click(".tabs a[data-view=published]")
    check(item_b.locator("img").count() == 1 and item_b.locator(".noimg").count() == 0,
          "写真を足して位置がそろうと公開し、一覧に写真が出る")
    page.screenshot(path=str(SHOTS / "admin-either.png"), full_page=True)

    # ---- 管理画面：登録した写真を 1 枚ずつ消す ----
    photos_of = ("(t) => fetch('api/recordings').then((r) => r.json())"
                 ".then((l) => l.find((r) => r.title === t).photos.map((p) => p.position))")
    open_edit(item_b.locator(".item-link"))
    page.set_input_files("input[name=photos]", str(dated_jpg))
    page.wait_for_selector("#previews figure.new")
    page.fill("input[name=place]", "入れかけの場所")
    asked = []
    page.once("dialog", lambda d: (asked.append(d.message), d.dismiss()))
    page.click("#previews figure.saved button")
    check("原本はサーバーに残ります" in "".join(asked) and page.locator("#previews figure.saved").count() == 1
          and page.evaluate(photos_of, "音声が先") == [0], "登録した写真の「×」は確かめ、やめれば消さない")
    page.screenshot(path=str(SHOTS / "admin-photo-delete.png"), full_page=True)
    page.once("dialog", lambda d: d.accept())
    page.click("#previews figure.saved button")
    page.wait_for_function("document.querySelector('#message').textContent.includes('写真を消しました')")
    page.wait_for_function("!busy")
    check(page.locator("#previews figure.saved").count() == 0 and page.evaluate(photos_of, "音声が先") == []
          and page.inner_text("#head-photo") == "写真なし", "確かめると、保存を待たずに消え、見出しも「写真なし」になる")
    check(page.input_value("input[name=place]") == "入れかけの場所" and page.locator("#previews figure.new").count() == 1
          and page.is_enabled("#previews figure.new button"), "写真を消しても、入れかけの値とまだ送っていない写真は残る")
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('保存しました')", timeout=60000)
    check(page.evaluate(photos_of, "音声が先") == [1], "消した後に足した写真は、消した番号を使い回さない")
    open_edit(item_b.locator(".item-link"))
    page.set_input_files("input[name=photos]", str(dated_jpg))
    page.wait_for_selector("#previews figure.new")
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_function("!busy && !editing", timeout=60000)
    open_edit(item_b.locator(".item-link"))
    # ほかの画面で 1 枚目を先に消していた：「×」は 404 になるが、読み直して残りの写真だけにする
    page.evaluate("fetch(`api/recordings/${editing}/photos/1`, { method: 'DELETE' }).then((r) => r.status)")
    seen = len(errors)
    page.once("dialog", lambda d: d.accept())
    page.locator("#previews figure.saved button").first.click()
    page.wait_for_function("!busy && document.querySelectorAll('#previews figure.saved').length === 1")
    check("-2-v1-s.webp" in page.get_attribute("#head-photo img", "src"),
          "ほかの画面で消していた写真も欄から外れ、1 枚目が消えると次の写真が見出しになる")
    errors[seen:] = [e for e in errors[seen:] if "404" not in e]  # 上の 404 は狙ったもの

    # ---- 管理画面：写真の枠（続けて選んでも、合わせて 10 枚まで） ----
    page.click(".tabs a[data-view=new]")
    many = []
    for i in range(6):
        f = WORK / f"in/IMG_R{i}.jpg"
        f.write_bytes(plain)
        many.append(str(f))
    page.set_input_files("input[name=photos]", many)
    page.set_input_files("input[name=photos]", many)
    page.wait_for_function("preparing === 0", timeout=60000)
    check(page.locator("#previews figure").count() == 10, "読んでいる途中にもう一度選んでも、合わせて 10 枚を超えない")
    page.evaluate("resetForm()")

    # ---- 管理画面：写真の無い録音・切る候補・一覧の検索と絞り込み ----
    main.get_by_role("button", name="自然現象").click()
    page.fill("input[name=title]", "風の端")
    page.fill("input[name=find]", "35.0116, 135.7681")
    page.locator("input[name=find]").dispatch_event("change")
    page.set_input_files("input[name=audio]", str(WORK / "in/RUMBLE.WAV"))
    page.get_by_role("button", name="アップロード").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('アップロードしました')", timeout=60000)
    item_c = published.locator(".item", has_text="風の端")
    published.locator(".item[data-status=ready]", has_text="風の端").wait_for(state="attached", timeout=90000)
    page.click(".tabs a[data-view=published]")
    check(page.inner_text("#count-published") == "4" and page.inner_text("#count-pending") == "0"
          and page.inner_text("#published-count") == "4 件", "公開中の一覧に 4 件出る")

    def shown_titles() -> list[str]:
        return published.locator(".item .title").all_inner_texts()

    page.click("#no-photo")
    check(shown_titles() == ["風の端"] and page.inner_text("#published-count") == "1 件（全 4 件）"
          and item_c.locator(".noimg").inner_text() == "写真なし",
          "「写真なし」で写真の無い録音だけになり、「写真なし」の印が出る")
    page.click("#no-photo")
    page.fill("#search", "ZOOM0042")
    check(shown_titles() == ["朝の森"], "元のファイル名で探せる")
    page.fill("#search", "doi")
    check(shown_titles() == ["朝の森"], "場所の名前で探せる（大文字小文字を問わない）")
    page.fill("#search", "ﾀｲ")
    check(shown_titles() == ["朝の森"], "半角カタカナで、カタカナのタグを探せる")
    page.fill("#search", "おおるり")
    check(shown_titles() == ["朝の森"], "ひらがなで、カタカナの項目の値を探せる")
    page.fill("#search", "flycatcher")
    check(shown_titles() == ["朝の森"], "英語でも探せる")
    page.fill("#search", "存在しない言葉")
    check(shown_titles() == [] and "当てはまる録音はありません" in page.inner_text("#published-list"),
          "当たらなければ、そう出る")
    page.fill("#search", "")
    page.locator("#source-filter").get_by_role("button", name="人").click()
    check(shown_titles() == ["音声が先"], "分類で絞り込める")
    page.locator("#source-filter").get_by_role("button", name="自然現象").click()
    check(sorted(shown_titles()) == sorted(["朝の森", "音声が先", "風の端"]), "分類は、どれかが付いていれば出す（ほかに聞こえる音も含む）")
    page.locator("#source-filter").get_by_role("button", name="人").click()
    page.locator("#source-filter").get_by_role("button", name="自然現象").click()
    check(len(shown_titles()) == 4, "絞り込みを外すと全部出る")
    page.click("#no-en")
    check(sorted(shown_titles()) == sorted(["写真が先", "音声が先", "風の端"])
          and item_c.locator(".badge").inner_text() == "英語なし", "「英語なし」で英語の足りない録音だけになり、印が出る")
    page.click("#no-en")
    page.screenshot(path=str(SHOTS / "admin-published.png"), full_page=True)

    open_edit(item_c.locator(".item-link"))
    page.click("#tab-sound-button")
    sug = page.evaluate("items.find((r) => r.title === '風の端').suggestion")
    check(bool(sug) and sug["trim_start"] is not None and sug["trim_end"] is not None, f"切る候補が出る（{sug}）")
    check(float(page.input_value("input[name=trim_start]")) == sug["trim_start"]
          and float(page.input_value("input[name=trim_end]")) == sug["trim_end"]
          and page.is_visible("#suggested-hint") and sug["note"] in page.inner_text("#suggested-hint"),
          "切る長さを保存していなければ、切る候補が欄に入り、候補だと分かる（なぜ出たかも、そこに出す）")
    check(page.is_enabled("#play-cut-start") and page.is_enabled("#play-cut-end"),
          "候補が欄に入ると、「切る部分を聴く」を押せる")
    page.screenshot(path=str(SHOTS / "admin-suggestion.png"), full_page=True)
    asked = []
    page.once("dialog", lambda d: (asked.append(d.message), d.dismiss()))
    page.click("#tab-info-button")
    page.fill("input[name=place]", "鴨川")
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('保存しました')")
    saved = page.evaluate("fetch('api/recordings').then((r) => r.json()).then((l) => l.find((r) => r.title === '風の端'))")
    check(not asked and saved["place"] == "鴨川" and (saved["plan"] or {}).get("trim_start") is None,
          "入れた候補は直しかけに数えず、情報の保存でも使わない（切るのはマスタリングを保存したときだけ）")

    # 画面を移ると、隠れるプレーヤーは止める。同じ録音に戻ると、入れかけの値は残る
    item_c.locator(".play").click()
    page.wait_for_function("!listAudio.paused")
    open_edit(item_c.locator(".item-link"))
    check(page.evaluate("listAudio.paused"), "一覧から編集へ移ると、一覧の ▶ の再生を止める")
    page.click("#tab-sound-button")
    page.locator("#orig-audio").evaluate("(a) => a.play()")
    page.wait_for_function("!document.querySelector('#orig-audio').paused")
    page.click("#back")
    check(page.is_visible("#view-published") and page.evaluate("document.querySelector('#orig-audio').paused"),
          "編集から一覧へ移ると、原本の再生を止める")
    open_edit(item_c.locator(".item-link"))
    page.fill("input[name=trim_start]", "")
    page.go_back()
    page.go_forward()
    check(page.is_visible("#view-form") and page.input_value("input[name=trim_start]") == "",
          "一覧を見て同じ録音の編集に戻ると、入れかけの値が残る")
    # 候補があるのに空で保存すると「切らない」と決めたものとして 0 を残し、候補を入れ直さない
    page.fill("input[name=trim_end]", "")
    page.get_by_role("button", name="保存してやり直す").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('やり直します')")
    check(page.input_value("input[name=trim_start]") == "0" and page.input_value("input[name=trim_end]") == "0"
          and page.is_hidden("#suggested-hint"), "候補があるのに切る欄を空で保存すると、0 を残して候補を入れ直さない")
    check(page.is_disabled("#play-cut-start") and page.is_disabled("#play-cut-end"),
          "切る長さが 0 なら、「切る部分を聴く」は押せない")
    page.click("#use-suggestion")
    check(float(page.input_value("input[name=trim_start]")) == sug["trim_start"] and page.is_enabled("#play-cut-start")
          and page.is_enabled("#play-cut-end"), "「切る候補を入れる」で候補が入ると、「切る部分を聴く」を押せる")
    page.wait_for_function("items.find((r) => r.title === '風の端')?.status === 'ready'", timeout=90000)

    # 作り直しに失敗した録音：「音」に失敗と「やり直す」が出る。やり直すとサーバーは rev を上げるので、画面もそれを映す。
    # 失敗させるため、確かめ用の一時ディレクトリの中の原本を、いったん読めない名前にする（終わったら戻す）
    page.click(".tabs a[data-view=published]")
    item_b = published.locator(".item", has_text="音声が先")
    bid = item_b.get_attribute("data-id")
    src = WORK / "data" / page.evaluate(f"items.find((r) => r.id === '{bid}').original")
    away = src.with_name(src.name + ".away")
    open_edit(item_b.locator(".item-link"))
    page.click("#tab-sound-button")
    # 原本を隠すのは、「音」のプレーヤーが原本を読み終えてから（後で読みに行くと 404 になる）
    page.wait_for_function("document.querySelector('#orig-audio').readyState >= 1", timeout=20000)
    src.rename(away)
    page.get_by_role("button", name="保存してやり直す").click()
    page.wait_for_function("editingRec?.status === 'failed'", timeout=60000)
    check(page.is_visible("#failed") and "作り直しに失敗" in page.inner_text("#head-tags")
          and "前の MP3 で公開を続けています" in page.inner_text("#failed-text"),
          "作り直しに失敗すると、「音」に失敗と「やり直す」が出て、見出しにも出る（公開は前の MP3 で続く）")
    away.rename(src)
    rev = page.evaluate("editingRec.rev")
    page.click("#retry")
    page.wait_for_function(f"editingRec.rev === {rev} + 1", timeout=30000)
    page.wait_for_function("editingRec.status === 'ready'", timeout=90000)
    check(page.is_hidden("#failed") and "公開中" in page.inner_text("#head-tags"),
          "「やり直す」で作り直すと、編集の画面も新しい状態を映す（失敗の知らせが消える）")
    page.get_by_role("button", name="保存してやり直す").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('やり直します')")
    check(True, "やり直した後も、そのまま「保存してやり直す」で保存できる（古い rev で断られない）")
    page.wait_for_function("editingRec.status === 'ready'", timeout=90000)

    wid_c = item_c.get_attribute("data-id")
    # 公開をやめる：「情報」のいちばん下から。未公開の一覧に「非公開」の印で移り、公開ページから消える。戻すと元に戻る
    page.click(".tabs a[data-view=published]")
    open_edit(item_c.locator(".item-link"))
    page.click("#tab-info-button")
    check(page.is_visible("#visibility") and page.inner_text("#visibility-toggle") == "公開をやめる",
          "公開中の録音の「情報」に「公開をやめる」が出る")
    # 開いた後にほかの画面か処理で rev が変わっていたら、切り替えても新しい rev は取り込まない
    # （取り込むと、古い欄のまま「保存してやり直す」が通ってしまう）
    seen_rev = page.evaluate("editingRec.rev")
    page.evaluate(f"fetch('api/recordings/{wid_c}/retry', {{ method: 'POST' }})")
    page.wait_for_function(f"fetch('api/recordings').then((r) => r.json())"
                           f".then((l) => l.find((x) => x.id === '{wid_c}').rev === {seen_rev} + 1)")
    page.click("#visibility-toggle")
    page.wait_for_function("document.querySelector('#message').textContent.includes('公開をやめました')")
    check(page.evaluate("editingRec.rev") == seen_rev and page.evaluate("editingRec.hidden"),
          "rev が変わった後に公開をやめても、画面の rev は古いまま（保存のときにサーバーが断る）")
    check(page.inner_text("#visibility-toggle") == "公開する" and "非公開" in page.inner_text("#head-tags"),
          "公開をやめると、ボタンが「公開する」になり、見出しに「非公開」が出る")
    check(page.is_hidden("#see-public"), "公開をやめると「公開ページで見る」を消す")
    page.click("#tab-sound-button")
    check(page.inner_text("#mp3-label") == "非公開の MP3" and page.is_visible("#mp3-field"),
          "公開をやめても、「音」で MP3 を聴ける")
    page.screenshot(path=str(SHOTS / "admin-hidden-sound.png"), full_page=True)
    page.click("#tab-info-button")
    page.screenshot(path=str(SHOTS / "admin-hidden.png"), full_page=True)
    page.click(".tabs a[data-view=pending]")
    hidden_item = page.locator("#pending-list .item", has_text="風の端")
    # 上で rev を上げた（やり直しを積んだ）ので、終わるまでは「作り直し中」も並ぶ
    check(hidden_item.locator(".status").all_inner_texts()[0] == "非公開" and hidden_item.locator(".play").count() == 0
          and page.inner_text("#count-pending") == "1" and page.inner_text("#count-published") == "3",
          "公開をやめた録音は、未公開の一覧に「非公開」の印で出る（▶ は出さない）")
    page.screenshot(path=str(SHOTS / "admin-pending-hidden.png"), full_page=True)
    pub.goto(f"{BASE}/")
    pub.wait_for_function("document.querySelector('#list-toggle').textContent.includes('3 件')", timeout=30000)
    check(True, "公開をやめた録音は、公開ページの一覧から消える")
    # ページの fetch で 404 を取ると、画面のエラー（コンソール）に数えられるので、ページの外から聞く
    gone = pub.request.get(f"{BASE}/audio/{wid_c}.mp3").status
    check(gone == 404, f"公開をやめた録音の MP3 は、公開ページのアドレスでは聴けない（{gone}）")
    open_edit(hidden_item.locator(".item-link"))
    page.click("#visibility-toggle")
    page.wait_for_function("document.querySelector('#message').textContent.includes('を公開しました')")
    check(page.inner_text("#visibility-toggle") == "公開をやめる" and "公開中" in page.inner_text("#head-tags"),
          "「公開する」で戻すと、見出しが「公開中」に戻る")
    pub.goto(f"{BASE}/")
    pub.wait_for_function("document.querySelector('#list-toggle').textContent.includes('4 件')", timeout=30000)
    back = pub.request.get(f"{BASE}/audio/{wid_c}.mp3").status
    check(back == 200, f"戻すと、公開ページの一覧と MP3 に戻る（{back}）")

    # 英語の無い録音も英語のページに出し、文は日本語のまま lang="ja" を付けて出す
    wid = item_c.get_attribute("data-id")
    pub.goto(f"{BASE}/en/")
    pub.wait_for_function("document.querySelector('#list-toggle').textContent === 'List (4)'", timeout=30000)
    check(True, "英語のページにも、英語の無い録音を含めて全部出る")
    pub.evaluate(f"location.hash = '{wid}'")
    pub.wait_for_selector("#detail:not([hidden]) audio")
    check(pub.inner_text("#detail h2 [lang=ja]") == "風の端" and "Elements" in pub.inner_text("#detail .meta"),
          "英語の無い録音は、英語のページでも日本語のまま出す（lang=\"ja\" を付ける）")
    mp.goto(f"{BASE}/en/#{rid}")
    mp.wait_for_selector("#detail:not([hidden]) audio")
    mp.wait_for_timeout(1000)
    mp.screenshot(path=str(SHOTS / "mobile-en-detail.png"))
    browser.close()

check(not errors, "画面のエラーが無い")
for e in errors:
    print("  ", e)
print(f"スクリーンショット: {SHOTS}")
sys.exit(1 if failures else 0)
