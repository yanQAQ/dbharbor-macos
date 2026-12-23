//! 受保护的事务：按"步骤计划"在一个事务里读镜像、写数据，并在动手之前把镜像交给调用方落盘。
//!
//! 驱动不知道什么叫"前镜像""撤销"，那是 `safety` 的事。这里只保证三件事：
//!
//! 1. 计划里的每一步都按顺序在**同一个事务**里执行，任何一步失败整体回滚；
//! 2. 第一条写语句之前必须先经过一次"屏障"——调用方把读到的镜像持久化，落盘失败即回滚。
//!    所以"先留后路再动手"由结构保证，不靠调用方自觉；
//! 3. 每一步的结果（读到的行、影响的行数、生成的主键）如实核对：与期望不符就回滚，绝不将就着往下走。
//!
//! [`run_plan`] 本身不碰任何数据库：它只通过 [`Executor`] 发出语句，所以可以用一个假的执行器
//! 把步骤机的每条规则都测到。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    drivers::{
        grid::{self, RowLocator},
        session::OpError,
        value::parse_bool,
        CellKind, DbCell, DbValue, Dialect, DriverResult, TableStructure,
    },
    error::{AppError, ErrorCode},
};

/// 一行镜像：可见列在前，隐藏的行号列（如果有）在最后。
pub type RowImage = Vec<DbCell>;

/// 整表读取时每批的行数：分批交给调用方，一张大表不会全堆在内存里。
pub(crate) const BATCH_ROWS: usize = 500;

/// 整表读取的一批数据。
pub(crate) type Batch = Result<Vec<RowImage>, AppError>;

/// 写入之后按行键读回核对时，一条语句最多读回这么多行：条件里的 OR 项与参数个数都要有界。
pub(crate) const VERIFY_CHUNK: usize = 100;

/// 屏障回调：把到目前为止读到的镜像持久化。返回错误即中止事务。
pub type GuardHook = std::sync::Arc<dyn Fn(&Captured) -> DriverResult<()> + Send + Sync>;

/// 一张要留镜像的表：怎么读它的行、怎么定位一行。
#[derive(Debug, Clone)]
pub struct ImageTable {
    /// 对象树里这张表的名字（`image_table` 收到的那个），事后按它再找这张表。
    pub name: String,
    pub info: TableStructure,
    /// 已经引用好的表名。
    pub qualified: String,
    /// 每个输出列的 SELECT 表达式（可见列在前，隐藏的行号在后）。
    pub select: Vec<String>,
    /// 每个可见列做"全列保险"比较时用的表达式。通常是列名本身；PostgreSQL 用转成文本的形式，
    /// 这样 json、数组、自定义类型都能比较（它们多半没有自己的相等运算符）。
    pub compare: Vec<String>,
    /// 每个输出列非空值的类型；为空表示按值本身判断（SQLite 的列没有固定类型）。
    pub kinds: Vec<CellKind>,
    pub locator: RowLocator,
    /// 新插入的行能不能靠"上一次插入生成的主键 / 行号"找回来。由驱动按表的定义判断：
    /// SQLite 的 `rowid` 表与 `INTEGER PRIMARY KEY`（它是 rowid 的别名）可以；MySQL 的 `AUTO_INCREMENT`、
    /// PostgreSQL 的自增列可以；普通主键不行（没有用到自增，数据库不会报告新行的主键）；
    /// PostgreSQL 的 `ctid` 也不行（新行的 `ctid` 无从得知）。
    pub auto_key: bool,
}

impl ImageTable {
    /// 可见列数。
    pub fn visible(&self) -> usize {
        self.info.columns.len()
    }

    /// 输出列数：可见列加上隐藏的行号列（如果有）。
    pub fn width(&self) -> usize {
        self.select.len()
    }

    /// 有没有可以定位一行的列。
    pub fn locatable(&self) -> bool {
        !matches!(self.locator, RowLocator::None)
    }

    /// 能不能单靠"上一次插入生成的主键"定位新插入的行（见 [`ImageTable::auto_key`]）。
    pub fn locatable_by_last_insert_id(&self) -> bool {
        self.auto_key
    }

    /// 一行镜像的定位键，与网格的 `GridRow::key` 同构（行号在带保险时连同全部可见列）。
    pub fn key_of(&self, image: &[DbCell]) -> Vec<DbCell> {
        let visible = self.visible();
        match &self.locator {
            RowLocator::Key { columns } => {
                columns.iter().map(|&index| image[index].clone()).collect()
            }
            RowLocator::Hidden { guard, .. } => {
                let mut key: Vec<DbCell> = image[visible..].to_vec();
                if *guard {
                    key.extend(image[..visible].iter().cloned());
                }
                key
            }
            RowLocator::None => Vec::new(),
        }
    }

    /// 这一列做比较时用的表达式。
    fn compare(&self, index: usize) -> &str {
        &self.compare[index]
    }
}

fn internal(message: impl Into<String>) -> AppError {
    AppError::internal(message)
}

/// 怎么找到要读的那（几）行。
#[derive(Debug, Clone)]
pub enum Locate {
    /// 按行键定位（[`ImageTable::key_of`] 的产物），恰好一行。
    Key(Vec<DbCell>),
    /// 按条件定位，可能命中多行：条件文本来自已经解析过的语句，参数单独绑定。
    Where {
        clause: String,
        params: Vec<DbValue>,
    },
    /// 按 `slot` 里第 `row` 行的**期望值**定位：那一行镜像先套用 `set`（某几列被语句改成了新值），
    /// 再用定位列去找。UPDATE 改过的行用它来读"写后镜像"——即使主键被一起改了也找得到。
    Expected {
        slot: usize,
        row: usize,
        set: Vec<(usize, DbValue)>,
    },
    /// 上一次 INSERT 生成的主键 / 行号。
    LastInsertId,
    /// 按"行键 + 全部可见列"定位：行还在，而且每一列都还是留底时的样子。
    /// 撤销时用它做冲突检测——只要有一列被别处改过，就一行都不动。
    Row {
        key: Vec<DbCell>,
        cells: Vec<DbValue>,
    },
}

/// 读镜像时对行数的期望。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// 必须恰好一行：多了少了都说明数据与预期不符。
    One,
    /// 必须一行都没有（把删掉的行放回去之前，先确认它的位置还空着）。
    None,
    /// 至多这些行；多出来的会导致回滚。
    Any { limit: u64 },
}

impl Expect {
    /// SQL 里 `LIMIT` 的值：多取一行，才能发现"比上限多"。
    fn fetch(&self) -> u64 {
        match self {
            Expect::One | Expect::None => 2,
            Expect::Any { limit } => limit.saturating_add(1),
        }
    }

    /// 读回来的行数是否满足期望。
    fn satisfied_by(&self, rows: usize) -> bool {
        match self {
            Expect::One => rows == 1,
            Expect::None => rows == 0,
            Expect::Any { limit } => rows as u64 <= *limit,
        }
    }
}

/// INSERT 之后怎么拿到新行的定位值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InsertCapture {
    /// 新行的定位值由语句本身给出（主键写在 INSERT 的列里），不需要额外读取。
    Given,
    /// 新行的定位值是数据库生成的：INSERT 之后读一次自增主键 / 行号。
    Generated,
}

#[derive(Debug, Clone)]
pub struct ReadStep {
    /// 读到的行放进哪个槽位。
    pub slot: usize,
    pub table: usize,
    pub locate: Locate,
    /// 给读到的行加锁（`FOR UPDATE`）。SQLite 靠 `BEGIN IMMEDIATE` 独占写入，用不上它。
    pub lock: bool,
    pub expect: Expect,
}

impl ReadStep {
    pub fn one(slot: usize, table: usize, locate: Locate, lock: bool) -> Self {
        Self {
            slot,
            table,
            locate,
            lock,
            expect: Expect::One,
        }
    }
}

/// 一条写语句必须影响多少行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Affect {
    /// 不核对。
    Any,
    /// 必须恰好这么多。
    Exactly(u64),
    /// 必须等于某个槽位里读到的行数：按条件写入时，实际命中的行必须正是留过镜像的那些。
    RowsIn(usize),
}

#[derive(Debug, Clone)]
pub struct WriteStep {
    pub sql: String,
    pub params: Vec<DbValue>,
    pub expect_affected: Affect,
    pub insert: InsertCapture,
}

impl WriteStep {
    /// 一条必须恰好命中一行的写语句（网格编辑的 UPDATE / DELETE）。
    pub fn exact(sql: String, params: Vec<DbValue>) -> Self {
        Self {
            sql,
            params,
            expect_affected: Affect::Exactly(1),
            insert: InsertCapture::Given,
        }
    }

    /// 一条只核对总行数、不读自增主键的写语句。
    pub fn counted(sql: String, params: Vec<DbValue>, expect_affected: u64) -> Self {
        Self {
            sql,
            params,
            expect_affected: Affect::Exactly(expect_affected),
            insert: InsertCapture::Given,
        }
    }
}

/// 按条件写入之后，给留过底的每一行读一次写后镜像：`from` 槽位里有几行，就读几行，
/// 而且每一行都必须找得到（找不到说明写入的结果与预期不符，整体回滚）。
/// 读到的行按下标放进 `into`，与 `from` 里的写前镜像一一对应。
#[derive(Debug, Clone)]
pub struct ReadManyStep {
    pub into: usize,
    pub from: usize,
    pub table: usize,
    /// 与 [`Locate::Expected`] 的 `set` 相同：语句把这些列改成了新值。
    pub set: Vec<(usize, DbValue)>,
    pub lock: bool,
}

/// 写入之后的核对：按行键读回一批行，逐格比对。交给服务器的值必须原样在表里——
/// 服务器把它改成别的（截掉的长文本、舍入过的小数、非严格模式下换成的零值……）就在这里拦下，整体回滚。
///
/// 读回的每一行各放进 `slots` 里自己的槽位（与 `keys` 一一对应）：批量写入靠它们留下写后镜像，之后可以撤销——
/// 撤销计划按"一组新增镜像一行"来写，所以每一行都得是单独的一组。
/// `first_row` 是这一批的第一行在整批数据里的行号（从 1 起），报错时指出来。
#[derive(Debug, Clone, PartialEq)]
pub struct VerifyStep {
    pub table: usize,
    /// 每一行读回之后放进哪个槽位，与 `keys` 一一对应。
    pub slots: Vec<usize>,
    /// 每一行的定位键，与 `cells` 一一对应。
    pub keys: Vec<Vec<DbCell>>,
    /// 每一行要核对的那几列：（列的下标，交给服务器的文本；`None` 表示交的是 NULL）。
    pub cells: Vec<Vec<(usize, Option<String>)>>,
    pub first_row: u64,
}

