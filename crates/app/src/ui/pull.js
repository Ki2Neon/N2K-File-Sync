// The scroll container is replaced when navigating. A gesture belongs to
// the exact view where it began, even if the user returns to the same item.
const threshold = 80;
let pull = null;
function reset() {
    if (!pull) return;
    pull.hint.style.removeProperty("height");
    pull.hint.removeAttribute("data-armed");
    pull = null;
}
function atTop() {
    return pull && pull.hint.isConnected && pull.main.scrollTop <= 0
        && !pull.main.closest("[inert]");
}

document.addEventListener("touchstart", event => {
    reset();
    if (event.touches.length !== 1 ||
        event.target.closest("input,select,textarea,[contenteditable],button:not(.target)")) return;
    const main = event.target.closest("main.scroll");
    const hint = main?.querySelector(".pull");
    if (!hint || main.scrollTop > 0) return;
    const touch = event.touches[0];
    pull = { main, hint, x: touch.clientX, y: touch.clientY, tracking: false };
}, { passive: true });

document.addEventListener("touchmove", event => {
    if (!atTop() || event.touches.length !== 1 || !event.cancelable) return reset();
    const touch = event.touches[0];
    const dy = touch.clientY - pull.y;
    const dx = Math.abs(touch.clientX - pull.x);
    if (!pull.tracking && Math.max(Math.abs(dy), dx) < 5) return;
    if (dy <= 0 || dx >= dy) return reset();
    event.preventDefault();
    pull.tracking = true;
    pull.hint.style.height = Math.min(65, dy * 0.6) + "px";
    pull.hint.toggleAttribute("data-armed", dy >= threshold);
}, { passive: false });

document.addEventListener("touchend", event => {
    if (atTop() && !event.touches.length && pull.hint.hasAttribute("data-armed")) {
        const touch = event.changedTouches[0];
        const dy = touch.clientY - pull.y;
        if (dy >= threshold && dy > Math.abs(touch.clientX - pull.x)) {
            dioxus.send(pull.hint.dataset.target);
        }
    }
    reset();
}, { passive: true });
document.addEventListener("touchcancel", reset, { passive: true });
document.addEventListener("visibilitychange", reset);
window.addEventListener("blur", reset);
await new Promise(resolve => window.addEventListener("pagehide", () => resolve(), { once: true }));
