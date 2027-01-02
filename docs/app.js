"use strict";

const $ = selector => document.querySelector(selector);

// The static list remains usable when client hints or JS are disabled.
// Never choose a package manager from a generic Linux user agent.
async function suggestPackage() {
  const packages = Array.from(document.querySelectorAll("[data-package]"));
  const ua = navigator.userAgent;
  const hints = navigator.userAgentData;
  const platform = hints?.platform || navigator.platform || "";
  let cpu = "";
  if (hints?.getHighEntropyValues) {
    try {
      const info = await hints.getHighEntropyValues(["architecture", "bitness"]);
      if (info.bitness === "64") cpu = {arm:"arm64", x86:"x64"}[info.architecture] || "";
    } catch { /* Local privacy settings may restrict client hints. */ }
  }
  if (!cpu && /aarch64|arm64/i.test(ua)) cpu = "arm64";
  if (!cpu && /x86_64|amd64/i.test(ua)) cpu = "x64";
  let targets = [];
  if (/Android/i.test(platform + ua)) targets = ["android"];
  else if (/iPhone|iPod|iPad/i.test(ua) || (/Mac/i.test(platform) && navigator.maxTouchPoints > 1)) targets = ["ios"];
  else if (/Mac/i.test(platform) && navigator.maxTouchPoints < 2) targets = ["macos"];
  else if (/Win/i.test(platform) && cpu) targets = ["windows-" + cpu];
  else if (/Linux/i.test(platform) && cpu) targets = ["deb-" + cpu, "rpm-" + cpu];
  const matches = packages.filter(a => targets.includes(a.dataset.package));
  for (const link of matches) {
    link.classList.add("recommended");
    const badge = document.createElement("em");
    badge.textContent = targets.length > 1 ? "CPU 一致" : "おすすめ";
    link.querySelector("strong").append(badge);
  }
  const main = $("#recommended");
  if (matches.length === 1 && targets.length === 1) {
    const link = matches[0];
    main.href = link.dataset.package === "ios" && $("#altstore") ? "#altstore" : link.href;
    main.querySelector("span").textContent = {
      "windows-x64":"Windows x64 版", "windows-arm64":"Windows ARM64 版",
      android:"Android 版", macos:"Mac 版", ios:"iOS 版を入手",
    }[link.dataset.package];
  }
}
suggestPackage();
const copySource = $("#copy-source");
if (copySource && navigator.clipboard?.writeText) {
  copySource.hidden = false;
  const label = copySource.querySelector("span");
  const initialLabel = label.textContent;
  let resetLabel;
  copySource.addEventListener("click", async () => {
    const source = $("#source-url");
    try {
      await navigator.clipboard.writeText(source.href);
      label.textContent = "コピー済み";
    } catch {
      window.getSelection()?.selectAllChildren(source);
      label.textContent = "手動でコピー";
    }
    clearTimeout(resetLabel);
    resetLabel = setTimeout(() => { label.textContent = initialLabel; }, 3000);
  });
}
const menu = $(".menu");
const nav = $("#nav");
function toggleMenu(open) {
  nav.classList.toggle("open", open);
  menu.setAttribute("aria-expanded", String(open));
}
menu.onclick = () => toggleMenu(!nav.classList.contains("open"));
document.addEventListener("click", event => {
  if (!menu.contains(event.target)) toggleMenu(false);
});
document.addEventListener("keydown", event => {
  if (event.key === "Escape" && nav.classList.contains("open")) {
    toggleMenu(false);
    menu.focus();
  }
});

