#!/usr/bin/env node
/**
 * 浏览器预览的替身与后端必须算出一模一样的东西：
 *
 * - 数据生成器（src/lib/mockGenerate.ts ↔ src-tauri/src/generate.rs）：预览里看到的头几行，就是真实应用里
 *   评估之后写进去的头几行。两边各自钉住下面这两组样例（后端在 generate.rs 的
 *   preview_sample_is_shared_with_the_browser_preview，每一行写成"列|列|…"，NULL 记作 ␀）。哪一边改了随机数、
 *   取数的次序或者某一种规则，这边或者那个测试会变红——两边要一起改。第一组是示例库 customers 的几列，
 *   第二组是其余的规则（固定值、随机整数、另两种字符的随机文本、UUID、留空、布尔、日期、从一组值里挑）。
 * - 可视化改表（src/lib/mockAlter.ts ↔ src-tauri/src/alter.rs）：预览里看到的语句、做不了的各处的原因、被拒绝时
 *   的那句话，就是真实应用里的。样例在后端 alter.rs 的 parity_samples_are_shared_with_the_browser_preview：
 *   PostgreSQL 上每一种改动各来一次，SQLite 上列出做不了的；另有四处被拒的改动，报的要是同一句话。
 * - 对象管理（src/lib/mockObjects.ts ↔ src-tauri/src/objects.rs）：模板、编辑草稿（canReplace / editableSql /
 *   notice）、删除语句以及 SQLite 拒绝函数与存储过程的文案，与后端 objects.rs 的
 *   parity_samples_are_shared_with_the_browser_preview 逐字一致。
 *
 * 用 vite 的模块加载器在 Node 里直接跑那份 TypeScript，不起服务、不占端口。
 */
import { createServer } from "vite";

const NULL = "␀";

/** 第一组：种子「种子-1」，5 行。 */
const FIRST = {
  seed: "种子-1",
  columns: [
    { kind: "int" },
    { kind: "text" },
    { kind: "text" },
    { kind: "float" },
    { kind: "json" },
    { kind: "bytes" },
    { kind: "text" },
    { kind: "text" },
  ],
  rules: [
    { kind: "sequence", start: "1", step: "1", nullPercent: 0 },
    { kind: "name", nullPercent: 0 },
    { kind: "email", nullPercent: 0 },
    { kind: "float_range", min: "0", max: "100", digits: 2, nullPercent: 0 },
    null,
    null,
    { kind: "text", minLen: 5, maxLen: 12, alphabet: "letters", nullPercent: 0 },
    { kind: "date_time", from: "2020-01-01", to: "2026-12-31", nullPercent: 0 },
  ],
  expected: [
    "1|许静|jqaqmkj13@example.com|14.89|oaefdfqfs|2022-11-28 15:38:12",
    "2|黄静嘉|exxulyxbbl6@example.test|7.53|qdaqdl|2025-11-21 19:18:43",
    "3|胡磊|ftqvrg97@example.org|73.32|wrmiidfqzni|2020-02-06 05:04:02",
    "4|黄嘉乐|fhrtmj56@example.org|72.61|ngpqmeastsro|2022-04-05 15:59:26",
    "5|程勇|qhdclj69@example.test|62.16|xeplyncrade|2021-04-20 02:10:04",
  ],
};

/** 第二组：种子「种子-2」，5 行，8 列都按文本校验。 */
const SECOND = {
  seed: "种子-2",
  columns: Array.from({ length: 8 }, () => ({ kind: "text" })),
  rules: [
    { kind: "fixed", value: "固定", nullPercent: 0 },
    { kind: "int_range", min: "-5", max: "9", nullPercent: 0 },
    { kind: "text", minLen: 1, maxLen: 4, alphabet: "letters_digits", nullPercent: 0 },
    { kind: "text", minLen: 3, maxLen: 6, alphabet: "hex", nullPercent: 0 },
    { kind: "uuid", nullPercent: 0 },
    { kind: "bool", truePercent: 30, nullPercent: 40 },
    { kind: "date", from: "2024-02-27", to: "2024-03-02", nullPercent: 0 },
    { kind: "pick", values: ["甲", "乙", "丙"], nullPercent: 0 },
  ],
  expected: [
    `固定|9|t|3897|badbc524-1abc-4fe7-b3ce-4d6932678a68|${NULL}|2024-03-02|丙`,
    "固定|-2|o|5813|7e009984-0907-4a4a-9e30-f103b93cd2c7|false|2024-02-29|乙",
    `固定|6|jku|f2a445|f1f7ca2c-3434-4a13-bd06-e54f8f6126c5|${NULL}|2024-02-28|乙`,
    `固定|-1|4|394|e71f0b24-9d5d-493a-8c67-91f561a7a59a|${NULL}|2024-02-28|甲`,
    `固定|-2|37|394|cb778877-faf0-41c9-82e0-10e1e234ae01|${NULL}|2024-03-02|甲`,
  ],
};

