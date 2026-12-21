/**
 * 前后端共享的数据传输对象。
 * 每个类型都与 Rust 端对应结构的序列化形状（camelCase）一一对应，注释里标了出处。
 * 数值类单元格一律用字符串承载（见 DbCell），不要在界面层把它们当成 number。
 */

/** 与 Rust 端 commands::app::AppInfo 的序列化形状（camelCase）一一对应。 */
export interface AppInfo {
  name: string;
  version: string;
  os: string;
  arch: string;
  appDataDir: string;
  uptimeSecs: number;
}

// ---------------------------------------------------------------------------
// 连接（Rust: vault::config / drivers::endpoint）
// ---------------------------------------------------------------------------

/**
 * 连接的种类。服务型数据库（MySQL、PostgreSQL）的目标设置平铺在连接配置里
 * （对应 Rust 的 `#[serde(flatten)]`），先按 `kind` 收窄再取字段。
 */
export type ConnectionKind = "sqlite" | "mysql" | "postgres" | "mssql" | "redis" | "mongo";
export type ServerKind = Exclude<ConnectionKind, "sqlite">;
export type SqlConnectionKind = "sqlite" | "mysql" | "postgres" | "mssql";

export function isSqlKind(kind: ConnectionKind | undefined): kind is SqlConnectionKind {
  return kind === "sqlite" || kind === "mysql" || kind === "postgres" || kind === "mssql";
}

/** drivers::endpoint::SslMode */
export type SslMode = "disabled" | "preferred" | "required" | "custom_ca";

/** drivers::endpoint::SslSettings */
export interface SslSettings {
  mode: SslMode;
  /** "自定义 CA"模式下 PEM 文件的位置（绝对路径）。 */
  caFile?: string;
}

/** drivers::endpoint::SshAuth：密码认证，或私钥（文件路径；口令只进钥匙串）。 */
export type SshAuth = "password" | { private_key: { file: string } };

/** drivers::endpoint::SshHop：一台 SSH 服务器（一跳）。 */
export interface SshHop {
  host: string;
  port: number;
  user: string;
  auth: SshAuth;
  /** 服务器主机密钥的 SHA256 指纹（`SHA256:…`），对不上就不连。 */
  hostKey: string;
  /** 到这一台之前还要经过的跳板机（最多一层）。 */
  jump?: SshHop;
}

/** SQLite 数据库文件。 */
export interface SqliteTarget {
  kind: "sqlite";
  path: string;
}

/** drivers::endpoint::ServerTarget：MySQL / PostgreSQL 的连接设置。 */
export interface ServerTarget {
  kind: ServerKind;
  host: string;
  port: number;
  user: string;
  /** 要打开的数据库；留空时 PostgreSQL 用用户的默认库，MySQL 不选库。 */
  database: string;
  /** MongoDB 认证数据库（authSource，默认 admin）。仅 `kind === "mongo"` 使用。 */
  authSource?: string;
  ssl: SslSettings;
  /** 经 SSH 隧道连接时，`host` / `port` 是数据库在最后一台 SSH 服务器看来的地址。 */
  ssh?: SshHop;
}

export type ConnectionTarget = SqliteTarget | ServerTarget;

interface ConnectionSettings {
  id?: string;
  name: string;
  color?: string;
  favorite: boolean;
  /** 只读连接：以只读方式打开，界面上不提供任何写入口，后端也会拒绝。 */
  readOnly: boolean;
}

/** vault::config::ConnectionConfig */
export type ConnectionConfig = ConnectionTarget &
  Omit<ConnectionSettings, "id"> & {
    id: string;
    /** 创建时间（Unix 毫秒）。 */
    createdAt: number;
  };

/** vault::connections::ConnectionInput：新建 / 编辑表单提交的内容。省略 `id` 表示新建。 */
export type ConnectionInput = ConnectionTarget & ConnectionSettings;

/** 每种连接的默认端口。 */
export const DEFAULT_PORT: Readonly<Record<ServerKind, number>> = {
  mysql: 3306,
  postgres: 5432,
  mssql: 1433,
  redis: 6379,
  mongo: 27017,
};

/**
 * 表单里这次填写的凭据（vault::secrets::ConnectionSecrets）。
 * 每一项三态：缺省 = 不改动已存的，`null` = 清除，字符串 = 写入钥匙串。它们只走 IPC，不进配置文件。
 */
export type SecretChange = string | null;
export interface ConnectionSecrets {
  password?: SecretChange;
  sshPassword?: SecretChange;
  sshKeyPassphrase?: SecretChange;
  jumpPassword?: SecretChange;
  jumpKeyPassphrase?: SecretChange;
}

/** vault::connections::ConnectionStatus */
export interface ConnectionStatus {
  metadataCache?: boolean;
  engine: string;
  readOnly: boolean;
}

export type MetadataPreview =
  { kind: "objects"; data: DbObject[] } | { kind: "diagram"; data: ErDiagram };

export interface MetadataUsage {
  enabled: boolean;
  entries: number;
  bytes: number;
}

/** vault::connections::TestReport */
export interface TestReport {
  engine: string;
  tables: number;
  views: number;
  /** Redis 连接当前逻辑库的键总数。 */
  keys?: number;
  /** MongoDB 连接当前库的集合总数。 */
  collections?: number;
}

// ---------------------------------------------------------------------------
// 对象与结构（Rust: drivers::value）
// ---------------------------------------------------------------------------

export type DbObjectType = "table" | "view" | "index" | "trigger" | "function" | "procedure";

/** drivers::value::DbObject。索引和触发器通过 `table` 挂在所属的表下面；PG 函数 / 存储过程通过 `signature` 区分重载。 */
export interface DbObject {
  kind: DbObjectType;
  name: string;
  table?: string;
  signature?: string;
}

/** objects::ManagedKind：对象管理支持的四类可编程对象。 */
export type ManagedKind = "view" | "trigger" | "function" | "procedure";

/** objects::ObjectTemplate：新建对象对话框的 SQL 模板。 */
export interface ObjectTemplate {
  kind: ManagedKind;
  sql: string;
  note?: string;
}

/** objects::ObjectEditDraft：编辑对象定义对话框的初始草稿。 */
export interface ObjectEditDraft {
  object: DbObject;
  currentDdl: string;
  editableSql: string;
  canReplace: boolean;
  notice?: string;
}

/** drivers::value::TableColumn */
export interface TableColumn {
  name: string;
  declaredType: string;
  nullable: boolean;
  primaryKey: boolean;
  /** 在复合主键里的序号（从 1 开始）；不是主键时为 0。 */
  primaryKeyPosition: number;
  /** `DEFAULT` 后面的原文。 */
  defaultValue?: string;
  /** 生成列：能看，不能写。 */
  generated: boolean;
  /** 类型、可空、默认值之外还带着什么（只有 MySQL / MariaDB 有）。 */
  extras?: ColumnExtras;
}

/** drivers::value::ColumnExtras：MySQL / MariaDB 的一列另外带着的东西。改它的类型要把整列的定义重写一遍，
 *  这些写不全的会跟着丢——带着它们的列，可视化改表不动它。 */
export interface ColumnExtras {
  autoIncrement: boolean;
  /** `ON UPDATE CURRENT_TIMESTAMP`。 */
  onUpdate: boolean;
  /** 默认值是表达式或 `CURRENT_TIMESTAMP`。 */
  defaultGenerated: boolean;
  /** 有注释。 */
  comment: boolean;
  /** 自己的排序规则（与表的不同）。 */
  collation?: string;
}

