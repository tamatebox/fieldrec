"""画面の通しの確認：管理画面でアップロード → 公開ページの地球儀・詳細・絞り込み → スマホの幅。

scripts/ui-check.sh から呼ぶ。引数：サーバーの URL、素材のディレクトリ、スクリーンショットの置き場所。
失敗したら 0 以外で終わる。
"""

import base64
import shutil
import struct
import subprocess
import sys
from pathlib import Path

from playwright.sync_api import sync_playwright

BASE, WORK, SHOTS = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3])
SHOTS.mkdir(parents=True, exist_ok=True)
errors: list[str] = []
failures: list[str] = []
# 写真に入れる位置（Doi Suthep）
LAT, LON = 18.8048, 98.9216


def check(ok: bool, what: str) -> None:
    print(("ok   " if ok else "FAIL ") + what)
    if not ok:
        failures.append(what)


def watch(page, name: str) -> None:
    page.on("console", lambda m: m.type == "error" and errors.append(f"{name} console: {m.text}"))
    page.on("pageerror", lambda e: errors.append(f"{name} pageerror: {e}"))
    # 地図の移動で取り消されたタイルなどの ERR_ABORTED は失敗ではない
    page.on(
        "requestfailed",
        lambda r: "ERR_ABORTED" not in (r.failure or "")
        and errors.append(f"{name} requestfailed: {r.url} {r.failure}"),
    )


def with_gps(jpeg: bytes, lat: float, lon: float, order: str) -> bytes:
    """JPEG に GPS だけの EXIF を足す。order は ">"（MM）か "<"（II）。"""

    def dms(x: float) -> bytes:
        x = abs(x)
        d = int(x)
        m = int((x - d) * 60)
        s = round(((x - d) * 60 - m) * 60 * 10000)
        return struct.pack(order + "6I", d, 1, m, 1, s, 10000)

    def ascii_entry(tag: int, ch: str) -> bytes:
        return struct.pack(order + "HHI", tag, 2, 2) + ch.encode() + b"\0\0\0"

    ifd0 = struct.pack(order + "HHHII", 1, 0x8825, 4, 1, 26) + struct.pack(order + "I", 0)
    gps = struct.pack(order + "H", 4) + ascii_entry(1, "N" if lat >= 0 else "S")
    gps += struct.pack(order + "HHII", 2, 5, 3, 80) + ascii_entry(3, "E" if lon >= 0 else "W")
    gps += struct.pack(order + "HHII", 4, 5, 3, 104) + struct.pack(order + "I", 0)
    head = (b"MM\0\x2a" if order == ">" else b"II\x2a\0") + struct.pack(order + "I", 8)
    tiff = head + ifd0 + gps + dms(lat) + dms(lon)
    app1 = b"\xff\xe1" + struct.pack(">H", 8 + len(tiff)) + b"Exif\0\0" + tiff
    return jpeg[:2] + app1 + jpeg[2:]


def read_gps(page, path: Path):
    """管理画面の readGps で、ファイルから位置を読む。"""
    b64 = base64.b64encode(path.read_bytes()).decode()
    return page.evaluate(
        """async ([b64, name]) => {
            const bin = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
            return await readGps(new File([bin], name));
        }""",
        [b64, path.name],
    )


def near(got, lat: float, lon: float) -> bool:
    return bool(got) and abs(got["lat"] - lat) < 1e-5 and abs(got["lon"] - lon) < 1e-5


plain = (WORK / "in/IMG_1234.jpg").read_bytes()
gps_jpg = WORK / "in/IMG_GPS.jpg"
gps_jpg.write_bytes(with_gps(plain, LAT, LON, ">"))
gps_le = WORK / "in/IMG_GPS_LE.jpg"
gps_le.write_bytes(with_gps(plain, -33.8568, -151.2153, "<"))
gps_heic = WORK / "in/IMG_GPS.heic"
if shutil.which("sips"):  # macOS だけ。HEIC の中の EXIF も読めるかを見る
    subprocess.run(["sips", "-s", "format", "heic", str(gps_jpg), "--out", str(gps_heic)], check=True,
                   capture_output=True)

