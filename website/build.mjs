import { copyFile, cp, readFile, writeFile, mkdir, rm } from "node:fs/promises";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { build, createServer } from "vite";

process.env.NODE_ENV = "production";
const destination = "dist/website";
await rm(destination, { recursive: true, force: true });
await mkdir(destination, { recursive: true });
const { version } = JSON.parse(await readFile("package.json", "utf8"));
// Windows 预览版单独发布，不随 macOS 的签名更新清单切换。
const windowsVersion = "1.2.0";
const windowsTag = `v${windowsVersion}-windows.1`;
const releases = "https://github.com/yanQAQ/dbharbor-macos/releases";
const windowsDownload = `${releases}/download/${windowsTag}`;
const windowsFilename = `DBHarbor_${windowsVersion}_x64-setup.exe`;
const update = JSON.parse(await readFile("website/latest.json", "utf8"));
const mac = update.platforms["darwin-aarch64"];
if (
  update.version !== version ||
  !mac.signature ||
  mac.url !==
    `https://github.com/yanQAQ/dbharbor-macos/releases/download/v${version}/DBHarbor_${version}_aarch64.app.tar.gz`
) {
  throw new Error("请先同步当前版本的签名更新清单");
}
await copyFile("website/latest.json", destination + "/latest.json");
const server = await createServer({
  server: { middlewareMode: true, hmr: false, watch: null },
  appType: "custom",
  optimizeDeps: { noDiscovery: true, include: [] },
});
try {
  const { EngineMark } = await server.ssrLoadModule("/src/features/connections/EngineMark.tsx");
  // Reuse the app's translated warnings without shipping the full catalogs twice.
  const { locales } = await server.ssrLoadModule("/src/lib/i18n.ts");
  const warnings = Object.fromEntries(
    Object.entries(locales).map(([code, { messages }]) => [
      code,
      {
        warning: messages["demo.warning"],
        mobile: messages["demo.mobile"],
        title: messages["status.enginePreview"],
      },
    ]),
  );
  await mkdir(destination + "/demo", { recursive: true });
  await writeFile(
    destination + "/demo/messages.js",
    `export default ${JSON.stringify(warnings)};\n`,
  );
  const engines = [
    ["postgres", "PostgreSQL"],
    ["mysql", "MySQL"],
    ["sqlite", "SQLite"],
    ["redis", "Redis"],
    ["mongo", "MongoDB"],
    ["mssql", "SQL Server"],
  ];
  const icons = engines
    .map(
      ([kind, name]) =>
        '<li class="' +
        kind +
        '">' +
        renderToStaticMarkup(createElement(EngineMark, { kind })) +
        name +
        "</li>",
    )
    .join("");
  const template = await readFile("website/index.html", "utf8");
  await writeFile(
    destination + "/index.html",
    template
      .replace("<!-- engines -->", icons)
      .replaceAll("{{version}}", version)
      .replaceAll("{{windowsVersion}}", windowsVersion)
      .replaceAll("{{windowsRelease}}", `${releases}/tag/${windowsTag}`)
      .replaceAll("{{windowsInstaller}}", `${windowsDownload}/${windowsFilename}`)
      .replaceAll("{{windowsChecksums}}", `${windowsDownload}/SHA256SUMS.txt`)
      .replaceAll("{{windowsFilename}}", windowsFilename),
  );
} finally {
  await server.close();
}
for (const file of ["site.css", "site.js", "assets", "demo"])
  await cp("website/" + file, destination + "/" + file, { recursive: true });
for (const [src, name] of [
  ["src/assets/core.webp", "core.webp"],
  ["src/assets/fonts/HarborDisplay.woff2", "display.woff2"],
  ["src-tauri/icons/128x128.png", "icon.png"],
]) {
  await copyFile(src, destination + "/assets/" + name);
}
await build({ base: "./", build: { outDir: destination + "/demo/app", sourcemap: false } });

// 演示使用前端模拟数据，浏览器不需要访问模型服务或数据库。
const demoPath = destination + "/demo/app/index.html";
const demo = await readFile(demoPath, "utf8");
const policy =
  "default-src 'self'; connect-src 'none'; img-src 'self' data:; font-src 'self' data:; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; form-action 'none'";
await writeFile(
  demoPath,
  demo.replace("<head>", `<head><meta http-equiv="Content-Security-Policy" content="${policy}">`),
);
