//! 批量写入：导入、跨库复制、数据生成器共用的一条写入路径。
//!
//! 一次批量写入 = 一份提议 = **一个事务**。规矩：
//!
//! - 行在评估提议时就按目标列的类型逐格校验过，暂存在数据目录的一个文件里（见 `snapshot::StagingStore`）；
//!   用户确认之后才从文件里逐行读出、分批写进数据库。行再多也不会整批读进内存。
//! - 任何一行出错（包括服务器把值改成了别的）整体回滚，不留半截数据；提交途中断线按"结果未知"报告，
//!   不自动重来。行数超过硬上限时直接拒绝：拆成几次是用户的决定，自动分批提交才会留下半截。
//! - 类型以服务器为准：值以文本交给服务器按列的类型解析；写得进去，读回来必须还是交给它的那个值。
//!   找得回来的行写完之后逐格核对（`drivers::guard` 的读回核对）；MySQL / MariaDB 的事务里临时强制严格模式。
//! - 留底分三档（见 [`Shape`]）：能逐行留底的可以撤销，留不了的靠执行前的整表快照。

use serde::{Deserialize, Serialize};

use crate::{
    copy::{self, CopyCreatePreview, CopyCreateRequest, CopyDataRequest, CopyExistingPreview},
    drivers::{
        grid::RowLocator,
        guard::{
            Affect, CheckStep, InsertCapture, Locate, ReadStep, RowImage, TxStep, VerifyStep,
            WriteStep,
        },
        CellKind, DbCell, DbDriver, DbObject, DbValue, Dialect, ImageTable, ObjectKind,
        StatementKind, TxPlan,
    },
    error::{AppError, ErrorCode},
    sql::{self, Level},
};

use super::{
    audit::{OpKind, SnapshotReason, Source},
    plan::{self, Arrangement, ImageSpec},
    service::{row_cap, Body, Job, Proposal, SafetyService},
    snapshot::{Staged, StagingStore},
};
use crate::generate::{
    candidates, compile, generate, generated_error, preview_of, Compiled, GeneratePreview,
    GenerateRequest, Generator, MAX_REFERENCE_VALUES,
};
use crate::import::{
    cut, problems_error, ImportFile, ImportProblem, ImportRequest, MAX_PROBLEMS, PROBLEM_CHARS,
};

/// 一次批量写入最多这么多行。再多的事务太大（回滚日志、预写日志、持锁的时间都跟着涨），请拆成几次。
pub const MAX_LOAD_ROWS: u64 = 1_000_000;
/// 暂存的数据（压缩前）最多这么多字节。
pub const MAX_STAGED_BYTES: u64 = 1 << 30;
/// 主键由数据库生成的表逐行写入、逐行读回，每行好几次往返；超过这个行数改按批写入。
pub const SINGLE_ROW_CAP: u64 = 500;
/// 一条 INSERT 最多带这么多行（与快照恢复同一条规矩：三种数据库对单条语句的参数个数都有上限）。
const BATCH_ROWS: usize = 200;
/// 一条 INSERT 里的参数（行数 × 列数）最多这么多：MySQL 与 PostgreSQL 单条语句的参数上限是 65535，SQLite 是 32766。
const MAX_PARAMS_PER_INSERT: usize = 30_000;
/// 确认卡片上给人看的样例行数。
const SAMPLE_ROWS: usize = 5;
/// 样例里每一个值的最多字符数。
const SAMPLE_CELL_CHARS: usize = 60;

/// 怎么写进目标表。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadMode {
    /// 追加在现有数据之后。
    Append,
    /// 先清空目标表，再写入。
    Replace,
}

/// 这次写入按哪种方式留底。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// 主键值都在数据里：按批写入，写完按主键读回核对；读回的行就是写后镜像，可以撤销。
    Keyed,
    /// 主键由数据库生成：逐行写入、逐行读回（读回的行就是写后镜像），可以撤销。行数有上限。
    Numbered,
    /// 没有可用的主键：按批写入，不留逐行镜像，也没法读回核对——保护全靠执行前的整表快照。
    Bulk,
}

/// 一次批量写入要写进哪张表的哪几列。
#[derive(Debug, Clone)]
pub struct LoadTarget {
    /// 对象树里目标表的名字。
    pub table: String,
    /// 暂存的每一行里的格依次写到目标表的哪一列（列的下标）。
    pub columns: Vec<usize>,
    pub mode: LoadMode,
}

/// 评估一份批量写入的提议要用的东西。
pub struct LoadRequest {
    pub target: LoadTarget,
    pub staged: Staged,
}

/// 评估完、等用户确认的一次批量写入。
pub(crate) struct LoadJob {
    pub table: ImageTable,
    pub target: LoadTarget,
    pub staged: Staged,
    pub shape: Shape,
    /// 留不留逐行的写后镜像（撤销靠它）：行数超过逐行留底的上限就不留，保护靠整表快照。
    pub keep_images: bool,
    /// 给人看的语句（摘要加样例）。评估时写好一次，之后卡片与历史里显示的都是它。
    pub display: Vec<String>,
}

/// 目标列的类型：有类型信息用它（服务型数据库按内省到的列类型）；没有的（SQLite 的列没有固定类型）按文本。
pub(crate) fn column_kind(table: &ImageTable, index: usize) -> CellKind {
    match table.kinds.get(index) {
        Some(kind) if *kind != CellKind::Null => *kind,
        _ => CellKind::Text,
    }
}

/// 把一个文本值按目标列的类型校验成单元格：类型与值对不上就报错，不猜、不纠正——与网格编辑同一套规则。
/// `None` 是 NULL。
pub fn typed_cell(kind: CellKind, text: Option<&str>) -> Result<DbCell, String> {
    let cell = match text {
        None => DbValue::Null.to_cell(),
        Some(text) => DbCell {
            kind,
            value: Some(text.to_string()),
        },
    };
    cell.to_value().map_err(|err| err.message)?;
    Ok(cell)
}

/// 这次写入按哪种方式留底（见 [`Shape`]）。
fn shape_of(table: &ImageTable, target: &LoadTarget, rows: u64) -> Shape {
    let key_given = match &table.locator {
        RowLocator::Key { columns } => columns.iter().all(|key| target.columns.contains(key)),
        _ => false,
    };
    if key_given {
        Shape::Keyed
    } else if table.locatable_by_last_insert_id() && rows <= SINGLE_ROW_CAP {
        Shape::Numbered
    } else {
        Shape::Bulk
    }
}

fn short(name: &str) -> String {
    name.rsplit('.').next().unwrap_or(name).to_string()
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::Validation, message)
}

/// 这张表现在有多少行。
async fn current_rows(session: &dyn DbDriver, table: &ImageTable) -> Result<u64, AppError> {
    let rows = session
        .read_raw(
            &format!("SELECT count(*) FROM {}", table.qualified),
            &[],
            1,
            false,
        )
        .await?;
    rows.rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.value.as_deref())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| AppError::internal("数据库没有返回预期的数值"))
}

