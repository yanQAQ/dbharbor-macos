<p align="center"><img width="90" alt="" src="src-tauri/icons/128x128.png"></p>
<h1 align="center">DBHarbor</h1>
<p align="center">
  <a href="README.md" lang="en">English</a> ·
  <a href="README.zh-CN.md" lang="zh-CN">简体中文</a> ·
  <a href="README.ja-JP.md" lang="ja">日本語</a> ·
  <a href="README.es-ES.md" lang="es">Español</a> ·
  <a href="README.fr-FR.md" lang="fr">Français</a>
</p>

DBHarbor est un client de bases de données open source pour macOS et Windows. Il permet de croiser des données de plusieurs serveurs, de vérifier les écritures avant exécution et de restaurer les modifications lorsque l’opération le permet.

[Mac v1.2.0](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0) · [Préversion pour Windows x64](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0-windows.1) · [Essayer la démo](https://yanqaq.github.io/dbharbor-macos/demo/) · [Guide en anglais](docs/GUIDE.md) · [Contribuer](CONTRIBUTING.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/workspace-fr-FR-dark.jpg">
  <img src="docs/workspace-fr-FR.jpg" alt="Accueil de DBHarbor avec six exemples de connexion et les actions rapides">
</picture>

## Premiers pas

La démo utilise des données fictives. N’y saisissez aucun mot de passe, aucune clé d’API ni donnée réelle.

**Windows 10/11 x64** · Téléchargez le [programme d’installation de la préversion](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0-windows.1/DBHarbor_1.2.0_x64-setup.exe) et [SHA256SUMS.txt](https://github.com/yanQAQ/dbharbor-macos/releases/download/v1.2.0-windows.1/SHA256SUMS.txt). Le programme n’est pas signé. [Vérifiez la somme de contrôle dans PowerShell](docs/GUIDE.md#windows-1011-x64) et la provenance du fichier avant de le lancer. WebView2 sera téléchargé si nécessaire. Les mises à jour sont manuelles.

**Mac Apple Silicon sous macOS 11 ou ultérieur** · Téléchargez le DMG et `SHA256SUMS.txt` dans le même dossier depuis la [page des versions](https://github.com/yanQAQ/dbharbor-macos/releases/tag/v1.2.0). Exécutez `shasum -a 256 -c SHA256SUMS.txt` dans ce dossier. Si le résultat est `OK` et que vous faites confiance à la source, ouvrez le DMG et glissez DBHarbor dans Applications. La signature est ad hoc et Apple n’a pas notarié l’application. macOS peut donc bloquer son ouverture.

**Dans la version 1.2.0**, l’interface propose le français, l’anglais, le chinois simplifié, le japonais et l’espagnol. Au premier lancement, elle suit les préférences du système. Utilisez `⌘,` sur Mac ou `Ctrl+,` sous Windows, puis **Apparence et langue → Langue de l’interface**. La traduction couvre la navigation, l’accueil, l’ouverture rapide, les connexions, les commandes et les résultats de l’éditeur SQL, les seuils de sécurité, le stockage, les mises à jour et l’aide. Certains outils, confirmations d’écriture et messages d’erreur restent en chinois.

## Fonctionnalités

- Connectez SQLite, PostgreSQL, MySQL (dont MariaDB), SQL Server, Redis et MongoDB. Les connexions aux serveurs prennent en charge TLS et les tunnels SSH.
- Utilisez la complétion SQL, les plans d’exécution, les diagrammes ER, la comparaison de schémas et les outils d’import et d’export.
- Effectuez une jointure interne ou gauche sur votre ordinateur. Les résultats des deux requêtes peuvent refléter des instants différents.
- Vérifiez le risque avant chaque écriture. L’annulation et la restauration dépendent du moteur et de l’opération. Gardez des sauvegardes indépendantes.
- L’assistant IA facultatif accepte les API compatibles OpenAI, Anthropic, Gemini et Ollama. Le fournisseur choisi peut recevoir vos messages, des schémas et les résultats des requêtes.

## Développer et contribuer

Pour l’aperçu dans le navigateur, installez Node.js 20.13 ou ultérieur et pnpm 10.

```sh
git clone https://github.com/yanQAQ/dbharbor-macos.git
cd dbharbor-macos
pnpm install --frozen-lockfile
pnpm dev
```

L’application de bureau nécessite Rust 1.94.1 et Xcode Command Line Tools sur macOS ou [les outils MSVC et WebView2](CONTRIBUTING.md#desktop-development) sur Windows 10/11 x64. Sous Windows, `pnpm build:windows` crée le programme d’installation et les mises à jour sont manuelles. Utilisez Ctrl à la place de ⌘. Arrêtez l’aperçu et lancez `pnpm tauri dev`.

Vous pouvez [signaler un problème](https://github.com/yanQAQ/dbharbor-macos/issues/new/choose) ou soumettre une modification en français. Précisez les étapes, les versions de l’application et du système et le moteur utilisé. Retirez les identifiants et les données privées. Pour corriger une traduction, modifiez [fr-FR.json](src/locales/fr-FR.json) puis lancez `pnpm i18n:check`. Pour le code, lancez aussi `pnpm check` et `pnpm build`.

[Guide de traduction](CONTRIBUTING.md#translations) · [MIT](LICENSE) © 2026 yanQAQ
