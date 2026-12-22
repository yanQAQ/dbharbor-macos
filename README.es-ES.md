<p align="center"><img width="90" alt="" src="src-tauri/icons/128x128.png"></p>
<h1 align="center">DBHarbor</h1>
<p align="center">
  <a href="README.md" lang="en">English</a> ·
  <a href="README.zh-CN.md" lang="zh-CN">简体中文</a> ·
  <a href="README.ja-JP.md" lang="ja">日本語</a> ·
  <a href="README.es-ES.md" lang="es">Español</a> ·
  <a href="README.fr-FR.md" lang="fr">Français</a>
</p>

DBHarbor es un cliente de bases de datos de código abierto para macOS y Windows. Permite combinar datos de distintos servidores, revisar las escrituras antes de ejecutarlas y recuperar cambios cuando la operación lo admite.

[Mac v1.2.0](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0) · [Vista previa para Windows x64](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0-windows.1) · [Probar la demo](https://yanqaq.github.io/dbharbor-macos/demo/) · [Guía en inglés](docs/GUIDE.md) · [Cómo contribuir](CONTRIBUTING.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/workspace-es-ES-dark.jpg">
  <img src="docs/workspace-es-ES.jpg" alt="Inicio de DBHarbor con seis conexiones de ejemplo y accesos rápidos">
</picture>

## Primeros pasos

La demo usa datos simulados. No introduzcas contraseñas, claves de API ni datos reales.

**Windows 10/11 x64** · Descarga el [instalador de prueba](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0-windows.1/DBHarbor_1.2.0_x64-setup.exe) y [SHA256SUMS.txt](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0-windows.1/SHA256SUMS.txt). El instalador no está firmado. [Verifica la suma en PowerShell](docs/GUIDE.md#windows-1011-x64) y comprueba el origen antes de ejecutarlo. Si falta WebView2, se descargará durante la instalación. Las actualizaciones son manuales.

**Mac con Apple Silicon y macOS 11 o posterior** · Descarga el DMG y `SHA256SUMS.txt` de la [página de versiones](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0) en la misma carpeta. Ejecuta allí `shasum -a 256 -c SHA256SUMS.txt`. Si obtienes `OK` y confías en el origen, abre el DMG y arrastra DBHarbor a Aplicaciones. La aplicación lleva una firma ad hoc y carece de notarización de Apple, por lo que macOS puede bloquearla.

**En la versión 1.2.0** puedes elegir español, inglés, chino simplificado, japonés o francés. La primera vez se usa la preferencia del sistema. Pulsa `⌘,` en Mac o `Ctrl+,` en Windows y abre **Apariencia e idioma → Idioma de la interfaz**. La traducción incluye la navegación, el inicio, la apertura rápida, las conexiones, los controles y resultados del editor SQL, los límites de seguridad, el almacenamiento, las actualizaciones y la ayuda. Algunas herramientas, confirmaciones de escritura y errores siguen en chino.

## Funciones

- Conecta SQLite, PostgreSQL, MySQL (incluido MariaDB), SQL Server, Redis y MongoDB. Las conexiones a servidores admiten TLS y túneles SSH.
- Usa el autocompletado de SQL, consulta planes de ejecución y diagramas ER, compara esquemas e importa o exporta datos.
- Combina resultados en tu equipo con una unión interna o izquierda. Las dos consultas se ejecutan por separado y pueden reflejar momentos distintos.
- Revisa el riesgo antes de escribir. La opción de deshacer y las instantáneas dependen del motor y de la operación. Mantén copias de seguridad independientes.
- El asistente de IA es opcional. Admite API compatibles con OpenAI, Anthropic, Gemini y Ollama. El proveedor elegido puede recibir mensajes, esquemas y resultados de consultas.

## Desarrollo y colaboración

Para la vista previa en el navegador necesitas Node.js 20.13 o posterior y pnpm 10.

```sh
git clone https://github.com/yanQAQ/dbharbor-macos.git
cd dbharbor-macos
pnpm install --frozen-lockfile
pnpm dev
```

La aplicación de escritorio requiere Rust 1.94.1 y Xcode Command Line Tools en macOS o [las herramientas MSVC y WebView2](CONTRIBUTING.md#desktop-development) en Windows 10/11 x64. En Windows, `pnpm build:windows` crea el instalador y las actualizaciones se hacen manualmente. Usa Ctrl en lugar de ⌘. Detén la vista previa y ejecuta `pnpm tauri dev`.

Puedes [informar de un problema](https://github.com/yanQAQ/dbharbor-macos/issues/new/choose) o enviar una solicitud de cambios en español. Incluye pasos para reproducirlo, versiones de la aplicación y del sistema operativo y tipo de base de datos. Omite credenciales y datos privados. Para corregir una traducción, edita [es-ES.json](src/locales/es-ES.json) y ejecuta `pnpm i18n:check`. Si cambias código, ejecuta también `pnpm check` y `pnpm build`.

[Guía de traducción](CONTRIBUTING.md#translations) · [MIT](LICENSE) © 2026 yanQAQ
