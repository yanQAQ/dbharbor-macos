import type { JoinPlan, JobProgress, BulkRequest, BulkReport } from "./types";
import { Channel } from "@tauri-apps/api/core";
import type {
  Acknowledgment,
  AiEvent,
  AppInfo,
  ChangeDetail,
  ChangeRecord,
  ChatEvent,
  ChatOutcome,
  ChatPreferences,
  ChatRequest,
  ChatTurnInput,
  ChatTurnOutcome,
  ConversationSummary,
  ConnectionConfig,
  ConnectionInput,
  ConnectionSafetyThresholds,
  ConnectionSecrets,
  ConnectionStatus,
  MetadataPreview,
  MetadataUsage,
  CopyCreatePreview,
  CopyCreateRequest,
  CopyDataRequest,
  CopyExistingPreview,
  DbCell,
  DbObject,
  EditorDraft,
  ErDiagram,
  ExecutionReport,
  ExportReport,
  ExportRequest,
  ExportTarget,
  Favorite,
  FavoriteInput,
  HistoryDraft,
  HistoryEntry,
  ImportFile,
  ImportFormat,
  ImportOptions,
  GeneratePreview,
  GenerateRequest,
  ImportPreview,
  AlterOp,
  AlterPlan,
  BackupEnvironment,
  BackupPreview,
  BackupReport,
  BackupRequest,
  DiffSide,
  ImportRequest,
  ManagedKind,
  MongoAggregateOutcome,
  MongoAggregateRequest,
  MongoCollectionInfo,
  MongoFindPage,
  MongoFindRequest,
  MongoIndexInfo,
  MongoMutation,
  MongoOverview,
  ObjectEditDraft,
  ObjectTemplate,
  Proposal,
  SchemaDiff,
  ProviderInput,
  ProviderSecrets,
  ProviderTestReport,
  ProviderUsageReport,
  ProviderView,
  ProposalDecision,
  RawRows,
  RecycleEntry,
  RedisConsoleOutcome,
  RedisKeyDetail,
  RedisMutation,
  RedisOverview,
  RedisScanPage,
  ResultSet,
  SafetyThresholds,
  SafetyThresholdsOverride,
  SchemaEntry,
  SchemaGroup,
  SnapshotHeader,
  Snippet,
  SnippetInput,
  SqlPart,
  SnapshotMeta,
  SqlOutcome,
  StorageReport,
  StorageUsage,
  StoredMessage,
  StreamEvent,
  TableChangeset,
  TableExportRequest,
  TableQuery,
  TableStructure,
  TestReport,
  WriteSource,
} from "./types";
import { createMockApi } from "./mock";
import { invoke, isTauri } from "./tauri";

/**
 * 前端访问后端的唯一入口。在普通浏览器里打开时自动切换到 Mock，便于自动化 GUI 测试与截图核对。
 *
 * 命令名与 Rust 端 `#[tauri::command]` 的函数名一致；参数用 camelCase，Tauri 会自动对应到
 * Rust 的 snake_case 形参。
 */