/// 对已经读回某个槽位的行做同样的比对：逐行写入之后，写后镜像已经在槽位里了，不必再读一次。
#[derive(Debug, Clone, PartialEq)]
pub struct CheckStep {
    pub table: usize,
    pub slot: usize,
    /// 与槽位里的行一一对应。
    pub cells: Vec<Vec<(usize, Option<String>)>>,
    pub first_row: u64,
}

#[derive(Debug, Clone)]
pub enum TxStep {
    /// 读写前镜像。必须在第一条写语句之前，并且经过一次屏障落盘。
    Read(ReadStep),
    /// 读写后镜像：写在语句之后，按留底的那一行（或生成的自增主键）找回来。
    ReadBack(ReadStep),
    ReadMany(ReadManyStep),
    Write(WriteStep),
    /// 写入之后按行键读回一批行并逐格核对（见 [`VerifyStep`]）。
    Verify(VerifyStep),
    /// 逐格核对某个槽位里已经读回的行（见 [`CheckStep`]）。
    Check(CheckStep),
    /// 把目前读到的镜像交给调用方落盘。第一条写语句之前、最后一条写语句之后必须各有一次。
    Barrier,
}

/// 一次受保护的事务：读哪些行、写哪些语句、什么时候落盘。
#[derive(Debug, Clone)]
pub struct TxPlan {
    /// 写进错误信息里的名词，例如"本次修改""撤销"。
    pub noun: String,
    pub dialect: Dialect,
    pub tables: Vec<ImageTable>,
    /// 槽位（存放读到的镜像）的个数。
    pub slots: usize,
    pub steps: Vec<TxStep>,
    /// 这次事务里不合列类型的值必须被服务器拒绝，而不是悄悄改成别的值（见 [`TxPlan::strict`]）。
    pub(crate) strict: bool,
}

impl TxPlan {
    pub fn new(noun: impl Into<String>, dialect: Dialect) -> Self {
        Self {
            noun: noun.into(),
            dialect,
            tables: Vec::new(),
            slots: 0,
            steps: Vec::new(),
            strict: false,
        }
    }

    /// 要求这次事务在"严格模式"下写入：交给服务器的值不合列的类型时，服务器必须报错，不许改成别的值
    /// 再往下走。MySQL / MariaDB 默认就是严格的，但旧版本或改过 `sql_mode` 的服务器不是——批量写入的事务
    /// 由驱动在开始前临时加上严格模式、结束后还原。别的数据库本来就严格，这个标记对它们没有作用。
    pub fn strict(&mut self) {
        self.strict = true;
    }

    /// 登记一张表，返回它的下标。
    pub fn table(&mut self, table: ImageTable) -> usize {
        self.tables.push(table);
        self.tables.len() - 1
    }

    /// 申请一个槽位，返回它的下标。
    pub fn slot(&mut self) -> usize {
        self.slots += 1;
        self.slots - 1
    }

    pub fn push(&mut self, step: TxStep) {
        self.steps.push(step);
    }

    /// 计划里真正发往数据库的语句条数（屏障不算）：整次提交的等待时间按它累加。
    pub fn statements(&self) -> usize {
        self.steps
            .iter()
            .map(|step| match step {
                TxStep::Barrier | TxStep::Check(_) => 0,
                // 读回核对按每条语句读回的行数分段
                TxStep::Verify(verify) => verify.keys.len().div_ceil(VERIFY_CHUNK),
                _ => 1,
            })
            .sum::<usize>()
            .max(1)
    }

    /// 结构检查：下标都在范围内；写前镜像必须先经过屏障落盘，写语句之后必须再有一次屏障；
    /// 自增主键先读后用。不合格的计划一个语句都不会发出。
    pub fn validate(&self) -> DriverResult<()> {
        // 见到过屏障；以及上一次屏障之后有没有写过语句。只读的计划不需要屏障：没有写语句就不检查
        let mut barriered = false;
        let mut wrote = false;
        let mut insert_id_ready = false;
        for step in &self.steps {
            match step {
                TxStep::Read(read) | TxStep::ReadBack(read) => {
                    if read.table >= self.tables.len() || read.slot >= self.slots {
                        return Err(internal("事务计划引用了不存在的表或槽位"));
                    }
                    if matches!(step, TxStep::Read(_)) && wrote {
                        // 写语句之后又去读新的写前镜像：它要保护的那条写语句之前没有落盘的机会
                        return Err(internal("事务计划在写语句之后又读写前镜像，中间没有屏障"));
                    }
                    match &read.locate {
                        Locate::Expected { slot, .. } if *slot >= self.slots => {
                            return Err(internal("事务计划引用了不存在的槽位"));
                        }
                        Locate::LastInsertId => {
                            if !insert_id_ready {
                                return Err(internal(
                                    "事务计划在生成自增主键的 INSERT 之前就用了它",
                                ));
                            }
                            if !self.tables[read.table].locatable_by_last_insert_id() {
                                return Err(internal("这张表不能靠自增主键定位新插入的行"));
                            }
                        }
                        _ => {}
                    }
                }
                TxStep::ReadMany(many) => {
                    if many.into >= self.slots
                        || many.from >= self.slots
                        || many.table >= self.tables.len()
                    {
                        return Err(internal("事务计划引用了不存在的表或槽位"));
                    }
                }
                TxStep::Write(write) => {
                    if let Affect::RowsIn(slot) = write.expect_affected {
                        if slot >= self.slots {
                            return Err(internal("事务计划引用了不存在的槽位"));
                        }
                    }
                    if !barriered {
                        return Err(internal("事务计划里第一条写语句之前没有屏障"));
                    }
                    wrote = true;
                    // 自增主键只对紧跟着的那条 INSERT 有效
                    insert_id_ready = write.insert == InsertCapture::Generated;
                }
                TxStep::Verify(verify) => {
                    let in_range = verify.table < self.tables.len()
                        && verify.slots.iter().all(|&slot| slot < self.slots);
                    let keys_fit = match self.tables.get(verify.table) {
                        Some(ImageTable {
                            locator: RowLocator::Key { columns },
                            ..
                        }) => verify.keys.iter().all(|key| key.len() == columns.len()),
                        _ => false,
                    };
                    if !in_range || !keys_fit {
                        return Err(internal(
                            "事务计划的读回核对引用了不存在的表或槽位，或者不是按主键读回",
                        ));
                    }
                    if verify.keys.is_empty()
                        || verify.keys.len() != verify.cells.len()
                        || verify.keys.len() != verify.slots.len()
                    {
                        return Err(internal(
                            "事务计划的读回核对里，定位键、要核对的格与槽位的个数对不上",
                        ));
                    }
                    if !barriered {
                        return Err(internal("事务计划里读回核对出现在第一条屏障之前"));
                    }
                }
                TxStep::Check(check) => {
                    if check.table >= self.tables.len() || check.slot >= self.slots {
                        return Err(internal("事务计划引用了不存在的表或槽位"));
                    }
                    if !barriered {
                        return Err(internal("事务计划里逐格核对出现在第一条屏障之前"));
                    }
                }
                TxStep::Barrier => {
                    barriered = true;
                    wrote = false;
                }
            }
        }
        if wrote {
            return Err(internal("事务计划里最后一条写语句之后没有屏障"));
        }
        Ok(())
    }
}

/// 步骤机执行过程中收集到的全部事实。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Captured {
    /// 每个槽位里读到的行镜像。
    pub slots: Vec<Vec<RowImage>>,
    /// 每条写语句实际影响的行数，按执行次序。
    pub affected: Vec<u64>,
    /// 最近一次 INSERT 生成的自增主键 / 行号。
    pub insert_id: Option<i64>,
}

impl Captured {
    pub fn total_affected(&self) -> u64 {
        self.affected.iter().sum()
    }
}

/// 驱动提供的执行原语。三个驱动各自在一个已开启的事务上实现它。
#[async_trait]
pub(crate) trait Executor {
    type Error: Into<OpError>;
    /// 执行一条 SELECT，把每一行按 `table` 的列定义变成镜像。
    async fn read(
        &mut self,
        sql: &str,
        params: &[DbValue],
        table: &ImageTable,
    ) -> Result<Vec<RowImage>, Self::Error>;
    /// 执行一条写语句，返回影响的行数。
    async fn write(&mut self, step: &WriteStep) -> Result<u64, Self::Error>;
    /// 上一次 INSERT 生成的自增主键 / 行号。
    async fn last_insert_id(&mut self) -> Result<i64, Self::Error>;
}

fn aborted(plan: &TxPlan, reason: impl std::fmt::Display) -> AppError {
    AppError::new(
        ErrorCode::Conflict,
        format!("{}中止：{reason}，事务已整体回滚", plan.noun),
    )
}

/// 一条读镜像语句的定位条件与参数。
fn locate_clause(
    plan: &TxPlan,
    read: &ReadStep,
    captured: &Captured,
) -> DriverResult<(String, Vec<DbValue>)> {
    let table = &plan.tables[read.table];
    let dialect = plan.dialect;
    let mut params: Vec<DbValue> = Vec::new();
    let bind = |expr: &str, value: DbValue, params: &mut Vec<DbValue>| -> String {
        if dialect == Dialect::Mssql && value == DbValue::Null {
            return format!("{expr} IS NULL");
        }
        params.push(value);
        dialect.null_safe_eq(expr, &dialect.placeholder(params.len() - 1))
    };
    let clause = match &read.locate {
        Locate::Key(key) => grid::locate_row(
            dialect,
            &table.info,
            &table.qualified,
            &table.locator,
            key,
            &mut params,
        )?,
        Locate::Where {
            clause,
            params: values,
        } => {
            params.extend(values.iter().cloned());
            clause.clone()
        }
        Locate::Expected { slot, row, set } => {
            let image = captured
                .slots
                .get(*slot)
                .and_then(|rows| rows.get(*row))
                .ok_or_else(|| internal("事务计划引用了还没读到的镜像"))?;
            let mut expected: Vec<DbValue> = image[..table.visible()]
                .iter()
                .map(DbCell::to_value)
                .collect::<Result<_, _>>()?;
            for (index, value) in set {
                let slot_value = expected
                    .get_mut(*index)
                    .ok_or_else(|| internal("事务计划要改的列不在表里"))?;
                *slot_value = value.clone();
            }
            match &table.locator {
                RowLocator::Key { columns } => columns
                    .iter()
                    .map(|&index| bind(table.compare(index), expected[index].clone(), &mut params))
                    .collect::<Vec<_>>()
                    .join(" AND "),
                // `rowid` 在 UPDATE 之后不变：照旧行号找。
                // PostgreSQL 的 `ctid` 在 UPDATE 之后会变，旧行号指向的是已经作废的旧版本，
                // 所以带保险的行号不能用来找写后镜像，只能按全部列的期望值去找。
                RowLocator::Hidden { expr, guard, .. } => {
                    let mut terms = Vec::new();
                    if !*guard {
                        terms.push(bind(expr, image[table.visible()].to_value()?, &mut params));
                    }
                    if *guard {
                        for (index, value) in expected.iter().enumerate() {
                            terms.push(bind(table.compare(index), value.clone(), &mut params));
                        }
                    }
                    terms.join(" AND ")
                }
                RowLocator::None => return Err(internal("这张表没有可以定位行的列")),
            }
        }
        Locate::LastInsertId => {
            let id = captured
                .insert_id
                .ok_or_else(|| internal("还没有读取自增主键"))?;
            grid::locate_row(
                dialect,
                &table.info,
                &table.qualified,
                &table.locator,
                &[DbValue::Int(id).to_cell()],
                &mut params,
            )?
        }
        // 先按行键找到那一行，再要求每个可见列都与留底时相等（按文本比较，NULL 也算相等）
        Locate::Row { key, cells } => image_clause(dialect, table, key, cells, &mut params)?,
    };
    Ok((clause, params))
}

