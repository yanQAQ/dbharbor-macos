/**
 * 轻量级中英双语字典（zh-CN / en-US）。
 *
 * 默认值固定为 `zh-CN`，保证现有中文用户体验与真实应用冒烟断言零回归；
 * 切换后写入 `localStorage` 并同步 `<html lang>`。
 */

export type Locale = "zh-CN" | "en-US";

const STORAGE_KEY = "dbharbor:locale";

export function readLocale(): Locale {
  try {
    const raw = window.localStorage.getItem(STORAGE_KEY);
    if (raw === "en-US" || raw === "zh-CN") return raw;
  } catch {
    // 隐私模式或无存储环境时回退默认中文
  }
  return "zh-CN";
}

export function writeLocale(locale: Locale): void {
  try {
    window.localStorage.setItem(STORAGE_KEY, locale);
  } catch {
    // 忽略写入失败
  }
}

export function applyLocale(locale: Locale): void {
  if (typeof document !== "undefined") {
    document.documentElement.lang = locale;
  }
}

const ZH_CN = {
  // 导航
  "nav.home.desc": "概览与快速开始",
  "nav.connections.desc": "管理数据库连接，浏览表与数据",
  "nav.editor": "SQL 编辑器",
  "nav.editor.desc": "编写并执行 SQL，写语句经过安全闸门",
  "nav.ai": "AI 助手",
  "nav.ai.desc": "用自然语言查数据；写操作由你确认",
  "nav.history.desc": "撤销写操作、恢复快照、查看审计记录",
  "nav.settings": "设置",
  "nav.settings.desc": "外观、语言、安全阈值、AI 渠道",
  "nav.aria": "主导航",
  "nav.help": "帮助与快捷键",
  "nav.help.desc": "查看快捷键、安全闸门说明与排查指南（?）",

  // 标题栏与状态栏
  "title.switchLight": "切换到浅色外观",
  "title.switchDark": "切换到深色外观",
  "title.help": "帮助与快捷键（?）",
  "status.engineError": "本地引擎不可用",
  "status.engineBusy": "正在连接本地引擎…",
  "status.enginePreview": "浏览器预览模式 · Mock 数据",
  "status.enginePreviewTitle": "在 Tauri 桌面壳里运行时，这里会连接真实的 Rust 引擎",
  "status.engineReady": "本地引擎就绪",
  "status.dataDir": "数据目录：",
  "status.pendingSuffix": "处未提交",
  "status.pendingTitle": "有尚未提交的修改，点击回到连接",
  "status.help": "帮助",

  // 工作台
  "nav.home": "工作台",
  "nav.connections": "数据库连接",
  "nav.history": "变更与恢复",
  "home.connected": "已打开",
  "nav.open": "已打开",
  "nav.favorites": "收藏连接",
  "nav.new": "新建连接",
  "nav.manage": "管理连接",
  "nav.search": "搜索连接、对象或命令",
  "nav.expand": "展开侧栏",
  "nav.collapse": "收起侧栏",
  "help.sc.sidebar": "展开或收起侧栏",
  "home.subtitle": "连接数据库，编写查询，追踪每次变更。",
  "home.create": "选择数据源",
  "home.empty": "凭据保存在 macOS 钥匙串中。",
  "home.tools": "常用工具",
  "home.assist": "用自然语言查询数据",
  "home.restore": "查看变更、回收站和快照",
  "home.commands": "查找命令和键盘快捷键",
  "home.mine": "我的连接",
  "home.all": "全部",
  "home.starred": "收藏",
  "home.none": "还没有收藏。点击连接旁的星标即可收藏。",
  "home.pin": "收藏连接",
  "home.unpin": "取消收藏",
  "home.readonly": "只读",
  "home.launch": "打开",
  "home.retry": "重试",
  "home.loading": "正在读取连接…",
  "home.more": "查看全部",
  "settings.safety": "安全与只读",
  "settings.storage": "本地存储",
  "settings.channels": "AI 渠道",

  // 设置页
  "settings.title": "设置",
  "settings.appearance": "外观与语言",
  "settings.theme.label": "主题",
  "settings.theme.desc": "跟随系统时会随 macOS 的外观自动切换。",
  "settings.theme.system": "跟随系统",
  "settings.theme.light": "浅色",
  "settings.theme.dark": "深色",
  "settings.language.label": "界面语言",
  "settings.language.desc":
    "立即切换主导航、工作台、外观、关于与帮助面板的语言。其他工具和表单保留中文。",
  "settings.readonly.section": "只读连接",
  "settings.readonly.label": "写保护",
  "settings.readonly.desc":
    "在连接的编辑表单里打开「只读连接」：数据库与安全闸门双层拒绝写入，任何来源都改不了。",
  "settings.about": "关于",
  "settings.version": "版本",
  "settings.dataDir": "数据目录",
  "settings.repo": "代码仓库",
  "settings.repoValue": "github.com/yanQAQ/dbharbor-macos",
  "settings.helpLink": "查看帮助文档与快捷键面板",

  // 帮助与快捷键面板
  "help.title": "帮助与快捷键",
  "help.subtitle": "键盘快捷键、安全闸门分级、支持的数据源与常见问题排查",
  "help.close": "关闭帮助面板",
  "help.tab.shortcuts": "快捷键",
  "help.tab.safety": "安全闸门",
  "help.tab.engines": "数据源与排查",
  "help.shortcuts.global": "全局导航与窗口",
  "help.shortcuts.editor": "SQL 编辑器与恢复",
  "help.sc.settings": "打开设置",
  "help.sc.views": "切换左侧 6 个主视图",
  "help.sc.quickOpen": "快速打开 / 切换表与对象",
  "help.sc.newConn": "新建数据库连接",
  "help.sc.closeTab": "关闭当前标签（连接或查询标签）",
  "help.sc.refresh": "刷新当前对象树或数据网格",
  "help.sc.focusAi": "跳转到 AI 助手并聚焦输入框",
  "help.sc.help": "打开本帮助与快捷键面板（输入框外按 ?）",
  "help.sc.run": "执行当前语句 / 选中文本",
  "help.sc.runAll": "执行编辑器中全部语句（写语句逐条确认）",
  "help.sc.format": "格式化当前 SQL",
  "help.sc.explain": "查看执行计划（EXPLAIN）",
  "help.sc.comment": "切换行注释",
  "help.sc.undo": "撤销当前连接最近一次写操作（编辑器内为重做输入）",
  "help.safety.intro":
    "DBHarbor 将所有写入（网格编辑、SQL 编辑器、导入、跨库复制、改表、对象管理、Redis/MongoDB 与 AI 提议）统一收口至安全闸门，先评估再确认、先留底再执行。",
  "help.safety.l0.name": "L0 只读",
  "help.safety.l0.rule": "纯读查询、元数据内省与白名单只读命令",
  "help.safety.l0.action": "自动执行（受只读会话、超时与行数上限保护）",
  "help.safety.l1.name": "L1 低风险写",
  "help.safety.l1.rule": "单语句、单表、带主键与 WHERE、影响行数 ≤ 阈值",
  "help.safety.l1.action": "点击确认；写入前留前后镜像，支持冲突检测与一键撤销",
  "help.safety.l2.name": "L2 高风险写",
  "help.safety.l2.rule": "无 WHERE 改删、超阈值、DDL、带触发器/级联外键、批量导入、$out/$merge",
  "help.safety.l2.action": "输入表名或目标名确认；执行前自动留整表结构与数据快照",
  "help.safety.l3.name": "L3 灾难性 / 越权",
  "help.safety.l3.rule": "DROP DATABASE/SCHEMA、FLUSHALL、系统/文件函数黑名单、权限变更",
  "help.safety.l3.action": "AI 模式下硬拦截；编辑器内需输入数据库名二次确认或直接拒绝",
  "help.safety.failClosed":
    "Fail-Closed 原则：若本地审计库 harbor.db 不可写、解析器无法识别语法或连接标记为「只读」，全部写入立即暂停，只读浏览不受影响。",
  "help.engines.listTitle": "支持的 6 类数据源",
  "help.engines.colEngine": "数据源",
  "help.engines.colPort": "默认端口",
  "help.engines.colFeatures": "传输与核心能力",
  "help.engines.sqlite": "本地文件直连；网格/SQL/导入导出/改表/ER/对象/热备",
  "help.engines.mysql": "四档 TLS + 单/双跳 SSH；完整 SQL 闸门、导出与 mysqldump 备份",
  "help.engines.postgres": "四档 TLS + 单/双跳 SSH；完整 SQL 闸门、导出与 pg_dump 备份",
  "help.engines.redis": "明文/TLS + 双跳 SSH；五类键值与 TTL 编辑、白名单安全控制台",
  "help.engines.mongo":
    "SCRAM + TLS + 双跳 SSH；集合/文档 CRUD、29 阶段只读聚合与 $out/$merge 闸门",
  "help.engines.mssql": "纯 Rust TDS 7.3 + TLS + 双跳 SSH；完整 SQL 闸门与 IDENTITY_INSERT 恢复",
  "help.trouble.title": "环境信息与常见排查",
  "help.trouble.gatekeeper":
    "未公证包首次打开提示「无法验证开发者」：在「系统设置 → 隐私与安全性」点击「仍要打开」，或在终端执行 xattr -cr /Applications/DBHarbor.app。",
  "help.trouble.keychain":
    "开发版重编译后若弹出 macOS 钥匙串授权框，请点击「始终允许」；正式签名打包后无需重复授权。",
  "help.trouble.footer": "按 Esc 关闭 · 完整说明见仓库 docs/USER_MANUAL.md",
} as const;