/** drivers::value::TableIndex */
export interface TableIndex {
  name: string;
  unique: boolean;
  /** `c` 手动建的索引；`u` 来自 UNIQUE 约束；`pk` 来自主键约束。 */
  origin: string;
  columns: (string | null)[];
}

/** drivers::value::ForeignKey */
export interface ForeignKey {
  column: string;
  referencesTable: string;
  referencesColumn?: string;
}

/** drivers::value::TableStructure */
export interface TableStructure {
  kind: "table" | "view";
  columns: TableColumn[];
  indexes: TableIndex[];
  foreignKeys: ForeignKey[];
  /** 定位一行所用的列。缺省表示无法唯一定位行（例如视图），因此不可编辑。 */
  keyColumns?: string[];
  /** 当前连接上是否允许在这个对象上做网格编辑。 */
  editable: boolean;
  autoincrement: boolean;
}

// ---------------------------------------------------------------------------
// 值与查询（Rust: drivers::value）
// ---------------------------------------------------------------------------

/**
 * 单元格的类型。服务型数据库还有精确小数、布尔、日期时间、JSON、UUID、区间、数组；
 * 后几种在线上就是数据库给出的规范文本，原样回传即可。
 */
export type CellKind =
  | "null"
  | "bool"
  | "int"
  | "uint"
  | "float"
  | "numeric"
  | "text"
  | "bytes"
  | "json"
  | "uuid"
  | "date"
  | "time"
  | "datetime"
  | "interval"
  | "array";

/**
 * 单元格在线上的表示。数值也用字符串：i64 超过 2^53 时 JS 的 Number 会丢精度。
 * 把它当作不透明的值原样回传；只有 `kind` 需要理解（决定怎么渲染和编辑）。
 */
export interface DbCell {
  kind: CellKind;
  value?: string;
}

/** drivers::value::ColumnMeta */
export interface ColumnMeta {
  name: string;
  declaredType: string;
  nullable: boolean;
  primaryKey: boolean;
  /** 这一列非空值在线上使用的类型。新增行、清空后重填时按它决定值的类型。 */
  cellKind: CellKind;
}

/** drivers::value::GridRow：`cells` 与 `columns` 一一对应，`key` 用于定位这一行。 */
export interface GridRow {
  key: DbCell[];
  cells: DbCell[];
}

/** drivers::value::SortSpec */
export interface SortSpec {
  column: string;
  desc: boolean;
}

export type FilterOp = "contains" | "equals" | "is_null" | "is_not_null";

/** drivers::value::ColumnFilter */
export interface ColumnFilter {
  column: string;
  op: FilterOp;
  value: string;
}

/**
 * 游标：边界行在各个排序列上的取值。由 ResultSet 给出，前端当作不透明的值原样回传。
 * `after` 表示从这一行之后继续（向后翻页），`before` 表示取这一行之前的一页（向前翻页）。
 */
export type PageCursor = { after: DbCell[] } | { before: DbCell[] };

/** drivers::value::TableQuery。带 `cursor` 时忽略 `offset`（大表顺序翻页用游标，跳页用偏移量）。 */
export interface TableQuery {
  table: string;
  offset: number;
  limit: number;
  sort: SortSpec[];
  filters: ColumnFilter[];
  cursor?: PageCursor;
  skipCount?: boolean;
}

/** drivers::value::ResultSet */
export interface ResultSet {
  totalExact?: boolean;
  columns: ColumnMeta[];
  keyColumns: string[];
  rows: GridRow[];
  total: number;
  offset: number;
  limit: number;
  /** 后面还有行时给出下一页的游标；已经是最后一页时缺省。 */
  nextCursor?: PageCursor;
  /** 前面还有行时给出上一页的游标；已经是第一页时缺省。 */
  prevCursor?: PageCursor;
}

// ---------------------------------------------------------------------------
// 网格编辑（Rust: drivers::value）
// ---------------------------------------------------------------------------

/**
 * 一次网格编辑的提交内容（drivers::value::TableChangeset）。
 * 这里只描述"改哪一行、哪一列、改成什么"，不含 SQL 文本——语句由后端生成并绑定参数。
 */
export interface CellUpdate {
  column: string;
  value: DbCell;
}

export interface RowUpdate {
  key: DbCell[];
  set: CellUpdate[];
}

export interface RowInsert {
  /** 只包含用户填了值的列；没填的列不写进 INSERT，让默认值生效。 */
  values: CellUpdate[];
}

export interface RowDelete {
  key: DbCell[];
}

export interface TableChangeset {
  table: string;
  updates: RowUpdate[];
  inserts: RowInsert[];
  deletes: RowDelete[];
}

export type StatementKind = "update" | "insert" | "delete";

// ---------------------------------------------------------------------------
// 安全闸门（Rust: sql / safety）。所有写入都走"提议 → 确认 → 执行"。
// ---------------------------------------------------------------------------

/** sql::Level：风险等级，只升不降。 */
export type SafetyLevel = "l0" | "l1" | "l2" | "l3";

/** safety::audit::Source：写操作的来源。 */
export type WriteSource =
  | "grid_edit"
  | "editor"
  | "ai"
  | "import"
  | "generate"
  | "undo"
  | "restore"
  | "schema"
  | "object"
  | "copy"
  | "redis"
  | "mongo";

/** safety::audit::Status：一次写操作的状态。 */
export type ChangeStatus = "prepared" | "committed" | "failed" | "unknown" | "undone";

/** safety::service::Confirmation：执行前要做的确认。 */
export type Confirmation = "none" | "table_name" | "database_name";

/** safety::service::Proposal：等待用户确认的一次写操作。卡片上的每一项都来自这里。 */
export interface Proposal {
  id: string;
  connectionId: string;
  source: WriteSource;
  level: SafetyLevel;
  /** 这条连接当前打开的数据库：L3 要输入的就是它。 */
  databaseName: string;
  /** 给人看的 SQL（凭据已脱敏），与将要执行的语句一一对应。 */
  statements: string[];
  /** 为什么是这个等级。 */
  reasons: string[];
  /** 涉及的表：目标表，加上要留整表快照的表。 */
  tables: string[];
  target: string | null;
  estimatedRows: number;
  /** 执行前会做什么保护。 */
  protections: string[];
  confirmation: Confirmation;
  /** 后端实际要求的确认短语（L2 表名 / L3 库名；不需要输入时缺省）。 */
  confirmationPhrase?: string;
  /** 执行后能不能一键撤销。 */
  undoable: boolean;
  blacklisted: string[];
  /** Unix 毫秒。过了这个时间还没确认，需要重新发起。 */
  expiresAt: number;
}

/** safety::audit::ExecutedStatement */
export interface ExecutedStatement {
  sql: string;
  affected: number;
}

/** safety::service::ExecutionReport */
export interface ExecutionReport {
  changeId: string;
  statements: number;
  rowsAffected: number;
  undoable: boolean;
  snapshots: string[];
  /** Redis 等非 SQL 数据源执行完成后的输出文本。 */
  output?: string;
}

/** drivers::guard::RawColumn */
export interface RawColumn {
  name: string;
  /** 数据库报告的列类型；表达式列可能为空。 */
  declaredType?: string;
}

