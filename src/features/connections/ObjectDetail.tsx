import { useState } from "react";
import {
  Columns3Cog,
  Copy,
  Dices,
  FileDown,
  FileUp,
  GitCompare,
  Pencil,
  Trash2,
} from "@/components/ui/icons";
import { SegmentedControl, type SegmentedOption } from "@/components/ui/SegmentedControl";
import { Button } from "@/components/ui/Button";
import { Loading } from "@/components/ui/Loading";
import { requestRefresh, useRefreshEffect } from "@/app/events";
import { toast } from "@/stores/toast";
import { ConfirmCard } from "@/features/safety/ConfirmCard";
import { toastExecuted } from "@/features/safety/undo";
import { errorMessage } from "@/lib/error";
import { ipc } from "@/lib/ipc";
import type { AlterOp, GenerateRequest, ImportRequest, ManagedKind, Proposal } from "@/lib/types";
import { useLoader } from "@/lib/useLoader";
import { useWorkspaceStore, type DetailTab, type WorkspaceTab } from "@/stores/workspace";
import { ConnectionOverview } from "./ConnectionOverview";
import { DataTab } from "./DataTab";
import { DdlTab } from "./DdlTab";
import { GenerateDialog } from "./GenerateDialog";
import { ImportWizard } from "./ImportWizard";
import { AlterTableDialog } from "./AlterTableDialog";
import { CopyTableDialog } from "./CopyTableDialog";
import { CreateObjectDialog, DropObjectDialog, EditObjectDialog } from "./ObjectDialog";
import { SchemaDiffDialog } from "./SchemaDiffDialog";
import { TableExportDialog } from "./TableExportDialog";
import { LoadError } from "./LoadError";
import { StructureTab } from "./StructureTab";
import {
  isContainer,
  isManagedObject,
  objectDisplayName,
  objectIcon,
  objectKey,
  objectKindLabel,
} from "./objects";

const TABS: readonly SegmentedOption<DetailTab>[] = [
  { value: "structure", label: "结构" },
  { value: "data", label: "数据" },
  { value: "ddl", label: "DDL" },
];
const DDL_ONLY: readonly SegmentedOption<DetailTab>[] = [{ value: "ddl", label: "DDL" }];