const realApi = {
  getAppInfo: () => invoke<AppInfo>("app_info"),

  // 选择数据库文件
  pickExistingSqlite: () => invoke<string | null>("pick_existing_sqlite"),
  pickNewSqlite: () => invoke<string | null>("pick_new_sqlite"),
  createSqliteFile: (path: string) => invoke<void>("create_sqlite_file", { path }),
  // 选择 SSL 的 CA 证书、SSH 的私钥文件（只拿路径，文件内容由后端在读的时候才打开）
  pickCertificateFile: () => invoke<string | null>("pick_certificate_file"),
  pickPrivateKeyFile: () => invoke<string | null>("pick_private_key_file"),

  // 连接管理
  listConnections: () => invoke<ConnectionConfig[]>("list_connections"),
  // `secrets` 不传表示不改动已存的凭据；传了时每一项见 ConnectionSecrets
  saveConnection: (input: ConnectionInput, secrets: ConnectionSecrets | null = null) =>
    invoke<ConnectionConfig>("save_connection", { input, secrets }),
  duplicateConnection: (id: string) => invoke<ConnectionConfig>("duplicate_connection", { id }),
  deleteConnection: (id: string) => invoke<void>("delete_connection", { id }),
  // 测试连接时，`secrets` 里没填的项沿用这条连接已保存的（编辑已有连接时）
  testConnection: (input: ConnectionInput, secrets: ConnectionSecrets | null = null) =>
    invoke<TestReport>("test_connection", { input, secrets }),
  connectDatabase: (id: string) => invoke<ConnectionStatus>("connect_database", { id }),
  disconnectDatabase: (id: string) => invoke<void>("disconnect_database", { id }),

  // 在已打开的连接上读写
  metadataCache: (action: "status" | "enable" | "disable" | "clear") =>
    invoke<MetadataUsage>("metadata_cache", { action }),
  metadataPreview: (id: string, kind: MetadataPreview["kind"]) =>
    invoke<MetadataPreview | null>("metadata_preview", { id, kind }),
  metadataForget: (id: string) => invoke<void>("metadata_forget", { id }),
  listObjects: (id: string, revision?: number) =>
    invoke<DbObject[]>("list_objects", { id, revision }),
  tableStructure: (id: string, table: string) =>
    invoke<TableStructure>("table_structure", { id, table }),
  objectDdl: (id: string, object: DbObject) => invoke<string>("object_ddl", { id, object }),
  jobProgress: (id: string) => invoke<JobProgress | null>("job_progress", { id }),
  jobCancel: (id: string) => invoke<boolean>("job_cancel", { id }),
  joinPreview: (jobId: string, connectionId: string, plan: JoinPlan) =>
    invoke<RawRows>("join_preview", { jobId, connectionId, plan }),
  bulkExport: (jobId: string, request: BulkRequest) =>
    invoke<BulkReport>("bulk_export", { jobId, request }),
  queryRows: (id: string, query: TableQuery, jobId?: string) =>
    invoke<ResultSet>("query_rows", { id, query, jobId }),

  // 安全闸门：所有写入都走"提议 → 确认 → 执行"。提议是一次性的，确认失败要重新发起。
  safetyProposeGrid: (id: string, changes: TableChangeset) =>
    invoke<Proposal>("safety_propose_grid", { connectionId: id, changes }),
  /** `source` 只能是 `editor` 或 `ai`；撤销、恢复的语句由后端自己生成，不经过这里。 */
  safetyRunSql: (id: string, source: WriteSource, sql: string, params: DbCell[], jobId?: string) =>
    invoke<SqlOutcome>("safety_run_sql", { connectionId: id, source, sql, params, jobId }),
  /** Schema 对比生成的迁移脚本：评估成一份提议（卡片上的语句就是这几条），不执行。 */
  safetyProposeSchema: (id: string, statements: string[]) =>
    invoke<Proposal>("safety_propose_schema", { connectionId: id, statements }),
  safetyProposeRestore: (snapshotId: string) =>
    invoke<Proposal>("safety_propose_restore", { snapshotId }),
  safetyConfirm: (proposalId: string, ack: Acknowledgment) =>
    invoke<ExecutionReport>("safety_confirm", { proposalId, ack }),
  safetyDiscard: (proposalId: string) => invoke<void>("safety_discard", { proposalId }),
  safetyUndo: (changeId: string) => invoke<ExecutionReport>("safety_undo", { changeId }),
  safetyLastUndoable: (id: string) =>
    invoke<ChangeRecord | null>("safety_last_undoable", { connectionId: id }),
  /** 一次写操作的反向脚本。 */
  safetyReverseScript: (changeId: string) => invoke<string>("safety_reverse_script", { changeId }),
  safetyRecycle: (id: string) => invoke<RecycleEntry[]>("safety_recycle", { connectionId: id }),
  safetyRecycleRestore: (entryId: string) =>
    invoke<ExecutionReport>("safety_recycle_restore", { entryId }),
  safetySnapshots: (id: string) => invoke<SnapshotMeta[]>("safety_snapshots", { connectionId: id }),
  safetySnapshotHeader: (snapshotId: string) =>
    invoke<SnapshotHeader>("safety_snapshot_header", { snapshotId }),
  safetyDeleteSnapshot: (snapshotId: string) =>
    invoke<void>("safety_delete_snapshot", { snapshotId }),
  /** 变更历史，新的在前；不传 `connectionId` 时列出所有连接的。 */
  safetyHistory: (connectionId?: string | null, limit?: number) =>
    invoke<ChangeRecord[]>("safety_history", { connectionId, limit }),
  safetyChangeDetail: (changeId: string) =>
    invoke<ChangeDetail>("safety_change_detail", { changeId }),
  safetyUsage: () => invoke<StorageUsage>("safety_usage"),
  safetyPrune: () => invoke<StorageReport>("safety_prune"),
  /** AI 助手的审计记录，新的在前；不传 `connectionId` 时列出所有连接的。 */
  safetyAiEvents: (connectionId?: string | null, limit?: number) =>
    invoke<AiEvent[]>("safety_ai_events", { connectionId, limit }),

  // 安全阈值：全局的一份；每个连接可以覆盖其中的若干项
  getSafetyThresholds: () => invoke<SafetyThresholds>("safety_get_thresholds"),
  saveSafetyThresholds: (thresholds: SafetyThresholds) =>
    invoke<void>("safety_save_thresholds", { thresholds }),
  getConnectionSafetyThresholds: (id: string) =>
    invoke<ConnectionSafetyThresholds>("safety_get_connection_thresholds", { id }),
  // `over` 传 null 表示这个连接沿用全局
  saveConnectionSafetyThresholds: (id: string, over: SafetyThresholdsOverride | null) =>
    invoke<void>("safety_save_connection_thresholds", { id, over }),

  // SQL 编辑器。拆分与补全用的结构只读；执行语句仍然是上面的 safetyRunSql，没有别的入口
  /** 把文本按语句拆开（只解析、不执行）。每句带着它在文本里的位置与单独分析的结论。 */
  editorSplit: (id: string, sql: string) =>
    invoke<SqlPart[]>("editor_split", { connectionId: id, sql }),
  /** 全部表与视图的列名，补全用。 */
  editorSchema: (id: string) => invoke<SchemaEntry[]>("editor_schema", { connectionId: id }),
  /** 不带库名 / 模式名的表名默认在哪个库 / 模式里：数据库自己报的，补全按它找表。SQLite 恒为 null。 */
  editorDefaultSchema: (id: string) =>
    invoke<string | null>("editor_default_schema", { connectionId: id }),
  /** "导出到哪里"的保存对话框；用户取消时返回 null。 */
  pickExportFile: (fileName: string, extensions: string[]) =>
    invoke<ExportTarget | null>("pick_export_file", { fileName, extensions }),
  /** "选择备份保存位置"对话框；用户取消时返回 null。 */
  pickBackupFile: (fileName: string, extensions: string[]) =>
    invoke<ExportTarget | null>("pick_backup_file", { fileName, extensions }),
  /** "选择备份工具可执行文件"对话框；用户取消时返回 null。 */
  pickBackupBinary: (toolName?: string | null) =>
    invoke<string | null>("pick_backup_binary", { toolName: toolName ?? null }),
  /** 外部备份环境探测（只读，不碰钥匙串）。 */
  backupInspect: (connectionId: string) =>
    invoke<BackupEnvironment>("backup_inspect", { connectionId }),
  /** 外部备份命令预览（只读，不碰钥匙串、不写磁盘）。 */
  backupPreview: (request: BackupRequest) => invoke<BackupPreview>("backup_preview", { request }),
  /** 执行外部备份（对数据库严格只读，导出到本地文件）。 */
  backupRun: (request: BackupRequest) => invoke<BackupReport>("backup_run", { request }),
  /** 把一条已经取回的结果写成文件。不执行任何语句。 */
  editorExport: (request: ExportRequest, rows: RawRows) =>
    invoke<ExportReport>("editor_export", { request, rows }),
  /** 整表 / 视图只读流式导出（CSV / JSON / NDJSON / SQL / XLSX）。 */
  tableExport: (request: TableExportRequest, jobId?: string) =>
    invoke<ExportReport>("table_export", { request, jobId }),

  // 导入。预览只读文件的前几行；评估出来的提议与其余写操作一样经上面的 safetyConfirm 执行，
  // 这一组命令里没有任何一个自己写数据库
  /** "选择要导入的文件"对话框；用户取消时返回 null。 */
  pickImportFile: () => invoke<ImportFile | null>("pick_import_file"),
  /** 读出列名和前 20 行。 */
  importPreview: (request: { path: string; format: ImportFormat | null; options: ImportOptions }) =>
    invoke<ImportPreview>("import_preview", { request }),
  /** 读整个文件、按目标列的类型逐格校验，评估成一份提议。对不上的地方在错误的 `details.problems` 里。 */
  importPropose: (id: string, request: ImportRequest) =>
    invoke<Proposal>("import_propose", { connectionId: id, request }),
  /** 数据生成器的预览（只读，只读连接上也行）：按规则造出前几行。 */
  generatePreview: (id: string, request: GenerateRequest) =>
    invoke<GeneratePreview>("generate_preview", { connectionId: id, request }),
  /** 生成全部的行、逐格校验、暂存，评估成一份提议。对不上的地方在错误的 `details.problems` 里。 */
  generatePropose: (id: string, request: GenerateRequest) =>
    invoke<Proposal>("generate_propose", { connectionId: id, request }),
  /** 对比两张表的结构（只读）：`source` 是要照着改的那一边，`target` 是会被改的那一边。 */
  schemaDiff: (source: DiffSide, target: DiffSide) =>
    invoke<SchemaDiff>("schema_diff", { source, target }),
  /** 可视化改表的预览（只读）：按当下的结构把改动拼成将要执行的语句。 */
  alterPreview: (id: string, table: string, ops: AlterOp[]) =>
    invoke<AlterPlan>("alter_preview", { connectionId: id, table, ops }),
  /** 可视化改表：把改动拼成语句、评估成一份提议（卡片上的语句就是 `batch` 那几条），不执行。 */
  alterPropose: (id: string, table: string, ops: AlterOp[]) =>
    invoke<Proposal>("alter_propose", { connectionId: id, table, ops }),
  // 跨库复制与类型映射。预览只读，建表与数据复制全部经安全闸门出提议（来源 `copy`）。
  copyPreviewCreate: (request: CopyCreateRequest) =>
    invoke<CopyCreatePreview>("copy_preview_create", { request }),
  copyProposeCreate: (request: CopyCreateRequest) =>
    invoke<Proposal>("copy_propose_create", { request }),
  copyPreviewExisting: (
    sourceConnectionId: string,
    sourceTable: string,
    targetConnectionId: string,
    targetTable: string,
  ) =>
    invoke<CopyExistingPreview>("copy_preview_existing", {
      sourceConnectionId,
      sourceTable,
      targetConnectionId,
      targetTable,
    }),
  copyProposeData: (request: CopyDataRequest) => invoke<Proposal>("copy_propose_data", { request }),
  /** ER 图（只读）：一个范围里的表、外键关系和排好的位置。`scope` 为空时用数据库自己的默认库 / 模式。 */
  erDiagram: (id: string, scope: string | null, filter: string | null, revision?: number) =>
    invoke<ErDiagram>("er_diagram", { id, scope, filter, revision }),
  // 对象管理（视图 / 触发器 / 函数 / 存储过程）。模板与编辑草稿只读；写操作全部经安全闸门出提议。
  objectTemplate: (id: string, kind: ManagedKind, table: string | null = null) =>
    invoke<ObjectTemplate>("object_template", { connectionId: id, kind, table }),
  objectEditDraft: (id: string, object: DbObject) =>
    invoke<ObjectEditDraft>("object_edit_draft", { connectionId: id, object }),
  objectProposeCreate: (id: string, kind: ManagedKind, sql: string) =>
    invoke<Proposal>("object_propose_create", { connectionId: id, kind, sql }),
  objectProposeReplace: (id: string, object: DbObject, sql: string, expectedDdl: string) =>
    invoke<Proposal>("object_propose_replace", { connectionId: id, object, sql, expectedDdl }),
  objectProposeDrop: (id: string, object: DbObject, cascade = false) =>
    invoke<Proposal>("object_propose_drop", { connectionId: id, object, cascade }),
  /** 查询历史，新的在前；`connectionId` 为空时列出所有连接的。 */
  editorHistory: (connectionId: string | null, search: string, limit: number) =>
    invoke<HistoryEntry[]>("editor_history", { connectionId, search, limit }),
  editorHistoryAdd: (entry: HistoryDraft) => invoke<HistoryEntry>("editor_history_add", { entry }),
  editorHistoryClear: (connectionId: string | null) =>
    invoke<number>("editor_history_clear", { connectionId }),
  editorDrafts: () => invoke<EditorDraft[]>("editor_drafts"),
  /** 用这份标签清单替换掉存的草稿（自动保存）。 */
  editorSaveDrafts: (drafts: EditorDraft[]) => invoke<void>("editor_save_drafts", { drafts }),
  editorFavorites: () => invoke<Favorite[]>("editor_favorites"),
  editorSaveFavorite: (favorite: FavoriteInput) =>
    invoke<Favorite>("editor_save_favorite", { favorite }),
  editorDeleteFavorite: (id: string) => invoke<void>("editor_delete_favorite", { id }),
  editorSnippets: () => invoke<Snippet[]>("editor_snippets"),
  editorSaveSnippet: (snippet: SnippetInput) => invoke<Snippet>("editor_save_snippet", { snippet }),
  editorDeleteSnippet: (id: string) => invoke<void>("editor_delete_snippet", { id }),

  // AI 渠道。密钥只经这里的入参进钥匙串，后端交回来的视图里没有密钥本身
  listProviders: () => invoke<ProviderView[]>("provider_list"),
  // `secrets` 不传表示不改动已存的密钥；传了时每一项见 ProviderSecrets
  saveProvider: (input: ProviderInput, secrets: ProviderSecrets | null = null) =>
    invoke<ProviderView>("provider_save", { input, secrets }),
  duplicateProvider: (id: string) => invoke<ProviderView>("provider_duplicate", { id }),
  deleteProvider: (id: string) => invoke<void>("provider_delete", { id }),
  // `id` 为 null 表示不设默认
  setDefaultProvider: (id: string | null) => invoke<void>("provider_set_default", { id }),
  /** 测试连接：按表单里的内容（可以还没保存）去渠道列一次模型，不花 token。 */
  testProvider: (input: ProviderInput, secrets: ProviderSecrets | null = null) =>
    invoke<ProviderTestReport>("provider_test", { input, secrets }),
  /** 拉取渠道的模型列表（给表单挑模型用）。 */
  providerModels: (input: ProviderInput, secrets: ProviderSecrets | null = null) =>
    invoke<string[]>("provider_models", { input, secrets }),
  /** 某个渠道最近几天的用量（含今天）。 */
  providerUsage: (id: string, days = 7) =>
    invoke<ProviderUsageReport>("provider_usage", { providerId: id, days }),
  /**
   * 发起一次对话请求，事件经 `onEvent` 逐个送到。返回完整的回复和这一次的账。
   * 事件是边收边报的：只有这次调用成功返回之后它们才算数，中途出错时返回错误。
   */
  providerStream: (id: string, request: ChatRequest, onEvent: (event: StreamEvent) => void) => {
    const channel = new Channel<StreamEvent>();
    channel.onmessage = onEvent;
    return invoke<ChatOutcome>("provider_stream", { providerId: id, request, onEvent: channel });
  },

  // AI 对话。写操作在这里只有"提议"：执行仍然只能经上面的 safetyConfirm（确认卡片），
  // 这一组命令里没有任何一个能执行写语句
  /**
   * 发起一轮对话，事件经 `onEvent` 逐个送到。返回的时候这一轮的消息已经落盘。
   * 出错时返回错误，前端重新读取这次对话。
   */
  chatSend: (input: ChatTurnInput, onEvent: (event: ChatEvent) => void) => {
    const channel = new Channel<ChatEvent>();
    channel.onmessage = onEvent;
    return invoke<ChatTurnOutcome>("chat_send", { input, onEvent: channel });
  },
  chatTakeInterrupted: () =>
    invoke<{ connectionId: string; conversationId: string } | null>("chat_take_interrupted"),
  /** 把用户在确认卡片上的决定告诉对话循环。提议已经不在等待时报错。 */
  chatDecide: (turnId: string, decision: ProposalDecision) =>
    invoke<void>("chat_decide", { turnId, decision }),
  /** 中止一轮：不再请求模型、不再执行工具；等着确认的提议按"用户中止"处理。 */
  chatCancel: (turnId: string) => invoke<void>("chat_cancel", { turnId }),
  chatConversations: (connectionId?: string | null) =>
    invoke<ConversationSummary[]>("chat_conversations", { connectionId }),
  chatSearch: (connectionId: string | null, query: string) =>
    invoke<ConversationSummary[]>("chat_search", { connectionId, query }),
  chatMessages: (conversationId: string, limit?: number, beforeId?: number) =>
    invoke<StoredMessage[]>("chat_messages", { conversationId, limit, beforeId }),
  chatDeleteConversation: (conversationId: string) =>
    invoke<void>("chat_delete_conversation", { conversationId }),
  /** 这条连接上能勾选的库 / 表（按库 / 模式分组）。只看结构。 */
  chatSchemaOptions: (connectionId: string) =>
    invoke<SchemaGroup[]>("chat_schema_options", { connectionId }),
  /** 这条连接上 AI 一次查询最多带回多少行。 */
  chatRowLimit: (connectionId: string) => invoke<number>("chat_row_limit", { connectionId }),
  chatPreferences: (connectionId: string) =>
    invoke<ChatPreferences>("chat_preferences", { connectionId }),
  /** 打开或关上某条连接的"允许发送示例数据"。默认关闭。 */
  chatSetSampleData: (connectionId: string, enabled: boolean) =>
    invoke<ChatPreferences>("chat_set_sample_data", { connectionId, enabled }),

  // P8：Redis 数据源。所有写操作（结构化编辑与控制台写命令）全部经 SafetyService 出提议，
  // 确认与执行仍然只有唯一的 safetyConfirm 出口。
  redisOverview: (connectionId: string) =>
    invoke<RedisOverview>("redis_overview", { connectionId }),
  redisSelectDb: (connectionId: string, db: number) =>
    invoke<RedisOverview>("redis_select_db", { connectionId, db }),
  redisScan: (
    connectionId: string,
    options: {
      cursor?: string | null;
      pattern?: string | null;
      count?: number | null;
      keyType?: string | null;
    } = {},
  ) =>
    invoke<RedisScanPage>("redis_scan", {
      connectionId,
      cursor: options.cursor ?? null,
      pattern: options.pattern ?? null,
      count: options.count ?? null,
      keyType: options.keyType ?? null,
    }),
  redisGetKey: (connectionId: string, key: string, limit?: number | null) =>
    invoke<RedisKeyDetail>("redis_get_key", { connectionId, key, limit: limit ?? null }),
  redisProposeMutation: (connectionId: string, mutation: RedisMutation) =>
    invoke<Proposal>("redis_propose_mutation", { connectionId, mutation }),
  redisConsoleRun: (connectionId: string, command: string) =>
    invoke<RedisConsoleOutcome>("redis_console_run", { connectionId, command }),

  // P8：MongoDB 数据源。所有写操作（文档增删改、集合新建/删除及 $out/$merge 聚合输出）全部经
  // SafetyService 出提议，确认与执行仍然只有唯一的 safetyConfirm 出口。
  mongoOverview: (connectionId: string) =>
    invoke<MongoOverview>("mongo_overview", { connectionId }),
  mongoListCollections: (connectionId: string, database: string) =>
    invoke<MongoCollectionInfo[]>("mongo_list_collections", { connectionId, database }),
  mongoFind: (connectionId: string, request: MongoFindRequest) =>
    invoke<MongoFindPage>("mongo_find", { connectionId, request }),
  mongoCollectionIndexes: (connectionId: string, database: string, collection: string) =>
    invoke<MongoIndexInfo[]>("mongo_collection_indexes", { connectionId, database, collection }),
  mongoProposeMutation: (connectionId: string, mutation: MongoMutation) =>
    invoke<Proposal>("mongo_propose_mutation", { connectionId, mutation }),
  mongoRunAggregate: (connectionId: string, request: MongoAggregateRequest) =>
    invoke<MongoAggregateOutcome>("mongo_run_aggregate", { connectionId, request }),
};

export type IpcApi = typeof realApi;

export const ipc: IpcApi = isTauri() ? realApi : createMockApi();