/// 一条写入语句的骨架：`INSERT INTO 表 (列) VALUES `，后面接各行的 `(?, …)`。
fn insert_head(dialect: Dialect, table: &ImageTable, target: &LoadTarget) -> String {
    let columns = target
        .columns
        .iter()
        .map(|&index| dialect.quote_ident(&table.info.columns[index].name))
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO {} ({columns}) VALUES ", table.qualified)
}

/// 一行的格变成参数。
fn params_of(row: &[DbCell]) -> Result<Vec<DbValue>, AppError> {
    row.iter()
        .map(DbCell::to_value)
        .collect::<Result<Vec<DbValue>, AppError>>()
}

/// 一行里要核对的格：（列的下标，交给服务器的文本）。
fn cells_of(columns: &[usize], row: &[DbCell]) -> Vec<(usize, Option<String>)> {
    columns
        .iter()
        .zip(row)
        .map(|(&column, cell)| (column, cell.value.clone()))
        .collect()
}

/// SQL Server 单次 `sp_executesql` RPC 最多允许 2100 个参数（留安全余量取 1800），且单条 `VALUES` 最多 1000 行。
const MAX_PARAMS_PER_INSERT_MSSQL: usize = 1_800;

/// 一批带多少行：列少的表每批 [`BATCH_ROWS`] 行；列多的表按方言的参数上限缩小，免得超过单句参数上限被拒绝。
pub(crate) fn batch_rows_for(dialect: Dialect, width: usize) -> usize {
    let max_params = if dialect == Dialect::Mssql {
        MAX_PARAMS_PER_INSERT_MSSQL
    } else {
        MAX_PARAMS_PER_INSERT
    };
    (max_params / width.max(1)).clamp(1, BATCH_ROWS)
}

#[cfg(test)]
pub(crate) fn batch_rows(width: usize) -> usize {
    batch_rows_for(Dialect::Postgres, width)
}

/// 确认卡片与变更历史里给人看的语句：摘要加前几行的样例。行再多，卡片上也只有这几行，
/// 但行数、列和方式写得一清二楚——执行的正是它描述的那一批。
fn load_display(
    dialect: Dialect,
    table: &ImageTable,
    target: &LoadTarget,
    staged: &Staged,
    shape: Shape,
    store: &StagingStore,
) -> Result<Vec<String>, AppError> {
    let mut out = Vec::new();
    if target.mode == LoadMode::Replace {
        out.push(format!(
            "DELETE FROM {}  -- 清空现有的数据（执行时重新清点行数）",
            table.qualified
        ));
    }
    let head = insert_head(dialect, table, target);
    let mut samples = Vec::new();
    for row in store.rows(&staged.file)?.take(SAMPLE_ROWS) {
        let row = row?;
        let placeholders = (0..row.len())
            .map(|column| dialect.placeholder(column))
            .collect::<Vec<_>>()
            .join(", ");
        let shown = plan::display(
            dialect,
            StatementKind::Insert,
            &format!("{head}({placeholders})"),
            &params_of(&row)?,
        );
        let tuple = shown.strip_prefix(&head).unwrap_or(&shown).to_string();
        let cut: String = tuple.chars().take(SAMPLE_CELL_CHARS * 2).collect();
        samples.push(if cut.len() < tuple.len() {
            format!("{cut}…")
        } else {
            cut
        });
    }
    let shown = samples.len() as u64;
    let more = staged.rows.saturating_sub(shown);
    let step = batch_rows_for(dialect, target.columns.len());
    let batches = staged.rows.div_ceil(step as u64);
    let tail = if more > 0 {
        format!("，… 其余 {more} 行写法相同")
    } else {
        String::new()
    };
    let how = if shape == Shape::Numbered {
        "逐行写入".to_string()
    } else {
        format!("分 {batches} 批，每批最多 {step} 行")
    };
    out.push(format!(
        "{head}{}{tail}  -- 共 {} 行（{how}，一个事务）",
        samples.join(", "),
        staged.rows
    ));
    Ok(out)
}

/// 写一批：一条多行 INSERT；主键值都在数据里时，紧接着按主键读回这一批、逐格核对。
/// 读回的每一行各放进自己的槽位（写后镜像），返回这些槽位。`target_columns` 是这一行里的格对应的列下标，
/// `key_slots` 是主键列在行里排第几。
#[allow(clippy::too_many_arguments)]
fn write_batch(
    plan: &mut TxPlan,
    index: usize,
    dialect: Dialect,
    head: &str,
    shape: Shape,
    keep_images: bool,
    target_columns: &[usize],
    key_slots: &[usize],
    batch: &[Vec<DbCell>],
    first_row: u64,
) -> Result<Option<Vec<usize>>, AppError> {
    let width = batch[0].len();
    let mut params = Vec::with_capacity(width * batch.len());
    let mut tuples = Vec::with_capacity(batch.len());
    for row in batch {
        let vals = params_of(row)?;
        let mut items = Vec::with_capacity(vals.len());
        for val in vals {
            if dialect == Dialect::Mssql && val == DbValue::Null {
                items.push("NULL".to_string());
            } else {
                let ph = dialect.placeholder(params.len());
                params.push(val);
                items.push(ph);
            }
        }
        tuples.push(format!("({})", items.join(", ")));
    }
    let sql = format!("{head}{}", tuples.join(", "));
    plan.push(TxStep::Write(WriteStep::counted(
        sql,
        params,
        batch.len() as u64,
    )));
    if shape != Shape::Keyed {
        return Ok(None);
    }
    let keys: Vec<Vec<DbCell>> = batch
        .iter()
        .map(|row| key_slots.iter().map(|&slot| row[slot].clone()).collect())
        .collect();
    let cells: Vec<Vec<(usize, Option<String>)>> = batch
        .iter()
        .map(|row| cells_of(target_columns, row))
        .collect();
    // 读回的每一行各放进自己的槽位：撤销计划按"一组新增镜像一行"来写
    let slots: Vec<usize> = (0..batch.len()).map(|_| plan.slot()).collect();
    plan.push(TxStep::Verify(VerifyStep {
        table: index,
        slots: slots.clone(),
        keys,
        cells,
        first_row,
    }));
    Ok(keep_images.then_some(slots))
}

/// 写一行（主键由数据库生成）：INSERT，按生成的键读回，再逐格核对读回来的那一行。
fn write_single(
    plan: &mut TxPlan,
    index: usize,
    dialect: Dialect,
    head: &str,
    target_columns: &[usize],
    row: &[DbCell],
    first_row: u64,
) -> Result<usize, AppError> {
    let vals = params_of(row)?;
    let mut params = Vec::with_capacity(vals.len());
    let mut items = Vec::with_capacity(vals.len());
    for val in vals {
        if dialect == Dialect::Mssql && val == DbValue::Null {
            items.push("NULL".to_string());
        } else {
            let ph = dialect.placeholder(params.len());
            params.push(val);
            items.push(ph);
        }
    }
    let placeholders = items.join(", ");
    plan.push(TxStep::Write(WriteStep {
        sql: format!("{head}({placeholders})"),
        params,
        expect_affected: Affect::Exactly(1),
        insert: InsertCapture::Generated,
    }));
    let slot = plan.slot();
    plan.push(TxStep::ReadBack(ReadStep::one(
        slot,
        index,
        Locate::LastInsertId,
        true,
    )));
    plan.push(TxStep::Check(CheckStep {
        table: index,
        slot,
        cells: vec![cells_of(target_columns, row)],
        first_row,
    }));
    Ok(slot)
}

