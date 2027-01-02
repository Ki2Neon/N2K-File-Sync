"""Generate static, JS-optional download links, including for old browsers."""
import re
from pathlib import Path
from urllib.parse import quote

from altstore import SOURCE_URL
from distribution import DEVICE_NOTICE, REPO, TARGETS, filename, require, VERSION_PATTERN

PORTAL = "https://github.com/" + REPO
DETAIL = {
    "windows-x64": ("Windows", "x64 · Windows 10 22H2 / 11", "EXE", "win"),
    "windows-arm64": ("Windows", "ARM64 · Windows 11", "EXE", "win"),
    "deb-x64": ("Ubuntu / Debian", "x64 · Ubuntu 22.04+ / Debian 12+", "DEB", "screen"),
    "deb-arm64": ("Ubuntu / Debian", "ARM64 · Ubuntu 22.04+ / Debian 12+", "DEB", "screen"),
    "rpm-x64": ("Fedora", "x64 · サポート期間内の OS", "RPM", "screen"),
    "rpm-arm64": ("Fedora", "ARM64 · サポート期間内の OS", "RPM", "screen"),
    "macos": ("macOS", "13+ · Intel / Apple Silicon", "DMG", "screen"),
    "android": ("Android", "11+ · arm64-v8a / x86_64", "APK", "android"),
    "ios": ("iOS", "16+ · ARM64 · 再署名が必要", "IPA", "phone"),
}


def replace(text, fragment):
    start, end = "<!-- downloads:start -->", "<!-- downloads:end -->"
    require(text.count(start) == text.count(end) == 1, "Missing or duplicate download markers")
    before, _, rest = text.partition(start)
    _, marker, after = rest.partition(end)
    require(marker, "Invalid marker order")
    return before + start + "\n" + fragment + "\n" + end + after


def ios_options(ipa):
    add = "altstore-classic://source?url=" + quote(SOURCE_URL, safe="")
    return f"""      <div id="altstore" role="group" aria-label="iOS 版のインストール">
        <div class="ios-actions">
          {ipa}
          <a class="source-add" href="{add}"><svg><use href="#plus"/></svg>AltStore Classic に追加</a>
        </div>
        <p>PC で AltServer を起動し、同じ Wi-Fi か USB で接続。無料署名は 7 日間有効。<a href="{PORTAL}/blob/main/docs/distribution.md#altstore-classic-で-n2k-を使う">導入・更新手順 <svg><use href="#external"/></svg></a></p>
        <div class="source-url">
          <a id="source-url" href="{SOURCE_URL}">{SOURCE_URL}</a>
          <button type="button" id="copy-source" hidden><svg aria-hidden="true"><use href="#clipboard-icon"/></svg><span aria-live="polite">ソース URL をコピー</span></button>
        </div>
      </div>"""


def update(ver, files, base=Path(".")):
    require(re.fullmatch(VERSION_PATTERN, ver), "Invalid download version")
    targets = {t: filename(t, ver) for t in TARGETS}
    if ver == "0.6.2":
        targets["windows-x64"] = "N2K-0.6.2-x64-Setup.exe"
    require(set(files) <= set(targets.values()), "Unexpected download")
    url = f"{PORTAL}/releases/download/v{ver}/"
    md = ["| インストーラー | 動作条件 |", "| --- | --- |"]
    html = [f'    <p class="current-build">v{ver}　·　インストールする機器に合わせて選択</p>',
            '    <div class="packages" aria-label="OS 別ダウンロード">']
    for key, name in targets.items():
        if name not in files:
            continue
        label, subtitle, ext, icon = DETAIL[key]
        md.append(f"| **[{label} {ver} · {ext}]({url}{name})** | {subtitle} |")
        link = (f'<a class="package" data-package="{key}" href="{url}{name}">'
                f'<svg><use href="#{icon}"/></svg><span><strong>{label}</strong>'
                f'<span>{subtitle}</span></span><b>{ext}<svg><use href="#download-icon"/></svg></b></a>')
        html.append(ios_options(link) if key == "ios" else "      " + link)
    md.extend(["", f"[SHA-256]({url}SHA256SUMS.txt) ・ [インストール手順と OS ごとの制限](docs/distribution.md) ・ "
               "[検証記録](docs/verification.md) ・ [ソースからビルド](#ソースからビルド)"])
    html.extend(['    </div>', '    <div class="links">'
                 f'<a href="{PORTAL}/blob/main/docs/distribution.md">導入手順と制限</a>'
                 f'<a href="{url}SHA256SUMS.txt">SHA-256</a>'
                 f'<a href="{PORTAL}/releases">すべてのリリース <svg><use href="#external"/></svg></a></div>'])
    warnings = ["Windows 版は未署名。WebView2 と Visual C++ ランタイムが必要。",
                "Android 版は配布用署名済み。開発版からの上書きはできない。"]
    if ver in DEVICE_NOTICE:
        warnings.insert(0, DEVICE_NOTICE[ver])
    if targets["macos"] in files:
        warnings.append("Mac 版は未公証。DMG から「アプリケーション」にコピー。")
    if targets["ios"] in files:
        warnings.append("iOS 版はサイドローディング用。インストールには利用者の署名が必要。")
    html.append('    <p class="fine">' + '<br>'.join(warnings) +
                f'<br><a href="{PORTAL}#以前の版からの更新">更新時の注意</a></p>')
    for relative, lines in (("docs/index.html", html), ("README.md", md)):
        path = base / relative
        text = replace(path.read_text(encoding="utf-8"), "\n".join(lines))
        text = re.sub(r"releases/tag/v[0-9.]+", "releases/tag/v" + ver, text, count=1)
        text = re.sub(r'">v[0-9.]+ <span>リリースノート', f'">v{ver} <span>リリースノート', text)
        text = re.sub(r"((?:style\.css|app\.js)\?v=)[\d.]+", lambda m: m[1] + ver, text)
        path.write_bytes(text.encode("utf-8"))