/// 定位一行，并要求它的每个可见列都还是 `cells` 时的样子。参数先绑定定位键，再绑定各个列。
///
/// 行号可能已经作废（PostgreSQL 的 `ctid` 在每次写入之后都会变）：带保险的行号只认列，不认行号；
/// 主键和不会变的行号（SQLite 的 `rowid`）照旧用来定位，全列比对只比其余的列。
pub(crate) fn image_clause(
    dialect: Dialect,
    table: &ImageTable,
    key: &[DbCell],
    cells: &[DbValue],
    params: &mut Vec<DbValue>,
) -> DriverResult<String> {
    if cells.len() != table.visible() {
        return Err(internal("留底的列数与表结构不一致"));
    }
    let bind = |expr: &str, value: DbValue, params: &mut Vec<DbValue>| -> String {
        if dialect == Dialect::Mssql && value == DbValue::Null {
            return format!("{expr} IS NULL");
        }
        params.push(value);
        dialect.null_safe_eq(expr, &dialect.placeholder(params.len() - 1))
    };
    let mut terms = Vec::new();
    // 定位条件已经比过主键列：全列保险只比其余的列
    let mut keys: Vec<usize> = Vec::new();
    match &table.locator {
        RowLocator::Key { columns } => {
            keys = columns.clone();
            terms.push(grid::locate_row(
                dialect,
                &table.info,
                &table.qualified,
                &table.locator,
                key,
                params,
            )?);
        }
        RowLocator::Hidden { guard: false, .. } => {
            terms.push(grid::locate_row(
                dialect,
                &table.info,
                &table.qualified,
                &table.locator,
                key,
                params,
            )?);
        }
        RowLocator::Hidden { guard: true, .. } => {}
        RowLocator::None => return Err(internal("这张表没有可以定位行的列")),
    }
    for (index, cell) in cells.iter().enumerate() {
        if keys.contains(&index) {
            continue;
        }
        terms.push(bind(&table.compare[index], cell.clone(), params));
    }
    Ok(terms.join(" AND "))
}

/// 读镜像的语句：多取一行用来发现行数不符；需要加锁时 PostgreSQL/MySQL 用 `FOR UPDATE`，SQL Server 用 `WITH (UPDLOCK, ROWLOCK)`。
fn read_sql(plan: &TxPlan, table: &ImageTable, clause: &str, read: &ReadStep) -> String {
    if plan.dialect == Dialect::Mssql {
        let hint = if read.lock {
            " WITH (UPDLOCK, ROWLOCK)"
        } else {
            ""
        };
        return format!(
            "SELECT TOP ({}) {} FROM {}{} WHERE {}",
            read.expect.fetch(),
            table.select.join(", "),
            table.qualified,
            hint,
            clause
        );
    }
    let mut sql = format!(
        "SELECT {} FROM {} WHERE {}",
        table.select.join(", "),
        table.qualified,
        clause
    );
    sql.push_str(&format!(" LIMIT {}", read.expect.fetch()));
    // SQLite 靠 `BEGIN IMMEDIATE` 独占写入，它也不支持 `FOR UPDATE`
    if read.lock && plan.dialect != Dialect::Sqlite {
        sql.push_str(" FOR UPDATE");
    }
    sql
}

/// 按计划走完一个事务。事务本身由调用方（驱动）开启和提交：这里只负责顺序与核对，
/// 返回错误时调用方必须回滚。
pub(crate) async fn run_plan<E: Executor>(
    plan: &TxPlan,
    hook: &GuardHook,
    exec: &mut E,
) -> Result<Captured, OpError> {
    plan.validate().map_err(OpError::from)?;
    let mut captured = Captured {
        slots: vec![Vec::new(); plan.slots],
        ..Captured::default()
    };
    for step in &plan.steps {
        match step {
            TxStep::Read(read) | TxStep::ReadBack(read) => {
                let table = &plan.tables[read.table];
                let (clause, params) =
                    locate_clause(plan, read, &captured).map_err(OpError::from)?;
                let rows = exec
                    .read(&read_sql(plan, table, &clause, read), &params, table)
                    .await
                    .map_err(Into::into)?;
                if !read.expect.satisfied_by(rows.len()) {
                    let expected = match read.expect {
                        Expect::One if matches!(read.locate, Locate::Row { .. }) => {
                            // 撤销前的冲突检测：这一行必须还是留底时的样子
                            return Err(OpError::fatal(AppError::new(
                                ErrorCode::Conflict,
                                format!(
                                    "{}中止：留底的那一行已经不是留底时的样子（被别处改动或删除了），什么都没有改动",
                                    plan.noun
                                ),
                            )));
                        }
                        Expect::One => "恰好 1 行".to_string(),
                        Expect::None => "0 行（这一行的位置应当空着）".to_string(),
                        Expect::Any { limit } => format!("至多 {limit} 行"),
                    };
                    return Err(OpError::fatal(aborted(
                        plan,
                        format!("定位到的行应有 {expected}，实际读到 {} 行", rows.len()),
                    )));
                }
                captured.slots[read.slot] = rows;
            }
            TxStep::ReadMany(many) => {
                let table = &plan.tables[many.table];
                let rows = captured.slots[many.from].len();
                for row in 0..rows {
                    let read = ReadStep {
                        slot: many.into,
                        table: many.table,
                        locate: Locate::Expected {
                            slot: many.from,
                            row,
                            set: many.set.clone(),
                        },
                        lock: many.lock,
                        expect: Expect::One,
                    };
                    let (clause, params) =
                        locate_clause(plan, &read, &captured).map_err(OpError::from)?;
                    let found = exec
                        .read(&read_sql(plan, table, &clause, &read), &params, table)
                        .await
                        .map_err(Into::into)?;
                    if found.len() != 1 {
                        return Err(OpError::fatal(aborted(
                            plan,
                            format!(
                                "写入之后有行找不到了：应读回 {rows} 行的写后镜像，第 {} 行没有找到",
                                row + 1
                            ),
                        )));
                    }
                    captured.slots[many.into].extend(found);
                }
            }
            TxStep::Write(write) => {
                let affected = exec.write(write).await.map_err(Into::into)?;
                match write.expect_affected {
                    Affect::Any => {}
                    Affect::Exactly(expected) if expected == affected => {}
                    Affect::RowsIn(slot) if captured.slots[slot].len() as u64 == affected => {}
                    _ => {
                        let expected = match write.expect_affected {
                            Affect::Exactly(expected) => expected,
                            Affect::RowsIn(slot) => captured.slots[slot].len() as u64,
                            Affect::Any => unreachable!(),
                        };
                        return Err(OpError::fatal(aborted(
                            plan,
                            format!("语句应影响 {expected} 行，实际影响 {affected} 行"),
                        )));
                    }
                }
                captured.affected.push(affected);
                if write.insert == InsertCapture::Generated {
                    captured.insert_id = Some(exec.last_insert_id().await.map_err(Into::into)?);
                }
            }
            TxStep::Verify(verify) => {
                verify_rows(plan, verify, &mut captured, exec).await?;
            }
            TxStep::Check(check) => {
                let table = &plan.tables[check.table];
                let found = &captured.slots[check.slot];
                if found.len() < check.cells.len() {
                    return Err(OpError::fatal(aborted(
                        plan,
                        format!(
                            "写入之后有行找不到了：这一批应读回 {} 行的写后镜像，实际只有 {} 行",
                            check.cells.len(),
                            found.len()
                        ),
                    )));
                }
                for (offset, (image, expected)) in found.iter().zip(&check.cells).enumerate() {
                    check_cells(
                        plan,
                        table,
                        image,
                        expected,
                        check.first_row + offset as u64,
                    )
                    .map_err(OpError::fatal)?;
                }
            }
            TxStep::Barrier => hook(&captured).map_err(OpError::from)?,
        }
    }
    Ok(captured)
}

/// 读回核对的语句：按行键逐行定位，用 `OR` 连起来。返回语句与参数。
fn verify_sql(
    plan: &TxPlan,
    table: &ImageTable,
    keys: &[Vec<DbCell>],
) -> DriverResult<(String, Vec<DbValue>)> {
    let mut params: Vec<DbValue> = Vec::new();
    let mut terms = Vec::with_capacity(keys.len());
    for key in keys {
        terms.push(format!(
            "({})",
            grid::locate_row(
                plan.dialect,
                &table.info,
                &table.qualified,
                &table.locator,
                key,
                &mut params,
            )?
        ));
    }
    // 多取一行用来发现"读回的行比键的个数多"
    let sql = if plan.dialect == Dialect::Mssql {
        format!(
            "SELECT TOP ({}) {} FROM {} WHERE {}",
            keys.len() + 1,
            table.select.join(", "),
            table.qualified,
            terms.join(" OR "),
        )
    } else {
        format!(
            "SELECT {} FROM {} WHERE {} LIMIT {}",
            table.select.join(", "),
            table.qualified,
            terms.join(" OR "),
            keys.len() + 1
        )
    };
    Ok((sql, params))
}

