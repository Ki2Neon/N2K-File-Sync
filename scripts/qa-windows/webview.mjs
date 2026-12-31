// Test-only WebView2 client. Accept neither a general debugging URL nor an
// arbitrary expression. The registration code is passed through stdin.
import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";

const [marker, action, value] = JSON.parse(readFileSync(0, "utf8"));
const [port, id] = marker;
const root = path.resolve(import.meta.dirname, "../../target/qa-windows");
const ownProfile = ["state/WebView/EBWebView", "state/WebView"].some(dir => {
  try {
    const data = readFileSync(path.join(dir, "DevToolsActivePort"), "ascii");
    return data.trim().split(/\r?\n/).join(" ") === marker.join(" ");
  } catch {
    return false;
  }
});
if (path.dirname(path.dirname(process.cwd())) !== root || !ownProfile ||
    !/^\d{4,5}$/.test(port) || !/^\/devtools\/browser\/[0-9a-f-]{36}$/.test(id)) {
  throw Error("Expected an isolated N2K test profile");
}
const address = "127.0.0.1:" + port;
const get = async name => (await fetch("http://" + address + "/json/" + name, {
  redirect: "error", signal: AbortSignal.timeout(3000),
})).json();
if ((await get("version")).webSocketDebuggerUrl !== "ws://" + address + id) {
  throw Error("Different WebView2 process");
}
const pages = (await get("list")).filter(p => p.type === "page" &&
  /^https?:\/\/dioxus\.index\.html\/$/.test(p.url) && p.title === "N2K");
if (pages.length !== 1 ||
    pages[0].webSocketDebuggerUrl !== "ws://" + address + "/devtools/page/" + pages[0].id) {
  throw Error("Expected one N2K page");
}

const ws = new WebSocket(pages[0].webSocketDebuggerUrl);
await new Promise((resolve, reject) => {
  ws.onopen = resolve;
  ws.onerror = event => reject(event.error);
});
const pending = new Map(), errors = [];
let sequence = 0;
ws.onmessage = event => {
  const message = JSON.parse(event.data);
  if (pending.has(message.id)) {
    pending.get(message.id)(message);
    pending.delete(message.id);
  } else if (message.method === "Runtime.exceptionThrown") {
    errors.push(message.params.exceptionDetails.text);
  } else if (message.method === "Runtime.consoleAPICalled" && message.params.type === "error") {
    errors.push("console.error");
  } else if (message.method === "Log.entryAdded" && message.params.entry.level === "error") {
    errors.push(message.params.entry.text);
  }
};
async function send(method, params = {}) {
  const response = await new Promise(resolve => {
    pending.set(++sequence, resolve);
    ws.send(JSON.stringify({ id: sequence, method, params }));
  });
  if (response.error) throw Error(response.error.message);
  return response.result;
}

async function evaluate(fn, argument) {
  const expression = "(" + fn + ")(" + JSON.stringify(argument) + ")";
  const response = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
  if (response.exceptionDetails) throw Error(response.exceptionDetails.text);
  return response.result.value;
}

async function click(label, selector = "button,input,summary,.cleanup-preview label") {
  for (let i = 0; i < 30; i++) {
    const point = await evaluate(([text, selector]) => {
      const matches = [...document.querySelectorAll(selector)].filter(e =>
        !e.disabled && !e.closest("[inert]") && e.getClientRects().length &&
        [e.innerText?.trim(), e.getAttribute("aria-label"),
         e.querySelector("strong")?.innerText?.trim()].includes(text));
      if (matches.length !== 1) return null;
      const e = matches[0];
      e.scrollIntoView({ block: "nearest", inline: "nearest", behavior: "instant" });
      const box = e.getBoundingClientRect();
      const x = box.x + box.width / 2, y = box.y + box.height / 2;
      return e.contains(document.elementFromPoint(x, y)) ? { x, y } : null;
    }, [label, selector]);
    if (point) {
      for (const type of ["mouseMoved", "mousePressed", "mouseReleased"]) {
        await send("Input.dispatchMouseEvent", {
          type, ...point, button: "left", buttons: type === "mousePressed" ? 1 : 0, clickCount: 1,
        });
      }
      await delay(250);
      return true;
    }
    await delay(100);
  }
  throw Error("Could not activate " + label);
}

