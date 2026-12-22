/* global document, window */
// 首次加载中断时重试一次。用户已经切换截图时，保留当前选择。
for (const image of document.querySelectorAll("img[src]")) {
  function retry() {
    const src = image.src;
    if (src.includes("?retry=")) return;
    window.setTimeout(() => {
      if (image.src === src && image.complete && !image.naturalWidth) {
        image.src = src + "?retry=1";
      }
    }, 650);
  }
  image.addEventListener("error", retry);
  if (image.complete && !image.naturalWidth) retry();
}

const menu = document.querySelector("#menu");
const nav = document.querySelector("#nav");
function openNav(open) {
  menu.setAttribute("aria-expanded", String(open));
  nav.classList.toggle("open", open);
}
menu.addEventListener("click", () => openNav(!nav.classList.contains("open")));
document.addEventListener("click", (e) => {
  if (!menu.contains(e.target)) openNav(false);
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && nav.classList.contains("open")) {
    openNav(false);
    menu.focus();
  }
});
const shot = document.querySelector("#shot");
const steps = [...document.querySelectorAll("[data-screen]")];
function show(button) {
  for (const step of steps) step.setAttribute("aria-pressed", String(step === button));
  shot.src = "assets/" + button.dataset.screen + ".png";
  shot.alt = button.querySelector("b").lastChild.textContent.trim();
  document.querySelector("#caption").textContent = button.lastElementChild.textContent;
}
for (const step of steps) step.addEventListener("click", () => show(step));
show(steps[0]);
const viewer = document.querySelector("dialog");
document.querySelector(".screen").addEventListener("click", () => {
  const photo = viewer.querySelector("img");
  photo.src = shot.src;
  photo.alt = shot.alt;
  viewer.showModal();
  viewer.scrollLeft = 0;
});
viewer.addEventListener("click", (event) => {
  if (event.target.tagName !== "IMG") viewer.close();
});
// 两个安装包始终可见，按当前桌面平台调整顺序和安装说明。
const installLink = document.querySelector("#install-link");
if (/^Win/i.test(window.navigator.platform)) {
  const mac = document.querySelector("#download-mac");
  const windows = document.querySelector("#download-windows");
  windows.classList.replace("secondary", "primary");
  mac.classList.replace("primary", "secondary");
  mac.before(windows);
  installLink.hash = "#install-windows";
}
function revealInstall(hash) {
  if (hash === "#install" || hash === "#install-windows") {
    document.getElementById(hash.slice(1)).open = true;
  }
}
window.addEventListener("hashchange", () => revealInstall(window.location.hash));
installLink.addEventListener("click", () => revealInstall(installLink.hash));
revealInstall(window.location.hash);