/** drivers::guard::RawRows：一条只读语句的结果，已经按行数上限截断。 */
export interface RawRows {
  columns: RawColumn[];
  rows: DbCell[][];
  truncated: boolean;
}

/** safety::service::SqlOutcome：只读的直接给出结果，要写的给出等待确认的提议。 */
export type SqlOutcome =
  { kind: "results"; results: RawRows[] } | { kind: "proposal"; proposal: Proposal };

/** safety::service::Acknowledgment：用户确认时输入的内容。 */
export interface Acknowledgment {
  phrase?: string | null;
}

/** safety::audit::RowRecord */
export interface RowRecord {
  key: DbCell[];
  cells: DbCell[];
}

/** safety::audit::ImageSet：一张表的写前 / 写后镜像。 */
export interface ImageSet {
  table: string;
  columns: string[];
  kind: StatementKind;
  before: RowRecord[];
  after: RowRecord[];
}

/** safety::audit::ChangeRecord：变更历史里的一条记录（不含镜像正文）。 */
export interface ChangeRecord {
  id: string;
  connectionId: string;
  connectionName: string;
  source: WriteSource;
  status: ChangeStatus;
  level: SafetyLevel;
  /** `update` / `insert` / `delete` / `ddl` / `admin` / `mixed` / `restore`。 */
  kind: string;
  tableName: string | null;
  statements: ExecutedStatement[];
  reasons: string[];
  rows: number;
  snapshotIds: string[];
  undoable: boolean;
  /** 这条记录撤销的是哪一条。 */
  undoOf: string | null;
  createdAt: number;
  finishedAt: number | null;
  error: string | null;
  /** 撤销它的那条记录。 */
  undoneBy: string | null;
}

/** safety::audit::ChangeDetail */
export type ChangeDetail = ChangeRecord & { images: ImageSet[] };

/** safety::audit::RecycleEntry：被删掉的那一行的完整镜像。 */
export interface RecycleEntry {
  id: string;
  changeId: string;
  connectionId: string;
  tableName: string;
  columns: string[];
  row: RowRecord;
  deletedAt: number;
  restoredAt: number | null;
  restoredBy: string | null;
}

export type SnapshotReason = "before_change" | "before_restore";

/** safety::audit::SnapshotMeta */
export interface SnapshotMeta {
  id: string;
  connectionId: string;
  tableName: string;
  file: string;
  rows: number;
  bytes: number;
  createdAt: number;
  reason: SnapshotReason;
  changeId: string | null;
  /** 登记留着、文件已经不在了时为 false。 */
  fileExists: boolean;
}

/** safety::snapshot::SnapshotKind：表的数据和结构，或者只有一个对象的定义。 */
export type SnapshotKind = "table" | "definition";

/** safety::snapshot::SnapshotHeader */
export interface SnapshotHeader {
  version: number;
  table: string;
  dialect: string;
  columns: string[];
  /** 建表 / 建视图语句。 */
  ddl: string;
  /** 早期快照没有这一项，按表的数据快照算。 */
  kind?: SnapshotKind;
}

/** safety::audit::StorageUsage */
export interface StorageUsage {
  auditBytes: number;
  snapshotBytes: number;
  changes: number;
  snapshots: number;
}

/** safety::service::StorageReport */
export interface StorageReport {
  removedSnapshots: number;
  removedChanges: number;
  /** 清理之后总占用仍然超过上限（保留期内的审计记录不能删）。 */
  stillOverLimit: boolean;
}

// ---------------------------------------------------------------------------
// SQL 编辑器（Rust: sql::split / editor）。编辑器执行语句仍然只走 safetyRunSql。
// ---------------------------------------------------------------------------

/** sql::Category */
export type SqlCategory = "read" | "dml" | "ddl" | "admin" | "unknown";

/** sql::Definition：语句点到的一个视图、索引、触发器、函数或存储过程。 */
export interface SqlDefinition {
  /** `view` / `index` / `trigger` / `function` / `procedure`。 */
  kind: string;
  name: string;
  owner: string | null;
  args?: string;
}

/**
 * sql::split::Part：拆出来的一句。`start` / `end` 是它在编辑器文本里的位置（含头不含尾），
 * 与 JavaScript 字符串的下标一致；`doc.slice(start, end)` 就是 `sql`，执行时原样交给闸门。
 * 其余字段是这一句单独分析的结论（sql::Analyzed），只用于界面提示。
 */
export interface SqlPart {
  start: number;
  end: number;
  /** 用户写的原文，不含结尾的分号。 */
  sql: string;
  /** `SELECT`、`UPDATE`、`EXPLAIN ANALYZE`、`CREATE`…… */
  verb: string;
  category: SqlCategory;
  level: SafetyLevel;
  reasons: string[];
  tables: string[];
  definitions?: SqlDefinition[];
  cascade?: boolean;
  target: string | null;
  isQuery: boolean;
  blacklisted: string[];
  /** 占位符的个数。 */
  placeholders: number;
  /** 不允许任何来源执行的原因；可以执行时为 null。 */
  refused: string | null;
  /** 语句里带着口令之类的凭据：历史、草稿里存的是脱敏后的文本。 */
  hasCredentials: boolean;
}

/** drivers::value::SchemaEntry：补全用的一张表或视图。 */
export interface SchemaEntry {
  kind: DbObjectType;
  name: string;
  columns: string[];
}

/** editor::store::Outcome：一次执行的结局。 */
export type HistoryOutcome = "ok" | "error" | "blocked" | "unknown";

/** editor::store::HistoryEntry：查询历史里的一条。 */
export interface HistoryEntry {
  id: string;
  connectionId: string;
  /** 落盘的文本：带口令的语句已经脱敏。 */
  sql: string;
  outcome: HistoryOutcome;
  durationMs: number;
  rows: number | null;
  error: string | null;
  createdAt: number;
}

/** editor::store::HistoryDraft：要记进查询历史的一次执行。 */
export interface HistoryDraft {
  connectionId: string;
  sql: string;
  outcome: HistoryOutcome;
  durationMs: number;
  rows: number | null;
  error: string | null;
}

/** editor::store::Draft：一个打开着的编辑器标签（草稿）。 */
export interface EditorDraft {
  /** 标签的 id，由前端生成。 */
  id: string;
  connectionId: string | null;
  title: string;
  sql: string;
  /** 光标位置（UTF-16 码元下标）。 */
  cursor: number;
  updatedAt: number;
}

/** editor::store::Favorite */
export interface Favorite {
  id: string;
  /** 只在某一条连接下显示；null 表示哪条连接都能用。 */
  connectionId: string | null;
  title: string;
  sql: string;
  createdAt: number;
  updatedAt: number;
}

/** editor::store::FavoriteInput：`id` 缺省表示新建。 */
export interface FavoriteInput {
  id?: string;
  connectionId: string | null;
  title: string;
  sql: string;
}

/** editor::store::Snippet */
export interface Snippet {
  id: string;
  title: string;
  sql: string;
  createdAt: number;
  updatedAt: number;
}

/** editor::store::SnippetInput：`id` 缺省表示新建。 */
export interface SnippetInput {
  id?: string;
  title: string;
  sql: string;
}

/** editor::export::ExportFormat */
export type ExportFormat = "csv" | "json" | "ndjson" | "sql" | "xlsx";

/** commands::files::ExportTarget：保存对话框选定的导出位置。 */
export interface ExportTarget {
  path: string;
  /** 选中的是一个已有的文件：保存对话框问过"替换吗"，用户同意了才会给出它。 */
  overwrite: boolean;
}

