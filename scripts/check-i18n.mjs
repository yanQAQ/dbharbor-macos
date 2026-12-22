import assert from "node:assert/strict";
import { readdir, readFile } from "node:fs/promises";
import { createServer } from "vite";

const server = await createServer({
  server: { middlewareMode: true, hmr: false, watch: null },
  optimizeDeps: { noDiscovery: true },
  logLevel: "error",
});

try {
  const { locales, localeCodes, translate, detectLocale, readLocale, writeLocale, applyLocale } =
    await server.ssrLoadModule("/src/lib/i18n.ts");
  const { platformShortcuts } = await server.ssrLoadModule("/src/lib/platform.ts");
  const windows = platformShortcuts(false);
  const mac = platformShortcuts(true);
  const ctrl = { ctrlKey: true, metaKey: false, altKey: false };
  const cmd = { ctrlKey: false, metaKey: true, altKey: false };
  assert.ok(windows.matches(ctrl) && !windows.matches(cmd));
  assert.ok(mac.matches(cmd) && !mac.matches(ctrl));
  assert.ok(!windows.matches({ ...ctrl, altKey: true })); // AltGr
  assert.ok(!windows.matches({ ...ctrl, metaKey: true }));
  assert.equal(windows.label("Enter", true), "Ctrl+Shift+Enter");
  assert.equal(mac.label("Enter", true), "⇧⌘⏎");
  assert.equal(windows.label(","), "Ctrl+,");
  assert.deepEqual(windows.keys("W"), ["Ctrl", "W"]);
  const files = (await readdir("src/locales")).filter((name) => name.endsWith(".json"));
  assert.deepEqual(files.sort(), localeCodes.map((code) => code + ".json").sort());
  const reference = locales["en-US"].messages;
  const keys = Object.keys(reference).sort();
  const placeholders = (text) => (text.match(/\{\w+\}/g) ?? []).sort();

  for (const code of localeCodes) {
    const raw = await readFile(`src/locales/${code}.json`, "utf8");
    const messages = JSON.parse(raw);
    assert.deepEqual(messages, locales[code].messages, `Wrong file registered for ${code}`);
    assert.deepEqual(Object.keys(messages).sort(), keys, `Key mismatch in ${code}`);
    assert.equal(detectLocale([code]), code);
    assert.ok(locales[code].label.trim());
    for (const key of keys) {
      const value = messages[key];
      const where = `${code} / ${key}`;
      assert.ok(typeof value === "string" && value.trim(), `Empty message at ${where}`);
      assert.deepEqual(placeholders(value), placeholders(reference[key]), where);
      assert.equal(translate(code, key), value, where);
    }
    for (const keys of [windows, mac]) {
      const shortcut = keys.label("Enter");
      assert.ok(translate(code, "editor.placeholder", { shortcut }).includes(shortcut));
      assert.ok(translate(code, "editor.drag", { alt: keys.alt }).includes(keys.alt));
    }
    const name = "test $& {name}";
    assert.ok(translate(code, "connections.deleteTitle", { name }).includes(name));
  }

  assert.equal(detectLocale(["xx-XX", "es-MX", "en-US"]), "es-ES");
  assert.equal(detectLocale(["fr_CA"]), "fr-FR");
  assert.equal(detectLocale(["ZH-Hans"]), "zh-CN");
  assert.equal(detectLocale(["ja"]), "ja-JP");
  assert.equal(detectLocale(["en-GB"]), "en-US");
  assert.equal(detectLocale(["xx"]), "en-US");
  assert.equal(detectLocale([]), "en-US");

  // Exercise the real preference code without accessing a user's browser storage.
  const storage = new Map();
  globalThis.window = {
    navigator: { languages: ["fr-CA"] },
    localStorage: {
      getItem: (key) => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
    },
  };
  globalThis.document = { documentElement: {} };
  assert.equal(readLocale(), "fr-FR");
  for (const code of localeCodes) {
    writeLocale(code);
    assert.equal(storage.get("dbharbor:locale"), code);
    assert.equal(readLocale(), code);
    applyLocale(code);
    assert.equal(globalThis.document.documentElement.lang, code);
  }
  storage.set("dbharbor:locale", "constructor");
  assert.equal(readLocale(), "fr-FR");
  Object.defineProperty(globalThis.window, "localStorage", {
    get() {
      throw new Error("Storage blocked");
    },
  });
  writeLocale("en-US");
  assert.equal(readLocale(), "fr-FR");
  console.log(
    `Checked ${keys.length} messages in ${localeCodes.length} languages and locale preferences.`,
  );
} finally {
  delete globalThis.document;
  delete globalThis.window;
  await server.close();
}