/// 这一行镜像的定位键是不是 `key`。键值在服务器那头可能被规范化过（`007` 存成 `7`），所以按值比，不按文本比。
fn same_key(table: &ImageTable, image: &[DbCell], key: &[DbCell]) -> bool {
    let RowLocator::Key { columns } = &table.locator else {
        return false;
    };
    columns.len() == key.len()
        && columns.iter().zip(key).all(|(&index, given)| {
            image.get(index).is_some_and(|stored| {
                same_value(
                    compare_kind(table, index, stored),
                    given.value.as_deref(),
                    stored,
                )
            })
        })
}

/// 报错时给人看的值：NULL 照实写，其余截到 60 个字符。
fn shown(value: Option<&str>) -> String {
    match value {
        None => "NULL".to_string(),
        Some(text) if text.chars().count() > 60 => {
            format!("「{}…」", text.chars().take(60).collect::<String>())
        }
        Some(text) => format!("「{text}」"),
    }
}

/// 逐格核对一行：交给服务器的每一个值都必须原样在表里。
fn check_cells(
    plan: &TxPlan,
    table: &ImageTable,
    image: &[DbCell],
    expected: &[(usize, Option<String>)],
    row: u64,
) -> Result<(), AppError> {
    for &(index, ref given) in expected {
        let Some(stored) = image.get(index) else {
            return Err(internal("读回的行列数不够"));
        };
        let kind = compare_kind(table, index, stored);
        if !same_value(kind, given.as_deref(), stored) {
            return Err(aborted(
                plan,
                format!(
                    "第 {row} 行的「{}」对不上：交上去的是{}，表里现在是{}",
                    table.info.columns[index].name,
                    shown(given.as_deref()),
                    shown(stored.value.as_deref()),
                ),
            ));
        }
    }
    Ok(())
}

async fn verify_rows<E: Executor>(
    plan: &TxPlan,
    verify: &VerifyStep,
    captured: &mut Captured,
    exec: &mut E,
) -> Result<(), OpError> {
    let table = &plan.tables[verify.table];
    for (index, keys) in verify.keys.chunks(VERIFY_CHUNK).enumerate() {
        let cells = &verify.cells[index * VERIFY_CHUNK..index * VERIFY_CHUNK + keys.len()];
        let slots = &verify.slots[index * VERIFY_CHUNK..index * VERIFY_CHUNK + keys.len()];
        let (sql, params) = verify_sql(plan, table, keys).map_err(OpError::from)?;
        let found = exec.read(&sql, &params, table).await.map_err(Into::into)?;
        // 少了是有行没写进去；多了是有键重复（同一批里两行同一个主键，读回时并成了一行）
        if found.len() != keys.len() {
            return Err(OpError::fatal(aborted(
                plan,
                format!(
                    "写入之后有行找不到了：第 {} 行起的一批应读回 {} 行，实际读到 {} 行",
                    verify.first_row + (index * VERIFY_CHUNK) as u64,
                    keys.len(),
                    found.len()
                ),
            )));
        }
        let mut used = vec![false; found.len()];
        for (offset, ((key, expected), &slot)) in keys.iter().zip(cells).zip(slots).enumerate() {
            let row = verify.first_row + (index * VERIFY_CHUNK + offset) as u64;
            // 一行读回的结果只能认领一次：两行数据的主键在服务器眼里是同一个值时，不能都对着它通过
            let hit = found
                .iter()
                .enumerate()
                .find(|(at, image)| !used[*at] && same_key(table, image, key));
            match hit {
                None => {
                    return Err(OpError::fatal(aborted(
                        plan,
                        format!(
                            "第 {row} 行写入之后按主键找不到了：键是{}",
                            shown(key.first().and_then(|cell| cell.value.as_deref()))
                        ),
                    )));
                }
                Some((at, image)) => {
                    used[at] = true;
                    check_cells(plan, table, image, expected, row).map_err(OpError::fatal)?;
                    captured.slots[slot] = vec![image.clone()];
                }
            }
        }
    }
    Ok(())
}

/// 比较这一列用的值类型：有主键表 / 服务型数据库按内省到的列类型；没有类型信息时（SQLite 的列没有固定类型）
/// 按读回来的那一格自己的类型。MySQL 的 `TIME` 列为了容纳负值或超过 24 小时按 `CellKind::Text` 传输，
/// 但读回核对时允许尾部小数零规范化（如 `12:34:56` 与 `12:34:56.000000`），按 `CellKind::Time` 比对。
fn compare_kind(table: &ImageTable, index: usize, stored: &DbCell) -> CellKind {
    match table.kinds.get(index) {
        Some(CellKind::Text)
            if table
                .info
                .columns
                .get(index)
                .is_some_and(|col| col.declared_type.to_ascii_lowercase().starts_with("time")) =>
        {
            CellKind::Time
        }
        Some(kind) if *kind != CellKind::Null => *kind,
        _ => stored.kind,
    }
}

/// 交给服务器的文本与读回来的值是不是同一个值。
///
/// 服务器会把交给它的文本规范化成自己存的写法：`1.0` 存成 `1`、`12:34` 存成 `12:34:00`、JSON 去掉多余的空格。
/// 这些不算改值。真正改了值的是另一回事：截掉的长文本、舍入过的小数、换成的零值——那些必须认出来。
pub(crate) fn same_value(kind: CellKind, given: Option<&str>, stored: &DbCell) -> bool {
    let (Some(given), Some(stored)) = (given, stored.value.as_deref()) else {
        // 一边是 NULL、另一边不是：只有两边都是 NULL 才对得上
        return given.is_none() && stored.value.is_none();
    };
    match kind {
        CellKind::Int | CellKind::Uint | CellKind::Numeric => same_number(given, stored),
        CellKind::Float => same_float(given, stored),
        CellKind::Bool => match (parse_bool(given), parse_bool(stored)) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        },
        CellKind::Date => given.trim() == stored.trim(),
        CellKind::Time => normalize_clock(given) == normalize_clock(stored),
        CellKind::DateTime => same_moment(given, stored),
        CellKind::Json => match (
            serde_json::from_str::<serde_json::Value>(given),
            serde_json::from_str::<serde_json::Value>(stored),
        ) {
            (Ok(left), Ok(right)) => json_same(&left, &right),
            _ => given.trim() == stored.trim(),
        },
        CellKind::Uuid | CellKind::Bytes => given.trim().eq_ignore_ascii_case(stored.trim()),
        CellKind::Text | CellKind::Interval | CellKind::Array | CellKind::Null => given == stored,
    }
}

/// JSON 按语义比：键的顺序不计较，数字按数值比（PostgreSQL 的 jsonb 把 `1.0` 存成 `1`，不算改值）。
/// 嵌套深度由解析那一侧的限制兜着，这里的递归不会太深。
fn json_same(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    use serde_json::Value;
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => {
            same_number(&left.to_string(), &right.to_string())
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, value)| right.get(key).is_some_and(|other| json_same(value, other)))
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(one, other)| json_same(one, other))
        }
        _ => left == right,
    }
}

/// 整数与小数按数值比，而且要精确：先按整数；带小数或指数的按十进制的有效数字比；有一边根本不是十进制数
/// （`NaN`、`Infinity`）时按文本比。
///
/// 不能转成浮点来比：浮点只有十几位有效数字，高精度的小数被服务器舍入之后与原来的值在浮点眼里没有区别，
/// 那样"改了值"就漏过去了。
fn same_number(left: &str, right: &str) -> bool {
    if let (Ok(left), Ok(right)) = (left.trim().parse::<i128>(), right.trim().parse::<i128>()) {
        return left == right;
    }
    match (decimal_key(left.trim()), decimal_key(right.trim())) {
        (Some(left), Some(right)) => left == right,
        _ => left.trim() == right.trim(),
    }
}

/// 浮点列按浮点数比：这一列存的本来就是一个浮点数，交给它的十进制文本只要落在同一个浮点数上就是同一个值
/// （别的工具导出的 CSV 常把浮点数写成 17 位有效数字，数据库读回来是最短的写法）。
/// PostgreSQL 浮点列支持 NaN，两边都是 NaN 视为同一个值。
fn same_float(left: &str, right: &str) -> bool {
    match (left.trim().parse::<f64>(), right.trim().parse::<f64>()) {
        (Ok(left), Ok(right)) => (left.is_nan() && right.is_nan()) || left == right,
        _ => left.trim() == right.trim(),
    }
}

/// 十进制数的规范形式：（是不是负数，去掉首尾 0 的有效数字，10 的幂），值 = 有效数字 × 10 的幂。
/// `1.0`、`+1`、`0.01e2`、`100e-2` 都是同一个形式，`-0` 与 `0` 也是。不是十进制数、或者指数大到放不下时返回 `None`。
fn decimal_key(text: &str) -> Option<(bool, String, i32)> {
    let (negative, text) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => (&text[..at], text[at + 1..].parse::<i32>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let numeric = whole
        .bytes()
        .chain(fraction.bytes())
        .all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !numeric {
        return None;
    }
    let mut digits: String = whole.chars().chain(fraction.chars()).collect();
    let mut power = exponent.checked_sub(i32::try_from(fraction.len()).ok()?)?;
    let leading = digits.len() - digits.trim_start_matches('0').len();
    digits.drain(..leading);
    while digits.ends_with('0') {
        digits.pop();
        power = power.checked_add(1)?;
    }
    if digits.is_empty() {
        // 0（包括 -0、0.00）：没有有效数字，也不分正负
        return Some((false, String::new(), 0));
    }
    Some((negative, digits, power))
}

/// `HH:MM`、`HH:MM:SS`、`HH:MM:SS.小数`：补上秒、去掉小数末尾的 0，便于比较。
fn normalize_clock(clock: &str) -> String {
    let mut parts = clock.trim().splitn(3, ':');
    let (hours, minutes) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let seconds = parts.next().unwrap_or("00");
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let fraction = fraction.trim_end_matches('0');
    if fraction.is_empty() {
        format!("{hours}:{minutes}:{seconds}")
    } else {
        format!("{hours}:{minutes}:{seconds}.{fraction}")
    }
}

/// 日期时间里三段的位置：日期、时钟、时区偏移。
///
/// 时区在时钟之后：时钟里只有数字、冒号和一个小数点，所以从第一个 `+` `-` 起、或者结尾的 `Z` 是时区。
fn split_moment(text: &str) -> Option<(&str, &str, &str)> {
    let text = text.trim();
    let at = text.find([' ', 'T', 't'])?;
    let (date, rest) = (&text[..at], &text[at + 1..]);
    let zone_at = match rest.find(['+', '-']) {
        Some(sign) => sign,
        None if rest.ends_with(['Z', 'z']) => rest.len() - 1,
        None => rest.len(),
    };
    Some((date, &rest[..zone_at], &rest[zone_at..]))
}

/// 日期时间是不是同一个时刻：日期与时钟（规范化之后）都相同；`infinity` / `-infinity` 按字面相等。
///
/// 只有**两边都带时区偏移**且时区写法不同时（如 `+08` 存入 `TIMESTAMPTZ` 后按会话时区 `+00` 读回），
/// 才按对得上处理；若交上去的值带时区偏移而读回来不带时区，说明目标列把时区丢掉了，判为不等。
fn same_moment(given: &str, stored: &str) -> bool {
    let g = given.trim();
    let s = stored.trim();
    if matches!(g, "infinity" | "-infinity") {
        return g == s;
    }
    let Some((given_date, given_clock, given_zone)) = split_moment(g) else {
        return false;
    };
    let Some((stored_date, stored_clock, stored_zone)) = split_moment(s) else {
        return false;
    };
    if !given_zone.is_empty() && !stored_zone.is_empty() && given_zone != stored_zone {
        return true;
    }
    if given_zone != stored_zone {
        return false;
    }
    given_date == stored_date && normalize_clock(given_clock) == normalize_clock(stored_clock)
}

// ---------------------------------------------------------------------------
// 受保护的读取
// ---------------------------------------------------------------------------

/// 任意查询结果的一列。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawColumn {
    pub name: String,
    /// 数据库报告的列类型；表达式列可能为空。
    #[serde(default)]
    pub declared_type: String,
}