/** editor::export::ExportRequest */
export interface ExportRequest {
  /** 目标文件的绝对路径。 */
  path: string;
  format: ExportFormat;
  /** 导出成 SQL 时写进哪张表；其余格式忽略。 */
  table: string | null;
  /** 按这条连接的方言生成 SQL 字面量；null 时按 SQLite。 */
  connectionId: string | null;
  /** 目标文件已存在时是否覆盖（保存对话框确认过才为真）。 */
  overwrite: boolean;
  /** 结果被行数上限截断过。 */
  truncated: boolean;
  /** CSV / XLSX 是否包含首行表头（默认 true）。 */
  includeHeader?: boolean;
  /** CSV 分隔符（`,` / `\t` / `;` / `|`，默认 `,`）。 */
  delimiter?: string | null;
  /** XLSX 工作表名（可选）。 */
  sheetName?: string | null;
}

/** editor::export::TableExportRequest：整表 / 视图流式导出请求（只读）。 */
export interface TableExportRequest {
  connectionId: string;
  table: string;
  path: string;
  format: ExportFormat;
  /** 要导出的列名顺序；为空表示按表结构导出全部列。 */
  columns: string[];
  includeHeader?: boolean;
  delimiter?: string | null;
  overwrite: boolean;
}

/** editor::export::ExportReport */
export interface ExportReport {
  path: string;
  rows: number;
  columns: number;
  bytes: number;
  warnings?: string[];
}

// ---------------------------------------------------------------------------
// 导入（Rust: import / commands::import）。行经安全闸门写入：先评估成提议，再由确认卡片执行。
// ---------------------------------------------------------------------------

/** import::ImportFormat */
export type ImportFormat = "csv" | "tsv" | "json" | "nd_json";

/** import::ImportOptions：读文件的选项。 */
export interface ImportOptions {
  /** CSV：第一行是列名。 */
  header: boolean;
  /** CSV：空字符串也当作 NULL（默认只有不带引号的空字段是 NULL，`""` 是空字符串）。 */
  emptyIsNull: boolean;
  /** CSV：分隔符，一个字符；null 按第一行自动判断。 */
  delimiter: string | null;
}

/** commands::import::ImportFile："选择要导入的文件"对话框给的文件。 */
export interface ImportFile {
  /** 绝对路径。 */
  path: string;
  /** 文件名（不含路径）。 */
  name: string;
  bytes: number;
}

/** import::ImportPreview：列名和前 20 行。只读文件，不碰数据库。 */
export interface ImportPreview {
  name: string;
  bytes: number;
  /** 实际按哪种格式读出来的。 */
  format: ImportFormat;
  /** CSV 实际用的分隔符。 */
  delimiter: string | null;
  /** 文件的列：CSV 是列名那一行（没有列名时是 `column1`、`column2`…），JSON 是第一条记录的键。 */
  columns: string[];
  /** 前 20 行，与 `columns` 对齐；null 是 NULL，长值截到 200 个字符。 */
  sample: (string | null)[][];
}

/** import::ImportMapping：文件的哪一列写到目标表的哪一列（列的下标）。 */
export interface ImportMapping {
  /** 文件里的列名，就是预览时看到的那个。评估时对不上会拒绝，让人重新预览。 */
  from: string;
  /** 目标表的列；null 表示这一列不导入。 */
  to: number | null;
}

/** import::ImportRequest：评估一次导入。 */
export interface ImportRequest {
  path: string;
  /** null 时按扩展名判断，认不出的扩展名按内容判断。 */
  format: ImportFormat | null;
  options: ImportOptions;
  /** 目标表（对象树里的名字）。 */
  table: string;
  /** 与预览的 `columns` 一一对应。 */
  mapping: ImportMapping[];
  /** 追加在现有数据之后，还是先清空再导入。 */
  mode: "append" | "replace";
}

/** import::ImportProblem：文件里一处读不了、或者对不上目标列类型的地方。 */
export interface ImportProblem {
  /** 第几行：CSV 是文件里的行号（列名那一行算第 1 行），JSON 是这条记录所在的行。 */
  row: number;
  /** 出问题的列；定位不到列时是空串。 */
  column: string;
  /** 读到的值（截到 120 个字符）；NULL 是 null。 */
  value: string | null;
  reason: string;
}

// ---------------------------------------------------------------------------
// 数据生成器（Rust: generate）。线上形状由 generate 的测试钉住：规则是按 `kind` 区分的对象，
// 规则的种类是 snake_case、参数是 camelCase，留空的比例与它们并排。
// ---------------------------------------------------------------------------

/** 随机文本用哪些字符。 */
export type Alphabet = "letters" | "letters_digits" | "hex";

/** 一列的生成规则。数字类的参数都写成字符串：生成的值以文本交给服务器，不经浮点。 */
export type Generator =
  | { kind: "skip" }
  | { kind: "fixed"; value: string }
  | { kind: "sequence"; start: string; step: string }
  | { kind: "int_range"; min: string; max: string }
  | { kind: "float_range"; min: string; max: string; digits: number }
  | { kind: "text"; minLen: number; maxLen: number; alphabet: Alphabet }
  | { kind: "name" }
  | { kind: "email" }
  | { kind: "uuid" }
  | { kind: "bool"; truePercent: number }
  | { kind: "date"; from: string; to: string }
  | { kind: "date_time"; from: string; to: string }
  | { kind: "pick"; values: string[] }
  | { kind: "reference"; table: string; column: string };

/** 一列的规则，加上留空（NULL）的比例（0–100）。只能用在允许为空的列上。 */
export type ColumnRule<K extends Generator["kind"] = Generator["kind"]> = Extract<
  Generator,
  { kind: K }
> & { nullPercent: number };

/** 一次生成：`columns` 与目标表的列一一对应（下标就是列），null 表示这一列不写。 */
export interface GenerateRequest {
  /** 目标表（对象树里的名字）。 */
  table: string;
  /** 要生成多少行：1 到 100000。 */
  rows: number;
  /** 追加在现有数据之后，还是先清空再写入。 */
  mode: "append" | "replace";
  columns: (ColumnRule | null)[];
  /** 随机种子；不给时由后端生成，随预览带回。同样的规则、种子、行数造出来的行一模一样。 */
  seed: string | null;
}

/** 预览：前几行的样子。 */
export interface GeneratePreview {
  seed: string;
  /** 要写的列（目标表的列名）。 */
  columns: string[];
  /** 前几行，与 `columns` 对齐；NULL 是 null。 */
  sample: (string | null)[][];
}

// ---------------------------------------------------------------------------
// Schema 对比（Rust: schema）
// ---------------------------------------------------------------------------

/** schema::DiffSide：对比的一边——哪条连接上的哪张表（对象树里的名字）。 */
export interface DiffSide {
  connectionId: string;
  table: string;
}

export type SchemaDialect = "sqlite" | "mysql" | "postgres" | "mssql";
export type SchemaChangeKind = "add" | "remove" | "modify";
export type DiffObject = "column" | "index" | "foreignKey";

/** schema::SchemaChange：一处差异。 */
export interface SchemaChange {
  kind: SchemaChangeKind;
  object: DiffObject;
  /** 列名、索引名，或者外键所在的列名。 */
  name: string;
  /** 源表上的样子。 */
  source: string;
  /** 目标表上的样子；目标表上没有这一样东西时是空串。 */
  target: string;
  /** 要执行的语句；生成不了时没有这一项，原因见 `note`。 */
  statement?: string;
  /** 生成不了语句的原因；或者生成得了、但有要注意的地方。 */
  note?: string;
}