with sync_playwright() as p:
    browser = p.chromium.launch(args=["--use-angle=swiftshader", "--enable-unsafe-swiftshader"])
    ctx = browser.new_context(viewport={"width": 1280, "height": 860}, locale="ja-JP")

    # ---- 管理画面 ----
    page = ctx.new_page()
    watch(page, "admin")
    page.goto(f"{BASE}/admin/")
    page.get_by_role("button", name="ラジオ").click()
    check(page.locator("input[placeholder*='kHz']").count() == 1, "ラジオに周波数の欄があり、例が出る")
    page.get_by_role("button", name="自然").click()
    for chip in ("森", "夜明け", "鳥", "虫"):
        page.get_by_role("button", name=chip, exact=True).click()
    page.fill("input[name=title]", "夜明けの森")
    page.fill("input[name=place]", "Doi Suthep, Chiang Mai")
    page.fill("input[name=tags]", "dawn 鳥, タイ")
    page.fill("textarea[name=note]", "寺の上の森。\n5 時半ごろから鳥が増える。")
    page.wait_for_timeout(2500)
    page.locator("#pick-map canvas").click(position={"x": 420, "y": 140})
    check(page.input_value("input[name=coords]") != "", "地図をクリックすると位置が入る")
    page.fill("input[name=coords]", "35.0116, 135.7681")
    page.locator("input[name=coords]").dispatch_event("change")
    check(page.input_value("input[name=coords]") == "35.0116, 135.7681", "貼った「緯度, 経度」が入る")
    page.fill("input[name=coords]", "")
    page.locator("input[name=coords]").dispatch_event("change")

    south_west = read_gps(page, gps_le)
    check(near(south_west, -33.8568, -151.2153), "リトルエンディアンの EXIF から南・西の位置が読める")
    check(read_gps(page, WORK / "in/IMG_1234.jpg") is None, "位置の無い写真からは何も読まない")
    if gps_heic.exists():
        check(near(read_gps(page, gps_heic), LAT, LON), "HEIC の写真から位置が読める")
    else:
        print("skip HEIC（sips が無い）")

    page.set_input_files("input[name=audio]", str(WORK / "in/ZOOM0042.WAV"))
    page.set_input_files("input[name=photos]", str(gps_jpg))
    page.wait_for_selector("#previews img")
    check(page.input_value("input[name=coords]") == f"{LAT}, {LON}", "位置が空なら写真の位置が入る")
    check(page.is_visible("#photo-pos"), "「写真の位置」のボタンが出る")
    page.screenshot(path=str(SHOTS / "admin-form.png"), full_page=True)
    page.get_by_role("button", name="アップロード").click()
    page.wait_for_function(
        "document.querySelector('#message').textContent.includes('アップロードしました')", timeout=60000
    )
    page.wait_for_selector(".status.ready", timeout=90000)
    check("公開中" in page.inner_text(".item .status"), "マスタリングが終わると公開中になる")
    page.click(".item .mastering summary")
    info = page.inner_text(".item .mastering")
    check("入力" in info and "出力" in info and "dBTP" in info, "マスタリングの記録（入力・ゲイン・出力）が出る")
    page.screenshot(path=str(SHOTS / "admin-list.png"), full_page=True)
    page.get_by_role("button", name="直す").click()
    check(page.input_value("input[name=coords]") == f"{LAT}, {LON}", "直すときに位置が戻る")
    page.fill("input[name=title]", "夜明けの森（直した）")
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('直しました')")

    # ---- 公開ページ ----
    pub = ctx.new_page()
    watch(pub, "public")
    pub.goto(f"{BASE}/")
    pub.wait_for_function("document.querySelector('#list-toggle').textContent.includes('1 件')", timeout=30000)
    pub.wait_for_timeout(4000)
    check(pub.is_hidden("#panel"), "最初は一覧を出さず、地図だけ")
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
    pub.screenshot(path=str(SHOTS / "public-globe.png"))

    # 点を押すと詳細だけが出る
    pub.evaluate(f"stopSpin(); map.jumpTo({{ center: [{LON}, {LAT}], zoom: 5 }})")
    pub.evaluate("new Promise((r) => { map.once('idle', r); setTimeout(r, 20000); })")
    x, y = pub.evaluate(f"(() => {{ const p = map.project([{LON}, {LAT}]); return [p.x, p.y]; }})()")
    pub.mouse.move(x, y)
    pub.wait_for_selector(".peek .peek-body img", timeout=5000)
    check("夜明けの森" in pub.inner_text(".peek"), "点に乗せると写真とタイトルが出る")
    pub.mouse.click(x, y)
    pub.wait_for_selector("#detail:not([hidden]) audio")
    check(pub.is_hidden("#panel-list"), "点を押すと詳細だけが出る（一覧は出ない）")
    detail = pub.inner_text("#detail")
    check("環境" in detail and "森" in detail and "夜明け" in detail, "詳細にジャンルの項目が出る")
    pub.get_by_role("button", name="← 地図へ").click()
    check(pub.is_hidden("#panel"), "詳細を閉じると地図だけに戻る")

    # 一覧から開く
    pub.click("#list-toggle")
    check(pub.inner_text("#count") == "1 件の録音", "一覧を開くと 1 件出る")
    pub.click(".card")
    pub.wait_for_selector("#detail:not([hidden]) audio")
    pub.wait_for_timeout(3000)
    detail = pub.inner_text("#detail")
    check("夜明けの森（直した）" in detail and "#タイ" in detail, "詳細に直したタイトルとタグが出る")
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
    pub.screenshot(path=str(SHOTS / "public-detail.png"))
    pub.get_by_role("button", name="← 一覧へ").click()
    check(pub.is_visible("#panel-list"), "一覧から開いた詳細を閉じると一覧に戻る")
    pub.click(".card")
    pub.get_by_role("button", name="#タイ").click()
    check("#タイ" in pub.inner_text("#filters"), "タグで絞り込める")

    # ---- スマホの幅 ----
    m = browser.new_context(viewport={"width": 390, "height": 844}, device_scale_factor=2, is_mobile=True, has_touch=True)
    mp = m.new_page()
    watch(mp, "mobile")
    mp.goto(f"{BASE}/")
    # 狭い画面の出典は、たたまれる前（地図を読み終えて 5 秒まで）は開いている
    mp.wait_for_selector(".maplibregl-ctrl-attrib.maplibregl-compact", state="attached")
    check(mp.locator(".maplibregl-ctrl-attrib.maplibregl-compact-show").count() == 1, "スマホでも出典は最初に見せる")
    mp.wait_for_function("document.querySelector('#list-toggle').textContent.includes('1 件')", timeout=30000)
    # 出典は地図を読み終えてから 5 秒見せる（ソフトウェアで描くここでは、読み終えるまで数秒かかる）
    mp.wait_for_function("map.loaded()", timeout=30000)
    mp.wait_for_timeout(5500)
    check(mp.is_hidden("#panel") and mp.is_visible("#list-toggle"), "スマホでも最初は地図だけ")
    check(mp.locator(".maplibregl-ctrl-attrib.maplibregl-compact").count() == 1
          and mp.locator(".maplibregl-compact-show").count() == 0, "出典の表示は 5 秒でたたむ")
    mp.screenshot(path=str(SHOTS / "mobile.png"))
    mp.click("#list-toggle")
    mp.wait_for_selector(".card")
    mp.screenshot(path=str(SHOTS / "mobile-list.png"))

    # ---- 管理画面：マスタリングの上書き・自分のマスター・ダウンロード ----
    links = page.eval_on_selector_all(".item .downloads a", "as => as.map(a => [a.textContent, a.getAttribute('href'), a.download])")
    check(any(t == "原本" and h.startswith("originals/") and d.endswith("ZOOM0042.WAV") for t, h, d in links),
          "一覧に原本のダウンロードがあり、元のファイル名で保存する")
    check(any(t == "公開中の MP3" and d.endswith(".mp3") for t, h, d in links), "一覧に公開中の MP3 のダウンロードがある")
    page.get_by_role("button", name="直す").click()
    check(page.is_visible("#mastering") and page.is_hidden("#files"), "直すときはマスタリングの欄を出し、ファイルの欄は隠す")
    check("既定 -20" in (page.get_attribute("input[name=target_lufs]", "placeholder") or ""), "空欄の既定の値を出す")
    page.fill("input[name=trim_start]", "1")
    page.fill("input[name=trim_end]", "1")
    page.get_by_role("button", name="マスタリングを保存してやり直す").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('やり直します')")
    page.wait_for_selector(".status.ready", timeout=90000)
    page.wait_for_function("document.querySelector('.item .mastering')?.textContent.includes('頭 1.00 秒')", timeout=30000)
    check(True, "上書きを保存すると、切った長さが記録に出る")
    page.wait_for_function("document.querySelector('#mastering-record').textContent.includes('頭 1.00 秒')", timeout=10000)
    check(True, "処理が終わると、直している欄の記録も新しくなる")
    page.fill("input[name=target_lufs]", "-24")
    page.press("input[name=target_lufs]", "Enter")
    page.wait_for_timeout(500)
    check(page.is_visible("#mastering") and page.input_value("input[name=target_lufs]") == "-24",
          "マスタリングの欄で Enter を押しても、フォームを送らず値も消えない")
    asked = []
    page.once("dialog", lambda d: (asked.append(d.message), d.dismiss()))
    page.get_by_role("button", name="情報を保存").click()
    page.wait_for_timeout(500)
    check(any("まだ保存していません" in m for m in asked) and page.is_visible("#mastering"),
          "マスタリングの欄を直しかけで情報を保存すると確かめ、やめれば欄は残る")
    page.fill("input[name=target_lufs]", "")
    page.set_input_files("input[name=master]", str(WORK / "in/ZOOM0042.WAV"))
    page.get_by_role("button", name="上げる").click()
    page.wait_for_function("document.querySelector('#message').textContent.includes('自分のマスターで公開し直します')", timeout=60000)
    page.wait_for_function(
        "document.querySelector('.item .status')?.textContent.includes('自分のマスター')", timeout=90000
    )
    check(page.is_enabled("input[name=source][value=master]") and page.is_checked("input[name=source][value=master]"),
          "自分のマスターを上げると、それを使う側になる")
    page.wait_for_function(
        "document.querySelector('#mastering-record').textContent.includes('自分のマスター（')", timeout=10000
    )
    check(True, "自分のマスターで作り終えると、直している欄の記録もそれになる")
    check(page.locator(".item .downloads a", has_text="自分のマスター").count() == 1, "自分のマスターもダウンロードできる")
    page.screenshot(path=str(SHOTS / "admin-mastering.png"), full_page=True)
    browser.close()

check(not errors, "画面のエラーが無い")
for e in errors:
    print("  ", e)
print(f"スクリーンショット: {SHOTS}")
sys.exit(1 if failures else 0)