/// 一条只读语句的结果，已经按行数上限截断。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawRows {
    pub columns: Vec<RawColumn>,
    pub rows: Vec<Vec<DbCell>>,
    /// 结果超过行数上限，只返回了前一部分。
    pub truncated: bool,
}

/// 给一条查询包一层行数上限。包不了（或改变不了语义）的语句由驱动流式读到上限后停止。
pub(crate) fn limit_wrap(dialect: Dialect, sql: &str, limit: u64) -> String {
    if dialect == Dialect::Mssql {
        return format!("SELECT TOP ({limit}) * FROM ({sql}) AS [__dbharbor]");
    }
    let alias = match dialect {
        Dialect::Mysql => "`__dbharbor`",
        Dialect::Postgres | Dialect::Sqlite | Dialect::Mssql => "\"__dbharbor\"",
    };
    format!("SELECT * FROM ({sql}) AS {alias} LIMIT {limit}")
}

/// 任意查询结果里的一个文本值变成单元格。列的类型事先不知道，按文本的样子猜一个种类，
/// 只影响界面上怎么对齐，值本身原样保留。
pub(crate) fn raw_cell(text: Option<String>) -> DbCell {
    let Some(text) = text else {
        return DbValue::Null.to_cell();
    };
    let kind = kind_of_text(&text);
    DbCell {
        kind,
        value: Some(text),
    }
}