/** schema::SchemaDiff。`script` 是按执行先后排好的语句，只含生成得了的。 */
export interface SchemaDiff {
  dialect: SchemaDialect;
  changes: SchemaChange[];
  script: string[];
  /** 两边不是同一种数据库时的提醒。 */
  note?: string;
}

/** 要加的一列（alter::AlterColumn）。`defaultValue` 是照 SQL 填的原文（`0`、`'新'`、`now()`）。 */
export interface AlterColumn {
  name: string;
  declaredType: string;
  nullable: boolean;
  defaultValue?: string;
}

/** 默认值怎么改（alter::DefaultChange）：`"drop"` 是去掉，`{ set }` 是设成这个写法（照 SQL 填的原文）。 */
export type DefaultChange = { set: string } | "drop";

/** 一次改动（alter::AlterOp）：带标签的对象。界面上改的是"想要的结构"，交给后端的是"改了什么"，
 *  语句由后端按内省到的现状拼出来——前端从头到尾拼不出 SQL。 */
export type AlterOp =
  | { op: "add_column"; column: AlterColumn }
  | { op: "drop_column"; name: string }
  | {
      op: "modify_column";
      name: string;
      declaredType?: string;
      nullable?: boolean;
      default?: DefaultChange;
    }
  | { op: "add_index"; name?: string; unique: boolean; columns: string[] }
  | { op: "drop_index"; name: string }
  | {
      op: "add_foreign_key";
      column: string;
      referencesTable: string;
      referencesColumn?: string;
    };

/** alter::AlterPlan：改表的计划。`changes` 与 Schema 对比的结果同形——`source` 是想要的样子，`target` 是现在的样子。 */
export interface AlterPlan {
  dialect: SchemaDialect;
  changes: SchemaChange[];
  /** 按执行先后排好的全部语句。 */
  script: string[];
  /** 这一次交给闸门的语句：MySQL / MariaDB 上只有排在最前面的那一条，其余数据库上就是 `script`。 */
  batch: string[];
  note?: string;
}

// ---------------------------------------------------------------------------
// 跨库复制与类型映射（Rust: copy）
// ---------------------------------------------------------------------------

/** copy::ColumnTypeMapping：「新建目标表」模式下单列的跨方言映射结果。 */
export interface ColumnTypeMapping {
  sourceName: string;
  sourceType: string;
  sourceNullable: boolean;
  sourcePrimaryKey: boolean;
  sourceGenerated: boolean;
  targetName: string;
  targetType: string;
  nullable: boolean;
  primaryKey: boolean;
  include: boolean;
  lossy: boolean;
  note?: string;
}

/** copy::CreateColumnSpec：用户在「新建目标表」模式下提交的单列规格。 */
export interface CreateColumnSpec {
  sourceName: string;
  targetName: string;
  targetType: string;
  nullable: boolean;
  primaryKey: boolean;
  include: boolean;
}

/** copy::CopyCreateRequest：「新建目标表」预览或建表提议的请求。 */
export interface CopyCreateRequest {
  sourceConnectionId: string;
  sourceTable: string;
  targetConnectionId: string;
  targetSchema?: string | null;
  targetTable: string;
  columns?: CreateColumnSpec[] | null;
}

/** copy::CopyCreatePreview：「新建目标表」预览返回。 */
export interface CopyCreatePreview {
  sourceDialect: SchemaDialect;
  targetDialect: SchemaDialect;
  defaultSchema?: string;
  availableSchemas: string[];
  targetTable: string;
  targetExists: boolean;
  sourceRows: number;
  columns: ColumnTypeMapping[];
  createSql?: string;
  warnings: string[];
  sampleRows: DbCell[][];
}

/** copy::ExistingColumnMapping：「写入已有表」模式下单列自动对应结果。 */
export interface ExistingColumnMapping {
  sourceName: string;
  sourceType: string;
  targetName?: string;
  targetType?: string;
  compatible: boolean;
  note?: string;
}

/** copy::CopyExistingPreview：「写入已有表」预览返回。 */
export interface CopyExistingPreview {
  sourceDialect: SchemaDialect;
  targetDialect: SchemaDialect;
  targetTable: string;
  sourceRows: number;
  targetRows: number;
  mappings: ExistingColumnMapping[];
  targetColumns: TableColumn[];
  warnings: string[];
  sampleRows: DbCell[][];
}

/** copy::DataColumnSpec：复制数据时的一对源列→目标列映射。 */
export interface DataColumnSpec {
  sourceName: string;
  targetName: string;
}

/** copy::CopyDataRequest：复制数据到已有目标表的请求。 */
export interface CopyDataRequest {
  sourceConnectionId: string;
  sourceTable: string;
  targetConnectionId: string;
  targetTable: string;
  mapping: DataColumnSpec[];
  mode: "append" | "replace";
}

// ---------------------------------------------------------------------------
// ER 图（Rust: er）
// ---------------------------------------------------------------------------

/** er::ErColumn：图上列出来的一列。 */
export interface ErColumn {
  name: string;
  declaredType: string;
  primaryKey: boolean;
  nullable: boolean;
  /** 这一行中线在图上的纵坐标。 */
  y: number;
  /** 这一列是外键、但被引用的表不在图里时，写着被引用的表。 */
  references?: string;
}

/** er::ErTable：一张表在图上的位置和列出来的列。 */
export interface ErTable {
  /** 对象树里的名字。 */
  name: string;
  /** 不带库、模式的短名字。 */
  label: string;
  x: number;
  y: number;
  width: number;
  height: number;
  /** 列出来的列，按定义的次序。 */
  columns: ErColumn[];
  /** 没有列出来的列数。 */
  hiddenColumns: number;
}

/** er::ErEdge：一条关系线。两端的表和列都是 `tables`、`columns` 里的下标。 */
export interface ErEdge {
  fromTable: number;
  fromColumn: number;
  toTable: number;
  /** 为空表示连到对方的表头（外键引用的是复合主键或者内省里找不到的列）。 */
  toColumn: number | null;
}

/** er::ErDiagram。位置都是按 `boxWidth` / `headerHeight` / `rowHeight` 算的，照着画就对得上。 */
export interface ErDiagram {
  /** 画的是哪个范围：PostgreSQL 的模式、MySQL / MariaDB 的库；SQLite 没有这一层。 */
  scope?: string;
  /** 可以画的全部范围；SQLite 是空的。 */
  scopes: string[];
  /** 表名里要包含的文字；没有筛选时没有这一项。 */
  filter?: string;
  /** 按名字排序。 */
  tables: ErTable[];
  edges: ErEdge[];
  /** 画布的大小，所有盒子都在它里面。 */
  width: number;
  height: number;
  boxWidth: number;
  headerHeight: number;
  rowHeight: number;
  /** 没有画出来的东西，说清楚是什么、有几处。 */
  notes: string[];
}

// ---------------------------------------------------------------------------
// 安全阈值（Rust: vault::settings）
// ---------------------------------------------------------------------------

/**
 * 安全阈值（vault::settings::Thresholds）。每一项的合法范围与说明见 features/settings/thresholds.ts，
 * 那里的范围必须与后端的 FIELDS 一致。
 */