impl LoadJob {
    /// 确认之后安排事务：行在这里才从暂存文件里逐行读出，整张表再大也不占内存。
    /// `current_rows` 是"清空后导入"时刚刚重新清点出来的现有行数：清空必须恰好删掉这么多。
    pub(crate) fn arrangement(
        self,
        dialect: Dialect,
        store: &StagingStore,
        current_rows: Option<u64>,
    ) -> Result<Arrangement, AppError> {
        let LoadJob {
            table,
            target,
            staged,
            shape,
            keep_images,
            display,
        } = self;
        let mut plan = TxPlan::new("批量写入", dialect);
        plan.strict();
        let index = plan.table(table.clone());
        plan.push(TxStep::Barrier);
        if let Some(rows) = current_rows {
            plan.push(TxStep::Write(WriteStep::counted(
                format!("DELETE FROM {}", table.qualified),
                Vec::new(),
                rows,
            )));
        }
        // 主键列在暂存的行里排第几（只有主键值都在数据里时用得上）
        let key_slots: Vec<usize> = match &table.locator {
            RowLocator::Key { columns } => columns
                .iter()
                .map(|key| target.columns.iter().position(|column| column == key))
                .collect::<Option<Vec<usize>>>()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let head = insert_head(dialect, &table, &target);
        let step = batch_rows_for(dialect, target.columns.len());
        let mut images = Vec::new();
        let mut batch: Vec<Vec<DbCell>> = Vec::new();
        let mut written: u64 = 0;
        let (rows, read_digest) = store.rows_digested(&staged.file)?;
        for row in rows {
            let row = row?;
            if row.len() != target.columns.len() {
                return Err(AppError::internal("暂存的行与评估时的列数不一致"));
            }
            if shape == Shape::Numbered {
                let slot = write_single(
                    &mut plan,
                    index,
                    dialect,
                    &head,
                    &target.columns,
                    &row,
                    written + 1,
                )?;
                if keep_images {
                    images.push(image_of(index, slot));
                }
            } else {
                batch.push(row);
                if batch.len() == step {
                    if let Some(slots) = write_batch(
                        &mut plan,
                        index,
                        dialect,
                        &head,
                        shape,
                        keep_images,
                        &target.columns,
                        &key_slots,
                        &batch,
                        written + 1,
                    )? {
                        images.extend(slots.into_iter().map(|slot| image_of(index, slot)));
                    }
                    batch.clear();
                }
            }
            written += 1;
        }
        if !batch.is_empty() {
            if let Some(slots) = write_batch(
                &mut plan,
                index,
                dialect,
                &head,
                shape,
                keep_images,
                &target.columns,
                &key_slots,
                &batch,
                written + 1 - batch.len() as u64,
            )? {
                images.extend(slots.into_iter().map(|slot| image_of(index, slot)));
            }
        }
        // 行数与内容都必须与评估时一模一样：确认卡片上写的是多少，写进去的就只能是多少。
        // 读出来的摘要对不上评估时记下的，就是文件在评估之后被改过——多一行、少一行、换了哪个值都算
        if read_digest.value() != staged.digest {
            let how = if written != staged.rows {
                format!("评估时 {} 行，现在是 {written} 行", staged.rows)
            } else {
                "内容与评估时的不一样".to_string()
            };
            return Err(AppError::new(
                ErrorCode::Conflict,
                format!("暂存的数据在评估之后变了（{how}），没有执行任何操作"),
            ));
        }
        plan.push(TxStep::Barrier);
        Ok(Arrangement {
            plan,
            images,
            display,
            kind: "insert",
        })
    }
}

/// 导入的一个文件：读文件、按目标列的类型逐格校验、暂存。行从文件到这里，之后与别的批量写入走同一条路
/// （[`SafetyService::propose_load`]）。读文件与压缩是纯计算，放在阻塞线程上跑。
struct Importing {
    request: ImportRequest,
    /// 目标表此刻的样子。
    table: ImageTable,
    store: StagingStore,
}

impl Importing {
    fn run(self) -> Result<(LoadTarget, Staged), AppError> {
        let Importing {
            request,
            table,
            store,
        } = self;
        if table.info.kind != ObjectKind::Table {
            return Err(invalid(format!(
                "只能往表里导入数据，「{}」不是表",
                short(&request.table)
            )));
        }
        let mut file = ImportFile::open(&request.path, request.format, &request.options)?;
        // 映射是照着预览给的。文件的列变了就对不上：让人重新预览，而不是按位置错位写进去
        if request.mapping.len() != file.columns().len() {
            return Err(invalid(format!(
                "文件里的列与预览时不一样（预览时 {} 列，现在 {} 列），请重新预览",
                request.mapping.len(),
                file.columns().len()
            )));
        }
        let mut targets: Vec<usize> = Vec::new();
        // 每一个文件列要写进的目标列与它的类型；不导入的列是 `None`
        let mut plan: Vec<Option<(usize, CellKind)>> = Vec::new();
        for (index, (spec, name)) in request.mapping.iter().zip(file.columns()).enumerate() {
            if spec.from != *name {
                return Err(invalid(format!(
                    "文件在预览之后被改过（第 {} 列预览时叫「{}」，现在是「{}」），请重新预览",
                    index + 1,
                    spec.from,
                    name
                )));
            }
            match spec.to {
                None => plan.push(None),
                Some(target) => {
                    if target >= table.info.columns.len() {
                        return Err(invalid(
                            "要写入的列不在目标表里，目标表可能变了，请重新预览",
                        ));
                    }
                    // 与 `propose_load` 同样的两条规矩，提前到这里：读整个文件之前就说明白
                    if table.info.columns[target].generated {
                        return Err(invalid(format!(
                            "「{}」是生成列，不能直接写入",
                            table.info.columns[target].name
                        )));
                    }
                    if targets.contains(&target) {
                        return Err(invalid(format!(
                            "「{}」在要写入的列里出现了两次",
                            table.info.columns[target].name
                        )));
                    }
                    plan.push(Some((target, column_kind(&table, target))));
                    targets.push(target);
                }
            }
        }
        if targets.is_empty() {
            return Err(invalid("没有选择要导入的列"));
        }
        let names: Vec<String> = plan
            .iter()
            .map(|entry| {
                entry
                    .map(|(target, _)| table.info.columns[target].name.clone())
                    .unwrap_or_default()
            })
            .collect();
        let header: Vec<String> = targets
            .iter()
            .map(|&target| table.info.columns[target].name.clone())
            .collect();
        let mut staging = store.create(&request.table, header)?;
        // 对不上的地方逐处记下来（最多 MAX_PROBLEMS 处）一起报，免得改一处、再试一次
        let mut problems: Vec<ImportProblem> = Vec::new();
        while problems.len() < MAX_PROBLEMS {
            let row = match file.next_row() {
                Ok(Some(row)) => row,
                // 文件读不下去：这一处就是原因
                Err(problem) => {
                    problems.push(problem);
                    break;
                }
                Ok(None) => break,
            };
            let line = file.line();
            let mut cells = Vec::with_capacity(targets.len());
            let mut bad = false;
            for ((value, entry), column) in row.iter().zip(&plan).zip(&names) {
                let Some((_, kind)) = entry else {
                    continue;
                };
                match typed_cell(*kind, value.as_deref()) {
                    Ok(cell) => cells.push(cell),
                    Err(reason) => {
                        bad = true;
                        // 问题列表里自己写明了是哪一列，去掉"单元格的值无效："这个前缀
                        let reason = reason
                            .strip_prefix("单元格的值无效：")
                            .unwrap_or(&reason)
                            .to_string();
                        problems.push(ImportProblem {
                            row: line,
                            column: column.clone(),
                            value: value.as_deref().map(|text| cut(text, PROBLEM_CHARS)),
                            reason,
                        });
                    }
                }
            }
            if bad {
                continue;
            }
            staging.push(&cells, MAX_STAGED_BYTES)?;
        }
        // 有任何一处对不上就不留暂存文件：`staging` 在这里被丢掉，写了一半的文件跟着删掉
        if !problems.is_empty() {
            return Err(problems_error(problems));
        }
        let staged = staging.finish()?;
        Ok((
            LoadTarget {
                table: request.table,
                columns: targets,
                mode: request.mode,
            },
            staged,
        ))
    }
}

/// 一批（或一行）的写后镜像：读回到 `slot` 里的行。
fn image_of(index: usize, slot: usize) -> ImageSpec {
    ImageSpec {
        table: index,
        kind: OpKind::Insert,
        before: None,
        after: vec![slot],
        after_known: true,
    }
}

impl SafetyService {
    /// 测试用入口（生产入口全部走带列快照核对的 [`Self::propose_load_checked`]）。
    #[cfg(test)]
    pub async fn propose_load(
        &self,
        source: Source,
        connection_id: &str,
        request: LoadRequest,
    ) -> Result<Proposal, AppError> {
        self.propose_load_checked(source, connection_id, request, None)
            .await
    }