export type MessageKey = keyof typeof ZH_CN;

const EN_US: Record<MessageKey, string> = {
  // Navigation
  "nav.home.desc": "Overview and quick start",
  "nav.connections.desc": "Manage database connections, browse schemas and data",
  "nav.editor": "SQL Editor",
  "nav.editor.desc": "Write and run SQL; writes go through the Safety Gate",
  "nav.ai": "AI Assistant",
  "nav.ai.desc": "Query in natural language; every write requires your approval",
  "nav.history.desc": "Undo writes, restore snapshots, inspect audit history",
  "nav.settings": "Settings",
  "nav.settings.desc": "Appearance, language, safety thresholds, AI channels",
  "nav.aria": "Primary navigation",
  "nav.help": "Help & Shortcuts",
  "nav.help.desc": "View keyboard shortcuts, Safety Gate guide and troubleshooting (?)",

  // TitleBar & StatusBar
  "title.switchLight": "Switch to Light Appearance",
  "title.switchDark": "Switch to Dark Appearance",
  "title.help": "Help & Shortcuts (?)",
  "status.engineError": "Local engine unavailable",
  "status.engineBusy": "Connecting to local engine…",
  "status.enginePreview": "Browser Preview · Mock Data",
  "status.enginePreviewTitle": "Connects to the native Rust engine when running inside Tauri",
  "status.engineReady": "Local engine ready",
  "status.dataDir": "Data directory: ",
  "status.pendingSuffix": "pending edits",
  "status.pendingTitle": "You have uncommitted grid edits; click to return to Connections",
  "status.help": "Help",

  // HomeView
  "nav.home": "Workspace",
  "nav.connections": "Connections",
  "nav.history": "Recovery",
  "home.connected": "Open",
  "nav.open": "Open tabs",
  "nav.favorites": "Favorites",
  "nav.new": "New connection",
  "nav.manage": "Manage connections",
  "nav.search": "Search connections, objects or commands",
  "nav.expand": "Expand sidebar",
  "nav.collapse": "Collapse sidebar",
  "help.sc.sidebar": "Toggle sidebar",
  "home.subtitle": "Connect databases, write SQL and review changes.",
  "home.create": "Choose a data source",
  "home.empty": "Credentials stay in macOS Keychain.",
  "home.tools": "Quick actions",
  "home.assist": "Ask a question about your data",
  "home.restore": "Review changes and snapshots",
  "home.commands": "Find commands and shortcuts",
  "home.mine": "My connections",
  "home.all": "All",
  "home.starred": "Starred",
  "home.none": "Click the star on a connection to pin it here.",
  "home.pin": "Add to favorites",
  "home.unpin": "Remove from favorites",
  "home.readonly": "Read only",
  "home.launch": "Open",
  "home.retry": "Retry",
  "home.loading": "Loading connections…",
  "home.more": "Show all",
  "settings.safety": "Safety",
  "settings.storage": "Storage",
  "settings.channels": "AI providers",

  // SettingsView
  "settings.title": "Settings",
  "settings.appearance": "Appearance & Language",
  "settings.theme.label": "Theme",
  "settings.theme.desc": "Follows your macOS appearance automatically when set to System.",
  "settings.theme.system": "System",
  "settings.theme.light": "Light",
  "settings.theme.dark": "Dark",
  "settings.language.label": "Interface Language",
  "settings.language.desc":
    "Switches primary navigation, Home, Appearance/About, and Help panels immediately (safety, storage, and AI channel forms remain in Chinese).",
  "settings.readonly.section": "Read-Only Connections",
  "settings.readonly.label": "Write Protection",
  "settings.readonly.desc":
    "Enable Read-Only in a connection form to block writes at both the Safety Gate and database driver layers.",
  "settings.about": "About",
  "settings.version": "Version",
  "settings.dataDir": "Data Directory",
  "settings.repo": "Repository",
  "settings.repoValue": "github.com/yanQAQ/dbharbor-macos",
  "settings.helpLink": "Open Help & Keyboard Shortcuts",

  // HelpModal
  "help.title": "Help & Keyboard Shortcuts",
  "help.subtitle": "Shortcuts, Safety Gate risk levels, supported engines, and troubleshooting",
  "help.close": "Close help panel",
  "help.tab.shortcuts": "Shortcuts",
  "help.tab.safety": "Safety Gate",
  "help.tab.engines": "Engines & Troubleshooting",
  "help.shortcuts.global": "Navigation & Window",
  "help.shortcuts.editor": "SQL Editor & Recovery",
  "help.sc.settings": "Open Settings",
  "help.sc.views": "Switch between the 6 primary sidebar views",
  "help.sc.quickOpen": "Quick Open / jump to tables and objects",
  "help.sc.newConn": "Create a new database connection",
  "help.sc.closeTab": "Close active workspace or editor tab",
  "help.sc.refresh": "Refresh object tree or current data grid",
  "help.sc.focusAi": "Jump to AI Assistant and focus the prompt box",
  "help.sc.help": "Open Help & Keyboard Shortcuts (press ? outside text inputs)",
  "help.sc.run": "Execute current statement or selection",
  "help.sc.runAll": "Run all statements in editor (writes confirm individually)",
  "help.sc.format": "Format SQL in editor",
  "help.sc.explain": "Show execution plan (EXPLAIN)",
  "help.sc.comment": "Toggle line comment",
  "help.sc.undo": "Undo last write on active connection (Redo text when inside SQL Editor)",
  "help.safety.intro":
    "All mutations—grid edits, SQL Editor, imports, cross-DB copy, schema alter, object DDL, Redis/MongoDB, and AI proposals—pass through the unified Safety Gate.",
  "help.safety.l0.name": "L0 Read-Only",
  "help.safety.l0.rule": "Pure read queries, metadata introspection, allowlisted read commands",
  "help.safety.l0.action": "Runs automatically inside read-only session, row cap, and timeout",
  "help.safety.l1.name": "L1 Low-Risk Write",
  "help.safety.l1.rule": "Single-table DML with primary key, WHERE clause, and rows ≤ threshold",
  "help.safety.l1.action":
    "One-click confirmation; captures before/after images for conflict-checked undo",
  "help.safety.l2.name": "L2 High-Risk Write",
  "help.safety.l2.rule":
    "Unfiltered UPDATE/DELETE, over-threshold, DDL, triggers/cascades, imports, $out/$merge",
  "help.safety.l2.action":
    "Type target table/object name; captures full table snapshot before execution",
  "help.safety.l3.name": "L3 Destructive / Privileged",
  "help.safety.l3.rule":
    "DROP DATABASE/SCHEMA, FLUSHALL, blacklisted system/file functions, privilege changes",
  "help.safety.l3.action": "Hard-blocked for AI; requires typing database name or refused outright",
  "help.safety.failClosed":
    "Fail-Closed Guarantee: if the local audit DB (harbor.db) is unreadable, SQL cannot be parsed, or a connection is Read-Only, all writes pause while read browsing continues safely.",
  "help.engines.listTitle": "6 Supported Data Sources",
  "help.engines.colEngine": "Engine",
  "help.engines.colPort": "Default Port",
  "help.engines.colFeatures": "Transport & Capabilities",
  "help.engines.sqlite": "Local file; grid, SQL, import/export, alter, ER, objects, hot backup",
  "help.engines.mysql": "4-tier TLS + 1/2-hop SSH; full SQL gate, export, mysqldump backup",
  "help.engines.postgres": "4-tier TLS + 1/2-hop SSH; full SQL gate, export, pg_dump backup",
  "help.engines.redis": "Plain/TLS + 2-hop SSH; 5 key types & TTL editing, allowlisted console",
  "help.engines.mongo": "SCRAM + TLS + 2-hop SSH; CRUD, 29-stage read aggregate, $out/$merge gate",
  "help.engines.mssql":
    "Pure Rust TDS 7.3 + TLS + 2-hop SSH; full SQL gate & IDENTITY_INSERT restore",
  "help.trouble.title": "Environment & Troubleshooting",
  "help.trouble.gatekeeper":
    "Unsigned/ad-hoc build blocked by macOS Gatekeeper: open System Settings → Privacy & Security → Open Anyway, or run xattr -cr /Applications/DBHarbor.app.",
  "help.trouble.keychain":
    "If macOS Keychain prompts after recompiling a dev build, click Always Allow; Developer ID signed releases avoid repeat prompts.",
  "help.trouble.footer": "Press Esc to close · Full manual in docs/USER_MANUAL.md",
};

const BUNDLES: Record<Locale, Record<MessageKey, string>> = {
  "zh-CN": ZH_CN,
  "en-US": EN_US,
};

export function translate(locale: Locale, key: MessageKey): string {
  return BUNDLES[locale][key];
}
