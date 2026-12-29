"use strict";

const $ = selector => document.querySelector(selector);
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
      img.src = "assets/" + platform + "-" + view + ".png";
      img.alt = (platform === "windows" ? "Windows" : "Android") + "版の" + descriptions[view];
      img.style.background = view === "dark" ? "#111419" : "";
    }
  };
}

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