const screens = document.querySelectorAll("[data-screen]");
const descriptions = {
  sync: "同期対象と進捗",
  request: "登録依頼の表示",
  devices: "登録した機器",
  history: "ファイルの送受信履歴",
  dark: "ダークテーマの同期一覧",
};
for (const button of screens) {
  button.onclick = () => {
    for (const option of screens) option.setAttribute("aria-pressed", String(option === button));
    for (const [selector, platform] of [[".computer", "windows"], [".mobile", "android"]]) {
      const img = $(selector + " img");
      const view = button.dataset.screen;
      const settings = view === "request" && platform === "android";
      img.src = "assets/" + platform + "-" + (settings ? "notifications" : view) + ".png";
      img.alt = settings ? "Android版の通知設定" :
        (platform === "windows" ? "Windows" : "Android") + "版の" + descriptions[view];
      img.style.background = view === "dark" || (view === "request" && !settings) ? "#111419" : "";
    }
  };
}

// Keep deep links and keyboard navigation usable. Without JS all three
// articles and the original screenshots remain available.
const featureTabs = [...document.querySelectorAll(".feature-switch a")];
const featureList = $(".feature-switch");
featureList.setAttribute("role", "tablist");
for (const tab of featureTabs) {
  const panel = $(tab.hash);
  tab.setAttribute("role", "tab");
  tab.setAttribute("aria-controls", panel.id);
  panel.setAttribute("role", "tabpanel");
  panel.tabIndex = 0;
  panel.setAttribute("aria-labelledby", tab.id);
  tab.addEventListener("click", event => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    selectFeature(tab);
    history.replaceState(null, "", tab.hash);
  });
}
function selectFeature(active) {
  for (const tab of featureTabs) {
    const selected = active === tab;
    tab.tabIndex = selected ? 0 : -1;
    tab.setAttribute("aria-selected", String(selected));
    $(tab.hash).hidden = !selected;
  }
}
function showLinkedFeature() {
  const active = featureTabs.find(tab => tab.hash === location.hash);
  if (active) {
    selectFeature(active);
    featureList.scrollIntoView({ block: "start" });
  }
}
selectFeature(featureTabs.find(tab => tab.hash === location.hash) || featureTabs[0]);
window.addEventListener("hashchange", showLinkedFeature);
featureList.addEventListener("keydown", event => {
  const index = featureTabs.indexOf(event.target);
  if (event.key === " " && index >= 0) {
    event.preventDefault();
    featureTabs[index].click();
    return;
  }
  const offsets = { ArrowLeft: -1, ArrowRight: 1, Home: -index, End: featureTabs.length - index - 1 };
  if (index < 0 || offsets[event.key] === undefined) return;
  event.preventDefault();
  const next = featureTabs[(index + offsets[event.key] + featureTabs.length) % featureTabs.length];
  next.focus();
  next.click();
});

// Synthetic examples only. This page never reads files or the clipboard.
const examples = {
  text: ["リンクをコピー → メモに貼り付け", "URLもテキストとして送る。接続する前にコピーした内容は送らない。"],
  media: ["写真をコピー → チャットに貼り付け", "画像・動画・音声が対象。対応するアプリの入力欄に貼り付けられる。"],
  file: ["PDFをコピー → ファイラーに貼り付け", "初期設定では100 MB以上で転送前に確認。Androidではロック解除後に通知から許可できる。"],
  folder: ["旅行フォルダー → 階層ごと貼り付け", "選んだ種類だけを転送。フォルダーに対応しないアプリには、通知でZIPに切り替えて渡せる。"],
};
const kinds = document.querySelectorAll("[data-kind]");
function showExample(active) {
  const [title, detail] = examples[active.dataset.kind];
  for (const kind of kinds) kind.setAttribute("aria-pressed", String(kind === active));
  $(".paste-result strong").textContent = title;
  $(".paste-result p").textContent = detail;
}
for (const kind of kinds) kind.onclick = () => showExample(kind);
showExample(kinds[0]);
$(".clip-try").hidden = false;