/** 右侧的详情区：所选对象的结构、数据、建表语句。 */
export function ObjectDetail({ tab }: { tab: WorkspaceTab }) {
  const connectionId = tab.connectionId;
  const object = useWorkspaceStore((state) => state.selection[connectionId]);
  const clearSelection = useWorkspaceStore((state) => state.clearSelection);
  const detailTab = useWorkspaceStore((state) => state.detailTab[connectionId]);
  const setDetailTab = useWorkspaceStore((state) => state.setDetailTab);

  // 只有表和视图需要读结构；索引和触发器只看建表语句
  const tableName = object && isContainer(object) ? object.name : null;
  const {
    data: loaded,
    error,
    reload,
    fresh,
  } = useLoader(
    () => (tableName ? ipc.tableStructure(connectionId, tableName) : Promise.resolve(null)),
    `structure:${connectionId}:${object?.kind ?? ""}:${tableName ?? ""}`,
  );
  // 换了一个对象、新的结构还没读回来的时候，手上的是上一个对象的结构：不能当成这一张表的。
  // 导入向导和数据生成器打开时照着它定初始值（列的对应、每一列的规则），记下了就不改了；
  // 数据页照着它定能不能编辑、按哪几列定位一行。
  const structure = fresh ? loaded : null;
  useRefreshEffect(reload);

  // 导入：向导只读文件，评估出来的提议由确认卡片展示，执行仍然只有确认这一条路
  const [importOpen, setImportOpen] = useState(false);
  const [importProposal, setImportProposal] = useState<Proposal | null>(null);
  const [importRequest, setImportRequest] = useState<ImportRequest | null>(null);
  // 数据生成器：对话框只是算出前几行给人看，评估出来的提议同样由确认卡片展示
  const [generateOpen, setGenerateOpen] = useState(false);
  const [generateProposal, setGenerateProposal] = useState<Proposal | null>(null);
  const [generateRequest, setGenerateRequest] = useState<GenerateRequest | null>(null);
  const canImport = object?.kind === "table" && structure?.kind === "table" && !tab.readOnly;
  // 整表 / 视图导出严格只读：表与视图、只读与可写连接均可导出（仅在结构已切到当前对象时显示）
  const canExport = (object?.kind === "table" || object?.kind === "view") && structure !== null;
  const [exportOpen, setExportOpen] = useState(false);
  // Schema 对比本身只读：只读连接上也能看差异，只是不能执行
  const canCompare = object?.kind === "table" && structure?.kind === "table";
  const [compareOpen, setCompareOpen] = useState(false);
  const [diffProposal, setDiffProposal] = useState<Proposal | null>(null);
  // 跨库复制：源表可以是只读连接（把只读源库的数据复制到可写的目标库），目标连接由用户在对话框里显式选择
  const [copyOpen, setCopyOpen] = useState(false);
  // 可视化改表：对话框只按现在的结构拼语句给人看，评估出来的提议同样由确认卡片展示。
  // 它本身只读：只读连接上也能看将要执行的语句，只是不能执行
  const canAlter = canCompare;
  const [alterOpen, setAlterOpen] = useState(false);
  const [alterProposal, setAlterProposal] = useState<Proposal | null>(null);
  const [alterRequest, setAlterRequest] = useState<{
    table: string;
    ops: AlterOp[];
    /** 上一次卡片上的语句：重新评估时拼出来的必须还是这几句。 */
    statements: string[];
  } | null>(null);
  // 对象管理（视图 / 触发器 / 函数 / 存储过程）：编辑定义、以此定义新建、删除
  const isPostgres = tab.engine.toLowerCase().includes("postgres");
  const canManageObject = object !== undefined && isManagedObject(object);
  const [editObjectOpen, setEditObjectOpen] = useState(false);
  const [createFromDdl, setCreateFromDdl] = useState<{ kind: ManagedKind; sql: string } | null>(
    null,
  );
  const [dropDialogOpen, setDropDialogOpen] = useState(false);
  const [dropping, setDropping] = useState(false);
  const [objectProposal, setObjectProposal] = useState<{
    proposal: Proposal;
    mode: "replace" | "create" | "drop";
    targetKey?: string;
    toastLabel: string;
    repropose: () => Promise<Proposal>;
  } | null>(null);

  const startDropObject = async () => {
    if (!object || tab.readOnly || dropping) return;
    if (isPostgres) {
      setDropDialogOpen(true);
      return;
    }
    const target = object;
    const targetKey = objectKey(target);
    setDropping(true);
    try {
      const proposal = await ipc.objectProposeDrop(connectionId, target, false);
      setObjectProposal({
        proposal,
        mode: "drop",
        targetKey,
        toastLabel: `已删除${objectKindLabel(target.kind)}`,
        repropose: () => ipc.objectProposeDrop(connectionId, target, false),
      });
    } catch (err) {
      toast(errorMessage(err), "error");
    } finally {
      setDropping(false);
    }
  };

  const reproposeObject = async () => {
    if (!objectProposal) return;
    const current = objectProposal;
    setObjectProposal(null);
    try {
      const next = await current.repropose();
      setObjectProposal({ ...current, proposal: next });
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };
  // 提议过期后按上一次的请求重新评估：文件或对应关系已经变了就报错，不替人猜
  const reproposeImport = async () => {
    if (!importRequest) return;
    setImportProposal(null);
    try {
      setImportProposal(await ipc.importPropose(connectionId, importRequest));
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };
  // 提议过期后按上一次的请求重新评估：规则、种子、行数都在请求里，造出来的还是同一批行
  const reproposeGenerate = async () => {
    if (!generateRequest) return;
    setGenerateProposal(null);
    try {
      setGenerateProposal(await ipc.generatePropose(connectionId, generateRequest));
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };

  // 提议过期后按上一次的改动重新评估。语句是照表当下的结构拼的：表在评估之后变过的话，同样的改动拼出来的
  // 就是另一批语句（或者做不了了）——不替人重新决定，先按现在的结构拼一遍，与上一次卡片上的不一样就请人
  // 重新打开对话框核对（与导入一样：文件变了就报错）
  const reproposeAlter = async () => {
    if (!alterRequest) return;
    setAlterProposal(null);
    try {
      const plan = await ipc.alterPreview(connectionId, alterRequest.table, alterRequest.ops);
      if (JSON.stringify(plan.batch) !== JSON.stringify(alterRequest.statements)) {
        toast(
          "表的结构在评估之后变过，同样的改动拼出来的语句已经不一样了：请重新打开「修改结构」，按现在的结构核对",
          "error",
        );
        return;
      }
      setAlterProposal(await ipc.alterPropose(connectionId, alterRequest.table, alterRequest.ops));
    } catch (err) {
      toast(errorMessage(err), "error");
    }
  };

  if (!object) return <ConnectionOverview tab={tab} />;

  const Icon = objectIcon(object.kind);
  const container = isContainer(object);
  const current: DetailTab = container ? (detailTab ?? "structure") : "ddl";
  const displayName = objectDisplayName(object);

  return (
    <section
      className="object-pane flex min-w-0 flex-1 flex-col"
      aria-label={`${objectKindLabel(object.kind)} ${displayName}`}
    >
      <header className="flex min-h-12 shrink-0 flex-wrap items-center gap-2 border-b border-neutral-200 px-3 py-2 dark:border-neutral-800">
        <Icon className="h-4 w-4 shrink-0 text-neutral-500 dark:text-neutral-400" aria-hidden />
        <h2 className="truncate font-mono text-[13px] font-semibold" title={displayName}>
          {displayName}
        </h2>
        <span className="shrink-0 rounded border border-neutral-200 px-1.5 text-[10px] leading-4 text-neutral-500 dark:border-neutral-700 dark:text-neutral-400">
          {objectKindLabel(object.kind)}
        </span>
        {object.table && (
          <span
            className="hidden shrink-0 truncate font-mono text-[11px] text-neutral-400 sm:inline dark:text-neutral-500"
            title={`所属：${object.table}`}
          >
            {object.table}
          </span>
        )}
        <div className="object-actions ml-auto flex flex-wrap items-center gap-1.5">
          {canManageObject && (
            <Button size="sm" onClick={() => setEditObjectOpen(true)} data-object-edit>
              <Pencil className="h-3.5 w-3.5" aria-hidden />
              编辑定义…
            </Button>
          )}
          {canManageObject && !tab.readOnly && (
            <Button
              size="sm"
              disabled={dropping}
              onClick={() => void startDropObject()}
              data-object-drop
            >
              <Trash2 className="h-3.5 w-3.5" aria-hidden />
              删除…
            </Button>
          )}
          {canAlter && (
            <Button
              size="sm"
              title="修改结构…"
              aria-label="修改结构…"
              onClick={() => setAlterOpen(true)}
              data-alter-open
            >
              <Columns3Cog className="h-3.5 w-3.5" aria-hidden />
              <span>修改结构</span>
            </Button>
          )}
          {canCompare && (
            <Button
              size="sm"
              title="对比结构…"
              aria-label="对比结构…"
              onClick={() => setCompareOpen(true)}
              data-schema-open
            >
              <GitCompare className="h-3.5 w-3.5" aria-hidden />
              <span>对比结构</span>
            </Button>
          )}
          {canCompare && (
            <Button
              size="sm"
              title="跨库复制…"
              aria-label="跨库复制…"
              onClick={() => setCopyOpen(true)}
              data-copy-open
            >
              <Copy className="h-3.5 w-3.5" aria-hidden />
              <span>跨库复制</span>
            </Button>
          )}
          {canExport && (
            <Button
              size="sm"
              title="导出…"
              aria-label="导出…"
              onClick={() => setExportOpen(true)}
              data-table-export-open
            >
              <FileDown className="h-3.5 w-3.5" aria-hidden />
              <span>导出</span>
            </Button>
          )}
          {canImport && (
            <Button
              size="sm"
              title="导入…"
              aria-label="导入…"
              onClick={() => setImportOpen(true)}
              data-import-open
            >
              <FileUp className="h-3.5 w-3.5" aria-hidden />
              <span>导入</span>
            </Button>
          )}
          {canImport && (
            <Button
              size="sm"
              title="生成数据…"
              aria-label="生成数据…"
              onClick={() => setGenerateOpen(true)}
              data-generate-open
            >
              <Dices className="h-3.5 w-3.5" aria-hidden />
              <span>生成数据</span>
            </Button>
          )}
          <SegmentedControl
            ariaLabel="详情"
            value={current}
            options={container ? TABS : DDL_ONLY}
            onChange={(next) => setDetailTab(connectionId, next)}
          />
        </div>
      </header>
      <div className="min-h-0 flex-1 overflow-auto bg-white dark:bg-neutral-950/20">
        {current === "ddl" ? (
          <DdlTab connectionId={connectionId} object={object} />
        ) : !structure ? (
          <div className="p-4">
            {error ? (
              <LoadError error={error} connectionId={connectionId} onRetry={reload} />
            ) : (
              <Loading label="正在读取表结构…" />
            )}
          </div>
        ) : current === "structure" ? (
          <StructureTab structure={structure} onData={() => setDetailTab(connectionId, "data")} />
        ) : (
          <DataTab tab={tab} object={object} structure={structure} />
        )}
      </div>

      {exportOpen && structure && (
        <TableExportDialog
          key={object.name}
          connectionId={connectionId}
          tableName={object.name}
          structure={structure}
          onClose={() => setExportOpen(false)}
        />
      )}
      {importOpen && structure?.kind === "table" && (
        <ImportWizard
          // 换了一张表就从头开始：选过的文件和列对应是照上一张表做的
          key={object.name}
          connectionId={connectionId}
          tableName={object.name}
          structure={structure}
          onClose={() => setImportOpen(false)}
          onProposal={(proposal, request) => {
            setImportOpen(false);
            setImportRequest(request);
            setImportProposal(proposal);
          }}
        />
      )}
      {generateOpen && structure?.kind === "table" && (
        <GenerateDialog
          // 换了一张表就从头开始：规则是照上一张表的列挑的
          key={object.name}
          connectionId={connectionId}
          tableName={object.name}
          structure={structure}
          onClose={() => setGenerateOpen(false)}
          onProposal={(proposal, request) => {
            setGenerateOpen(false);
            setGenerateRequest(request);
            setGenerateProposal(proposal);
          }}
        />
      )}
      {alterOpen && structure?.kind === "table" && (
        <AlterTableDialog
          // 换了一张表就从头开始：行是照上一张表的结构排的
          key={object.name}
          connectionId={connectionId}
          tableName={object.name}
          structure={structure}
          readOnly={tab.readOnly}
          onClose={() => setAlterOpen(false)}
          onProposal={(proposal, ops) => {
            setAlterOpen(false);
            setAlterRequest({ table: object.name, ops, statements: proposal.statements });
            setAlterProposal(proposal);
          }}
        />
      )}
      {compareOpen && structure?.kind === "table" && (
        <SchemaDiffDialog
          connectionId={connectionId}
          tableName={object.name}
          readOnly={tab.readOnly}
          onClose={() => setCompareOpen(false)}
          onProposal={(proposal) => {
            setCompareOpen(false);
            setDiffProposal(proposal);
          }}
        />
      )}
      {copyOpen && structure?.kind === "table" && (
        <CopyTableDialog
          // 换了一张表就从头开始：类型映射与目标选择是照上一张表做的
          key={object.name}
          sourceConnectionId={connectionId}
          sourceTable={object.name}
          onClose={() => setCopyOpen(false)}
        />
      )}
      {alterProposal && (
        <ConfirmCard
          proposal={alterProposal}
          onClose={() => setAlterProposal(null)}
          onRepropose={() => void reproposeAlter()}
          onDone={(report) => {
            setAlterProposal(null);
            toastExecuted(connectionId, report, "已修改表结构");
            // 结构变了：结构页、数据页都要按新的样子重画
            requestRefresh();
          }}
        />
      )}
      {diffProposal && (
        <ConfirmCard
          proposal={diffProposal}
          onClose={() => setDiffProposal(null)}
          onDone={(report) => {
            setDiffProposal(null);
            toastExecuted(connectionId, report, "已修改表结构");
            // 结构变了：结构页、数据页都要按新的样子重画
            requestRefresh();
          }}
        />
      )}
      {importProposal && (
        <ConfirmCard
          proposal={importProposal}
          onClose={() => setImportProposal(null)}
          onRepropose={() => void reproposeImport()}
          onDone={(report) => {
            setImportProposal(null);
            toastExecuted(connectionId, report, "已导入");
            // 打开着的表要按导入后的数据重画
            requestRefresh();
          }}
        />
      )}
      {generateProposal && (
        <ConfirmCard
          proposal={generateProposal}
          onClose={() => setGenerateProposal(null)}
          onRepropose={() => void reproposeGenerate()}
          onDone={(report) => {
            setGenerateProposal(null);
            toastExecuted(connectionId, report, "已生成");
            // 打开着的表要按生成后的数据重画
            requestRefresh();
          }}
        />
      )}
      {editObjectOpen && canManageObject && (
        <EditObjectDialog
          key={objectKey(object)}
          connectionId={connectionId}
          object={object}
          readOnly={tab.readOnly}
          onClose={() => setEditObjectOpen(false)}
          onCreateFromDdl={(kind, ddl) => {
            setEditObjectOpen(false);
            setCreateFromDdl({ kind, sql: ddl });
          }}
          onProposal={(proposal, req) => {
            setEditObjectOpen(false);
            setObjectProposal({
              proposal,
              mode: "replace",
              toastLabel: `已更新${objectKindLabel(object.kind)}定义`,
              repropose: () =>
                ipc.objectProposeReplace(connectionId, req.object, req.sql, req.expectedDdl),
            });
          }}
        />
      )}
      {createFromDdl && (
        <CreateObjectDialog
          connectionId={connectionId}
          engine={tab.engine}
          readOnly={tab.readOnly}
          initialKind={createFromDdl.kind}
          initialSql={createFromDdl.sql}
          onClose={() => setCreateFromDdl(null)}
          onProposal={(proposal, req) => {
            setCreateFromDdl(null);
            setObjectProposal({
              proposal,
              mode: "create",
              toastLabel: `已新建${objectKindLabel(req.kind)}`,
              repropose: () => ipc.objectProposeCreate(connectionId, req.kind, req.sql),
            });
          }}
        />
      )}
      {dropDialogOpen && canManageObject && (
        <DropObjectDialog
          key={objectKey(object)}
          connectionId={connectionId}
          object={object}
          onClose={() => setDropDialogOpen(false)}
          onProposal={(proposal, cascade) => {
            setDropDialogOpen(false);
            setObjectProposal({
              proposal,
              mode: "drop",
              targetKey: objectKey(object),
              toastLabel: `已删除${objectKindLabel(object.kind)}`,
              repropose: () => ipc.objectProposeDrop(connectionId, object, cascade),
            });
          }}
        />
      )}
      {objectProposal && (
        <ConfirmCard
          proposal={objectProposal.proposal}
          onClose={() => setObjectProposal(null)}
          onRepropose={() => void reproposeObject()}
          onDone={(report) => {
            const wasDrop = objectProposal.mode === "drop";
            const droppedKey = objectProposal.targetKey;
            const label = objectProposal.toastLabel;
            setObjectProposal(null);
            toastExecuted(connectionId, report, label);
            // 仅当当前选中的仍是刚被删除的对象时才清空选中态
            const currentSelected = useWorkspaceStore.getState().selection[connectionId];
            if (
              wasDrop &&
              currentSelected &&
              (!droppedKey || objectKey(currentSelected) === droppedKey)
            ) {
              clearSelection(connectionId);
            }
            requestRefresh();
          }}
        />
      )}
    </section>
  );
}