async function execute() {
  switch (action) {
    case "click": return click(value);
    case "toggle-limit": return click(value, '.one-way button[role="switch"]');
    case "send-only":
      await click("送信のみ");
      return evaluate(() => document.querySelector('.directions button.selected')?.innerText.trim() === "送信のみ" ? "send" : "both");
    case "set-unit": {
      if (!["GB", "MB"].includes(value)) throw Error("Expected GB or MB");
      await evaluate(unit => {
        const select = document.querySelector('.one-way select[aria-label="容量の単位"]');
        select.value = unit;
        select.dispatchEvent(new Event("change", { bubbles: true }));
      }, value);
      await delay(200);
      return evaluate(() => document.querySelector('.one-way input[inputmode="decimal"]').value);
    }
    case "set-days":
    case "set-capacity": {
      if (!/^\d+(\.\d+)?$/.test(value)) throw Error("Expected a decimal limit");
      const mode = action === "set-days" ? "numeric" : "decimal";
      await evaluate(mode => {
        const field = document.querySelector('.one-way input[inputmode="' + mode + '"]');
        field.scrollIntoView({ block: "nearest" });
        field.focus();
        field.select();
      }, mode);
      await send("Input.insertText", { text: value });
      await delay(200);
      return evaluate(mode => document.querySelector('.one-way input[inputmode="' + mode + '"]').value, mode);
    }
    case "limits": return evaluate(() => ({
      keep: document.querySelector('.one-way [aria-label="範囲外になったファイルとフォルダー"] .selected')?.innerText,
      mirror: document.querySelector('.one-way [aria-label="削除"]')?.getAttribute("aria-checked"),
      days: document.querySelector('.one-way input[inputmode="numeric"]')?.value,
      unit: document.querySelector('.one-way select[aria-label="容量の単位"]')?.value,
      capacity: document.querySelector('.one-way input[inputmode="decimal"]')?.value,
      blocked: document.querySelector(".setup button.primary.full")?.disabled,
      controls: document.querySelectorAll(".one-way input").length,
      summary: document.querySelector(".one-way")?.innerText,
    }));
    case "destination": return evaluate(() => document.querySelector(".pairing-path .path")?.textContent || "");
    case "setup": return evaluate(() => ({
      actions: [...document.querySelectorAll(" .purpose-card strong")].map(e => e.innerText),
      filters: [...document.querySelectorAll(".dialog .pair-filter .toggle")].map(e =>
        [e.getAttribute("aria-label"),e.getAttribute("aria-checked")]),
      direction: ({ "双方向": "both", "送信のみ": "send" })[document.querySelector('.directions button.selected')?.innerText.trim()] ?? null,
      priority: document.querySelector('.dialog [aria-label="初回の優先端末"] .selected')?.innerText ?? null,
      receiver: !!document.querySelector(".dialog .roles button:nth-child(2).selected"),
      inherited: document.querySelectorAll(".target-settings .inherited").length,
      editable: document.querySelectorAll(".target-settings .toggle").length,
    }));
    case "machines": return evaluate(() => [...document.querySelectorAll(".machine strong")].map(e => e.innerText));
    case "incoming": return evaluate(() => document.querySelector(".registration-banner")?.innerText || "");
    case "notices": return evaluate(() => {
      const panel = document.querySelector(".notification-settings");
      const states = [...panel.querySelectorAll('button[role="switch"]')].map(el =>
        [el.getAttribute("aria-label"), el.getAttribute("aria-checked")]);
      const preview = panel.querySelector(".notice-preview");
      return { states, counts: preview.innerText.includes("接続中("), bar: !!preview.querySelector(".grow i") };
    });
    case "setup-layout": {
      const target = value === "theme" ? ".preference.theme" :
        value === "incoming" ? ".registration-banner" :
        value === "notices" ? ".notification-settings" : ".dialog";
      if (!["clip", "allow", "known", "backup", "policy", "theme", "notices", "incoming"].includes(value) ||
          await evaluate(selector => !document.querySelector(selector) ||
            !!document.querySelector(".qr,.code.output,input.code"), target)) {
        throw Error("Expected a non-secret settings panel");
      }
      const results = {};
      try {
        for (const width of [320, 360, 412, 780, 1080]) {
          await send("Emulation.setDeviceMetricsOverride", {
            width, height: 676, deviceScaleFactor: 1, mobile: false,
          });
          await delay(160);
          results[width] = await evaluate(selector => {
            const panel = document.querySelector(selector);
            const notices = selector === ".notification-settings";
            if (notices) panel.scrollIntoView({ block: "start", behavior: "instant" });
            const bounds = panel.getBoundingClientRect();
            const errors = [];
            if (panel.scrollWidth > panel.clientWidth + 1 || bounds.left < -1 || bounds.right > innerWidth + 1 ||
                !notices && (bounds.top < -1 || bounds.bottom > innerHeight + 1)) errors.push("panel");
            for (const el of panel.querySelectorAll("button,summary,input,textarea,label,.line,.summary-block")) {
              if (!el.getClientRects().length || el.offsetWidth === 0 || el.closest("details:not([open]) > :not(summary)")) continue;
              const box = el.getBoundingClientRect();
              if (notices && el.getAttribute("role") === "switch") {
                const toggle = el.querySelector(".toggle").getBoundingClientRect();
                if (box.height < 44 || toggle.right > box.right || el.querySelector(".grow").getBoundingClientRect().right > toggle.left)
                  errors.push("switch");
              }
              if (selector === ".preference.theme" && el.tagName === "BUTTON") {
                const range = document.createRange();
                range.selectNodeContents(el.lastChild);
                if (range.getClientRects().length !== 1) errors.push("wrapped theme label");
              }
              if (box.left < bounds.left - 1 || box.right > bounds.right + 1 ||
                  el.tagName === "BUTTON" && el.scrollWidth > el.clientWidth + 1)
                errors.push(el.className || el.tagName);
            }
            return errors;
          }, target);
          if (width === 320 || width === 412) {
            const { data } = await send("Page.captureScreenshot", { format: "png", captureBeyondViewport: false });
            writeFileSync(value + "-" + width + ".png", Buffer.from(data, "base64"));
          }
        }
      } finally {
        await send("Emulation.clearDeviceMetricsOverride");
      }
      return results;
    }
    case "compact": {
      if (await evaluate(() => !document.querySelector(".history-row") ||
          !!document.querySelector(".dialog,.qr,.code.output,input.code"))) {
        throw Error("Expected history without any open dialogs");
      }
      const sizes = {};
      try {
        for (const width of [320, 360, 412, 781, 880]) {
          await send("Emulation.setDeviceMetricsOverride", {
            width, height: 686, deviceScaleFactor: 1, mobile: false,
          });
          await delay(180);
          sizes[width] = await evaluate(() => [...document.querySelectorAll(".history-row")].map(row => {
            const result = row.querySelector(".summary");
            const time = row.querySelector("time");
            const box = row.getBoundingClientRect();
            const clipped = e => e.scrollWidth > e.clientWidth + 1;
            return {
              width: innerWidth, height: box.height,
              overflow: clipped(row) || box.right > innerWidth || box.left < 0 || clipped(time),
              result: result.innerText, clipped: clipped(result),
              nameWidth: row.querySelector("strong").clientWidth,
            };
          }));
          const { data } = await send("Page.captureScreenshot", { format: "png", captureBeyondViewport: false });
          writeFileSync(`history-${width}.png`, Buffer.from(data, "base64"));
        }
      } finally {
        await send("Emulation.clearDeviceMetricsOverride");
      }
      return sizes;
    }
    case "detail": return evaluate(() => document.querySelector(".dialog")?.innerText);
    case "history": return evaluate(() => [...document.querySelectorAll(".history-row")].map(e => ({
      height: e.getBoundingClientRect().height,
      overflow: e.scrollWidth > e.clientWidth + 1,
      name: e.querySelector("strong").innerText,
      result: e.querySelector(".summary").innerText,
    })));
    case "code": return evaluate(() => document.querySelector(".code.output")?.innerText.trim());
    case "enter":
      await click("8 文字のコード");
      if (value.includes(" ")) {
        await send("Input.insertText", { text: value.toLowerCase() });
      } else {
        for (const text of value.toLowerCase()) {
          await send("Input.insertText", { text });
          await delay(65);
        }
      }
      await delay(200);
      if (!await evaluate(expected => {
        const input = document.querySelector("input.code");
        return input?.value === expected && input.scrollWidth <= input.clientWidth + 1;
      }, value.replace(" ", "").replace(/^(.{4})/, "$1 "))) {
        throw Error("Registration input must show two groups of four characters");
      }
      return click("接続");
    case "scanner-frame": {
      // Deliver pixels in memory to the debug-only ScannerFrameSource.
      // Save neither the invitation nor a screenshot of either credential.
      if (!/^emulator-[0-9]{4,5}$/.test(value)) throw Error("Emulator required");
      const data = await evaluate(async () => {
        const svg = document.querySelector(".qr svg");
        if (!svg) return null;
        const picture = new Image();
        picture.src = "data:image/svg+xml," + encodeURIComponent(new XMLSerializer().serializeToString(svg));
        await picture.decode();
        const canvas = document.createElement("canvas");
        canvas.width = picture.naturalWidth;
        canvas.height = picture.naturalHeight;
        if (canvas.width < 100 || canvas.width > 1024 || canvas.width !== canvas.height) return null;
        canvas.getContext("2d").drawImage(picture, 0, 0);
        return canvas.toDataURL("image/png").split(",")[1];
      });
      if (!data) throw Error("No QR frame");
      const push = spawnSync("adb", [
        "-s", value, "shell", "-T", "run-as io.n2k.sync sh -c 'base64 -d > cache/n2k-qr-frame.png'",
      ], { input: Buffer.from(data, "ascii"), windowsHide: true, timeout: 5000 });
      if (push.status || push.error || push.stderr?.length) throw Error("Frame delivery failed");
      return true;
    }
    case "qr":
      return evaluate(() => {
        const svg = document.querySelector(".qr svg");
        return !!svg && svg.getBoundingClientRect().width > 100 && !!svg.querySelector("path");
      });
    case "home":
      return evaluate(() => ({
        targets: document.querySelectorAll("button.target").length,
        bottom: Math.abs(document.querySelector("nav.tabs").getBoundingClientRect().bottom - innerHeight),
        theme: document.querySelector("[data-theme]").dataset.theme,
      }));
    case "colors": {
      const colors = {};
      for (const preference of ["light", "dark"]) {
        await send("Emulation.setEmulatedMedia", {
          features: [{ name: "prefers-color-scheme", value: preference }],
        });
        await delay(320);
        colors[preference] = await evaluate(() => {
          const el = document.querySelector("[data-theme]");
          const style = getComputedStyle(el);
          return { theme: el.dataset.theme, background: style.backgroundColor, text: style.color };
        });
      }
      return colors;
    }
    case "shot": {
      if (!/^[a-z-]+$/.test(value) ||
          await evaluate(() => !!document.querySelector(".qr,.code.output,input.code"))) {
        throw Error("Refusing to save registration material");
      }
      const { data } = await send("Page.captureScreenshot", {
        format: "png", captureBeyondViewport: false,
      });
      writeFileSync(value + ".png", Buffer.from(data, "base64"));
      return true;
    }
    case "errors":
      await send("Runtime.enable");
      await send("Log.enable");
      await delay(200);
      return errors;
    default: throw Error("Unknown UI test action");
  }
}

try {
  console.log(JSON.stringify(await execute()));
} finally {
  ws.close();
}