// Last modified (in days) and file size (in tenths of a MiB).
const photos = [[1, 32], [6, 38], [12, 42], [23, 33], [32, 47], [42, 36], [59, 36], [87, 35]];
function updateBackup() {
  const days = $("#retain").valueAsNumber;
  const saved = $("#all-saved").checked;
  const candidates = photos.filter(([age]) => saved && age > days);
  const total = candidates.reduce((sum, [, size]) => sum + size, 0);
  const remaining = photos.length - candidates.length;
  $("#retention").textContent = days + " 日";
  $("#retain").setAttribute("aria-valuetext", days + " 日");
  $(".retained-bar").style.setProperty("--kept", remaining / photos.length * 100 + "%");
  $(".space-result span").textContent = "元に残す " + remaining + " 件";
  $(".space-result strong").textContent = saved
    ? "削除候補 " + candidates.length + " 件 · " + (total / 10).toFixed(1) + " MiB"
    : "確認待ち · 削除なし";
}
$(".backup-try").addEventListener("input", updateBackup);
updateBackup();
$(".backup-try").hidden = false;

const dialog = $("#zoom");
for (const button of document.querySelectorAll("[data-zoom]")) {
  button.onclick = () => {
    const original = button.querySelector("img");
    const preview = dialog.querySelector("img");
    preview.src = original.src;
    preview.alt = original.alt;
    dialog.showModal();
  };
}
dialog.onclick = event => {
  if (event.target === dialog) dialog.close();
};

// Newest first. Age is measured in 24-hour periods, sizes in decimal MB.
const samples = [
  ["朝の海.mp4", 0, 480],
  ["灯台.jpg", 1, 12],
  ["花火.mp4", 3, 900],
  ["夕暮れ.mp4", 6, 640],
  ["山頂.jpg", 9, 8],
  ["夏の旅行.mp4", 21, 1200],
];
const rows = samples.map(([name, days, size]) => {
  const li = document.createElement("li");
  const movie = name.endsWith(".mp4");
  const picture = movie
    ? '<rect x="2" y="5" width="14" height="14" rx="2"/><path d="m16 10 6-4v12l-6-4"/>'
    : '<rect x="3" y="3" width="18" height="18" rx="3"/><circle cx="9" cy="9" r="2"/><path d="m4 18 5-5 3 3 4-4 5 5"/>';
  li.innerHTML = '<span class="thumb' + (movie ? " video" : "") + '"><svg aria-hidden="true" viewBox="0 0 24 24">' +
    picture + '</svg></span><span>' + name + '<small>' +
    (days ? days + "日前" : "今日") + " · " + size + ' MB</small></span><span class="status"></span>';
  $("#files").append(li);
  return {li, days, size};
});
const age = $("#age");
const size = $("#size");
function amount(mb) {
  return mb >= 1000 ? mb / 1000 + " GB" : mb + " MB";
}
function updateDemo() {
  age.disabled = !$("#age-on").checked;
  size.disabled = !$("#size-on").checked;
  const days = age.disabled ? Infinity : age.valueAsNumber;
  const limit = size.disabled ? Infinity : size.valueAsNumber;
  $("#age-value").textContent = age.disabled ? "制限なし" : days + " 日";
  $("#size-value").textContent = size.disabled ? "制限なし" : amount(limit);
  age.setAttribute("aria-valuetext", age.value + " 日");
  size.setAttribute("aria-valuetext", amount(size.valueAsNumber));
  let count = 0, total = 0, full = false;
  for (const file of rows) {
    const expired = file.days > days;
    // A file that does not fit ends the selection, even if later files are smaller.
    if (!expired && total + file.size > limit) full = true;
    const included = !expired && !full;
    if (included) {
      count++;
      total += file.size;
    }
    file.li.classList.toggle("included", included);
    file.li.querySelector(".status").innerHTML = included
      ? '<svg aria-hidden="true"><use href="#check"/></svg>同期'
      : expired ? "期間外" : "容量外";
  }
  $("#summary").textContent = count + " 件 / " + amount(total);
}
$(".controls").addEventListener("input", updateDemo);
$("#reset").onclick = () => {
  $("#age-on").checked = $("#size-on").checked = true;
  age.value = age.defaultValue;
  size.value = size.defaultValue;
  updateDemo();
};
updateDemo();