    /// 带列快照核对的批量写入评估：确认暂存期间目标表列未重排、改名或改类型，
    /// 并在提议上记录 `expect_structure`，防止确认前表结构漂移。
    async fn propose_load_checked(
        &self,
        source: Source,
        connection_id: &str,
        request: LoadRequest,
        expected_columns: Option<&[(String, CellKind)]>,
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        let thresholds = self.settings.effective(connection_id)?;
        self.audit()?;
        let LoadRequest { target, staged } = request;
        if staged.rows > MAX_LOAD_ROWS {
            return Err(invalid(format!(
                "一次最多写入 {MAX_LOAD_ROWS} 行（这次是 {} 行）：请把数据拆成几次导入。\
                 分批提交会留下半截数据，DBHarbor 不替你拆",
                staged.rows
            )));
        }
        if target.columns.is_empty() {
            return Err(invalid("没有指定要写入哪些列"));
        }
        let table = session.image_table(&target.table).await?;
        if let Some(expected) = expected_columns {
            if expected.len() != target.columns.len() {
                return Err(AppError::new(
                    ErrorCode::Conflict,
                    "目标表的结构在准备数据期间发生了变化，请重新预览后再试",
                ));
            }
            for (&index, (exp_name, exp_kind)) in target.columns.iter().zip(expected) {
                let Some(col) = table.info.columns.get(index) else {
                    return Err(AppError::new(
                        ErrorCode::Conflict,
                        "目标表的结构在准备数据期间发生了变化，请重新预览后再试",
                    ));
                };
                if col.name != *exp_name || column_kind(&table, index) != *exp_kind {
                    return Err(AppError::new(
                        ErrorCode::Conflict,
                        format!(
                            "目标表列「{exp_name}」的结构或类型在准备数据期间发生了变化，请重新预览后再试"
                        ),
                    ));
                }
            }
        }
        let mut seen: Vec<usize> = Vec::with_capacity(target.columns.len());
        for &index in &target.columns {
            let Some(column) = table.info.columns.get(index) else {
                return Err(AppError::internal("要写入的列不在目标表里"));
            };
            if column.generated {
                return Err(invalid(format!(
                    "「{}」是生成列，不能直接写入",
                    column.name
                )));
            }
            if seen.contains(&index) {
                return Err(invalid(format!(
                    "「{}」在要写入的列里出现了两次",
                    column.name
                )));
            }
            seen.push(index);
        }
        let shape = shape_of(&table, &target, staged.rows);
        let side = self.side_effects(session.as_ref(), &table).await?;
        let current = current_rows(session.as_ref(), &table).await?;
        let cap = row_cap(&thresholds);
        let keep_images = shape != Shape::Bulk && staged.rows <= cap;
        // 整表快照：清空后导入会动到现有的行；留不了逐行镜像（没有主键、行数太多）、或者表上有触发器和级联外键时，
        // 连带的改动不在镜像里，撤销会只撤一半——这些情况都只靠快照
        let needs_snapshot = target.mode == LoadMode::Replace
            || !keep_images
            || side.triggers
            || !side.children.is_empty();
        let mut reasons = vec![format!(
            "批量写入 {} 行：{}",
            staged.rows,
            match shape {
                Shape::Keyed => "值以文本交给服务器按列的类型解析，写完按主键读回逐格核对",
                Shape::Numbered => "值以文本交给服务器按列的类型解析，每写一行就读回逐格核对",
                Shape::Bulk => "这张表没有可用的主键，写入之后没法读回核对，只核对行数",
            }
        )];
        if !keep_images && shape != Shape::Bulk {
            reasons.push(format!(
                "行数超过逐行留底的上限 {cap} 行：不留逐行的写后镜像，保护靠执行前的整表快照"
            ));
        }
        if target.mode == LoadMode::Replace {
            reasons.push(format!(
                "先清空「{}」现有的 {current} 行，再写入",
                short(&target.table)
            ));
        }
        if side.triggers {
            reasons
                .push("这张表上有触发器：一次写入可能连带改动别的表，逐行撤销不完整".to_string());
        }
        if !side.children.is_empty() {
            reasons.push(format!(
                "有级联外键指向这张表（{}）：写入触发的级联改动不在镜像里",
                side.children.join("、")
            ));
        }
        reasons.push("写入在一个事务里完成：任何一行出错整体回滚，不留半截数据".to_string());
        let (level, snapshots, companions) = if needs_snapshot {
            (
                Level::L2,
                self.snapshot_list(session.as_ref(), vec![target.table.clone()])
                    .await?,
                self.companions_of(session.as_ref(), std::slice::from_ref(&target.table))
                    .await?,
            )
        } else {
            (Level::L1, Vec::new(), Vec::new())
        };
        let display = load_display(
            session.dialect(),
            &table,
            &target,
            &staged,
            shape,
            &self.staging,
        )?;
        let rows = staged.rows;
        let expect_structure = Some((table.name.clone(), table.info.clone()));
        let job = Job {
            source,
            level,
            kind: "insert",
            table: Some(target.table.clone()),
            body: Body::Load(Box::new(LoadJob {
                table,
                target,
                staged,
                shape,
                keep_images,
                display,
            })),
            snapshots,
            companions,
            definitions: Vec::new(),
            snapshot_reason: SnapshotReason::BeforeChange,
            reasons,
            estimated: rows,
            undo_of: None,
            recycled: Vec::new(),
            blacklisted: Vec::new(),
            credentials: false,
            expect_structure,
            expect_definition: None,
        };
        self.register(connection_id, session, job).await
    }
}

impl SafetyService {
    /// 导入一个文件：读文件、按目标列的类型逐格校验、暂存，再交给 [`Self::propose_load_checked`] 评估。
    /// 这里只到提议为止，执行仍然只有确认这一条路。
    pub async fn propose_import(
        &self,
        connection_id: &str,
        request: ImportRequest,
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        self.audit()?;
        let table = session.image_table(&request.table).await?;
        let table_snapshot = table.clone();
        let importing = Importing {
            request,
            table,
            store: self.staging.clone(),
        };
        let (target, staged) = tokio::task::spawn_blocking(move || importing.run())
            .await
            .map_err(|_| {
                AppError::internal("导入的校验没有跑完（后台任务被中断），没有执行任何操作")
            })??;
        let expected: Vec<(String, CellKind)> = target
            .columns
            .iter()
            .filter_map(|&idx| {
                table_snapshot
                    .info
                    .columns
                    .get(idx)
                    .map(|col| (col.name.clone(), column_kind(&table_snapshot, idx)))
            })
            .collect();
        self.propose_load_checked(
            Source::Import,
            connection_id,
            LoadRequest { target, staged },
            Some(&expected),
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// 数据生成器：规则造出行，之后与导入走同一条路
// ---------------------------------------------------------------------------

/// "引用另一张表的值"要的候选值：(对象树里的表名, 请求里写的列名, 这一列里不同的值)。
type ReferenceValues = Vec<(String, String, Vec<String>)>;

/// 读出每一处"引用"要的候选值，只读。表和列先在内省里找：语句里的标识符用内省到的名字按方言引用，
/// 请求里写的名字不进语句。不同的值超过上限、一个值都没有，都直接报错——不悄悄只取前面的一部分，也不换成 NULL。
async fn reference_values(
    driver: &dyn DbDriver,
    request: &GenerateRequest,
) -> Result<ReferenceValues, AppError> {
    let mut wanted: Vec<(String, String)> = Vec::new();
    for rule in request.columns.iter().flatten() {
        if let Generator::Reference { table, column } = &rule.generator {
            let pair = (table.clone(), column.clone());
            if !wanted.contains(&pair) {
                wanted.push(pair);
            }
        }
    }
    let mut out: ReferenceValues = Vec::with_capacity(wanted.len());
    for (name, column) in wanted {
        let table = driver.image_table(&name).await?;
        // 列先按原名找，再不分大小写找；不分大小写对上不止一列的不算找到
        let found = table
            .info
            .columns
            .iter()
            .find(|info| info.name == column)
            .or_else(|| {
                let mut folded = table
                    .info
                    .columns
                    .iter()
                    .filter(|info| info.name.eq_ignore_ascii_case(&column));
                let first = folded.next()?;
                folded.next().is_none().then_some(first)
            })
            .ok_or_else(|| invalid(format!("「{}」里没有叫「{}」的列", short(&name), column)))?;
        let quoted = driver.dialect().quote_ident(&found.name);
        let sql = format!(
            "SELECT DISTINCT {quoted} FROM {} WHERE {quoted} IS NOT NULL",
            table.qualified
        );
        // 多读一行：读回来的行数超过上限就是超了（见 `candidates`）
        let rows = driver
            .read_raw(&sql, &[], MAX_REFERENCE_VALUES + 1, false)
            .await?;
        let what = format!("「{}」的「{}」", short(&name), found.name);
        out.push((name, column, candidates(rows.rows, &what)?));
    }
    Ok(out)
}

/// 把规则对着目标表编译好。只能往表里生成；生成列不能写（与 [`SafetyService::propose_load`] 同一条规矩）。
fn compile_for(
    request: &GenerateRequest,
    table: &ImageTable,
    candidates: &ReferenceValues,
) -> Result<Compiled, AppError> {
    if table.info.kind != ObjectKind::Table {
        return Err(invalid(format!(
            "只能往表里生成数据，「{}」不是表",
            short(&request.table)
        )));
    }
    let names: Vec<String> = table
        .info
        .columns
        .iter()
        .map(|column| column.name.clone())
        .collect();
    let nullable: Vec<bool> = table
        .info
        .columns
        .iter()
        .map(|column| column.nullable)
        .collect();
    let generated: Vec<bool> = table
        .info
        .columns
        .iter()
        .map(|column| column.generated)
        .collect();
    let kinds: Vec<CellKind> = (0..table.info.columns.len())
        .map(|index| column_kind(table, index))
        .collect();
    let lookup = |name: &str, column: &str| -> Result<Vec<String>, AppError> {
        candidates
            .iter()
            .find(|(table, target, _)| table == name && target == column)
            .map(|(_, _, values)| values.clone())
            .ok_or_else(|| AppError::internal("引用的候选值没有读出来"))
    };
    compile(request, &names, &nullable, &generated, &kinds, &lookup)
}

impl SafetyService {
    /// 数据生成器的预览：按规则造出前几行。只读——只读连接上也行；"引用另一张表的值"的候选值走只读查询。
    pub async fn preview_generate(
        &self,
        connection_id: &str,
        request: GenerateRequest,
    ) -> Result<GeneratePreview, AppError> {
        let session = self.opened(connection_id)?;
        let table = session.image_table(&request.table).await?;
        let candidates = reference_values(session.as_ref(), &request).await?;
        // 造行是纯计算，放在阻塞线程上，不占异步运行时
        tokio::task::spawn_blocking(move || {
            let compiled = compile_for(&request, &table, &candidates)?;
            preview_of(&compiled).map_err(generated_error)
        })
        .await
        .map_err(|_| AppError::internal("预览没有算完（后台任务被中断），没有执行任何操作"))?
    }

    /// 生成一批数据：按规则造出全部的行、按目标列的类型逐格校验、暂存，再交给 [`Self::propose_load`] 评估。
    /// 这里只到提议为止，执行仍然只有确认这一条路。
    pub async fn propose_generate(
        &self,
        connection_id: &str,
        request: GenerateRequest,
    ) -> Result<Proposal, AppError> {
        let session = self.writable(connection_id)?;
        self.audit()?;
        let table = session.image_table(&request.table).await?;
        let table_snapshot = table.clone();
        let candidates = reference_values(session.as_ref(), &request).await?;
        let store = self.staging.clone();
        let (target, staged) = tokio::task::spawn_blocking(move || {
            let compiled = compile_for(&request, &table, &candidates)?;
            let mut staging = store.create(&request.table, compiled.names.clone())?;
            generate(&compiled, compiled.rows, |row| {
                staging.push(row, MAX_STAGED_BYTES)
            })
            .map_err(generated_error)?;
            // 有任何一处对不上，上面已经带着问题回去了：`staging` 跟着丢掉，写了一半的文件一起删掉
            let staged = staging.finish()?;
            if staged.rows != request.rows {
                return Err(AppError::internal(
                    "生成的行数与要求的对不上，没有执行任何操作",
                ));
            }
            Ok((
                LoadTarget {
                    table: request.table,
                    columns: compiled.columns.clone(),
                    mode: request.mode,
                },
                staged,
            ))
        })
        .await
        .map_err(|_| AppError::internal("数据没有生成完（后台任务被中断），没有执行任何操作"))??;
        let expected: Vec<(String, CellKind)> = target
            .columns
            .iter()
            .filter_map(|&idx| {
                table_snapshot
                    .info
                    .columns
                    .get(idx)
                    .map(|col| (col.name.clone(), column_kind(&table_snapshot, idx)))
            })
            .collect();
        self.propose_load_checked(
            Source::Generate,
            connection_id,
            LoadRequest { target, staged },
            Some(&expected),
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// 跨库复制与类型映射：预览建表 / 经闸门建表 / 预览已有表 / 流式读源表并经 propose_load 写入
// ---------------------------------------------------------------------------

/// 跨库复制预览时从源表取出的样例行数。
const COPY_SAMPLE_ROWS: u64 = 5;

/// 列出目标连接上可以建表的非系统模式（PostgreSQL）或数据库（MySQL / MariaDB）；SQLite 返回空。
async fn available_target_schemas(
    driver: &dyn DbDriver,
    objects: &[DbObject],
    default_schema: Option<&str>,
) -> Vec<String> {
    let dialect = driver.dialect();
    if dialect == Dialect::Sqlite {
        return Vec::new();
    }
    let mut schemas: Vec<String> = Vec::new();
    let mut push_unique = |name: String| {
        if !name.is_empty() && !copy::is_system_schema(dialect, &name) && !schemas.contains(&name) {
            schemas.push(name);
        }
    };
    let query = match dialect {
        Dialect::Postgres => {
            "SELECT nspname FROM pg_namespace \
             WHERE nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') \
               AND nspname NOT LIKE 'pg_%' \
               AND has_schema_privilege(nspname, 'CREATE') \
             ORDER BY nspname"
        }
        Dialect::Mysql => {
            "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA \
             WHERE SCHEMA_NAME NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys') \
             ORDER BY SCHEMA_NAME"
        }
        Dialect::Mssql => {
            "SELECT name FROM sys.schemas \
             WHERE name NOT IN ('sys', 'INFORMATION_SCHEMA', 'guest', 'db_owner', \
               'db_accessadmin', 'db_securityadmin', 'db_ddladmin', 'db_backupoperator', \
               'db_datareader', 'db_datawriter', 'db_denydatareader', 'db_denydatawriter') \
             ORDER BY name"
        }
        Dialect::Sqlite => unreachable!(),
    };
    if let Ok(rows) = driver.read_raw(query, &[], 500, false).await {
        for row in rows.rows {
            if let Some(name) = row.first().and_then(|c| c.value.clone()) {
                push_unique(name);
            }
        }
    }
    if let Some(default) = default_schema {
        push_unique(default.to_string());
    }
    for obj in objects {
        if let Some((prefix, _)) = obj.name.split_once('.') {
            push_unique(prefix.to_string());
        }
    }
    schemas.sort();
    schemas
}

/// 读源表前几行用于跨库复制预览（只读，轻量 `LIMIT 5`，不重复跑整表 `COUNT(*)`）。
async fn sample_source_rows(
    driver: &dyn DbDriver,
    table: &ImageTable,
) -> Result<Vec<Vec<DbCell>>, AppError> {
    let visible = table.visible();
    if visible == 0 {
        return Ok(Vec::new());
    }
    let cols = table.select[..visible].join(", ");
    let sql = if driver.dialect() == Dialect::Mssql {
        format!(
            "SELECT TOP ({COPY_SAMPLE_ROWS}) {cols} FROM {}",
            table.qualified
        )
    } else {
        format!(
            "SELECT {cols} FROM {} LIMIT {COPY_SAMPLE_ROWS}",
            table.qualified
        )
    };
    let rows = driver.read_raw(&sql, &[], COPY_SAMPLE_ROWS, false).await?;
    Ok(rows.rows)
}

/// 判断两个目标名在对应方言下是不是同一张表或视图。
fn same_object_name(dialect: Dialect, a: &str, b: &str) -> bool {
    match dialect {
        Dialect::Postgres => a == b,
        Dialect::Sqlite | Dialect::Mysql | Dialect::Mssql => a.eq_ignore_ascii_case(b),
    }
}

/// 检查目标库是否已存在同名表或视图。
fn target_relation_exists(dialect: Dialect, objects: &[DbObject], qualified: &str) -> bool {
    objects.iter().any(|obj| {
        matches!(obj.kind, ObjectKind::Table | ObjectKind::View)
            && same_object_name(dialect, &obj.name, qualified)
    })
}

/// 解析「新建目标表」时的有效模式：SQLite 保留调用方原值（传了模式名即报错）；
/// PostgreSQL / MySQL 留空时回退到连接默认模式或第一个可用模式。
fn resolve_effective_schema(
    dialect: Dialect,
    requested: Option<&str>,
    default_schema: Option<&str>,
    available: &[String],
) -> Option<String> {
    if dialect == Dialect::Sqlite {
        return requested.map(str::to_string);
    }
    requested
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| default_schema.map(str::to_string))
        .or_else(|| available.first().cloned())
}

/// 防止同一条连接上把一张表复制到自身。
fn reject_self_copy(
    source_connection_id: &str,
    source_table: &str,
    target_connection_id: &str,
    target_table: &str,
    dialect: Dialect,
) -> Result<(), AppError> {
    if source_connection_id == target_connection_id
        && same_object_name(dialect, source_table, target_table)
    {
        return Err(invalid("源表和目标表是同一张表，不能复制到自身"));
    }
    Ok(())
}

impl SafetyService {
    /// 跨库复制（新建目标表）预览：只读，返回跨方言类型映射、样例行与复核过的 `CREATE TABLE` 语句。
    /// 源连接与目标连接都可以是只读的；真正建表只在 [`Self::propose_copy_create`] + 确认卡片执行。
    pub async fn preview_copy_create(
        &self,
        request: CopyCreateRequest,
    ) -> Result<CopyCreatePreview, AppError> {
        let source_session = self.opened(&request.source_connection_id)?;
        let target_session = self.opened(&request.target_connection_id)?;
        let source_table = source_session.image_table(&request.source_table).await?;
        if source_table.info.kind != ObjectKind::Table {
            return Err(invalid(format!(
                "只能复制普通表，「{}」不是表",
                short(&request.source_table)
            )));
        }
        let source_rows = current_rows(source_session.as_ref(), &source_table).await?;
        let sample_rows = sample_source_rows(source_session.as_ref(), &source_table).await?;

        let target_dialect = target_session.dialect();
        let default_schema = target_session.default_schema().await?;
        let target_objects = target_session.list_objects().await?;
        let available_schemas = available_target_schemas(
            target_session.as_ref(),
            &target_objects,
            default_schema.as_deref(),
        )
        .await;
        let effective_schema = resolve_effective_schema(
            target_dialect,
            request.target_schema.as_deref(),
            default_schema.as_deref(),
            &available_schemas,
        );

        let mut plan = copy::build_create_plan(
            source_session.dialect(),
            target_dialect,
            &source_table.info,
            effective_schema.as_deref(),
            &request.target_table,
            request.columns.as_deref(),
        )?;
        let target_exists =
            target_relation_exists(target_dialect, &target_objects, &plan.qualified_name);
        let is_self = request.source_connection_id == request.target_connection_id
            && same_object_name(target_dialect, &source_table.qualified, &plan.quoted_table);
        if is_self {
            plan.warnings
                .insert(0, "目标表与源表是同一张表，请换一个新表名".to_string());
        } else if target_exists {
            plan.warnings.insert(
                0,
                format!(
                    "目标库里已存在名为「{}」的表或视图，请换一个表名或改用「写入已有表」",
                    plan.qualified_name
                ),
            );
        }
        if source_rows > MAX_LOAD_ROWS {
            plan.warnings.push(format!(
                "源表当前有 {source_rows} 行，超过单次批量写入上限 {MAX_LOAD_ROWS} 行：可以先建表，数据需拆批复制"
            ));
        }

        Ok(CopyCreatePreview {
            source_dialect: copy::dialect_str(source_session.dialect()).to_string(),
            target_dialect: copy::dialect_str(target_dialect).to_string(),
            default_schema,
            available_schemas,
            target_table: plan.qualified_name,
            target_exists,
            source_rows,
            columns: plan.columns,
            create_sql: (!target_exists && !is_self).then_some(plan.create_sql),
            warnings: plan.warnings,
            sample_rows,
        })
    }

    /// 跨库复制（新建目标表）提议：校验并复核 `CREATE TABLE` 后交给安全闸门（来源 `Source::Copy`，L2）。
    pub async fn propose_copy_create(
        &self,
        request: CopyCreateRequest,
    ) -> Result<Proposal, AppError> {
        let source_session = self.opened(&request.source_connection_id)?;
        let target_session = self.writable(&request.target_connection_id)?;
        self.audit()?;
        let source_table = source_session.image_table(&request.source_table).await?;
        if source_table.info.kind != ObjectKind::Table {
            return Err(invalid(format!(
                "只能复制普通表，「{}」不是表",
                short(&request.source_table)
            )));
        }

        let target_dialect = target_session.dialect();
        let default_schema = target_session.default_schema().await?;
        let target_objects = target_session.list_objects().await?;
        let available_schemas = available_target_schemas(
            target_session.as_ref(),
            &target_objects,
            default_schema.as_deref(),
        )
        .await;
        let effective_schema = resolve_effective_schema(
            target_dialect,
            request.target_schema.as_deref(),
            default_schema.as_deref(),
            &available_schemas,
        );
        let plan = copy::build_create_plan(
            source_session.dialect(),
            target_dialect,
            &source_table.info,
            effective_schema.as_deref(),
            &request.target_table,
            request.columns.as_deref(),
        )?;
        reject_self_copy(
            &request.source_connection_id,
            &source_table.qualified,
            &request.target_connection_id,
            &plan.quoted_table,
            target_dialect,
        )?;
        if target_relation_exists(target_dialect, &target_objects, &plan.qualified_name) {
            return Err(AppError::new(
                ErrorCode::Conflict,
                format!(
                    "目标库里已存在名为「{}」的表或视图，请换一个表名或改用「写入已有表」",
                    plan.qualified_name
                ),
            ));
        }

        let script = sql::analyze(target_dialect, &plan.create_sql);
        if let Some(reason) = script.refused() {
            return Err(invalid(format!("建表语句未通过安全分析：{reason}")));
        }
        let [analyzed] = script.statements.as_slice() else {
            return Err(invalid("建表语句只能包含一条 CREATE TABLE 语句"));
        };
        let thresholds = self.settings.effective(&request.target_connection_id)?;
        let mut job = self
            .assess(Source::Copy, &target_session, analyzed, &[], thresholds)
            .await?;
        job.table = Some(plan.qualified_name.clone());
        job.reasons.insert(
            0,
            format!(
                "跨库复制：按类型映射从「{}」新建目标表「{}」",
                short(&source_table.name),
                plan.qualified_name
            ),
        );
        self.register(&request.target_connection_id, target_session, job)
            .await
    }

    /// 跨库复制（写入已有表）预览：只读，自动匹配同名列、检查类型兼容性并返回样例行。
    pub async fn preview_copy_existing(
        &self,
        source_connection_id: &str,
        source_table: &str,
        target_connection_id: &str,
        target_table: &str,
    ) -> Result<CopyExistingPreview, AppError> {
        let source_session = self.opened(source_connection_id)?;
        let target_session = self.opened(target_connection_id)?;
        let src = source_session.image_table(source_table).await?;
        if src.info.kind != ObjectKind::Table {
            return Err(invalid(format!(
                "只能从普通表复制数据，「{}」不是表",
                short(source_table)
            )));
        }
        let dst = target_session.image_table(target_table).await?;
        if dst.info.kind != ObjectKind::Table {
            return Err(invalid(format!(
                "只能往普通表里写入数据，「{}」不是表",
                short(target_table)
            )));
        }
        reject_self_copy(
            source_connection_id,
            &src.qualified,
            target_connection_id,
            &dst.qualified,
            target_session.dialect(),
        )?;
        let source_rows = current_rows(source_session.as_ref(), &src).await?;
        let target_rows = current_rows(target_session.as_ref(), &dst).await?;
        let sample_rows = sample_source_rows(source_session.as_ref(), &src).await?;
        let mappings =
            copy::suggest_existing_mappings(&src.info, target_session.dialect(), &dst.info);

        let mut warnings = Vec::new();
        if source_rows == 0 {
            warnings.push("源表当前为空，没有数据可以复制".to_string());
        } else if source_rows > MAX_LOAD_ROWS {
            warnings.push(format!(
                "源表有 {source_rows} 行，超过单次批量写入上限 {MAX_LOAD_ROWS} 行，无法一次复制"
            ));
        }
        let incompatible = mappings
            .iter()
            .filter(|m| m.target_name.is_some() && !m.compatible)
            .count();
        if incompatible > 0 {
            warnings.push(format!(
                "有 {incompatible} 处列映射类型存在差异或风险，请在下方逐列确认"
            ));
        }

        Ok(CopyExistingPreview {
            source_dialect: copy::dialect_str(source_session.dialect()).to_string(),
            target_dialect: copy::dialect_str(target_session.dialect()).to_string(),
            target_table: dst.name,
            source_rows,
            target_rows,
            mappings,
            target_columns: dst.info.columns,
            warnings,
            sample_rows,
        })
    }

    /// 跨库复制（复制数据到已有目标表）提议：从源表流式读取、按目标列类型逐格适配校验并写入暂存文件，
    /// 再交给 [`Self::propose_load`]（来源 `Source::Copy`）走统一的安全闸门评估。
    pub async fn propose_copy_data(&self, request: CopyDataRequest) -> Result<Proposal, AppError> {
        let source_session = self.opened(&request.source_connection_id)?;
        let target_session = self.writable(&request.target_connection_id)?;
        self.audit()?;
        let source_table = source_session.image_table(&request.source_table).await?;
        if source_table.info.kind != ObjectKind::Table {
            return Err(invalid(format!(
                "只能从普通表复制数据，「{}」不是表",
                short(&request.source_table)
            )));
        }
        let target_table = target_session.image_table(&request.target_table).await?;
        if target_table.info.kind != ObjectKind::Table {
            return Err(invalid(format!(
                "只能往普通表里写入数据，「{}」不是表",
                short(&request.target_table)
            )));
        }
        let target_dialect = target_session.dialect();
        reject_self_copy(
            &request.source_connection_id,
            &source_table.qualified,
            &request.target_connection_id,
            &target_table.qualified,
            target_dialect,
        )?;
        if request.mapping.is_empty() {
            return Err(invalid("没有选择要复制的列"));
        }

        // 解析列映射下标、目标列类型与声明类型
        struct ColPair {
            src_idx: usize,
            tgt_idx: usize,
            tgt_name: String,
            tgt_kind: Option<CellKind>,
            tgt_declared_type: String,
        }
        let mut pairs: Vec<ColPair> = Vec::with_capacity(request.mapping.len());
        let mut seen_target: Vec<usize> = Vec::with_capacity(request.mapping.len());
        for spec in &request.mapping {
            let Some(src_idx) = source_table
                .info
                .columns
                .iter()
                .position(|c| c.name == spec.source_name)
            else {
                return Err(invalid(format!(
                    "「{}」不是源表的列（源表结构可能已变化，请重新预览）",
                    spec.source_name
                )));
            };
            let Some(tgt_idx) = target_table
                .info
                .columns
                .iter()
                .position(|c| c.name == spec.target_name)
            else {
                return Err(invalid(format!(
                    "「{}」不是目标表的列（目标表结构可能已变化，请重新预览）",
                    spec.target_name
                )));
            };
            if target_table.info.columns[tgt_idx].generated {
                return Err(invalid(format!(
                    "「{}」是生成列，不能直接写入",
                    spec.target_name
                )));
            }
            if seen_target.contains(&tgt_idx) {
                return Err(invalid(format!(
                    "目标列「{}」在列映射里出现了两次",
                    spec.target_name
                )));
            }
            seen_target.push(tgt_idx);
            let tgt_kind = target_table
                .kinds
                .get(tgt_idx)
                .copied()
                .filter(|k| *k != CellKind::Null);
            let tgt_declared_type = target_table.info.columns[tgt_idx].declared_type.clone();
            pairs.push(ColPair {
                src_idx,
                tgt_idx,
                tgt_name: spec.target_name.clone(),
                tgt_kind,
                tgt_declared_type,
            });
        }

        // 快速预检行数上限，避免超限表白流式读完才报错
        let count = current_rows(source_session.as_ref(), &source_table).await?;
        if count == 0 {
            return Err(invalid("源表里没有数据可以复制"));
        }
        if count > MAX_LOAD_ROWS {
            return Err(invalid(format!(
                "一次最多复制 {MAX_LOAD_ROWS} 行（源表当前有 {count} 行）：请分批处理"
            )));
        }

        let header: Vec<String> = pairs.iter().map(|p| p.tgt_name.clone()).collect();
        let target_columns: Vec<usize> = pairs.iter().map(|p| p.tgt_idx).collect();
        let expected_columns: Vec<(String, CellKind)> = pairs
            .iter()
            .map(|p| (p.tgt_name.clone(), column_kind(&target_table, p.tgt_idx)))
            .collect();

        // 把逐格适配、gzip 压缩和写盘挪到阻塞线程池，避免在 Tokio 异步工作线程上做重磁盘 I/O
        let store = self.staging.clone();
        let stage_table = target_table.name.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<RowImage>>(4);
        let worker = tokio::task::spawn_blocking(move || -> Result<Staged, AppError> {
            let mut staging = store.create(&stage_table, header)?;
            let mut problems: Vec<ImportProblem> = Vec::new();
            let mut row_num: u64 = 0;
            for batch in rx {
                for row in batch {
                    row_num += 1;
                    if row_num > MAX_LOAD_ROWS {
                        return Err(invalid(format!(
                            "一次最多复制 {MAX_LOAD_ROWS} 行（已超过上限）：请分批处理"
                        )));
                    }
                    let mut cells = Vec::with_capacity(pairs.len());
                    let mut bad = false;
                    for pair in &pairs {
                        let Some(src_cell) = row.get(pair.src_idx) else {
                            return Err(AppError::internal("源表读出的行列数与结构不一致"));
                        };
                        match copy::adapt_cell(
                            src_cell,
                            target_dialect,
                            pair.tgt_kind,
                            &pair.tgt_declared_type,
                        ) {
                            Ok(cell) => cells.push(cell),
                            Err(reason) => {
                                bad = true;
                                let clean = reason
                                    .strip_prefix("单元格的值无效：")
                                    .unwrap_or(&reason)
                                    .to_string();
                                problems.push(ImportProblem {
                                    row: row_num,
                                    column: pair.tgt_name.clone(),
                                    value: src_cell
                                        .value
                                        .as_deref()
                                        .map(|text| cut(text, PROBLEM_CHARS)),
                                    reason: clean,
                                });
                                if problems.len() >= MAX_PROBLEMS {
                                    return Err(problems_error(problems));
                                }
                            }
                        }
                    }
                    if !bad && problems.is_empty() {
                        staging.push(&cells, MAX_STAGED_BYTES)?;
                    }
                }
            }
            if !problems.is_empty() {
                return Err(problems_error(problems));
            }
            if row_num == 0 {
                return Err(invalid("源表里没有数据可以复制"));
            }
            staging.finish()
        });

        let stream_result = source_session
            .snapshot_rows(&source_table, &mut |batch| {
                tx.send(batch).map_err(|_| invalid("暂存写入已提前中止"))
            })
            .await;
        drop(tx);

        let worker_result = worker.await.map_err(|_| {
            AppError::internal("跨库复制的数据校验没有跑完（后台任务被中断），没有执行任何操作")
        })?;
        // 优先返回阻塞线程里发现的精确校验问题或暂存错误；若阻塞线程正常收尾，再传播读取错误
        let staged = match (worker_result, stream_result) {
            (Err(worker_err), _) => return Err(worker_err),
            (Ok(_), Err(read_err)) => return Err(read_err),
            (Ok(staged), Ok(_)) => staged,
        };

        self.propose_load_checked(
            Source::Copy,
            &request.target_connection_id,
            LoadRequest {
                target: LoadTarget {
                    table: target_table.name,
                    columns: target_columns,
                    mode: request.mode,
                },
                staged,
            },
            Some(&expected_columns),
        )
        .await
    }
}