const server = await createServer({
  server: { middlewareMode: true },
  appType: "custom",
  logLevel: "error",
});
let failed = false;
try {
  const { createGenerateMock } = await server.ssrLoadModule("/src/lib/mockGenerate.ts");
  for (const [name, group] of [
    ["第一组", FIRST],
    ["第二组", SECOND],
  ]) {
    const columns = group.columns.map((one, index) => ({
      name: `c${index}`,
      declaredType: "",
      nullable: true,
      primaryKey: false,
      primaryKeyPosition: 0,
      generated: false,
      cellKind: one.kind,
    }));
    const mock = createGenerateMock({
      tableOf: () => ({ kind: "table", name: "t", columns, rows: [] }),
      cellsOf: () => [],
      propose: () => {
        throw new Error("对账只算预览，不评估");
      },
    });
    const preview = await mock.generatePreview("c", {
      table: "t",
      rows: 5,
      mode: "append",
      columns: group.rules,
      seed: group.seed,
    });
    // 与后端的测试同一个记法：只列要写的列，NULL 记作 ␀
    const written = group.rules.flatMap((rule, index) => (rule === null ? [] : [index]));
    const rows = preview.sample.map((row) => row.map((value) => value ?? NULL).join("|"));
    const same =
      preview.seed === group.seed &&
      JSON.stringify(preview.columns) === JSON.stringify(written.map((index) => `c${index}`)) &&
      JSON.stringify(rows) === JSON.stringify(group.expected);
    console.log(`${same ? "✓" : "✗"} 数据生成器：浏览器预览的替身与后端钉住的样例一致（${name}）`);
    if (!same) {
      failed = true;
      console.log(
        `  列：${JSON.stringify(preview.columns)}\n  替身算出来的：${JSON.stringify(rows, null, 1)}\n  后端钉住的：${JSON.stringify(group.expected, null, 1)}`,
      );
    }
  }

  // ---- 可视化改表 ----
  const { planAlter } = await server.ssrLoadModule("/src/lib/mockAlter.ts");
  const plain = (name, declaredType, nullable = true) => ({
    name,
    declaredType,
    nullable,
    primaryKey: false,
    primaryKeyPosition: 0,
    generated: false,
  });
  // 与后端测试里的 users() 同一张表：主键 id、name、score（有索引）、note、parent_id、legacy
  const USERS = {
    kind: "table",
    columns: [
      { ...plain("id", "INT", false), primaryKey: true, primaryKeyPosition: 1 },
      {
        ...plain("name", "VARCHAR(50)", false),
        extras: { autoIncrement: false, onUpdate: false, defaultGenerated: false, comment: false },
      },
      plain("score", "INT"),
      plain("note", "TEXT"),
      plain("parent_id", "INT"),
      plain("legacy", "INT"),
    ],
    indexes: [
      { name: "users_pkey", unique: true, origin: "pk", columns: ["id"] },
      { name: "users_by_score", unique: false, origin: "c", columns: ["score"] },
    ],
    foreignKeys: [],
    keyColumns: ["id"],
    editable: true,
    autoincrement: true,
  };
  const contextOf = (dialect) => ({
    dialect,
    structure: USERS,
    table: dialect === "postgres" ? '"public"."users"' : '"users"',
    shortTable: "users",
    taken: [],
    catalog: [["shop.parents", ["id"]]],
  });
  /** 与后端测试的 outline 同一个记法：每一处是"对象 动作 名字 → 语句（没有语句时写原因）"。 */
  const outline = (plan) =>
    plan.changes.map((change) =>
      [
        change.object === "column" ? "Column" : change.object === "index" ? "Index" : "ForeignKey",
        change.kind === "add" ? "Add" : change.kind === "remove" ? "Remove" : "Modify",
        change.name,
        "=>",
        change.statement ?? `✗ ${change.note ?? ""}`,
      ].join(" "),
    );
  const PG = '"public"."users"';
  const first = planAlter(contextOf("postgres"), [
    {
      op: "add_column",
      column: { name: "email", declaredType: "varchar(255)", nullable: false, defaultValue: "''" },
    },
    { op: "modify_column", name: "score", declaredType: "bigint", nullable: false },
    { op: "drop_index", name: "users_by_score" },
    { op: "add_index", name: null, unique: true, columns: ["email"] },
    {
      op: "add_foreign_key",
      column: "parent_id",
      referencesTable: "shop.parents",
      referencesColumn: "id",
    },
  ]);
  const second = planAlter(contextOf("sqlite"), [
    {
      op: "add_column",
      column: { name: "email", declaredType: "TEXT", nullable: false, defaultValue: "''" },
    },
    { op: "drop_column", name: "note" },
    { op: "drop_index", name: "users_by_score" },
    { op: "add_index", name: null, unique: true, columns: ["score"] },
  ]);
  const groups = [
    [
      "PostgreSQL，每一种改动各一次",
      first,
      [
        `DROP INDEX "users_by_score"`,
        `ALTER TABLE ${PG} ADD COLUMN "email" varchar(255) NOT NULL DEFAULT ''`,
        `ALTER TABLE ${PG} ALTER COLUMN "score" TYPE bigint`,
        `ALTER TABLE ${PG} ALTER COLUMN "score" SET NOT NULL`,
        `CREATE UNIQUE INDEX "users_email_idx" ON ${PG} ("email")`,
        `ALTER TABLE ${PG} ADD CONSTRAINT "users_parent_id_fkey" FOREIGN KEY ("parent_id") REFERENCES "shop"."parents" ("id")`,
      ],
      [
        `Column Add email => ALTER TABLE ${PG} ADD COLUMN "email" varchar(255) NOT NULL DEFAULT ''`,
        `Column Modify score => ALTER TABLE ${PG} ALTER COLUMN "score" TYPE bigint`,
        `Column Modify score => ALTER TABLE ${PG} ALTER COLUMN "score" SET NOT NULL`,
        `Index Add users_email_idx => CREATE UNIQUE INDEX "users_email_idx" ON ${PG} ("email")`,
        'Index Remove users_by_score => DROP INDEX "users_by_score"',
        `ForeignKey Add parent_id => ALTER TABLE ${PG} ADD CONSTRAINT "users_parent_id_fkey" FOREIGN KEY ("parent_id") REFERENCES "shop"."parents" ("id")`,
      ],
    ],
    [
      "SQLite，加列、删列、删索引、建索引",
      second,
      [
        'DROP INDEX "users_by_score"',
        'ALTER TABLE "users" DROP COLUMN "note"',
        `ALTER TABLE "users" ADD COLUMN "email" TEXT NOT NULL DEFAULT ''`,
        'CREATE UNIQUE INDEX "users_score_idx" ON "users" ("score")',
      ],
      [
        `Column Add email => ALTER TABLE "users" ADD COLUMN "email" TEXT NOT NULL DEFAULT ''`,
        'Column Remove note => ALTER TABLE "users" DROP COLUMN "note"',
        'Index Add users_score_idx => CREATE UNIQUE INDEX "users_score_idx" ON "users" ("score")',
        'Index Remove users_by_score => DROP INDEX "users_by_score"',
      ],
    ],
  ];
  for (const [name, plan, script, expected] of groups) {
    // 没有做不了的改动、也不是 MySQL：交给闸门的语句就是全部语句，没有额外的话
    const same =
      JSON.stringify(plan.script) === JSON.stringify(script) &&
      JSON.stringify(outline(plan)) === JSON.stringify(expected) &&
      plan.note === undefined &&
      JSON.stringify(plan.batch) === JSON.stringify(script);
    console.log(`${same ? "✓" : "✗"} 可视化改表：浏览器预览的替身与后端钉住的样例一致（${name}）`);
    if (!same) {
      failed = true;
      console.log(
        `  替身算出来的：${JSON.stringify({ script: plan.script, outline: outline(plan), note: plan.note, batch: plan.batch }, null, 1)}\n  后端钉住的：${JSON.stringify({ script, outline: expected }, null, 1)}`,
      );
    }
  }
  // 被拒的改动：报的是同一句话、同一个错误码
  const add = (name, declaredType) => ({
    op: "add_column",
    column: { name, declaredType, nullable: true },
  });
  for (const [ops, expected] of [
    [[add("NAME", "int")], "「NAME」已经是这张表的列了"],
    [
      [{ op: "drop_column", name: "score" }],
      "索引「users_by_score」用到了「score」：要先删掉这个索引，再删这一列",
    ],
    [
      [{ op: "add_index", name: "users_by_score", unique: false, columns: ["score"] }],
      "索引名「users_by_score」已经被占用了，换一个名字",
    ],
    [
      [add("c", "int"), { op: "drop_column", name: "note" }, { op: "drop_column", name: "note" }],
      "「note」在这一批里删了两次",
    ],
    [
      [
        {
          op: "add_foreign_key",
          column: "note",
          referencesTable: "shop.parents",
          referencesColumn: "id",
        },
        { op: "drop_column", name: "note" },
      ],
      "「note」在这一批里要删：删掉的列上加不了索引和外键",
    ],
  ]) {
    for (const dialect of ["sqlite", "postgres"]) {
      let message = "";
      let code = "";
      try {
        planAlter(contextOf(dialect), ops);
      } catch (err) {
        message = err.message;
        code = err.code;
      }
      const same = code === "validation" && message.includes(expected);
      console.log(
        `${same ? "✓" : "✗"} 可视化改表：被拒的改动报的是同一句话（${dialect}，${expected}）`,
      );
      if (!same) {
        failed = true;
        console.log(`  替身报的：${code} ${message}`);
      }
    }
  }

  // ---- 对象管理（视图 / 触发器 / 函数 / 存储过程） ----
  const { buildObjectTemplate, buildObjectEditDraft, buildObjectDropSql } =
    await server.ssrLoadModule("/src/lib/mockObjects.ts");
  const checkObject = (label, actual, expected) => {
    const same = JSON.stringify(actual) === JSON.stringify(expected);
    console.log(`${same ? "✓" : "✗"} 对象管理：浏览器预览的替身与后端钉住的样例一致（${label}）`);
    if (!same) {
      failed = true;
      console.log(
        `  替身算出来的：${JSON.stringify(actual)}\n  后端钉住的：${JSON.stringify(expected)}`,
      );
    }
  };
  checkObject(
    "PostgreSQL 函数模板",
    buildObjectTemplate("postgres", "function", "public", null).sql,
    'CREATE FUNCTION "public"."new_function"(n integer)\nRETURNS integer\nLANGUAGE sql\nAS $$\n  SELECT n + 1;\n$$;',
  );
  const myViewDraft = buildObjectEditDraft(
    "mysql",
    { kind: "view", name: "shop.order_summary" },
    "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `order_summary` AS select 1",
  );
  checkObject(
    "MySQL 视图编辑草稿（自动补 OR REPLACE 与库名）",
    { canReplace: myViewDraft.canReplace, editableSql: myViewDraft.editableSql },
    {
      canReplace: true,
      editableSql:
        "CREATE OR REPLACE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `shop`.`order_summary` AS select 1",
    },
  );
  const myProcDraft = buildObjectEditDraft(
    "mysql",
    { kind: "procedure", name: "shop.refresh_totals" },
    "CREATE PROCEDURE `refresh_totals`() BEGIN SELECT 1; END",
  );
  checkObject(
    "MySQL 存储过程不可原子替换提示",
    { canReplace: myProcDraft.canReplace, notice: myProcDraft.notice },
    {
      canReplace: false,
      notice:
        "MySQL / MariaDB 的 DDL 会隐式提交，且不支持对存储过程原子执行 CREATE OR REPLACE；为避免删除后重建失败无法回滚，请复制定义后按需先删除再新建（删除前会自动保留定义快照）",
    },
  );
  const pgMvDraft = buildObjectEditDraft(
    "postgres",
    { kind: "view", name: "public.mv_daily" },
    'CREATE MATERIALIZED VIEW "public"."mv_daily" AS\nSELECT 1;',
  );
  checkObject(
    "PostgreSQL 物化视图不可原子替换提示",
    { canReplace: pgMvDraft.canReplace, notice: pgMvDraft.notice },
    {
      canReplace: false,
      notice:
        "PostgreSQL 不支持 CREATE OR REPLACE MATERIALIZED VIEW：请新建物化视图或先删除后再重建（删除前会自动保留定义快照）",
    },
  );
  checkObject(
    "SQLite 删除视图",
    buildObjectDropSql(
      "sqlite",
      { kind: "view", name: "v_recent" },
      "CREATE VIEW v_recent AS SELECT 1",
      false,
    ),
    'DROP VIEW "v_recent"',
  );
  checkObject(
    "PostgreSQL 带签名与 CASCADE 删除函数",
    buildObjectDropSql(
      "postgres",
      { kind: "function", name: "public.calc_total", signature: "a integer, b text" },
      "CREATE OR REPLACE FUNCTION public.calc_total(a integer, b text) RETURNS text LANGUAGE sql AS $$ SELECT b $$;",
      true,
    ),
    'DROP FUNCTION "public"."calc_total"(a integer, b text) CASCADE',
  );
  checkObject(
    "PostgreSQL 删除触发器（不带模式前缀 + ON 表）",
    buildObjectDropSql(
      "postgres",
      { kind: "trigger", name: "public.trg_touch", table: "public.orders" },
      "CREATE TRIGGER trg_touch AFTER INSERT ON public.orders FOR EACH ROW EXECUTE FUNCTION public.touch();",
      false,
    ),
    'DROP TRIGGER "trg_touch" ON "public"."orders"',
  );
  let sqliteFnMsg = "";
  try {
    buildObjectTemplate("sqlite", "function", null, null);
  } catch (err) {
    sqliteFnMsg = err.message;
  }
  checkObject("SQLite 拒绝存储函数模板", sqliteFnMsg, "SQLite 不支持存储函数或存储过程");

  // ---- 跨库复制与类型映射 ----
  const { buildCopyCreatePlan, mapColumnType } = await server.ssrLoadModule("/src/lib/mockCopy.ts");
  const checkCopy = (label, actual, expected) => {
    const same = JSON.stringify(actual) === JSON.stringify(expected);
    console.log(`${same ? "✓" : "✗"} 跨库复制：浏览器预览的替身与后端钉住的样例一致（${label}）`);
    if (!same) {
      failed = true;
      console.log(
        `  替身算出来的：${JSON.stringify(actual)}\n  后端钉住的：${JSON.stringify(expected)}`,
      );
    }
  };
  const copyCol = (name, declaredType, nullable, primaryKey, primaryKeyPosition) => ({
    name,
    declaredType,
    nullable,
    primaryKey,
    primaryKeyPosition,
    generated: false,
  });
  const mysqlSrc = {
    kind: "table",
    columns: [
      copyCol("id", "bigint unsigned", false, true, 1),
      copyCol("is_vip", "tinyint(1)", false, false, 0),
      copyCol("amount", "decimal(10,2)", false, false, 0),
      copyCol("extra", "json", true, false, 0),
      copyCol("created_at", "datetime", false, false, 0),
    ],
    indexes: [],
    foreignKeys: [],
    keyColumns: ["id"],
    editable: true,
    autoincrement: true,
  };
  checkCopy(
    "MySQL → PostgreSQL 建表与类型映射",
    buildCopyCreatePlan("mysql", "postgres", mysqlSrc, "public", "orders_pg").createSql,
    'CREATE TABLE "public"."orders_pg" (\n  "id" NUMERIC(20, 0) NOT NULL,\n  "is_vip" BOOLEAN NOT NULL,\n  "amount" NUMERIC(10, 2) NOT NULL,\n  "extra" JSONB,\n  "created_at" TIMESTAMP NOT NULL,\n  PRIMARY KEY ("id")\n);',
  );
  const pgSrc = {
    kind: "table",
    columns: [
      copyCol("code", "text", false, true, 1),
      copyCol("enabled", "boolean", false, false, 0),
      copyCol("uid", "uuid", false, false, 0),
      copyCol("updated_at", "timestamp with time zone", true, false, 0),
      copyCol("raw", "bytea", true, false, 0),
    ],
    indexes: [],
    foreignKeys: [],
    keyColumns: ["code"],
    editable: true,
    autoincrement: false,
  };
  checkCopy(
    "PostgreSQL → MySQL 主键 TEXT 与 TIMESTAMPTZ 映射",
    buildCopyCreatePlan("postgres", "mysql", pgSrc, "shop", "items_mysql").createSql,
    "CREATE TABLE `shop`.`items_mysql` (\n  `code` VARCHAR(255) NOT NULL,\n  `enabled` TINYINT(1) NOT NULL,\n  `uid` CHAR(36) NOT NULL,\n  `updated_at` VARCHAR(64),\n  `raw` LONGBLOB,\n  PRIMARY KEY (`code`)\n);",
  );
  checkCopy(
    "PostgreSQL → SQLite 映射（含 BLOB 与 TEXT）",
    buildCopyCreatePlan("postgres", "sqlite", pgSrc, null, "items_sqlite").createSql,
    'CREATE TABLE "items_sqlite" (\n  "code" TEXT NOT NULL,\n  "enabled" INTEGER NOT NULL,\n  "uid" TEXT NOT NULL,\n  "updated_at" TEXT,\n  "raw" BLOB,\n  PRIMARY KEY ("code")\n);',
  );
  let copyErr1 = "";
  try {
    buildCopyCreatePlan("postgres", "sqlite", pgSrc, "main", "items_sqlite");
  } catch (err) {
    copyErr1 = err.message;
  }
  checkCopy("SQLite 指定模式被拒文案", copyErr1, "SQLite 不支持指定模式名「main」，请留空");
  let copyErr2 = "";
  try {
    buildCopyCreatePlan("sqlite", "postgres", pgSrc, "pg_catalog", "x");
  } catch (err) {
    copyErr2 = err.message;
  }
  checkCopy("PostgreSQL 系统模式被拒文案", copyErr2, "不能向系统模式 / 系统库「pg_catalog」建表");
  let copyErr3 = "";
  try {
    buildCopyCreatePlan("sqlite", "postgres", pgSrc, "pg_temp", "x");
  } catch (err) {
    copyErr3 = err.message;
  }
  checkCopy("PostgreSQL pg_temp 别名被拒文案", copyErr3, "不能向系统模式 / 系统库「pg_temp」建表");
  let copyErr4 = "";
  try {
    buildCopyCreatePlan("sqlite", "postgres", pgSrc, "org.app", "x");
  } catch (err) {
    copyErr4 = err.message;
  }
  checkCopy("模式名含点号被拒文案", copyErr4, "目标模式 / 库名不能包含点号（.）");
  checkCopy(
    "PG BIT(8) → MySQL 与 MySQL BIT(64) → PG 区分映射",
    [
      mapColumnType("postgres", "mysql", "bit(8)", false).targetType,
      mapColumnType("mysql", "postgres", "bit(64)", false).targetType,
    ],
    ["VARCHAR(8)", "NUMERIC(20, 0)"],
  );

  // ---- 外部备份入口 ----
  const { buildBackupPreviewPlan } = await server.ssrLoadModule("/src/lib/mockBackup.ts");
  const checkBackup = (label, actual, expected) => {
    const same = JSON.stringify(actual) === JSON.stringify(expected);
    console.log(`${same ? "✓" : "✗"} 外部备份：浏览器预览的替身与后端钉住的样例一致（${label}）`);
    if (!same) {
      failed = true;
      console.log(
        `  替身算出来的：${JSON.stringify(actual)}\n  后端钉住的：${JSON.stringify(expected)}`,
      );
    }
  };
  const pgBackupCfg = {
    id: "pg1",
    name: "PG 主库",
    favorite: false,
    readOnly: true,
    kind: "postgres",
    host: "db.internal",
    port: 5432,
    user: "readonly_app",
    database: "shop",
    ssl: { mode: "preferred" },
    createdAt: 0,
  };
  const myBackupCfg = {
    id: "my1",
    name: "MySQL 主库",
    favorite: false,
    readOnly: false,
    kind: "mysql",
    host: "mysql.internal",
    port: 3306,
    user: "backup_user",
    database: "shop",
    ssl: { mode: "preferred" },
    createdAt: 0,
  };
  const sqBackupCfg = {
    id: "sq1",
    name: "SQLite",
    favorite: false,
    readOnly: true,
    kind: "sqlite",
    path: "/Users/demo/my db.sqlite",
    createdAt: 0,
  };
  const baseBackupReq = (connectionId, engine, format) => ({
    connectionId,
    engine,
    format,
    content: "both",
    schemas: [],
    tables: [],
    noOwner: true,
    singleTransaction: true,
    includeRoutines: true,
    outputPath: "/tmp/out.sql",
    overwrite: false,
  });
  checkBackup(
    "PostgreSQL pg_dump 自定义归档命令预览",
    buildBackupPreviewPlan(
      pgBackupCfg,
      "shop",
      { ...baseBackupReq("pg1", "pg_dump", "pg_custom"), schemas: ["public"] },
      "/opt/homebrew/opt/libpq/bin/pg_dump",
      "/tmp/shop.dump",
    ).commandPreview,
    `PGSSLMODE=prefer /opt/homebrew/opt/libpq/bin/pg_dump --host=db.internal --port=5432 --username=readonly_app --format=custom --no-owner --no-privileges '--schema="public"' --dbname=shop --file=/tmp/shop.dump`,
  );
  checkBackup(
    "MySQL mysqldump SQL 备份命令预览",
    buildBackupPreviewPlan(
      myBackupCfg,
      "shop",
      baseBackupReq("my1", "mysqldump", "sql"),
      "/opt/homebrew/bin/mysqldump",
      "/tmp/shop.sql",
    ).commandPreview,
    "/opt/homebrew/bin/mysqldump --protocol=TCP --host=mysql.internal --port=3306 --user=backup_user --default-character-set=utf8mb4 --hex-blob --single-transaction --routines --triggers --ssl-mode=PREFERRED --result-file=/tmp/shop.sql -- shop",
  );
  checkBackup(
    "SQLite sqlite3 命令行预览",
    buildBackupPreviewPlan(
      sqBackupCfg,
      null,
      baseBackupReq("sq1", "sqlite_cli", "sql"),
      "/usr/bin/sqlite3",
      "/tmp/out.sql",
    ).commandPreview,
    "/usr/bin/sqlite3 -readonly '/Users/demo/my db.sqlite' .dump > /tmp/out.sql",
  );
  let backupErr1 = "";
  try {
    buildBackupPreviewPlan(
      pgBackupCfg,
      "shop",
      { ...baseBackupReq("pg1", "pg_dump", "sql"), tables: ["--file=/etc/passwd"] },
      null,
      "/tmp/a.sql",
    );
  } catch (err) {
    backupErr1 = err.message;
  }
  checkBackup("参数注入被拒文案", backupErr1, "表名「--file=/etc/passwd」不能以短横线（-）开头");
  let backupErr2 = "";
  try {
    buildBackupPreviewPlan(
      pgBackupCfg,
      "shop",
      { ...baseBackupReq("pg1", "pg_dump", "sql"), schemas: ["pg_catalog"] },
      null,
      "/tmp/a.sql",
    );
  } catch (err) {
    backupErr2 = err.message;
  }
  checkBackup("系统模式被拒文案", backupErr2, "不支持备份系统模式「pg_catalog」");
  let backupErr3 = "";
  try {
    buildBackupPreviewPlan(
      pgBackupCfg,
      "shop",
      {
        ...baseBackupReq("pg1", "pg_dump", "sql"),
        database: "host=evil.example sslmode=disable dbname=x",
      },
      null,
      "/tmp/a.sql",
    );
  } catch (err) {
    backupErr3 = err.message;
  }
  checkBackup(
    "PG --dbname 连接串注入被拒文案",
    backupErr3,
    "PostgreSQL 数据库名不能包含等号、空白字符或连接串前缀（postgres:// / postgresql://）",
  );
  let backupErr4 = "";
  try {
    buildBackupPreviewPlan(
      pgBackupCfg,
      "shop",
      { ...baseBackupReq("pg1", "pg_dump", "sql"), tables: ["pg_catalog.pg_class"] },
      null,
      "/tmp/a.sql",
    );
  } catch (err) {
    backupErr4 = err.message;
  }
  checkBackup("PG 系统表被拒文案", backupErr4, "不支持备份系统模式「pg_catalog」中的表");
  checkBackup(
    "PG CustomCa 预览包含 PGSSLROOTCERT",
    buildBackupPreviewPlan(
      { ...pgBackupCfg, ssl: { mode: "custom_ca", caFile: "/etc/ssl/custom-ca.pem" } },
      "shop",
      baseBackupReq("pg1", "pg_dump", "sql"),
      "/opt/homebrew/opt/libpq/bin/pg_dump",
      "/tmp/shop.sql",
    ).commandPreview.startsWith("PGSSLMODE=verify-full PGSSLROOTCERT=/etc/ssl/custom-ca.pem "),
    true,
  );
  checkBackup(
    "SQLite 内置热备 SQL 单引号转义预览",
    buildBackupPreviewPlan(
      sqBackupCfg,
      null,
      baseBackupReq("sq1", "sqlite_builtin", "sqlite_db"),
      null,
      "/tmp/it's.db",
    ).commandPreview,
    "-- 内置 SQLite 在线热备（只读打开源库）\nVACUUM INTO '/tmp/it''s.db';",
  );

  // ---- 导出向导补充（XLSX / NDJSON / 整表导出） ----
  const {
    parseExportDelimiter,
    resolveSelectedColumns,
    sanitizeSheetName,
    fitsExcelNumber,
    renderMockExport,
  } = await server.ssrLoadModule("/src/lib/mockExport.ts");
  const checkExport = (label, actual, expected) => {
    const same = JSON.stringify(actual) === JSON.stringify(expected);
    console.log(`${same ? "✓" : "✗"} 导出补充：浏览器预览的替身与后端钉住的样例一致（${label}）`);
    if (!same) {
      failed = true;
      console.log(
        `  替身算出来的：${JSON.stringify(actual)}\n  后端钉住的：${JSON.stringify(expected)}`,
      );
    }
  };
  let expErr1 = "";
  try {
    parseExportDelimiter("x");
  } catch (err) {
    expErr1 = err.message;
  }
  checkExport(
    "非法 CSV 分隔符被拒文案",
    expErr1,
    "不支持的 CSV 分隔符「x」，仅支持逗号（,）、制表符（Tab）、分号（;）或竖线（|）",
  );
  let expErr2 = "";
  try {
    resolveSelectedColumns(["id", "name"], ["id", "id"]);
  } catch (err) {
    expErr2 = err.message;
  }
  checkExport("重复导出列被拒文案", expErr2, "导出列清单里重复选择了列「id」");
  let expErr3 = "";
  try {
    resolveSelectedColumns(["id", "name"], ["missing"]);
  } catch (err) {
    expErr3 = err.message;
  }
  checkExport("不存在的导出列被拒文案", expErr3, "表中不存在要导出的列「missing」");
  checkExport(
    "XLSX 工作表名清理与 15 位 / 非规格化 / 指数零数值精度边界",
    [
      sanitizeSheetName("History"),
      sanitizeSheetName("'a:b\\c/d?e*f[g]h'"),
      sanitizeSheetName("' ' 'a' ' '"),
      sanitizeSheetName("ok\uFFFE\uFFFF"),
      fitsExcelNumber("123456789012345"),
      fitsExcelNumber("1234567890123456"),
      fitsExcelNumber("1e-320"),
      fitsExcelNumber("0e9999999999"),
    ],
    ["Sheet1", "abcdefgh", "a", "ok", true, false, false, false],
  );
  checkExport(
    "NDJSON 数值保精度与 +1 / 007 按字符串写出",
    renderMockExport(
      "ndjson",
      ["a", "b", "big"],
      [
        [
          { kind: "int", value: "+1" },
          { kind: "int", value: "007" },
          { kind: "int", value: "12345678901234567890" },
        ],
      ],
      { dialect: "sqlite", includeHeader: true, delimiter: "," },
    ).text,
    '{"a":"+1","b":"007","big":12345678901234567890}\n',
  );
  checkExport(
    "SQL 导出 Bytes 含单引号注入回退转义字符串",
    renderMockExport(
      "sql",
      ["id", "raw"],
      [
        [
          { kind: "int", value: "+1" },
          { kind: "bytes", value: "'); DROP TABLE users; --" },
        ],
      ],
      { dialect: "postgres", table: "public.t", includeHeader: true, delimiter: "," },
    ).text,
    `-- 由 DBHarbor 导出：1 行，2 列\nINSERT INTO "public"."t" ("id", "raw") VALUES ('+1', '''); DROP TABLE users; --');\n`,
  );
  checkExport(
    "CSV 无表头空结果输出空串",
    renderMockExport("csv", ["id"], [], { dialect: "sqlite", includeHeader: false, delimiter: "," })
      .text,
    "",
  );

  // ---- Redis 数据源（与 src-tauri/src/drivers/redis/policy.rs::parity_samples_are_shared_with_the_browser_preview 逐字核对）----
  const { parseRedisCommandLine, classifyRedisCommand } =
    await server.ssrLoadModule("/src/lib/mockRedis.ts");
  const checkRedis = (label, actual, expected) => {
    const same = JSON.stringify(actual) === JSON.stringify(expected);
    console.log(`${same ? "✓" : "✗"} Redis：浏览器预览的替身与后端钉住的样例一致（${label}）`);
    if (!same) {
      failed = true;
      console.log(
        `  替身算出来的：${JSON.stringify(actual)}\n  后端钉住的：${JSON.stringify(expected)}`,
      );
    }
  };
  checkRedis("KEYS 拦截提示", classifyRedisCommand(parseRedisCommandLine("KEYS *")), {
    kind: "blocked",
    reason:
      "`KEYS` 会全量扫描并阻塞 Redis 服务，已禁止在控制台直接执行；请使用左侧键浏览器（基于 `SCAN`）或执行 `SCAN 0 MATCH 模式 COUNT 100`",
  });
  checkRedis("SELECT 拦截提示", classifyRedisCommand(parseRedisCommandLine("SELECT 1")), {
    kind: "blocked",
    reason: "请使用左侧顶部的逻辑库下拉框切换数据库，避免控制台与界面显示的当前库不一致",
  });
  checkRedis(
    "CONFIG 拦截提示",
    classifyRedisCommand(parseRedisCommandLine("CONFIG GET requirepass")),
    {
      kind: "blocked",
      reason: "`CONFIG` 属于服务端运维、凭据或高危管理命令，已禁止通过控制台执行",
    },
  );
  checkRedis(
    "COPY ... DB 跨库拦截提示",
    classifyRedisCommand(parseRedisCommandLine("COPY a b DB 2")),
    {
      kind: "blocked",
      reason: "`COPY ... DB` 会跨逻辑库写入，绕过当前库保护，已禁止通过控制台执行",
    },
  );
  checkRedis(
    "EVAL 脚本拦截提示",
    classifyRedisCommand(parseRedisCommandLine('EVAL "return 1" 0')),
    {
      kind: "blocked",
      reason:
        "`EVAL` 执行服务器端脚本，可能绕过命令分级调用 FLUSHALL / KEYS / SELECT，已禁止通过控制台执行",
    },
  );
  checkRedis("未知命令默认拒绝提示", classifyRedisCommand(parseRedisCommandLine("FOOBAR 123")), {
    kind: "blocked",
    reason: "命令 `FOOBAR` 不在允许的安全清单里，已按默认拒绝原则拦截",
  });
  let redisNewlineErr = "";
  try {
    parseRedisCommandLine("GET a\nDEL b");
  } catch (err) {
    redisNewlineErr = err.message;
  }
  checkRedis(
    "换行注入分词被拒文案",
    redisNewlineErr,
    "控制台一次只能执行一条命令，请不要包含换行符",
  );
  let redisNulErr = "";
  try {
    parseRedisCommandLine('SET k "\\x00"');
  } catch (err) {
    redisNulErr = err.message;
  }
  checkRedis("空字符转义被拒文案", redisNulErr, "Redis 命令不能通过 \\x00 写入空字符");
  const delCls = classifyRedisCommand(parseRedisCommandLine("DEL session:42"));
  checkRedis(
    "单键 DEL 分级为 L2 且目标为键名",
    delCls.kind === "write"
      ? {
          level: delCls.spec.level,
          targetKey: delCls.spec.targetKey,
          reason0: delCls.spec.reasons[0],
        }
      : delCls,
    {
      level: "l2",
      targetKey: "session:42",
      reason0: "DEL 将永久删除 1 个键，且无法自动撤销",
    },
  );
  const getdelCls = classifyRedisCommand(parseRedisCommandLine("GETDEL secret"));
  checkRedis(
    "GETDEL 分级为 L2 且目标为键名",
    getdelCls.kind === "write"
      ? { level: getdelCls.spec.level, targetKey: getdelCls.spec.targetKey }
      : getdelCls,
    { level: "l2", targetKey: "secret" },
  );
  const flushCls = classifyRedisCommand(parseRedisCommandLine("FLUSHALL"));
  checkRedis(
    "FLUSHALL 分级为 L3 且短语为 FLUSHALL",
    flushCls.kind === "write"
      ? {
          level: flushCls.spec.level,
          explicitPhrase: flushCls.spec.explicitPhrase,
          reason0: flushCls.spec.reasons[0],
        }
      : flushCls,
    {
      level: "l3",
      explicitPhrase: "FLUSHALL",
      reason0: "FLUSHALL 会清空当前 Redis 实例里的全部逻辑库，且无法撤销",
    },
  );

  // ---- MongoDB 数据源（与 src-tauri/src/drivers/mongo/policy.rs::parity_samples_are_shared_with_the_browser_preview 逐字核对）----
  const { classifyMongoPipeline } = await server.ssrLoadModule("/src/lib/mockMongo.ts");
  const checkMongo = (label, actual, expected) => {
    const same = JSON.stringify(actual) === JSON.stringify(expected);
    console.log(`${same ? "✓" : "✗"} MongoDB：浏览器预览的替身与后端钉住的样例一致（${label}）`);
    if (!same) {
      failed = true;
      console.log(
        `  替身算出来的：${JSON.stringify(actual)}\n  后端钉住的：${JSON.stringify(expected)}`,
      );
    }
  };
  checkMongo(
    "$where 拦截提示",
    classifyMongoPipeline("shop", "orders", '[{"$match":{"$where":"1==1"}}]'),
    {
      kind: "blocked",
      reason: "禁止使用 `$where`：该操作符会在 MongoDB 服务端执行任意 JavaScript，已按安全策略拦截",
    },
  );
  checkMongo(
    "$currentOp 拦截提示",
    classifyMongoPipeline("shop", "orders", '[{"$currentOp":{}}]'),
    {
      kind: "blocked",
      reason: "`$currentOp` 属于服务端运维或会话诊断阶段，已按安全策略禁止执行",
    },
  );
  checkMongo(
    "未知聚合阶段默认拒绝提示",
    classifyMongoPipeline("shop", "orders", '[{"$customBad":{}}]'),
    {
      kind: "blocked",
      reason: "聚合阶段 `$customBad` 不在允许的安全白名单内，已按默认拒绝原则拦截",
    },
  );
  checkMongo(
    "非末尾 $out 拦截提示",
    classifyMongoPipeline("shop", "orders", '[{"$out":"a"},{"$limit":1}]'),
    {
      kind: "blocked",
      reason: "写入阶段 `$out` 只能出现在聚合管道的最后一个阶段",
    },
  );
  checkMongo(
    "系统库写入拦截提示",
    classifyMongoPipeline("shop", "orders", '[{"$out":{"db":"admin","coll":"x"}}]'),
    {
      kind: "blocked",
      reason: "不能修改或删除 MongoDB 系统库「admin」中的数据或集合",
    },
  );
  checkMongo(
    "$unionWith 偷读 system.* 拦截提示",
    classifyMongoPipeline("admin", "orders", '[{"$unionWith":"system.users"}]'),
    {
      kind: "blocked",
      reason: "不允许操作 MongoDB 内部系统集合（system.*）",
    },
  );
  checkMongo(
    "非字符串 $out.db 拦截提示",
    classifyMongoPipeline("shop", "orders", '[{"$out":{"db":{"$symbol":"admin"},"coll":"x"}}]'),
    {
      kind: "blocked",
      reason: "`$out.db` 字段必须是字符串",
    },
  );
  const outCls = classifyMongoPipeline("shop", "orders", '[{"$match":{}},{"$out":"orders_copy"}]');
  checkMongo(
    "$out 分级为 L2 且目标为同库集合",
    outCls.kind === "write"
      ? {
          level: outCls.spec.level,
          target: outCls.spec.target,
          reason0: outCls.spec.reasons[0],
        }
      : outCls,
    {
      level: "l2",
      target: "shop.orders_copy",
      reason0: "聚合管道末尾包含写入阶段 `$out`，会将结果写入集合「shop.orders_copy」",
    },
  );
  const mergeCls = classifyMongoPipeline(
    "shop",
    "orders",
    '[{"$merge":{"into":{"db":"report","coll":"summary"}}}]',
  );
  checkMongo(
    "跨库 $merge 要求确认目标库名",
    mergeCls.kind === "write"
      ? {
          level: mergeCls.spec.level,
          explicitPhrase: mergeCls.spec.explicitPhrase,
          target: mergeCls.spec.target,
        }
      : mergeCls,
    {
      level: "l2",
      explicitPhrase: "report",
      target: "report.summary",
    },
  );

  // ---- SQL Server 数据源（与 src-tauri/src/drivers/mssql/fixture.rs 逐字核对）----
  const checkMssql = (label, actual, expected) => {
    const same = JSON.stringify(actual) === JSON.stringify(expected);
    console.log(`${same ? "✓" : "✗"} SQL Server：浏览器预览的替身与后端钉住的样例一致（${label}）`);
    if (!same) {
      failed = true;
      console.log(
        `  替身算出来的：${JSON.stringify(actual)}\n  后端钉住的：${JSON.stringify(expected)}`,
      );
    }
  };
  const mssqlPlan = planAlter(
    {
      dialect: "mssql",
      structure: {
        kind: "table",
        columns: [
          {
            name: "id",
            declaredType: "INT",
            nullable: false,
            primaryKey: true,
            primaryKeyPosition: 1,
            generated: false,
          },
          {
            name: "name",
            declaredType: "NVARCHAR(50)",
            nullable: false,
            primaryKey: false,
            primaryKeyPosition: 0,
            generated: false,
          },
        ],
        indexes: [{ name: "idx_name", unique: false, origin: "c", columns: ["name"] }],
        foreignKeys: [],
        keyColumns: ["id"],
        editable: true,
        autoincrement: true,
      },
      table: "[dbo].[users]",
      shortTable: "users",
      taken: [],
      catalog: [],
    },
    [
      { op: "drop_index", name: "idx_name" },
      {
        op: "add_column",
        column: { name: "bio", declaredType: "NVARCHAR(200)", nullable: true },
      },
      { op: "modify_column", name: "name", declaredType: "NVARCHAR(120)", nullable: true },
    ],
  );
  checkMssql("改表脚本（DROP INDEX ON / ADD / ALTER COLUMN）", mssqlPlan.script, [
    "DROP INDEX [idx_name] ON [dbo].[users]",
    "ALTER TABLE [dbo].[users] ADD [bio] NVARCHAR(200)",
    "ALTER TABLE [dbo].[users] ALTER COLUMN [name] NVARCHAR(120) NULL",
  ]);
  const mssqlTpl = buildObjectTemplate("mssql", "procedure", "dbo", "dbo.users");
  const mssqlDraft = buildObjectEditDraft(
    "mssql",
    { kind: "procedure", name: "dbo.new_procedure" },
    mssqlTpl.sql,
  );
  checkMssql(
    "对象管理存储过程模板与 CREATE OR ALTER 草稿",
    {
      canReplace: mssqlDraft.canReplace,
      startsWithOrAlter: mssqlDraft.editableSql.startsWith("CREATE OR ALTER "),
      dropSql: buildObjectDropSql(
        "mssql",
        { kind: "procedure", name: "dbo.new_procedure" },
        "",
        false,
      ),
    },
    {
      canReplace: true,
      startsWithOrAlter: true,
      dropSql: "DROP PROCEDURE [dbo].[new_procedure]",
    },
  );
  checkMssql(
    "跨库类型映射（PG ↔ MSSQL）",
    [
      mapColumnType("postgres", "mssql", "boolean", false).targetType,
      mapColumnType("postgres", "mssql", "uuid", false).targetType,
      mapColumnType("postgres", "mssql", "bytea", false).targetType,
      mapColumnType("postgres", "mssql", "text", true).targetType,
      mapColumnType("mssql", "postgres", "uniqueidentifier", false).targetType,
      mapColumnType("mssql", "postgres", "bit", false).targetType,
    ],
    ["BIT", "UNIQUEIDENTIFIER", "VARBINARY(MAX)", "NVARCHAR(255)", "UUID", "BOOLEAN"],
  );
  const mssqlCopyPlan = buildCopyCreatePlan(
    "postgres",
    "mssql",
    {
      kind: "table",
      columns: [
        {
          name: "id",
          declaredType: "INT",
          nullable: false,
          primaryKey: true,
          primaryKeyPosition: 1,
          generated: false,
        },
        {
          name: "name",
          declaredType: "TEXT",
          nullable: true,
          primaryKey: false,
          primaryKeyPosition: 0,
          generated: false,
        },
      ],
      indexes: [],
      foreignKeys: [],
      keyColumns: ["id"],
      editable: true,
      autoincrement: false,
    },
    "dbo",
    "users_copy",
  );
  checkMssql(
    "跨库建表 DDL（方括号与 NVARCHAR(MAX)）",
    mssqlCopyPlan.createSql,
    "CREATE TABLE [dbo].[users_copy] (\n  [id] INT NOT NULL,\n  [name] NVARCHAR(MAX),\n  PRIMARY KEY ([id])\n);",
  );
  checkMssql(
    "SQL 导出（N'...' 与 0x...）",
    renderMockExport(
      "sql",
      ["title", "raw", "ok"],
      [
        [
          { kind: "text", value: "你好'世界" },
          { kind: "bytes", value: "deadbeef" },
          { kind: "bool", value: "true" },
        ],
      ],
      { dialect: "mssql", table: "dbo.items", includeHeader: true, delimiter: "," },
    ).text,
    "-- 由 DBHarbor 导出：1 行，3 列\nINSERT INTO [dbo].[items] ([title], [raw], [ok]) VALUES (N'你好''世界', 0xdeadbeef, 1);\n",
  );
  let mssqlBackupErr = "";
  try {
    buildBackupPreviewPlan(
      {
        id: "m1",
        name: "MSSQL",
        kind: "mssql",
        host: "127.0.0.1",
        port: 1433,
        user: "sa",
        database: "dbharbor",
        ssl: { mode: "disabled" },
        favorite: false,
        readOnly: false,
        createdAt: 0,
      },
      "dbharbor",
      {
        connectionId: "m1",
        engine: "pg_dump",
        format: "sql",
        content: "both",
        schemas: [],
        tables: [],
        noOwner: true,
        singleTransaction: true,
        includeRoutines: true,
        outputPath: "/tmp/out.sql",
        overwrite: false,
      },
      null,
      "/tmp/out.sql",
    );
  } catch (err) {
    mssqlBackupErr = err.message;
  }
  checkMssql(
    "外部备份拒绝 SQL Server 提示",
    mssqlBackupErr,
    "SQL Server 暂不支持通过外部命令行导出本地备份文件（请使用 T-SQL BACKUP DATABASE 或 sqlcmd / Azure Data Studio）",
  );
} finally {
  await server.close();
}
process.exit(failed ? 1 : 0);