export interface SafetyThresholds {
  /** 写操作的影响行数超过它就是 L2（高风险写）。 */
  affectedRowThreshold: number;
  /** 单条语句允许执行的时间（秒）。重新连接后生效。 */
  statementTimeoutSecs: number;
  /** 等待锁的时间（秒）。重新连接后生效。 */
  lockTimeoutSecs: number;
  /** 只读查询一次最多返回的行数。 */
  queryRowLimit: number;
  /** 整表快照的大小上限（MB）。 */
  snapshotLimitMb: number;
  /** 变更历史与快照保留的天数。 */
  retentionDays: number;
  /** 变更历史与快照总共能占的空间（MB）。 */
  storageLimitMb: number;
}

/** vault::settings::ThresholdsOverride：连接级的覆盖，只写与全局不同的项。 */
export type SafetyThresholdsOverride = Partial<SafetyThresholds>;

/** commands::safety::ConnectionThresholds：全局的一份，加上这个连接自己的覆盖。 */
export interface ConnectionSafetyThresholds {
  thresholds: SafetyThresholds;
  over: SafetyThresholdsOverride;
}

// ---------------------------------------------------------------------------
// AI 渠道（Rust: ai）
// ---------------------------------------------------------------------------

/** ai::config::Protocol：渠道说的是哪一种协议。决定请求怎么拼、响应怎么读。 */
export type ProviderProtocol =
  "openai_chat" | "openai_responses" | "anthropic" | "gemini" | "ollama";

/** ai::config::ProviderSettings：一个渠道的全部设置项，没有密钥。 */
export interface ProviderSettings {
  name: string;
  protocol: ProviderProtocol;
  /** 接口的根地址，各协议在它后面接自己的路径。 */
  baseUrl: string;
  model: string;
  /** 上下文窗口（tokens）。 */
  contextWindow: number;
  /** 最大输出 tokens。 */
  maxOutputTokens: number;
  /** 留空（null）表示用渠道的默认值。 */
  temperature: number | null;
  topP: number | null;
  stream: boolean;
  tools: boolean;
  /** 追加在内置提示之后的系统提示词。 */
  systemPrompt: string | null;
  /** 等待渠道响应的时间（秒）。 */
  timeoutSecs: number;
  /** 只允许 HTTPS；本机地址不受它限制。 */
  httpsOnly: boolean;
  /** 这个渠道专用的代理地址：填了就一律走它。不填时跟随系统代理，但本机地址从不走系统代理。 */
  proxy: string | null;
  /** 每 100 万 tokens 的单价。 */
  inputPrice: number | null;
  outputPrice: number | null;
  /** 价格的货币单位，只用于显示。 */
  currency: string | null;
  /** 每天最多用多少 tokens（输入 + 输出）。 */
  dailyTokenLimit: number | null;
  /** 每天最多花多少钱。 */
  dailyCostLimit: number | null;
}

/** ai::config::ProviderConfig */
export interface ProviderConfig extends ProviderSettings {
  id: string;
  /** 创建时间（Unix 毫秒）。 */
  createdAt: number;
}

/** ai::config::ProviderInput：新建 / 编辑表单交上来的渠道。`id` 缺省表示新建。 */
export interface ProviderInput extends ProviderSettings {
  id?: string;
}

/**
 * 表单提交上来的密钥变更。每一项：缺省 = 不改动已存的，`null` = 清除，有值 = 写入钥匙串。
 * 请求头按名字给：值为 `null` 的沿用已保存的同名请求头，不在清单里的名字删除。
 */
export interface ProviderSecrets {
  apiKey?: string | null;
  headers?: Record<string, string | null> | null;
}

/** ai::service::ProviderView：交给界面的渠道。里面只有"有没有密钥"这样的标志，没有密钥本身。 */
export interface ProviderView extends ProviderConfig {
  isDefault: boolean;
  hasApiKey: boolean;
  /** 存了哪些自定义请求头（只有名字）。 */
  headerNames: string[];
}

/** ai::service::TestReport：测试连接的结果。 */
export interface ProviderTestReport {
  latencyMs: number;
  /** 渠道列出了多少个模型；列不出来时为 null。 */
  modelCount: number | null;
  /** 配置的模型在不在渠道的列表里；没法确认时为 null。 */
  modelFound: boolean | null;
  /** 列表里靠前的几个模型名。 */
  sample: string[];
  /** 没法确认模型时的说明。 */
  note: string | null;
}

/** ai::usage::DayUsage：某个渠道某一天的用量。 */
export interface AiDayUsage {
  /** `YYYY-MM-DD`（本地日期）。 */
  date: string;
  requests: number;
  inputTokens: number;
  outputTokens: number;
  cachedInputTokens: number;
  /** 结清的请求花了多少钱。 */
  cost: number;
  /** 还在途的请求最坏要花多少 token、多少钱，已经算在 `tokens` 和 `totalCost` 里。 */
  reservedTokens: number;
  reservedCost: number;
  /** 一共用了多少 token：实报的加上在途的最坏情况。拿它跟上限比。 */
  tokens: number;
  totalCost: number;
  tokenLimit: number | null;
  costLimit: number | null;
}

/** ai::service::UsageReport */
export interface ProviderUsageReport {
  /** 今天的一定有：还没用过就是 0。 */
  today: AiDayUsage;
  /** 最近几天里有记录的日子（含今天），按日期从旧到新。 */
  recent: AiDayUsage[];
}

/** ai::protocol::ToolCall：模型发起的一次工具调用。 */
export interface ToolCall {
  id: string;
  name: string;
  /** 实参，JSON 文本。 */
  arguments: string;
}

/** ai::protocol::ChatMessage：与协议无关的一条消息。 */
export type ChatMessage =
  | { role: "system"; content: string }
  | { role: "user"; content: string }
  | { role: "assistant"; content: string; toolCalls: ToolCall[] }
  | { role: "tool"; toolCallId: string; name: string; content: string };

/** ai::protocol::ToolDef：交给模型的工具定义。 */
export interface ToolDef {
  name: string;
  description: string;
  /** 参数的 JSON Schema。 */
  parameters: unknown;
}

/** ai::protocol::ChatRequest */
export interface ChatRequest {
  messages: ChatMessage[];
  tools: ToolDef[];
}

/** ai::protocol::Usage：一次请求的 token 用量，以渠道自己报的数为准。 */
export interface AiUsage {
  inputTokens: number;
  outputTokens: number;
  reasoningTokens: number | null;
  cachedInputTokens: number | null;
}

/** ai::protocol::StopReason */
export type StopReason = "stop" | "tool_calls" | "length" | "content_filter" | { other: string };

/** ai::protocol::StreamEvent：流式响应里的一步。 */
export type StreamEvent =
  | { kind: "text_delta"; text: string }
  | { kind: "reasoning_delta"; text: string }
  | { kind: "tool_call_start"; index: number; id: string; name: string }
  | { kind: "tool_call_ready"; index: number; id: string; name: string; arguments: string }
  | { kind: "usage"; usage: AiUsage }
  | { kind: "finished"; stopReason: StopReason };

/** ai::protocol::AssistantOutput：一次回复的完整内容。 */
export interface AssistantOutput {
  text: string;
  /** 模型的思考过程。只用来展示，不进历史。 */
  reasoning: string;
  toolCalls: ToolCall[];
  usage: AiUsage | null;
  stopReason: StopReason | null;
}