fn kind_of_text(text: &str) -> CellKind {
    use super::value::{all_ascii_digits, is_clock, is_date, is_decimal};

    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    if all_ascii_digits(body) {
        return if text.parse::<i64>().is_ok() {
            CellKind::Int
        } else if text.parse::<u64>().is_ok() {
            CellKind::Uint
        } else {
            // 超出整数范围的精确数值仍保留原文，避免按无符号整数回传后溢出。
            CellKind::Numeric
        };
    }
    if text.contains('.') && is_decimal(text) {
        return CellKind::Numeric;
    }
    if is_date(text) {
        return CellKind::Date;
    }
    if is_clock(text) {
        return CellKind::Time;
    }
    if let Some((date, clock)) = text.split_once(' ') {
        if is_date(date) && is_clock(clock) {
            return CellKind::DateTime;
        }
    }
    CellKind::Text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::{ObjectKind, TableColumn};
    use std::sync::{Arc, Mutex};

    #[test]
    fn raw_values_keep_precision_and_dotted_text() {
        for (value, kind) in [
            ("-9223372036854775808", CellKind::Int),
            ("18446744073709551615", CellKind::Uint),
            ("18446744073709551616", CellKind::Numeric),
            ("-18446744073709551615", CellKind::Numeric),
            ("1.20", CellKind::Numeric),
            ("192.168.1.1", CellKind::Text),
            ("..", CellKind::Text),
            ("1:2", CellKind::Text),
            ("12:3雪", CellKind::Text),
            ("12:34:56.123", CellKind::Time),
            ("2025-03-01 00:00:00.000", CellKind::DateTime),
        ] {
            let cell = raw_cell(Some(value.into()));
            assert_eq!(cell.kind, kind);
            assert_eq!(
                cell.to_value().unwrap().to_cell().value.as_deref(),
                Some(value)
            );
        }
    }

    fn structure(key_columns: Option<Vec<&str>>) -> TableStructure {
        let column = |name: &str, primary_key: bool| TableColumn {
            name: name.to_string(),
            declared_type: if primary_key { "INTEGER" } else { "TEXT" }.to_string(),
            nullable: !primary_key,
            primary_key,
            primary_key_position: i64::from(primary_key),
            default_value: None,
            generated: false,
            extras: None,
        };
        TableStructure {
            kind: ObjectKind::Table,
            columns: vec![column("id", true), column("name", false)],
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            key_columns: key_columns.map(|keys| keys.iter().map(|key| key.to_string()).collect()),
            editable: true,
            autoincrement: false,
        }
    }

    fn table(
        dialect: Dialect,
        select: &[&str],
        compare: Vec<String>,
        locator: RowLocator,
    ) -> ImageTable {
        let auto_key = match &locator {
            RowLocator::Hidden { guard: false, .. } => true,
            RowLocator::Key { columns } => columns.len() == 1,
            _ => false,
        };
        ImageTable {
            name: "t".to_string(),
            info: structure(match &locator {
                RowLocator::Key { .. } => Some(vec!["id"]),
                RowLocator::Hidden { .. } => Some(vec!["rowid"]),
                RowLocator::None => None,
            }),
            qualified: dialect.quote_ident("t"),
            select: select.iter().map(|expr| expr.to_string()).collect(),
            compare,
            kinds: select.iter().map(|_| CellKind::Text).collect(),
            locator,
            auto_key,
        }
    }

    /// 有主键的表：`id`、`name`。
    fn pk_table(dialect: Dialect) -> ImageTable {
        let ident = |name: &str| dialect.quote_ident(name);
        table(
            dialect,
            &[&ident("id"), &ident("name")],
            vec![ident("id"), ident("name")],
            RowLocator::Key { columns: vec![0] },
        )
    }

    /// 没有主键的 SQLite 表：靠 `rowid` 定位。
    fn rowid_table() -> ImageTable {
        table(
            Dialect::Sqlite,
            &["\"id\"", "\"name\"", "\"rowid\""],
            vec!["\"id\"".to_string(), "\"name\"".to_string()],
            RowLocator::Hidden {
                select: "\"rowid\"".to_string(),
                expr: "\"rowid\"".to_string(),
                guard: false,
                compare: Vec::new(),
            },
        )
    }

    /// 没有主键的 PostgreSQL 表：靠 `ctid` 加全部列定位。
    fn ctid_table() -> ImageTable {
        table(
            Dialect::Postgres,
            &["\"id\"::text", "\"name\"::text", "ctid::text"],
            vec!["\"id\"::text".to_string(), "\"name\"::text".to_string()],
            RowLocator::Hidden {
                select: "ctid::text".to_string(),
                expr: "ctid".to_string(),
                guard: true,
                compare: vec!["\"id\"::text".to_string(), "\"name\"::text".to_string()],
            },
        )
    }

    fn int(value: i64) -> DbCell {
        DbValue::Int(value).to_cell()
    }

    fn text(value: &str) -> DbCell {
        DbValue::Text(value.to_string()).to_cell()
    }

    /// 有主键的表 / `rowid` 表的一行。
    fn row(id: i64, name: Option<&str>) -> RowImage {
        vec![int(id), name.map_or(DbValue::Null.to_cell(), text)]
    }

    /// 假的执行器：按 WHERE 子句回放准备好的行，记下发出的每条语句。
    struct Fake {
        rows: Vec<(&'static str, Vec<RowImage>)>,
        log: Vec<String>,
        insert_id: i64,
        write_result: u64,
    }

    impl Fake {
        fn new() -> Self {
            Self {
                rows: Vec::new(),
                log: Vec::new(),
                insert_id: 0,
                write_result: 1,
            }
        }

        /// 子查询语句里含 `needle` 时回放这些行。
        fn serves(mut self, needle: &'static str, rows: Vec<RowImage>) -> Self {
            self.rows.push((needle, rows));
            self
        }
    }

    #[async_trait]
    impl Executor for Fake {
        type Error = OpError;

        async fn read(
            &mut self,
            sql: &str,
            params: &[DbValue],
            _table: &ImageTable,
        ) -> Result<Vec<RowImage>, OpError> {
            self.log.push(format!("{sql} {}", DisplayParams(params)));
            Ok(self
                .rows
                .iter()
                .find(|(needle, _)| sql.contains(*needle))
                .map(|(_, rows)| rows.clone())
                .unwrap_or_default())
        }

        async fn write(&mut self, step: &WriteStep) -> Result<u64, OpError> {
            self.log.push(format!("WRITE {}", step.sql));
            Ok(self.write_result)
        }

        async fn last_insert_id(&mut self) -> Result<i64, OpError> {
            self.log.push("LAST_INSERT_ID".to_string());
            Ok(self.insert_id)
        }
    }

    struct DisplayParams<'a>(&'a [DbValue]);

    impl std::fmt::Display for DisplayParams<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let texts: Vec<String> = self
                .0
                .iter()
                .map(|value| value.to_cell().value.unwrap_or_else(|| "NULL".to_string()))
                .collect();
            write!(f, "[{}]", texts.join(", "))
        }
    }

    fn ok_hook() -> GuardHook {
        Arc::new(|_: &Captured| Ok(()))
    }

    /// 读一行 → 屏障 → 写一行 → 屏障。
    fn single_row_plan(dialect: Dialect) -> TxPlan {
        let mut plan = TxPlan::new("本次修改", dialect);
        let table = plan.table(pk_table(dialect));
        let slot = plan.slot();
        plan.push(TxStep::Read(ReadStep::one(
            slot,
            table,
            Locate::Key(vec![int(7)]),
            true,
        )));
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Write(WriteStep::exact(
            "UPDATE t SET name = '新' WHERE id = 7".to_string(),
            Vec::new(),
        )));
        plan.push(TxStep::Barrier);
        plan
    }

    #[test]
    fn a_write_before_the_first_barrier_is_refused_and_nothing_runs() {
        let mut plan = TxPlan::new("本次修改", Dialect::Sqlite);
        let table = plan.table(pk_table(Dialect::Sqlite));
        let slot = plan.slot();
        plan.push(TxStep::Read(ReadStep::one(
            slot,
            table,
            Locate::Key(vec![int(7)]),
            true,
        )));
        plan.push(TxStep::Write(WriteStep::exact(
            "DELETE FROM t".to_string(),
            Vec::new(),
        )));
        plan.push(TxStep::Barrier);
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("之前没有屏障"), "{}", err.message);

        let mut fake = Fake::new();
        let ran = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(run_plan(&plan, &ok_hook(), &mut fake));
        assert!(ran.is_err());
        assert!(fake.log.is_empty(), "不合格的计划一个语句都不能发出");
    }

    #[test]
    fn a_plan_that_ends_on_a_write_is_refused() {
        let mut plan = single_row_plan(Dialect::Sqlite);
        plan.steps.pop();
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("之后没有屏障"), "{}", err.message);

        // 只读的计划不需要屏障
        let mut reading = TxPlan::new("本次修改", Dialect::Sqlite);
        let table = reading.table(pk_table(Dialect::Sqlite));
        let slot = reading.slot();
        reading.push(TxStep::Read(ReadStep::one(
            slot,
            table,
            Locate::Key(vec![int(7)]),
            true,
        )));
        reading.validate().unwrap();
    }

    #[test]
    fn a_before_image_read_after_a_write_needs_a_barrier_in_between() {
        // 写语句之后读到的镜像没有机会在它保护的那条写语句之前落盘：这样的计划不合格
        let mut plan = single_row_plan(Dialect::Sqlite);
        let table = 0;
        let slot = plan.slot();
        plan.steps.insert(
            3,
            TxStep::Read(ReadStep::one(slot, table, Locate::Key(vec![int(8)]), true)),
        );
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("写前镜像"), "{}", err.message);
        // 写后镜像不受这条限制：它们本来就在写语句之后
        plan.steps[3] =
            TxStep::ReadBack(ReadStep::one(slot, table, Locate::Key(vec![int(8)]), true));
        plan.validate().unwrap();
    }

    #[test]
    fn consecutive_writes_share_one_barrier() {
        let mut plan = single_row_plan(Dialect::Sqlite);
        plan.steps.insert(
            3,
            TxStep::Write(WriteStep::exact(
                "DELETE FROM t WHERE id = 8".to_string(),
                Vec::new(),
            )),
        );
        plan.validate().unwrap();
    }

    #[test]
    fn generated_ids_cannot_be_used_before_they_exist() {
        let mut plan = TxPlan::new("本次修改", Dialect::Sqlite);
        let table = plan.table(rowid_table());
        let slot = plan.slot();
        plan.push(TxStep::Read(ReadStep::one(
            slot,
            table,
            Locate::LastInsertId,
            false,
        )));
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("自增主键"), "{}", err.message);

        // `ctid` 表的新行靠 `ctid` 找不到
        let mut plan = TxPlan::new("本次修改", Dialect::Postgres);
        let table = plan.table(ctid_table());
        let slot = plan.slot();
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Write(WriteStep {
            sql: "INSERT INTO t (id) VALUES (1)".to_string(),
            params: Vec::new(),
            expect_affected: Affect::Any,
            insert: InsertCapture::Generated,
        }));
        plan.push(TxStep::ReadBack(ReadStep::one(
            slot,
            table,
            Locate::LastInsertId,
            false,
        )));
        plan.push(TxStep::Barrier);
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("不能靠自增主键"), "{}", err.message);
    }

    #[tokio::test]
    async fn the_hook_sees_the_images_before_any_write_and_its_failure_stops_the_write() {
        let plan = single_row_plan(Dialect::Sqlite);
        let snapshots = Arc::new(Mutex::new(Vec::new()));
        let hook: GuardHook = {
            let snapshots = Arc::clone(&snapshots);
            Arc::new(move |captured: &Captured| {
                snapshots.lock().unwrap().push(captured.clone());
                Ok(())
            })
        };
        let mut fake = Fake::new().serves("WHERE", vec![row(7, Some("旧"))]);
        let captured = run_plan(&plan, &hook, &mut fake).await.unwrap();
        assert_eq!(captured.slots[0], vec![row(7, Some("旧"))]);
        assert_eq!(captured.affected, vec![1]);
        let snapshots = snapshots.lock().unwrap().clone();
        assert_eq!(snapshots.len(), 2);
        // 第一次屏障发生在写入之前：只有读到的镜像，还没有任何影响行数
        assert!(snapshots[0].affected.is_empty());
        assert_eq!(snapshots[1].affected, vec![1]);

        // 屏障落盘失败：后面的写语句一条都不发出
        let failing: GuardHook =
            Arc::new(|_: &Captured| Err(AppError::new(ErrorCode::Io, "审计库写不进去")));
        let mut fake = Fake::new().serves("WHERE", vec![row(7, Some("旧"))]);
        let err = run_plan(&plan, &failing, &mut fake).await.unwrap_err();
        assert_eq!(err.error.message, "审计库写不进去");
        assert!(!fake.log.iter().any(|entry| entry.starts_with("WRITE")));
    }

    #[tokio::test]
    async fn reads_that_do_not_find_exactly_one_row_abort_before_writing() {
        for rows in [vec![], vec![row(7, Some("a")), row(7, Some("b"))]] {
            let plan = single_row_plan(Dialect::Sqlite);
            let mut fake = Fake::new().serves("WHERE", rows.clone());
            let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
            assert_eq!(err.error.code, ErrorCode::Conflict);
            assert!(!err.connection_lost);
            assert!(
                err.error.message.contains(&format!(
                    "应有 恰好 1 行，实际读到 {} 行，事务已整体回滚",
                    rows.len()
                )),
                "{}",
                err.error.message
            );
            assert!(!fake.log.iter().any(|entry| entry.starts_with("WRITE")));
        }
    }

    #[tokio::test]
    async fn statements_that_reach_more_rows_than_were_imaged_abort() {
        let mut plan = TxPlan::new("本次修改", Dialect::Postgres);
        let table = plan.table(pk_table(Dialect::Postgres));
        let slot = plan.slot();
        let read = ReadStep {
            slot,
            table,
            locate: Locate::Where {
                clause: "name = $1".to_string(),
                params: vec![DbValue::Text("x".to_string())],
            },
            lock: true,
            expect: Expect::Any { limit: 2 },
        };
        let write = WriteStep::counted(
            "UPDATE t SET name = 'y' WHERE name = $1".to_string(),
            vec![DbValue::Text("x".to_string())],
            2,
        );
        plan.push(TxStep::Read(read));
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Write(write));
        plan.push(TxStep::Barrier);

        // 留镜像时命中 3 行，超过上限：写入之前就中止
        let mut fake = Fake::new().serves(
            "WHERE name = $1",
            vec![row(1, Some("x")), row(2, Some("x")), row(3, Some("x"))],
        );
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        assert_eq!(err.error.code, ErrorCode::Conflict);
        assert!(
            err.error.message.contains("至多 2 行，实际读到 3 行"),
            "{}",
            err.error.message
        );
        assert_eq!(fake.log.len(), 1);
        assert!(
            fake.log[0].contains(" LIMIT 3 FOR UPDATE [x]"),
            "{}",
            fake.log[0]
        );

        // 镜像 2 行、语句却影响 1 行（评估之后有行被别处删掉）：同样中止
        let mut fake = Fake::new().serves(
            "WHERE name = $1",
            vec![row(1, Some("x")), row(2, Some("x"))],
        );
        fake.write_result = 1;
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        assert!(
            err.error.message.contains("应影响 2 行，实际影响 1 行"),
            "{}",
            err.error.message
        );
    }

    #[tokio::test]
    async fn grid_writes_must_hit_exactly_their_row() {
        let plan = single_row_plan(Dialect::Sqlite);
        let mut fake = Fake::new().serves("WHERE", vec![row(7, Some("a"))]);
        fake.write_result = 0;
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        assert_eq!(err.error.code, ErrorCode::Conflict);
        assert!(
            err.error.message.contains("应影响 1 行，实际影响 0 行"),
            "{}",
            err.error.message
        );
    }

    #[tokio::test]
    async fn read_sql_follows_each_dialects_syntax() {
        for (dialect, sql) in [
            (Dialect::Sqlite, "SELECT \"id\", \"name\" FROM \"t\" WHERE \"id\" IS ? LIMIT 2"),
            (Dialect::Mysql, "SELECT `id`, `name` FROM `t` WHERE `id` <=> ? LIMIT 2 FOR UPDATE"),
            (Dialect::Postgres, "SELECT \"id\", \"name\" FROM \"t\" WHERE \"id\" IS NOT DISTINCT FROM $1 LIMIT 2 FOR UPDATE"),
        ] {
            let plan = single_row_plan(dialect);
            let mut fake = Fake::new().serves("WHERE", vec![row(7, Some("a"))]);
            run_plan(&plan, &ok_hook(), &mut fake).await.unwrap();
            assert_eq!(fake.log, vec![format!("{sql} [7]"), "WRITE UPDATE t SET name = '新' WHERE id = 7".to_string()], "{dialect:?}");
        }
    }

    #[tokio::test]
    async fn last_insert_id_flows_into_the_next_read() {
        let mut plan = TxPlan::new("本次修改", Dialect::Sqlite);
        let table = plan.table(rowid_table());
        let slot = plan.slot();
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Write(WriteStep {
            sql: "INSERT INTO t (name) VALUES (?)".to_string(),
            params: vec![DbValue::Text("新".to_string())],
            expect_affected: Affect::Any,
            insert: InsertCapture::Generated,
        }));
        plan.push(TxStep::ReadBack(ReadStep::one(
            slot,
            table,
            Locate::LastInsertId,
            false,
        )));
        plan.push(TxStep::Barrier);
        let mut fake = Fake::new().serves("WHERE", vec![vec![int(0), text("新"), int(42)]]);
        fake.insert_id = 42;
        let captured = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap();
        assert_eq!(captured.insert_id, Some(42));
        assert_eq!(
            fake.log,
            vec![
                "WRITE INSERT INTO t (name) VALUES (?)".to_string(),
                "LAST_INSERT_ID".to_string(),
                "SELECT \"id\", \"name\", \"rowid\" FROM \"t\" WHERE \"rowid\" IS ? LIMIT 2 [42]"
                    .to_string(),
            ]
        );
        assert_eq!(rowid_table().key_of(&captured.slots[0][0]), vec![int(42)]);
    }

    #[tokio::test]
    async fn expected_locate_follows_a_changed_primary_key() {
        let mut plan = TxPlan::new("本次修改", Dialect::Mysql);
        let table = plan.table(pk_table(Dialect::Mysql));
        let before = plan.slot();
        let after = plan.slot();
        plan.push(TxStep::Read(ReadStep::one(
            before,
            table,
            Locate::Key(vec![int(7)]),
            true,
        )));
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Write(WriteStep::exact(
            "UPDATE t SET id = 9, name = '新' WHERE id = 7".to_string(),
            Vec::new(),
        )));
        plan.push(TxStep::ReadBack(ReadStep::one(
            after,
            table,
            Locate::Expected {
                slot: before,
                row: 0,
                set: vec![(0, DbValue::Int(9)), (1, DbValue::Text("新".to_string()))],
            },
            true,
        )));
        plan.push(TxStep::Barrier);
        let mut fake = Fake::new().serves("WHERE", vec![row(7, Some("旧"))]);
        run_plan(&plan, &ok_hook(), &mut fake).await.unwrap();
        assert_eq!(
            fake.log[2],
            "SELECT `id`, `name` FROM `t` WHERE `id` <=> ? LIMIT 2 FOR UPDATE [9]"
        );
    }

    #[tokio::test]
    async fn without_a_stable_row_number_the_expected_row_is_matched_on_every_column() {
        let mut plan = TxPlan::new("本次修改", Dialect::Postgres);
        let table = plan.table(ctid_table());
        let before = plan.slot();
        let after = plan.slot();
        plan.push(TxStep::Read(ReadStep::one(
            before,
            table,
            Locate::Key(vec![text("(0,1)"), int(7), text("旧")]),
            true,
        )));
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Write(WriteStep::exact(
            "UPDATE t SET name = '新' WHERE ctid = $1 AND …".to_string(),
            Vec::new(),
        )));
        plan.push(TxStep::ReadBack(ReadStep::one(
            after,
            table,
            Locate::Expected {
                slot: before,
                row: 0,
                set: vec![(1, DbValue::Text("新".to_string()))],
            },
            true,
        )));
        plan.push(TxStep::Barrier);
        let mut fake = Fake::new().serves("WHERE", vec![vec![int(7), text("旧"), text("(0,1)")]]);
        run_plan(&plan, &ok_hook(), &mut fake).await.unwrap();
        assert_eq!(
            fake.log[0],
            "SELECT \"id\"::text, \"name\"::text, ctid::text FROM \"t\" WHERE ctid IS NOT DISTINCT FROM $1 AND \"id\"::text IS NOT DISTINCT FROM $2 AND \"name\"::text IS NOT DISTINCT FROM $3 LIMIT 2 FOR UPDATE [(0,1), 7, 旧]"
        );
        // 写后镜像：UPDATE 之后 `ctid` 变了，旧行号找不到新版本，所以只按全部列的期望值去找
        assert_eq!(
            fake.log[2],
            "SELECT \"id\"::text, \"name\"::text, ctid::text FROM \"t\" WHERE \"id\"::text IS NOT DISTINCT FROM $1 AND \"name\"::text IS NOT DISTINCT FROM $2 LIMIT 2 FOR UPDATE [7, 新]"
        );
    }

    #[tokio::test]
    async fn a_missing_image_or_an_unknown_column_is_a_plan_bug() {
        let mut plan = TxPlan::new("本次修改", Dialect::Sqlite);
        let table = plan.table(pk_table(Dialect::Sqlite));
        let slot = plan.slot();
        plan.push(TxStep::Read(ReadStep::one(
            slot,
            table,
            Locate::Expected {
                slot,
                row: 0,
                set: vec![(5, DbValue::Int(1))],
            },
            false,
        )));
        let mut fake = Fake::new();
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        assert_eq!(err.error.code, ErrorCode::Internal);
        assert!(
            err.error.message.contains("还没读到的镜像"),
            "{}",
            err.error.message
        );
    }

    #[test]
    fn queries_are_wrapped_with_a_row_limit() {
        assert_eq!(
            limit_wrap(Dialect::Sqlite, "SELECT * FROM t", 1001),
            "SELECT * FROM (SELECT * FROM t) AS \"__dbharbor\" LIMIT 1001"
        );
        assert_eq!(
            limit_wrap(Dialect::Mysql, "SELECT 1", 1001),
            "SELECT * FROM (SELECT 1) AS `__dbharbor` LIMIT 1001"
        );
        assert_eq!(
            limit_wrap(Dialect::Postgres, "SELECT 1", 1001),
            "SELECT * FROM (SELECT 1) AS \"__dbharbor\" LIMIT 1001"
        );
    }

    #[test]
    fn keys_follow_the_shape_the_grid_uses() {
        assert_eq!(
            pk_table(Dialect::Sqlite).key_of(&row(7, Some("a"))),
            vec![int(7)]
        );
        assert_eq!(
            ctid_table().key_of(&[int(7), text("a"), text("(0,1)")]),
            vec![text("(0,1)"), int(7), text("a")]
        );
        assert!(pk_table(Dialect::Sqlite).locatable_by_last_insert_id());
        assert!(rowid_table().locatable_by_last_insert_id());
        assert!(!ctid_table().locatable_by_last_insert_id());
    }

    // ---- 读回核对（批量写入用）----

    /// 屏障 → 写一批 → 按主键读回核对 → 屏障。核对第 `count` 行、从 `first_row` 起。
    fn verify_plan(dialect: Dialect, count: usize, first_row: u64) -> TxPlan {
        let mut plan = TxPlan::new("导入", dialect);
        let table = plan.table(pk_table(dialect));
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Write(WriteStep::counted(
            "INSERT INTO t (id, name) VALUES (?, ?), (?, ?)".to_string(),
            Vec::new(),
            count as u64,
        )));
        let keys: Vec<Vec<DbCell>> = (1..=count as i64).map(|id| vec![int(id)]).collect();
        let slots: Vec<usize> = (0..count).map(|_| plan.slot()).collect();
        plan.push(TxStep::Verify(VerifyStep {
            table,
            slots,
            cells: keys
                .iter()
                .map(|key| {
                    vec![(
                        1usize,
                        Some(format!("名字{}", key[0].value.as_deref().unwrap_or(""))),
                    )]
                })
                .collect(),
            keys,
            first_row,
        }));
        plan.push(TxStep::Barrier);
        plan
    }

    fn matching_rows(count: i64) -> Vec<RowImage> {
        (1..=count)
            .map(|id| row(id, Some(&format!("名字{id}"))))
            .collect()
    }

    #[tokio::test]
    async fn verify_reads_the_written_rows_back_by_key_and_keeps_them_as_images() {
        let plan = verify_plan(Dialect::Sqlite, 2, 1);
        let mut fake = Fake::new().serves("WHERE", matching_rows(2));
        fake.write_result = 2;
        let captured = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap();
        // 读回的每一行单独留作写后镜像（撤销按一行一组来写）
        assert_eq!(
            captured.slots,
            vec![vec![row(1, Some("名字1"))], vec![row(2, Some("名字2"))]]
        );
        let select = fake
            .log
            .iter()
            .find(|entry| entry.starts_with("SELECT"))
            .expect("应当有一条读回语句");
        // 每一行用自己的定位条件，用 OR 连起来；多取一行用来发现行数不符
        assert!(
            select.contains("WHERE (\"id\" IS ?) OR (\"id\" IS ?) LIMIT 3 [1, 2]"),
            "{select}"
        );
    }

    /// 只回放参数里点到的那几行：读回核对每一条语句只带这一批的键。
    struct ByParams {
        rows: Vec<RowImage>,
        /// 每一次读回带了多少个定位键：核对是不是真的分段去读
        reads: Vec<usize>,
    }

    #[async_trait]
    impl Executor for ByParams {
        type Error = OpError;

        async fn read(
            &mut self,
            _sql: &str,
            params: &[DbValue],
            _table: &ImageTable,
        ) -> Result<Vec<RowImage>, OpError> {
            self.reads.push(params.len());
            Ok(self
                .rows
                .iter()
                .filter(|image| params.iter().any(|value| value.to_cell() == image[0]))
                .cloned()
                .collect())
        }

        async fn write(&mut self, _step: &WriteStep) -> Result<u64, OpError> {
            Ok(self.rows.len() as u64)
        }

        async fn last_insert_id(&mut self) -> Result<i64, OpError> {
            Ok(0)
        }
    }

    #[tokio::test]
    async fn a_value_the_server_changed_stops_the_whole_transaction() {
        let plan = verify_plan(Dialect::Sqlite, 3, 1);
        // 第 2 行写进去之后变了样：交上去的是「名字2」，表里是「别的」
        let rows = vec![
            row(1, Some("名字1")),
            row(2, Some("别的")),
            row(3, Some("名字3")),
        ];
        let mut fake = Fake::new().serves("WHERE", rows);
        fake.write_result = 3;
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        assert_eq!(err.error.code, ErrorCode::Conflict);
        assert!(!err.connection_lost);
        for part in [
            "导入中止",
            "第 2 行的「name」对不上",
            "交上去的是「名字2」",
            "表里现在是「别的」",
            "事务已整体回滚",
        ] {
            assert!(
                err.error.message.contains(part),
                "缺少「{part}」：{}",
                err.error.message
            );
        }
    }

    #[tokio::test]
    async fn rows_missing_after_the_write_stop_the_transaction() {
        // 键重复（1、1、2）：读回时并成两行，比键的个数少
        let mut plan = verify_plan(Dialect::Sqlite, 3, 4);
        if let TxStep::Verify(verify) = &mut plan.steps[2] {
            verify.keys[1] = vec![int(1)];
        }
        let mut fake = Fake::new().serves("WHERE", vec![row(1, Some("a")), row(2, Some("b"))]);
        fake.write_result = 3;
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        // 行号从 first_row 起算：这是整批数据的第 4 到 6 行
        assert!(
            err.error
                .message
                .contains("第 4 行起的一批应读回 3 行，实际读到 2 行"),
            "{}",
            err.error.message
        );

        // 行数对得上、但有一个键不在读回的行里
        let plan = verify_plan(Dialect::Sqlite, 2, 1);
        let mut fake = Fake::new().serves("WHERE", vec![row(1, Some("名字1")), row(3, Some("x"))]);
        fake.write_result = 2;
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        assert!(
            err.error
                .message
                .contains("第 2 行写入之后按主键找不到了：键是「2」"),
            "{}",
            err.error.message
        );
    }

    #[tokio::test]
    async fn verify_reads_in_chunks_and_every_chunk_is_checked() {
        let count = VERIFY_CHUNK * 2 + 5;
        let plan = verify_plan(Dialect::Sqlite, count, 1);
        let selects = plan.statements();
        assert_eq!(selects, 1 + 3, "一条写入 + 三条读回");
        let mut fake = ByParams {
            rows: matching_rows(count as i64),
            reads: Vec::new(),
        };
        let captured = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap();
        // 真的是分三段去读的：每段最多 100 个键，不会把 205 行拼进一条语句
        assert_eq!(
            fake.reads,
            vec![VERIFY_CHUNK, VERIFY_CHUNK, 5],
            "每一段读回带的键数"
        );
        assert_eq!(captured.slots.len(), count);
        assert!(captured.slots.iter().all(|slot| slot.len() == 1));
        assert_eq!(
            plan.steps
                .iter()
                .filter(|step| matches!(step, TxStep::Verify(_)))
                .count(),
            1,
            "核对是一个步骤，由步骤机自己分段"
        );

        // 第三段里的第 2 行被改了：报出来的行号是它在整批数据里的行号
        let plan = verify_plan(Dialect::Sqlite, count, 1);
        let mut rows = matching_rows(count as i64);
        let bad = VERIFY_CHUNK * 2 + 1;
        rows[bad] = row(bad as i64 + 1, Some("被截断了"));
        let mut fake = ByParams {
            rows,
            reads: Vec::new(),
        };
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        assert!(
            err.error.message.contains(&format!("第 {} 行", bad + 1)),
            "{}",
            err.error.message
        );
    }

    #[tokio::test]
    async fn check_compares_images_that_were_already_read_back() {
        let mut plan = TxPlan::new("导入", Dialect::Sqlite);
        let table = plan.table(pk_table(Dialect::Sqlite));
        let slot = plan.slot();
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Write(WriteStep {
            sql: "INSERT INTO t (name) VALUES (?)".to_string(),
            params: vec![DbValue::Text("名字".to_string())],
            expect_affected: Affect::Exactly(1),
            insert: InsertCapture::Generated,
        }));
        plan.push(TxStep::ReadBack(ReadStep::one(
            slot,
            table,
            Locate::LastInsertId,
            true,
        )));
        plan.push(TxStep::Check(CheckStep {
            table,
            slot,
            cells: vec![vec![(1, Some("名字".to_string()))]],
            first_row: 7,
        }));
        plan.push(TxStep::Barrier);
        let mut fake = Fake::new().serves("WHERE", vec![row(9, Some("名字"))]);
        fake.insert_id = 9;
        run_plan(&plan, &ok_hook(), &mut fake).await.unwrap();
        // 不多发语句：核对用的是已经读回来的那一行
        assert_eq!(
            fake.log
                .iter()
                .filter(|entry| entry.starts_with("SELECT"))
                .count(),
            1
        );

        let mut fake = Fake::new().serves("WHERE", vec![row(9, Some("名"))]);
        fake.insert_id = 9;
        let err = run_plan(&plan, &ok_hook(), &mut fake).await.unwrap_err();
        assert!(
            err.error
                .message
                .contains("第 7 行的「name」对不上：交上去的是「名字」，表里现在是「名」"),
            "{}",
            err.error.message
        );
    }

    #[test]
    fn verify_is_only_allowed_by_primary_key_after_a_barrier_and_with_matching_counts() {
        // 键的个数与表的主键列数不一致
        let mut plan = verify_plan(Dialect::Sqlite, 1, 1);
        if let TxStep::Verify(verify) = &mut plan.steps[2] {
            verify.keys[0] = vec![int(1), int(1)];
        }
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("按主键读回"), "{}", err.message);

        // 没有主键的表（靠行号定位）：新行的行号无从得知
        let mut plan = TxPlan::new("导入", Dialect::Postgres);
        let table = plan.table(ctid_table());
        plan.push(TxStep::Barrier);
        plan.push(TxStep::Verify(VerifyStep {
            table,
            slots: vec![0],
            keys: vec![vec![int(1)]],
            cells: vec![vec![(1, Some("a".to_string()))]],
            first_row: 1,
        }));
        plan.push(TxStep::Barrier);
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("按主键读回"), "{}", err.message);

        // 键与格数对不上
        let mut plan = verify_plan(Dialect::Sqlite, 2, 1);
        if let TxStep::Verify(verify) = &mut plan.steps[2] {
            verify.cells.pop();
        }
        let err = plan.validate().unwrap_err();
        assert!(
            err.message.contains("定位键、要核对的格与槽位的个数对不上"),
            "{}",
            err.message
        );

        // 第一条屏障之前就核对：不合格（只留核对和收尾的屏障）
        let mut plan = verify_plan(Dialect::Sqlite, 1, 1);
        plan.steps.drain(..2);
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("第一条屏障之前"), "{}", err.message);

        // 槽位不存在
        let mut plan = verify_plan(Dialect::Sqlite, 1, 1);
        plan.slots = 0;
        let err = plan.validate().unwrap_err();
        assert!(err.message.contains("不存在的表或槽位"), "{}", err.message);
    }

    #[test]
    fn the_servers_own_normal_forms_compare_equal_but_changed_values_do_not() {
        let cell = |kind: CellKind, value: &str| DbCell {
            kind,
            value: Some(value.to_string()),
        };
        let same = |kind: CellKind, given: &str, stored: &str| {
            assert!(
                same_value(kind, Some(given), &cell(kind, stored)),
                "{given} 对比 {stored}"
            );
        };
        let differ = |kind: CellKind, given: &str, stored: &str| {
            assert!(
                !same_value(kind, Some(given), &cell(kind, stored)),
                "{given} 不该等于 {stored}"
            );
        };
        // 服务器自己的规范写法：不算改值
        same(CellKind::Int, "1.0", "1");
        same(CellKind::Int, "007", "7");
        same(CellKind::Numeric, "1.5", "1.50");
        same(CellKind::Numeric, "1e3", "1000");
        same(CellKind::Float, "0.1", "0.1");
        same(CellKind::Bool, "TRUE", "true");
        same(CellKind::Bool, "1", "t");
        same(CellKind::Time, "12:34", "12:34:00");
        same(CellKind::Time, "12:34:56.50", "12:34:56.500000");
        same(
            CellKind::DateTime,
            "2026-12-31T12:34",
            "2026-12-31 12:34:00",
        );
        same(
            CellKind::DateTime,
            "2026-12-31 12:34:56+08",
            "2026-12-31 12:34:56+08:00",
        );
        same(
            CellKind::DateTime,
            "2026-12-31 12:34:56+05",
            "2027-01-01 01:34:56+08",
        );
        same(CellKind::Date, " 2026-12-31 ", "2026-12-31");
        same(
            CellKind::Json,
            "{\"b\": 1, \"a\": [1, 2]}",
            "{\"a\": [1, 2], \"b\": 1}",
        );
        same(
            CellKind::Json,
            "{\"a\": 1.0, \"b\": [1e2]}",
            "{\"b\": [100], \"a\": 1}",
        );
        same(
            CellKind::Uuid,
            "0E7A2F3C-9B5D-4E6F-8A1B-2C3D4E5F6A7B",
            "0e7a2f3c-9b5d-4e6f-8a1b-2c3d4e5f6a7b",
        );
        same(CellKind::Bytes, "DEADBEEF", "deadbeef");
        // 64 位整数不丢精度：两个超过 2^53 的整数只差 1，也不能当成相等
        differ(CellKind::Int, "9007199254740993", "9007199254740992");
        // 真的改了值
        differ(CellKind::Int, "1.5", "2");
        differ(CellKind::Numeric, "1.239", "1.24");
        differ(CellKind::Numeric, "abc", "0");
        differ(CellKind::Text, "abcdef", "abc");
        differ(CellKind::Text, "abc", "");
        differ(
            CellKind::DateTime,
            "2026-02-30 10:00:00",
            "0000-00-00 00:00:00",
        );
        differ(CellKind::Time, "not-a-time", "00:00:00");
        differ(CellKind::Json, "{\"a\": 1}", "{\"a\": 2}");
        differ(CellKind::Json, "{\"a\": 1}", "{\"a\": 1, \"b\": 2}");
        // NULL 只与 NULL 相等
        assert!(same_value(CellKind::Text, None, &DbValue::Null.to_cell()));
        assert!(!same_value(CellKind::Text, None, &cell(CellKind::Text, "")));
        assert!(!same_value(
            CellKind::Text,
            Some(""),
            &DbValue::Null.to_cell()
        ));
    }

    #[test]
    fn decimals_are_compared_with_every_digit() {
        let cell = |kind: CellKind, value: &str| DbCell {
            kind,
            value: Some(value.to_string()),
        };
        let same = |kind: CellKind, given: &str, stored: &str| {
            assert!(
                same_value(kind, Some(given), &cell(kind, stored)),
                "{given} 对比 {stored}"
            );
        };
        let differ = |kind: CellKind, given: &str, stored: &str| {
            assert!(
                !same_value(kind, Some(given), &cell(kind, stored)),
                "{given} 不该等于 {stored}"
            );
        };
        // 服务器按列的精度舍入了小数：差在第 25 位有效数字上也要认出来（转成浮点就看不出区别）
        differ(
            CellKind::Numeric,
            "1.000000000000000000000000000001",
            "1.00000000000000000000",
        );
        differ(
            CellKind::Numeric,
            "0.12345678901234567890123",
            "0.12345678901234567890124",
        );
        // 写法不同、值相同
        same(CellKind::Numeric, "+1", "1");
        same(CellKind::Numeric, ".5", "0.500");
        same(CellKind::Numeric, "0.01e2", "1");
        same(CellKind::Numeric, "100e-2", "1.00");
        same(CellKind::Numeric, "1e-2", "0.01");
        same(CellKind::Numeric, "-0.0", "0");
        // 超过 128 位的整数也按数字比
        differ(
            CellKind::Numeric,
            "170141183460469231731687303715884105728",
            "170141183460469231731687303715884105727",
        );
        // 指数大到放不下、或者根本不是数：按文本比
        differ(CellKind::Numeric, "1e2147483647", "1e2147483646");
        same(CellKind::Numeric, "1e2147483648", "1e2147483648");
        same(CellKind::Numeric, "NaN", "NaN");
        differ(CellKind::Numeric, "Infinity", "-Infinity");
        // 浮点列照旧按浮点数比：17 位有效数字的写法与最短的写法是同一个值
        same(CellKind::Float, "0.10000000000000001", "0.1");
        differ(CellKind::Float, "0.1", "0.2");
    }
}