/** ai::service::ContextReport：一次对话请求里上下文预算的执行情况。 */
export interface ContextReport {
  estimatedInputTokens: number;
  availableTokens: number;
  droppedTurns: number;
  droppedMessages: number;
}

/** ai::service::ChatOutcome：一次对话请求的结局。 */
export interface ChatOutcome {
  output: AssistantOutput;
  context: ContextReport;
  /** 这个渠道今天的用量；账本写不进去时为 null。 */
  usage: AiDayUsage | null;
  warning: string | null;
}

/** ai::chat::ToolStatus：一次工具调用的结局，落盘时只留这一个状态和一句摘要。 */
export type ToolStatus = "done" | "refused" | "declined" | "failed";

/** ai::chat::AnswerKind：模型的最终回答，还是调用工具之前的过程说明。 */
export type AnswerKind = "answer" | "note";

/** ai::chat::TurnStop：一轮对话怎么结束的。 */
export type TurnStop = "answered" | "cancelled";

/** ai::chat::TableBrief：一张表或视图。 */
export interface TableBrief {
  name: string;
  kind: string;
  columns: number;
}

/**
 * ai::chat::ToolArguments：模型给一个工具的参数，后端已经按结构严格解析过。
 * 判别字段是 `tool`。这些是模型给的文字，不可信——能不能执行由后端逐项判断。
 */
export type ToolArguments =
  | { tool: "list_tables"; schema: string | null }
  | { tool: "get_table_schema"; table: string }
  | { tool: "get_table_row_count"; table: string }
  | { tool: "run_readonly_sql"; sql: string }
  | { tool: "explain_sql"; sql: string }
  | { tool: "get_sample_rows"; table: string; limit: number }
  | { tool: "propose_sql_change"; sql: string };

/** ai::chat::ToolOutcome：一次工具调用的结局。判别字段是 `status`。 */
export type ToolOutcome =
  | { status: "tables"; tables: TableBrief[]; truncated: boolean }
  | { status: "schema"; table: string; structure: TableStructure }
  | { status: "count"; table: string; rows: number }
  | { status: "rows"; rows: RawRows; elapsedMs: number; clipped: boolean }
  | { status: "written"; changeId: string; rowsAffected: number; undoable: boolean }
  | { status: "refused"; reason: string }
  | { status: "declined"; reason: string }
  | { status: "failed"; reason: string; unknown: boolean };

/** ai::chat::ChatEvent：一轮对话里边跑边报的事件。判别字段是 `kind`。 */
export type ChatEvent =
  | { kind: "started"; turnId: string; conversationId: string; userMessageId: number }
  | { kind: "round"; round: number }
  | { kind: "text_delta"; text: string }
  | { kind: "reasoning_delta"; text: string }
  | { kind: "tool_announced"; callId: string; name: string }
  | { kind: "tool_started"; callId: string; arguments: ToolArguments }
  | { kind: "tool_finished"; callId: string; outcome: ToolOutcome }
  | { kind: "tool_invalid"; callId: string; name: string; reason: string }
  | { kind: "awaiting_proposal"; callId: string; proposal: Proposal }
  | { kind: "proposal_resolved"; callId: string }
  | { kind: "context"; context: ContextReport };

/**
 * ai::chat::StoredMessage：落盘的一条消息。判别字段是 `role`。
 * 工具消息只有工具名、参数、状态和一句摘要——没有单元格的值；`arguments` 在模型给的工具名或参数
 * 不合法时为 null。
 */
export type StoredMessage =
  | { role: "user"; id: number; text: string; createdAt: number }
  | { role: "assistant"; id: number; text: string; kind: AnswerKind; createdAt: number }
  | {
      role: "tool";
      id: number;
      name: string;
      arguments: ToolArguments | null;
      status: ToolStatus;
      summary: string;
      createdAt: number;
    }
  | { role: "notice"; id: number; text: string; createdAt: number };

/** ai::chat::TurnInput：发起一轮对话的入参。`conversationId` 为 null 表示新开一次对话。 */
export interface ChatTurnInput {
  conversationId: string | null;
  connectionId: string;
  providerId: string;
  text: string;
  /** 这次带上哪些表的结构（对象树里的名字）。没列出的表不发给模型。 */
  schemaTables: string[];
}

/**
 * ai::chat::ProposalDecision：用户在确认卡片上对一份写提议的决定。判别字段是 `decision`。
 * 只是"把结局告诉对话循环"，不触发任何执行——执行只经 `safetyConfirm`（确认卡片）。
 */
export type ProposalDecision =
  { decision: "confirmed"; changeId: string } | { decision: "rejected"; reason: string };

/** ai::chat::TurnOutcome：一轮对话结束时后端交回来的结果。 */
export interface ChatTurnOutcome {
  turnId: string;
  conversationId: string;
  /** 这一轮落盘的消息，按次序。 */
  messages: StoredMessage[];
  context: ContextReport;
  /** 这个渠道今天的用量；账本写不进去时为 null。 */
  usage: AiDayUsage | null;
  warning: string | null;
  stop: TurnStop;
}

/** ai::chat::ConversationSummary：对话列表里的一条。 */
export interface ConversationSummary {
  id: string;
  connectionId: string;
  title: string;
  messageCount: number;
  createdAt: number;
  updatedAt: number;
}

/** ai::chat::SchemaGroup：一个库 / 模式下的表和视图。SQLite 没有这一层，`schema` 是空串。 */
export interface SchemaGroup {
  schema: string;
  tables: TableBrief[];
}

/** ai::chat::Preferences：这条连接上 AI 助手的开关。示例数据默认关闭。 */
export interface ChatPreferences {
  sampleData: boolean;
}

/** safety::audit::AiAction：AI 助手做过的一件事。 */
export type AiAction =
  | "read"
  | "explain"
  | "count"
  | "sample"
  | "blocked"
  | "sample_off"
  | "proposed"
  | "confirmed"
  | "declined"
  | "failed"
  | "expired";

/** safety::audit::AiEvent：审计库里的一条 AI 事件。没有行数据，`reason` 只有 DBHarbor 自己写的文字。 */
export interface AiEvent {
  id: string;
  connectionId: string;
  conversationId: string | null;
  action: AiAction;
  statement: string | null;
  reason: string | null;
  rows: number | null;
  truncated: boolean;
  /** 写操作执行成功后，变更历史里对应的那条记录。 */
  changeId: string | null;
  createdAt: number;
}

// ---------------------------------------------------------------------------
// 外部备份入口（Rust: backup / commands::backup）
// ---------------------------------------------------------------------------

/** backup::BackupEngine */
export type BackupEngine =
  "sqlite_builtin" | "sqlite_cli" | "pg_dump" | "mysqldump" | "mariadb_dump";

/** backup::BackupFormat */
export type BackupFormat = "sqlite_db" | "sql" | "pg_custom";

/** backup::BackupContent */
export type BackupContent = "both" | "schema_only" | "data_only";

/** backup::DetectedTool */
export interface DetectedTool {
  engine: BackupEngine;
  name: string;
  path: string;
  version?: string;
}

/** backup::BackupEnvironment */
export interface BackupEnvironment {
  dialect: SchemaDialect;
  connectionName: string;
  databaseName: string;
  availableDatabases: string[];
  availableSchemas: string[];
  availableTables: string[];
  detectedTools: DetectedTool[];
  recommendedEngine: BackupEngine;
  defaultFileName: string;
  installHint?: string;
  usesSsh: boolean;
  sslMode: SslMode;
  warnings: string[];
}

/** backup::BackupRequest */
export interface BackupRequest {
  connectionId: string;
  engine: BackupEngine;
  binaryPath?: string | null;
  format: BackupFormat;
  content: BackupContent;
  database?: string | null;
  schemas: string[];
  tables: string[];
  noOwner: boolean;
  singleTransaction: boolean;
  includeRoutines: boolean;
  outputPath: string;
  overwrite: boolean;
  timeoutSecs?: number | null;
}

/** backup::BackupPreview */
export interface BackupPreview {
  engine: BackupEngine;
  binaryPath?: string;
  toolAvailable: boolean;
  commandPreview: string;
  secretNote: string;
  warnings: string[];
  suggestedExtension: string;
}

/** backup::BackupReport */
export interface BackupReport {
  path: string;
  engine: BackupEngine;
  format: BackupFormat;
  bytes: number;
  durationMs: number;
  commandPreview: string;
  warnings: string[];
}

// ---------------------------------------------------------------------------
// P8：Redis 数据源（Rust: drivers::redis / safety::service）
// ---------------------------------------------------------------------------

export type RedisKeyType = "string" | "hash" | "list" | "set" | "zset" | "stream";

export interface RedisDbInfo {
  index: number;
  keys: number;
}

export interface RedisOverview {
  engine: string;
  version: string;
  dbIndex: number;
  dbSize: number;
  databases: RedisDbInfo[];
  usedMemory?: string;
  readOnly: boolean;
}

export interface RedisKeySummary {
  key: string;
  keyType: string;
  /** 剩余秒数；-1 永不过期，-2 不存在。 */
  ttlSecs: number;
  /** 键名含非 UTF-8 原始字节时为 true。 */
  binaryKey?: boolean;
}

export interface RedisScanPage {
  cursor: string;
  finished: boolean;
  keys: RedisKeySummary[];
  dbSize: number;
}

export interface RedisHashEntry {
  field: string;
  value: string;
  binary: boolean;
  fieldBinary?: boolean;
}

export interface RedisListItem {
  index: number;
  value: string;
  binary: boolean;
}

export interface RedisSetItem {
  value: string;
  binary: boolean;
}

export interface RedisZSetEntry {
  member: string;
  score: string;
  binary: boolean;
}

export interface RedisStreamEntry {
  id: string;
  fields: RedisHashEntry[];
}

export type RedisValue =
  | { kind: "string"; text: string; binary: boolean; bytes: number; truncated: boolean }
  | { kind: "hash"; total: number; entries: RedisHashEntry[]; truncated: boolean }
  | { kind: "list"; total: number; items: RedisListItem[]; truncated: boolean }
  | { kind: "set"; total: number; members: RedisSetItem[]; truncated: boolean }
  | { kind: "zset"; total: number; entries: RedisZSetEntry[]; truncated: boolean }
  | { kind: "stream"; total: number; entries: RedisStreamEntry[]; truncated: boolean }
  | { kind: "unknown"; rawType: string };

export interface RedisKeyDetail {
  key: string;
  keyType: string;
  ttlSecs: number;
  encoding?: string;
  memoryBytes?: number;
  value: RedisValue;
}

export interface RedisCommandResult {
  command: string;
  output: string;
  rawType: string;
  elapsedMs: number;
}

export type RedisMutation =
  | { op: "set_string"; key: string; value: string; ttlSecs?: number | null; keepTtl?: boolean }
  | { op: "set_ttl"; key: string; ttlSecs?: number | null }
  | { op: "rename_key"; key: string; newKey: string; overwrite?: boolean }
  | { op: "delete_key"; key: string }
  | { op: "hash_set"; key: string; field: string; value: string }
  | { op: "hash_delete"; key: string; field: string }
  | { op: "list_push"; key: string; value: string; head?: boolean }
  | { op: "list_set"; key: string; index: number; value: string }
  | { op: "list_remove"; key: string; value: string }
  | { op: "set_add"; key: string; member: string }
  | { op: "set_remove"; key: string; member: string }
  | { op: "zset_add"; key: string; member: string; score: number }
  | { op: "zset_remove"; key: string; member: string };

export type RedisConsoleOutcome =
  { kind: "read"; result: RedisCommandResult } | { kind: "proposed"; proposal: Proposal };

// ---------------------------------------------------------------------------
// P8：MongoDB 数据源（Rust: drivers::mongo / safety::service）
// ---------------------------------------------------------------------------

export interface MongoDbInfo {
  name: string;
  sizeBytes: number;
  empty: boolean;
  system: boolean;
}

export interface MongoOverview {
  engine: string;
  version: string;
  defaultDatabase: string;
  databases: MongoDbInfo[];
  readOnly: boolean;
}

export interface MongoCollectionInfo {
  name: string;
  kind: string;
  estimatedCount: number;
}

export interface MongoDocItem {
  idJson?: string;
  idDisplay: string;
  json: string;
  editJson: string;
  preview: string;
}

export interface MongoFindRequest {
  database: string;
  collection: string;
  filterJson?: string;
  sortJson?: string;
  page?: number;
  pageSize?: number;
}

export interface MongoFindPage {
  documents: MongoDocItem[];
  total: number;
  page: number;
  pageSize: number;
  hasMore: boolean;
  elapsedMs: number;
}

export interface MongoIndexInfo {
  name: string;
  keysJson: string;
  unique: boolean;
  sparse: boolean;
}

export interface MongoAggregateRequest {
  database: string;
  collection: string;
  pipelineJson: string;
  limit?: number | null;
}

export interface MongoAggregateResult {
  documents: MongoDocItem[];
  truncated: boolean;
  elapsedMs: number;
}

export type MongoMutation =
  | { op: "insert_document"; database: string; collection: string; document: string }
  | {
      op: "replace_document";
      database: string;
      collection: string;
      idJson: string;
      document: string;
    }
  | { op: "delete_document"; database: string; collection: string; idJson: string }
  | { op: "delete_many"; database: string; collection: string; filterJson: string }
  | { op: "create_collection"; database: string; collection: string }
  | { op: "drop_collection"; database: string; collection: string };

export type MongoAggregateOutcome =
  { kind: "read"; result: MongoAggregateResult } | { kind: "proposed"; proposal: Proposal };

export interface JobProgress {
  phase:
    | "preparing"
    | "connecting"
    | "queued"
    | "counting"
    | "executing"
    | "indexing"
    | "joining"
    | "writing"
    | "verifying"
    | "finalizing";
  rows: number;
  bytes: number;
  parts: number;
  leftRows: number;
  rightRows: number;
  inputBytes: number;
  spilled: boolean;
}
export interface JoinPlan {
  rightId: string;
  leftSql: string;
  rightSql: string;
  leftKeys: string[];
  rightKeys: string[];
  kind: "inner" | "left";
  memoryMib: number;
}
export type BulkSource =
  | { kind: "query"; sql: string }
  | { kind: "table"; table: string; columns: string[] }
  | { kind: "join"; plan: JoinPlan };
export interface BulkRequest {
  connectionId: string;
  source: BulkSource;
  path: string;
  overwrite: boolean;
  partRows: number;
  resume: boolean;
}
export interface BulkReport {
  rows: number;
  bytes: number;
  parts: number;
  verified: number;
  path: string;
}
