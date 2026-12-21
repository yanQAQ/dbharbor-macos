//! ER 图：一个范围里的表、表之间的外键关系，以及自动布局。
//!
//! 只读。表、列、外键都取自现有的内省（`list_objects`、`diagram_tables`）：这里不拼 SQL、不执行任何语句、
//! 不碰用户提供的文字。布局是纯函数，同一份输入永远得到同一张图。

use serde::{Deserialize, Serialize};

use crate::{
    drivers::{DbDriver, DbObject, DiagramColumn, DiagramTable, Dialect, ObjectKind},
    error::{AppError, ErrorCode},
};

/// 一张图最多画多少张表。超过了直接拒绝：表再多图就看不清了。
const MAX_TABLES: usize = 200;
/// 一张表在图上最多列出多少列。外键用到的列一定列出来（给它们让位的是排在后面的普通列），其余的只报个数。
const MAX_COLUMNS: usize = 16;
/// 筛选文字的上限。
const MAX_FILTER: usize = 200;

const BOX_WIDTH: i64 = 220;
const HEADER_HEIGHT: i64 = 30;
const ROW_HEIGHT: i64 = 22;
const GAP_X: i64 = 90;
const GAP_Y: i64 = 40;
const MARGIN: i64 = 40;
/// 重心法来回扫几遍（每一遍先从左往右、再从右往左）。
const SWEEPS: usize = 3;
/// 提醒里最多列出几处没有画出来的外键。
const EXAMPLES: usize = 5;

/// 一张 ER 图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErDiagram {
    /// 画的是哪个范围：PostgreSQL 的模式、MySQL / MariaDB 的库。SQLite 没有这一层，是空。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// 可以画的全部范围，按名字排序；SQLite 是空的。
    pub scopes: Vec<String>,
    /// 表名里要包含的文字；没有筛选时不发这个字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    /// 按名字排序。关系线用这里的下标指代表。
    pub tables: Vec<ErTable>,
    pub edges: Vec<ErEdge>,
    /// 画布的大小，所有盒子都在它里面。
    pub width: i64,
    pub height: i64,
    /// 画图要用的尺寸。位置都是按它们算的，前端照着画就对得上。
    pub box_width: i64,
    pub header_height: i64,
    pub row_height: i64,
    /// 没有画出来的东西，说清楚是什么、有几处。
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErTable {
    /// 对象树里的名字。
    pub name: String,
    /// 图上显示的短名字：不带库、模式。
    pub label: String,
    pub x: i64,
    pub y: i64,
    pub width: i64,
    /// 盒子的高度：表头、列出来的列（一列也没有时留一行），再加上"还有 N 列没有列出"那一行。
    /// 前端按它画盒子，盒子里的每一行都照这个高度排，关系线的端点才对得上。
    pub height: i64,
    /// 列出来的列，按定义的次序。
    pub columns: Vec<ErColumn>,
    /// 没有列出来的列数。
    pub hidden_columns: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErColumn {
    pub name: String,
    /// 建表时写的原始类型；没有写类型时为空串。
    pub declared_type: String,
    pub primary_key: bool,
    pub nullable: bool,
    /// 这一行中线在图上的纵坐标。
    pub y: i64,
    /// 这一列是外键、但被引用的表不在图里时，写着被引用的表（对象树里的名字）：画不出关系线，写在列上。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<String>,
}

/// 一条关系线：`from` 那张表的外键，指向 `to` 那张表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErEdge {
    /// 外键所在的表（`tables` 里的下标）和列（那张表 `columns` 里的下标）。
    pub from_table: usize,
    pub from_column: usize,
    /// 被引用的表（`tables` 里的下标）和列。
    pub to_table: usize,
    /// 被引用的列。外键没有写出列名、对方的主键又不是单独一列时是空：关系线连到表头。
    pub to_column: Option<usize>,
}

/// 指定的范围：必须是可画的范围之一。范围是从表名里来的，不在清单里的名字要么写错了，要么里面一张表都没有，
/// 画出来只会是一张空图——按输入错误报出来，不让人对着空图猜。
fn chosen_scope(scopes: &[String], given: &str) -> Result<String, AppError> {
    if scopes.is_empty() {
        return Err(AppError::new(
            ErrorCode::Validation,
            "这个数据库没有库 / 模式这一层，不能指定范围",
        ));
    }
    if scopes.iter().any(|scope| scope == given) {
        return Ok(given.to_string());
    }
    let examples = scopes
        .iter()
        .take(EXAMPLES)
        .cloned()
        .collect::<Vec<_>>()
        .join("、");
    let more = if scopes.len() > EXAMPLES {
        format!(" 等 {} 个", scopes.len())
    } else {
        String::new()
    };
    Err(AppError::new(
        ErrorCode::Validation,
        format!("没有叫「{given}」的库 / 模式，或者它里面没有表（可以画的有 {examples}{more}）"),
    ))
}

/// 画哪个范围：给了就用给的（要在可画的范围里，见 [`chosen_scope`]）；没给时用数据库自己报的默认库 / 模式，
/// 它不在可画的范围里就用排在最前的那个。
async fn pick_scope(
    driver: &dyn DbDriver,
    scopes: &[String],
    given: Option<&str>,
) -> Result<Option<String>, AppError> {
    if let Some(scope) = given {
        return chosen_scope(scopes, scope).map(Some);
    }
    if scopes.is_empty() {
        return Ok(None);
    }
    let current = driver.default_schema().await.unwrap_or(None);
    Ok(Some(
        current
            .filter(|name| scopes.contains(name))
            .unwrap_or_else(|| scopes[0].clone()),
    ))
}

/// 画一条连接上一个范围里的表。
pub async fn diagram(
    driver: &dyn DbDriver,
    scope: Option<&str>,
    filter: Option<&str>,
) -> Result<ErDiagram, AppError> {
    diagram_from_catalog(driver, scope, filter, None).await
}

pub async fn diagram_from_catalog(
    driver: &dyn DbDriver,
    scope: Option<&str>,
    filter: Option<&str>,
    catalog: Option<(&crate::metadata::Catalog, u32)>,
) -> Result<ErDiagram, AppError> {
    let filter = filter.map(str::trim).filter(|text| !text.is_empty());
    if filter.is_some_and(|text| text.chars().count() > MAX_FILTER) {
        return Err(AppError::new(
            ErrorCode::Validation,
            format!("筛选文字最多 {MAX_FILTER} 个字符"),
        ));
    }
    let objects = match catalog {
        Some((catalog, revision)) => catalog.objects(driver, revision).await?,
        None => std::sync::Arc::new(driver.list_objects().await?),
    };
    // SQLite 没有库 / 模式这一层；PostgreSQL 是模式，MySQL / MariaDB 是库
    let scopes = scopes_of(&objects, driver.dialect() != Dialect::Sqlite);
    let scope = pick_scope(driver, &scopes, scope).await?;
    let names = select(&objects, scope.as_deref(), filter)?;
    let mut tables = Vec::with_capacity(names.len());
    if !names.is_empty() {
        let mut loaded = driver.diagram_tables(&names).await?;
        // 保持原来的布局顺序。枚举之后表被删掉或失去权限时不能默默画一张残缺的图。
        for name in names {
            let table = loaded.remove(&name).ok_or_else(|| {
                AppError::new(
                    ErrorCode::NotFound,
                    format!("无法读取「{name}」的结构，请刷新后重试"),
                )
            })?;
            tables.push((name, table));
        }
    }
    Ok(build(scope, filter.map(str::to_string), scopes, tables))
}

/// 可以画的范围：表名里库 / 模式的那一段，去重、排序。只有对象名带库 / 模式的数据库才有（`layered`）。
fn scopes_of(objects: &[DbObject], layered: bool) -> Vec<String> {
    if !layered {
        return Vec::new();
    }
    let mut scopes: Vec<String> = objects
        .iter()
        .filter(|object| object.kind == ObjectKind::Table)
        .filter_map(|object| {
            object
                .name
                .split_once('.')
                .map(|(scope, _)| scope.to_string())
        })
        .collect();
    scopes.sort();
    scopes.dedup();
    scopes
}

/// 选出要画的表：`scope` 这个范围里的（不给范围就是全部），只要表不要视图，名字里要包含 `filter`
/// （不分大小写）。按名字排序，所以同一份对象清单永远选出同一个次序。
fn select(
    objects: &[DbObject],
    scope: Option<&str>,
    filter: Option<&str>,
) -> Result<Vec<String>, AppError> {
    let needle = filter
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_lowercase);
    let prefix = scope.map(|scope| format!("{scope}."));
    let mut names: Vec<String> = objects
        .iter()
        .filter(|object| object.kind == ObjectKind::Table)
        .filter(|object| {
            prefix
                .as_ref()
                .is_none_or(|prefix| object.name.starts_with(prefix))
        })
        .filter(|object| {
            needle
                .as_ref()
                .is_none_or(|needle| object.name.to_lowercase().contains(needle))
        })
        .map(|object| object.name.clone())
        .collect();
    names.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    if names.len() > MAX_TABLES {
        return Err(AppError::new(
            ErrorCode::Validation,
            format!(
                "{} 张表，超过 ER 图一次能画的 {MAX_TABLES} 张：请换一个更小的库或模式，或者按表名筛选",
                names.len()
            ),
        ));
    }
    Ok(names)
}

/// 外键指向的表在图上的下标：先按原名找，再不分大小写找（SQLite 的表名不分大小写，外键里写的不一定是
/// 建表时的写法）。不分大小写找到的不止一张时不算找到——分不出是哪一张。
fn find_table(names: &[String], reference: &str) -> Option<usize> {
    names.iter().position(|name| name == reference).or_else(|| {
        let mut folded = names
            .iter()
            .enumerate()
            .filter(|(_, name)| name.eq_ignore_ascii_case(reference))
            .map(|(index, _)| index);
        let first = folded.next()?;
        folded.next().is_none().then_some(first)
    })
}

/// 列在一张表里的下标：先按原名找，再不分大小写找（SQLite 的列名不分大小写，外键里写的不一定是建表时的
/// 写法）。不分大小写找到的不止一列时不算找到——分不出是哪一列。
fn find_column(columns: &[DiagramColumn], name: &str) -> Option<usize> {
    columns
        .iter()
        .position(|column| column.name == name)
        .or_else(|| {
            let mut folded = columns
                .iter()
                .enumerate()
                .filter(|(_, column)| column.name.eq_ignore_ascii_case(name))
                .map(|(index, _)| index);
            let first = folded.next()?;
            folded.next().is_none().then_some(first)
        })
}

/// 没有写出被引用列的外键，指向对方的主键：主键只有一列时就是那一列。
fn sole_primary_key(structure: &DiagramTable) -> Option<usize> {
    let mut keys = structure
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.primary_key)
        .map(|(index, _)| index);
    let first = keys.next()?;
    keys.next().is_none().then_some(first)
}

/// `label` 是图上显示的短名字。
fn label(name: &str) -> &str {
    name.rsplit_once('.').map_or(name, |(_, short)| short)
}

fn push_unique(list: &mut Vec<usize>, value: usize) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// 把取回来的结构变成一张图：对上外键、挑出要列的列、排好位置。
///
/// `tables` 按名字排序（[`select`] 给的就是这个次序），布局认这个次序。
fn build(
    scope: Option<String>,
    filter: Option<String>,
    scopes: Vec<String>,
    tables: Vec<(String, DiagramTable)>,
) -> ErDiagram {
    let names: Vec<String> = tables.iter().map(|(name, _)| name.clone()).collect();
    let mut notes: Vec<String> = Vec::new();

    // ---- 对上外键。下标都是"这一张表全部的列"里的下标 ----
    // (外键所在的表, 外键列, 被引用的表, 被引用的列)
    let mut links: Vec<(usize, usize, usize, Option<usize>)> = Vec::new();
    // (表, 列, 被引用的表)：外键指向的表不在图里
    let mut dangling: Vec<(usize, usize, String)> = Vec::new();
    let mut nameless = 0usize;
    let mut homeless = 0usize;
    for (index, (_, structure)) in tables.iter().enumerate() {
        for key in &structure.foreign_keys {
            let Some(from_column) = find_column(&structure.columns, &key.column) else {
                homeless += 1;
                continue;
            };
            let Some(to) = find_table(&names, &key.references_table) else {
                dangling.push((index, from_column, key.references_table.clone()));
                continue;
            };
            // 写了列名就找那一列；没写列名的是对方的主键（只有一列时才认得出）
            let to_column = match key.references_column.as_deref() {
                Some(name) => find_column(&tables[to].1.columns, name),
                None => sole_primary_key(&tables[to].1),
            };
            if to_column.is_none() {
                nameless += 1;
            }
            let link = (index, from_column, to, to_column);
            if !links.contains(&link) {
                links.push(link);
            }
        }
    }

    // ---- 挑出要列的列：外键用到的列一定列出来，其余的按定义的次序补到上限 ----
    let mut must_show: Vec<Vec<usize>> = vec![Vec::new(); tables.len()];
    for &(from, from_column, to, to_column) in &links {
        must_show[from].push(from_column);
        if let Some(to_column) = to_column {
            must_show[to].push(to_column);
        }
    }
    let mut shown: Vec<Vec<usize>> = Vec::with_capacity(tables.len());
    for (index, (_, structure)) in tables.iter().enumerate() {
        let mut columns: Vec<usize> = structure
            .columns
            .iter()
            .enumerate()
            .filter(|&(position, _)| must_show[index].contains(&position))
            .map(|(position, _)| position)
            .collect();
        for position in 0..structure.columns.len() {
            if columns.len() >= MAX_COLUMNS {
                break;
            }
            if !columns.contains(&position) {
                columns.push(position);
            }
        }
        columns.sort_unstable();
        shown.push(columns);
    }
    // 每张表"全部的列"里的下标 → 列出来的下标
    let place =
        |table: usize, column: usize| shown[table].iter().position(|&shown| shown == column);

    let edges: Vec<ErEdge> = links
        .iter()
        .filter_map(|&(from, from_column, to, to_column)| {
            Some(ErEdge {
                from_table: from,
                from_column: place(from, from_column)?,
                to_table: to,
                to_column: to_column.and_then(|column| place(to, column)),
            })
        })
        .collect();

    let mut laid_out: Vec<ErTable> = tables
        .iter()
        .enumerate()
        .map(|(index, (name, structure))| ErTable {
            label: label(name).to_string(),
            name: name.clone(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            columns: shown[index]
                .iter()
                .map(|&position| {
                    let column = &structure.columns[position];
                    ErColumn {
                        name: column.name.clone(),
                        declared_type: column.declared_type.clone(),
                        primary_key: column.primary_key,
                        nullable: column.nullable,
                        y: 0,
                        references: dangling
                            .iter()
                            .find(|(table, at, _)| *table == index && *at == position)
                            .map(|(_, _, target)| target.clone()),
                    }
                })
                .collect(),
            hidden_columns: structure.columns.len() - shown[index].len(),
        })
        .collect();
    let (width, height) = layout(&mut laid_out, &edges);

    if !dangling.is_empty() {
        let examples = dangling
            .iter()
            .take(EXAMPLES)
            .map(|(table, column, target)| {
                format!(
                    "{}.{} → {target}",
                    label(&names[*table]),
                    tables[*table].1.columns[*column].name
                )
            })
            .collect::<Vec<_>>()
            .join("，");
        let more = if dangling.len() > EXAMPLES {
            format!("等 {} 处", dangling.len())
        } else {
            String::new()
        };
        notes.push(format!(
            "有 {} 处外键指向的表不在图里（在别的库或模式里、被筛选掉了，或者数据库里确实没有），没有画出关系线：{examples}{more}",
            dangling.len()
        ));
    }
    if nameless > 0 {
        notes.push(format!(
            "有 {nameless} 处外键引用的是对方的复合主键或者内省里找不到的列，关系线连到对方的表头"
        ));
    }
    if homeless > 0 {
        notes.push(format!(
            "有 {homeless} 处外键所在的列在内省里找不到，没有画出关系线"
        ));
    }

    ErDiagram {
        scope,
        scopes,
        filter,
        tables: laid_out,
        edges,
        width,
        height,
        box_width: BOX_WIDTH,
        header_height: HEADER_HEIGHT,
        row_height: ROW_HEIGHT,
        notes,
    }
}

/// 给一张表分层：它引用的每一张表都在它的左边一层；它引用的表引用的表再往左，以此类推。
/// 成环时，绕回去的那条线不参与分层（线上按几何位置另走一条路）。
fn assign_layer(node: usize, parents: &[Vec<usize>], layer: &mut [usize], state: &mut [u8]) {
    if state[node] != 0 {
        return;
    }
    state[node] = 1;
    let mut depth = 0;
    for &parent in &parents[node] {
        if state[parent] == 1 {
            continue;
        }
        assign_layer(parent, parents, layer, state);
        depth = depth.max(layer[parent] + 1);
    }
    layer[node] = depth;
    state[node] = 2;
}

/// `node` 在相邻一层（`target`）里的邻居的平均位置；那一层没有它的邻居时是它现在的位置（保持不动）。
fn center(
    node: usize,
    layer_of: &[usize],
    slot: &[i64],
    neighbours: &[usize],
    target: usize,
) -> f64 {
    let slots: Vec<i64> = neighbours
        .iter()
        .filter(|&&other| layer_of[other] == target)
        .map(|&other| slot[other])
        .collect();
    if slots.is_empty() {
        slot[node] as f64
    } else {
        slots.iter().sum::<i64>() as f64 / slots.len() as f64
    }
}

/// 每张表在它那一层里的位置。
fn slots(order: &[Vec<usize>]) -> Vec<i64> {
    let mut slot = vec![0i64; order.iter().map(Vec::len).sum()];
    for tables in order {
        for (position, &node) in tables.iter().enumerate() {
            slot[node] = position as i64;
        }
    }
    slot
}

/// 某一列的中线：`column` 为空时是表头的中线。`table_y` 是这张表在布局里的纵坐标
/// （这时还没写到 [`ErTable`] 上，所以单独给）。
fn row_center(table_y: i64, column: Option<usize>) -> i64 {
    table_y
        + match column {
            Some(column) => HEADER_HEIGHT + ROW_HEIGHT * column as i64 + ROW_HEIGHT / 2,
            None => HEADER_HEIGHT / 2,
        }
}

/// 自动布局，给出画布的大小。
///
/// 被引用的表（父表）排在左边，引用它的表（子表）排在右边，一层一层排开。同一层里用重心法来回扫几遍，
/// 让关系线尽量少交叉；纵向让外键那一行与它引用的那一行对齐，再从上往下推开，保证盒子不重叠。
/// 没有任何外键关系的表排在主图右边的网格里。同一份输入永远得到同一张图。
fn layout(tables: &mut [ErTable], edges: &[ErEdge]) -> (i64, i64) {
    let count = tables.len();
    if count == 0 {
        return (0, 0);
    }
    for table in tables.iter_mut() {
        table.width = BOX_WIDTH;
        // 盒子里画的是表头、列出来的列，没有列出来的列占一行写个数
        let rows = table.columns.len().max(1) + usize::from(table.hidden_columns > 0);
        table.height = HEADER_HEIGHT + ROW_HEIGHT * rows as i64;
    }

    // 子表 → 父表、父表 → 子表。自引用不参与布局（关系线从盒子右边绕回自己）
    let mut parents: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
    for edge in edges {
        if edge.from_table == edge.to_table {
            continue;
        }
        push_unique(&mut parents[edge.from_table], edge.to_table);
        push_unique(&mut children[edge.to_table], edge.from_table);
    }

    let mut layer = vec![0usize; count];
    let mut state = vec![0u8; count];
    for node in 0..count {
        assign_layer(node, &parents, &mut layer, &mut state);
    }
    let depth = layer.iter().copied().max().unwrap_or(0);
    // 每一层的次序：先是名字的次序（下标），再用重心法排
    let mut order: Vec<Vec<usize>> = vec![Vec::new(); depth + 1];
    for (node, &level) in layer.iter().enumerate() {
        order[level].push(node);
    }
    for _ in 0..SWEEPS {
        for level in 1..=depth {
            let slot = slots(&order);
            order[level].sort_by(|&a, &b| {
                center(a, &layer, &slot, &parents[a], level - 1)
                    .total_cmp(&center(b, &layer, &slot, &parents[b], level - 1))
                    .then_with(|| slot[a].cmp(&slot[b]))
            });
        }
        for level in (0..depth).rev() {
            let slot = slots(&order);
            order[level].sort_by(|&a, &b| {
                center(a, &layer, &slot, &children[a], level + 1)
                    .total_cmp(&center(b, &layer, &slot, &children[b], level + 1))
                    .then_with(|| slot[a].cmp(&slot[b]))
            });
        }
    }

    // 位置：一层一列。纵向先取"外键那一行与它引用的那一行对齐"的地方，再从上往下推开
    let mut x = vec![0i64; count];
    let mut y = vec![0i64; count];
    for (level, nodes) in order.iter().enumerate() {
        let column_x = MARGIN + level as i64 * (BOX_WIDTH + GAP_X);
        let mut cursor = MARGIN;
        for &node in nodes {
            x[node] = column_x;
            let wanted = if level == 0 {
                cursor
            } else {
                // (外键那一行在盒子里的纵坐标, 被引用那一行的中线)
                let rows: Vec<(i64, i64)> = edges
                    .iter()
                    .filter(|edge| edge.from_table == node && layer[edge.to_table] == level - 1)
                    .map(|edge| {
                        (
                            HEADER_HEIGHT + ROW_HEIGHT * edge.from_column as i64 + ROW_HEIGHT / 2,
                            row_center(y[edge.to_table], edge.to_column),
                        )
                    })
                    .collect();
                if rows.is_empty() {
                    cursor
                } else {
                    rows.iter()
                        .map(|&(offset, target)| target - offset)
                        .sum::<i64>()
                        / rows.len() as i64
                }
            };
            y[node] = wanted.max(cursor);
            cursor = y[node] + tables[node].height + GAP_Y;
        }
    }

    // 没有任何外键关系的表：按名字的次序排成网格，放在主图右边
    let linked: Vec<bool> = (0..count)
        .map(|node| !parents[node].is_empty() || !children[node].is_empty())
        .collect();
    let isolated: Vec<usize> = (0..count).filter(|&node| !linked[node]).collect();
    if !isolated.is_empty() {
        let main_right = (0..count)
            .filter(|&node| linked[node])
            .map(|node| x[node] + tables[node].width)
            .max()
            .unwrap_or(0);
        let main_bottom = (0..count)
            .filter(|&node| linked[node])
            .map(|node| y[node] + tables[node].height)
            .max()
            .unwrap_or(0);
        let mean_height = isolated
            .iter()
            .map(|&node| tables[node].height)
            .sum::<i64>()
            / isolated.len() as i64;
        // 每一栏放几张：栏的高度与主图差不多；没有主图时排成一个大致方正的块
        let per_column = if main_right == 0 {
            ((isolated.len() as f64 * BOX_WIDTH as f64 / mean_height.max(1) as f64)
                .sqrt()
                .ceil()) as usize
        } else {
            ((main_bottom - MARGIN + GAP_Y).div_euclid(mean_height + GAP_Y)).max(1) as usize
        }
        .max(1);
        let start_x = if main_right == 0 {
            MARGIN
        } else {
            main_right + GAP_X
        };
        let columns = isolated.len().div_ceil(per_column);
        let mut cursors = vec![MARGIN; columns];
        for (position, &node) in isolated.iter().enumerate() {
            let column = position / per_column;
            x[node] = start_x + column as i64 * (BOX_WIDTH + GAP_X);
            y[node] = cursors[column];
            cursors[column] = y[node] + tables[node].height + GAP_Y;
        }
    }

    for (node, table) in tables.iter_mut().enumerate() {
        table.x = x[node];
        table.y = y[node];
        for (row, column) in table.columns.iter_mut().enumerate() {
            column.y = table.y + HEADER_HEIGHT + ROW_HEIGHT * row as i64 + ROW_HEIGHT / 2;
        }
    }
    let width = tables
        .iter()
        .map(|table| table.x + table.width)
        .max()
        .unwrap_or(0)
        + MARGIN;
    let height = tables
        .iter()
        .map(|table| table.y + table.height)
        .max()
        .unwrap_or(0)
        + MARGIN;
    (width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::ForeignKey;

    fn column(name: &str, primary_key: bool) -> DiagramColumn {
        DiagramColumn {
            name: name.to_string(),
            declared_type: if primary_key { "INTEGER" } else { "TEXT" }.to_string(),
            nullable: !primary_key,
            primary_key,
        }
    }

    fn key(column: &str, references_table: &str, references_column: Option<&str>) -> ForeignKey {
        ForeignKey {
            column: column.to_string(),
            references_table: references_table.to_string(),
            references_column: references_column.map(str::to_string),
        }
    }

    /// 一张表：`id` 是主键。
    fn table(names: &[&str], keys: &[ForeignKey]) -> DiagramTable {
        DiagramTable {
            columns: names
                .iter()
                .map(|name| column(name, *name == "id"))
                .collect(),
            foreign_keys: keys.to_vec(),
        }
    }

    /// 一个范围里的 `customers`（父表）、`orders`（引用 customers）、`audit_log`（引用 orders）、
    /// `tags`（孤立的），按名字排好。
    fn shop() -> Vec<(String, DiagramTable)> {
        vec![
            (
                "public.audit_log".to_string(),
                table(
                    &["id", "order_id", "what"],
                    &[key("order_id", "public.orders", Some("id"))],
                ),
            ),
            ("public.customers".to_string(), table(&["id", "name"], &[])),
            (
                "public.orders".to_string(),
                table(
                    &["id", "customer_id", "note"],
                    &[key("customer_id", "public.customers", Some("id"))],
                ),
            ),
            ("public.tags".to_string(), table(&["id", "label"], &[])),
        ]
    }

    fn built() -> ErDiagram {
        build(
            Some("public".to_string()),
            None,
            vec!["public".to_string()],
            shop(),
        )
    }

    fn find<'a>(diagram: &'a ErDiagram, name: &str) -> &'a ErTable {
        diagram
            .tables
            .iter()
            .find(|table| table.name.ends_with(name))
            .unwrap_or_else(|| panic!("图里没有 {name}"))
    }

    fn overlaps(a: &ErTable, b: &ErTable) -> bool {
        a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
    }

    /// 盒子都在画布里、互不重叠，盒子装得下它画的那几行，每一列的中线按前端拿到的尺寸算得出来。
    fn assert_apart(diagram: &ErDiagram) {
        for (index, a) in diagram.tables.iter().enumerate() {
            assert!(a.x >= 0 && a.y >= 0, "{} 跑到了画布外面", a.name);
            assert!(
                a.x + a.width <= diagram.width && a.y + a.height <= diagram.height,
                "{} 超出了画布",
                a.name
            );
            assert_eq!(a.width, diagram.box_width, "{}", a.name);
            // 表头、列出来的列（至少一行）、"还有 N 列没有列出"那一行。高度少了，前端就会把列压扁，
            // 关系线的端点对不上所指的行
            assert_eq!(
                a.height,
                diagram.header_height
                    + diagram.row_height
                        * (a.columns.len().max(1) + usize::from(a.hidden_columns > 0)) as i64,
                "{} 的高度",
                a.name
            );
            for b in &diagram.tables[index + 1..] {
                assert!(!overlaps(a, b), "{} 与 {} 重叠", a.name, b.name);
            }
            for (row, column) in a.columns.iter().enumerate() {
                assert_eq!(
                    column.y,
                    a.y + diagram.header_height
                        + diagram.row_height * row as i64
                        + diagram.row_height / 2,
                    "{}.{} 的位置",
                    a.name,
                    column.name
                );
            }
        }
    }

    #[test]
    fn parents_sit_to_the_left_of_children_and_nothing_overlaps() {
        let diagram = built();
        let customers = find(&diagram, "customers");
        let orders = find(&diagram, "orders");
        let audit = find(&diagram, "audit_log");
        assert!(customers.x < orders.x, "父表在子表的左边");
        assert!(orders.x < audit.x);
        assert_apart(&diagram);
        assert!(diagram.notes.is_empty(), "{:?}", diagram.notes);
    }

    /// 菱形：`accounts`、`billing` 在最左边，`customers` 同时引用它们，`orders` 引用 `customers`。
    fn diamond() -> ErDiagram {
        build(
            None,
            None,
            Vec::new(),
            vec![
                ("accounts".to_string(), table(&["id", "name"], &[])),
                ("billing".to_string(), table(&["id", "name"], &[])),
                (
                    "customers".to_string(),
                    table(
                        &["id", "a_id", "b_id"],
                        &[
                            key("a_id", "accounts", Some("id")),
                            key("b_id", "billing", Some("id")),
                        ],
                    ),
                ),
                (
                    "orders".to_string(),
                    table(
                        &["id", "customer_id", "note"],
                        &[key("customer_id", "customers", Some("id"))],
                    ),
                ),
            ],
        )
    }

    #[test]
    fn a_foreign_key_row_lines_up_with_the_row_it_references() {
        let diagram = diamond();
        let orders = find(&diagram, "orders");
        let customers = find(&diagram, "customers");
        let edge = &diagram.edges[2];
        assert_eq!(diagram.tables[edge.from_table].name, "orders");
        assert_eq!(diagram.tables[edge.to_table].name, "customers");
        assert_eq!(orders.columns[edge.from_column].name, "customer_id");
        assert_eq!(customers.columns[edge.to_column.unwrap()].name, "id");
        // customers 被它上面的两张父表推到了上边距之下，orders 的 customer_id 正好对得上 customers 的 id
        assert!(customers.y > MARGIN);
        assert_eq!(
            orders.columns[edge.from_column].y,
            customers.columns[edge.to_column.unwrap()].y
        );
        assert_apart(&diagram);
    }

    #[test]
    fn a_row_that_cannot_line_up_without_leaving_the_canvas_sticks_to_the_margin() {
        let diagram = built();
        // audit_log 的外键在第 2 行，要对上 orders 的第 1 行就得顶出画布：贴着上边距放
        let audit = find(&diagram, "audit_log");
        assert_eq!(audit.y, MARGIN);
        assert!(audit.columns[1].y > find(&diagram, "orders").columns[0].y);
    }

    #[test]
    fn tables_without_relations_go_into_a_grid_beside_the_main_picture() {
        let diagram = built();
        let tags = find(&diagram, "tags");
        let audit = find(&diagram, "audit_log");
        assert!(tags.x >= audit.x + audit.width, "孤立的表排在主图右边");
        assert_eq!(tags.y, MARGIN);
        assert_apart(&diagram);
    }

    #[test]
    fn cycles_and_self_references_do_not_break_the_layout() {
        let mut tables = shop();
        // customers ↔ orders ↔ audit_log 成环；tags 引用自己
        tables[1]
            .1
            .foreign_keys
            .push(key("id", "public.audit_log", Some("order_id")));
        tables[3]
            .1
            .foreign_keys
            .push(key("label", "public.tags", Some("label")));
        let diagram = build(None, None, Vec::new(), tables);
        assert_apart(&diagram);
        let tags = find(&diagram, "tags");
        // 只有自引用的表还是孤立的：排在主图右边的网格里，不占主图的一层
        let audit = find(&diagram, "audit_log");
        assert!(tags.x >= audit.x + audit.width, "自引用不算表之间的关系");
        let self_edge = diagram
            .edges
            .iter()
            .find(|edge| edge.from_table == edge.to_table)
            .expect("自引用也是一条关系线");
        assert_eq!(diagram.tables[self_edge.from_table].name, "public.tags");
        assert_eq!(tags.columns[self_edge.from_column].name, "label");
        // 绕回去的那条线（customers → audit_log）不参与分层：有没有它，每张表的位置都一样，
        // 图不会因为它整体往右挪一列
        let mut plain = shop();
        plain[3]
            .1
            .foreign_keys
            .push(key("label", "public.tags", Some("label")));
        let without = build(None, None, Vec::new(), plain);
        for (with, without) in diagram.tables.iter().zip(&without.tables) {
            assert_eq!((with.x, with.y), (without.x, without.y), "{}", with.name);
        }
        assert_eq!(diagram.edges.len(), without.edges.len() + 1);
    }

    #[test]
    fn isolated_tables_alone_form_a_roughly_square_block() {
        let tables: Vec<(String, DiagramTable)> = (0..7)
            .map(|index| (format!("t{index}"), table(&["id", "a", "b", "c"], &[])))
            .collect();
        let diagram = build(None, None, Vec::new(), tables);
        assert_apart(&diagram);
        // 7 张 220×118 的盒子：每栏 4 张，共两栏
        let columns: Vec<i64> = diagram.tables.iter().map(|table| table.x).collect();
        assert_eq!(columns.iter().filter(|x| **x == MARGIN).count(), 4);
        assert_eq!(
            columns
                .iter()
                .filter(|x| **x == MARGIN + BOX_WIDTH + GAP_X)
                .count(),
            3
        );
    }

    #[test]
    fn the_same_input_always_gives_the_same_picture() {
        assert_eq!(built(), built());
    }

    #[test]
    fn an_empty_scope_gives_an_empty_picture() {
        let diagram = build(None, None, Vec::new(), Vec::new());
        assert!(diagram.tables.is_empty());
        assert_eq!((diagram.width, diagram.height), (0, 0));
        assert!(diagram.notes.is_empty());
    }

    #[test]
    fn foreign_key_columns_are_listed_even_past_the_column_cap() {
        // 31 列：id、28 个 filler、外键列 parent_id（第 30 列）、被引用的列 code（第 31 列）——两头的列都超出了上限
        let mut names: Vec<&str> = vec!["id"];
        names.extend((0..28).map(|_| "filler"));
        names.extend(["parent_id", "code"]);
        let structure = DiagramTable {
            foreign_keys: vec![key("parent_id", "public.nodes", Some("code"))],
            ..table(&names, &[])
        };
        let diagram = build(
            None,
            None,
            Vec::new(),
            vec![("public.nodes".to_string(), structure)],
        );
        let nodes = &diagram.tables[0];
        // 总数还是 16：外键用到的两列一定在，给它们让位的是排在最后的普通列
        assert_eq!(nodes.columns.len(), MAX_COLUMNS);
        assert_eq!(nodes.hidden_columns, 31 - MAX_COLUMNS);
        // 次序还是定义的次序
        let listed: Vec<&str> = nodes
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(&listed[..3], ["id", "filler", "filler"]);
        assert_eq!(&listed[MAX_COLUMNS - 2..], ["parent_id", "code"]);
        assert_eq!(diagram.edges[0].from_column, MAX_COLUMNS - 2);
        assert_eq!(diagram.edges[0].to_column, Some(MAX_COLUMNS - 1));
        // 盒子比 16 列多出一行，放"还有 15 列没有列出"
        assert_eq!(
            nodes.height,
            HEADER_HEIGHT + ROW_HEIGHT * (MAX_COLUMNS as i64 + 1)
        );
        assert!(diagram.notes.is_empty(), "{:?}", diagram.notes);
    }

    #[test]
    fn a_table_without_columns_still_gets_a_row() {
        // SQLite 允许建没有列的表：盒子里留一行，界面上写"（没有列）"
        let empty = DiagramTable {
            columns: Vec::new(),
            ..table(&[], &[])
        };
        let diagram = build(None, None, Vec::new(), vec![("empty".to_string(), empty)]);
        let table = &diagram.tables[0];
        assert_eq!(table.height, HEADER_HEIGHT + ROW_HEIGHT);
        assert_eq!(table.hidden_columns, 0);
        assert_apart(&diagram);
    }

    #[test]
    fn two_foreign_keys_between_the_same_pair_of_tables_draw_two_lines() {
        let tables = vec![
            ("public.pairs".to_string(), table(&["id", "a", "b"], &[])),
            (
                "public.items".to_string(),
                table(
                    &["id", "a_id", "b_id"],
                    &[
                        key("a_id", "public.pairs", Some("a")),
                        key("b_id", "public.pairs", Some("b")),
                    ],
                ),
            ),
        ];
        let diagram = build(None, None, Vec::new(), tables);
        let pairs = find(&diagram, "pairs");
        let items = find(&diagram, "items");
        let ends: Vec<(&str, &str)> = diagram
            .edges
            .iter()
            .map(|edge| {
                (
                    items.columns[edge.from_column].name.as_str(),
                    pairs.columns[edge.to_column.unwrap()].name.as_str(),
                )
            })
            .collect();
        assert_eq!(ends, [("a_id", "a"), ("b_id", "b")]);
        assert_apart(&diagram);
    }

    #[test]
    fn a_scope_that_cannot_be_drawn_is_refused_instead_of_giving_an_empty_picture() {
        let scopes: Vec<String> = ["auth", "shop"].into_iter().map(str::to_string).collect();
        assert_eq!(chosen_scope(&scopes, "shop").unwrap(), "shop");
        // 范围按整段、分大小写地比：`sho`、`SHOP` 都不是 `shop`
        let err = chosen_scope(&scopes, "sho").unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert_eq!(
            err.message,
            "没有叫「sho」的库 / 模式，或者它里面没有表（可以画的有 auth、shop）"
        );
        assert_eq!(
            chosen_scope(&scopes, "SHOP").unwrap_err().code,
            ErrorCode::Validation
        );
        let many: Vec<String> = (0..=EXAMPLES).map(|index| format!("s{index}")).collect();
        let err = chosen_scope(&many, "nope").unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert_eq!(
            err.message,
            "没有叫「nope」的库 / 模式，或者它里面没有表（可以画的有 s0、s1、s2、s3、s4 等 6 个）"
        );
        // SQLite 没有库 / 模式这一层
        let err = chosen_scope(&[], "main").unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert_eq!(err.message, "这个数据库没有库 / 模式这一层，不能指定范围");
    }

    #[test]
    fn a_case_insensitive_match_that_fits_two_tables_is_not_a_match() {
        let tables = vec![
            ("Users".to_string(), table(&["id"], &[])),
            ("users".to_string(), table(&["id"], &[])),
            (
                "orders".to_string(),
                table(&["id", "owner_id"], &[key("owner_id", "USERS", Some("id"))]),
            ),
            // 写法与其中一张逐字相同：就是那一张，不用猜
            (
                "profiles".to_string(),
                table(&["id", "user_id"], &[key("user_id", "Users", Some("id"))]),
            ),
        ];
        let diagram = build(None, None, Vec::new(), tables);
        // 分不清是哪一张：不画线，按指向图外处理
        assert!(diagram.edges.len() == 1, "{:?}", diagram.edges);
        let orders = find(&diagram, "orders");
        assert_eq!(orders.columns[1].references.as_deref(), Some("USERS"));
        assert_eq!(diagram.notes.len(), 1, "{:?}", diagram.notes);
        // 按原名找得到的那条照样画，连的是逐字相同的那一张
        let exact = &diagram.edges[0];
        assert_eq!(diagram.tables[exact.from_table].name, "profiles");
        assert_eq!(diagram.tables[exact.to_table].name, "Users");
    }

    #[test]
    fn foreign_keys_resolve_by_name_then_by_case_and_the_rest_is_reported() {
        let tables = vec![
            ("Users".to_string(), table(&["id"], &[])),
            (
                "orders".to_string(),
                table(
                    &["id", "user_id", "ghost_id", "odd_id"],
                    &[
                        key("user_id", "users", None),
                        key("ghost_id", "elsewhere.types", Some("id")),
                        key("odd_id", "Users", Some("no_such_column")),
                    ],
                ),
            ),
        ];
        let diagram = build(None, None, Vec::new(), tables);
        let orders = &diagram.tables[1];
        // 大小写不同也对得上（SQLite 的表名不分大小写）；主键只有一列时，没写出列名就是它
        let resolved = &diagram.edges[0];
        assert_eq!(diagram.tables[resolved.from_table].name, "orders");
        assert_eq!(diagram.tables[resolved.to_table].name, "Users");
        assert_eq!(resolved.to_column, Some(0));
        // 写了列名却在内省里找不到：不去猜主键，关系线连到表头，并说一声
        let odd = &diagram.edges[1];
        assert_eq!(orders.columns[odd.from_column].name, "odd_id");
        assert_eq!(odd.to_column, None);
        // 指向图外的外键：不画线，列上写着被引用的表，并说一声
        assert_eq!(diagram.edges.len(), 2);
        assert_eq!(
            orders.columns[2].references.as_deref(),
            Some("elsewhere.types")
        );
        assert_eq!(orders.columns[0].references, None);
        assert_eq!(
            diagram.notes,
            vec![
                "有 1 处外键指向的表不在图里（在别的库或模式里、被筛选掉了，或者数据库里确实没有），没有画出关系线：orders.ghost_id → elsewhere.types",
                "有 1 处外键引用的是对方的复合主键或者内省里找不到的列，关系线连到对方的表头",
            ]
        );
    }

    #[test]
    fn a_foreign_key_without_a_column_name_on_a_composite_key_attaches_to_the_header() {
        let members = DiagramTable {
            columns: vec![column("team_id", true), column("user_id", true)],
            ..table(&[], &[])
        };
        let tables = vec![
            ("members".to_string(), members),
            (
                "votes".to_string(),
                table(&["id", "member_id"], &[key("member_id", "members", None)]),
            ),
        ];
        let diagram = build(None, None, Vec::new(), tables);
        assert_eq!(diagram.edges[0].to_column, None);
        // 连到表头的那条线：`toColumn` 发的是 null，不是缺字段（前端按 `=== null` 认）
        let json = serde_json::to_value(&diagram).unwrap();
        assert!(json["edges"][0].get("toColumn").is_some());
        assert!(json["edges"][0]["toColumn"].is_null());
    }

    #[test]
    fn a_foreign_key_whose_own_column_is_missing_is_reported_not_drawn() {
        let tables = vec![(
            "t".to_string(),
            table(&["id"], &[key("nope", "t", Some("id"))]),
        )];
        let diagram = build(None, None, Vec::new(), tables);
        assert!(diagram.edges.is_empty());
        assert_eq!(
            diagram.notes,
            vec!["有 1 处外键所在的列在内省里找不到，没有画出关系线"]
        );
    }

    fn object(kind: ObjectKind, name: &str) -> DbObject {
        DbObject {
            kind,
            name: name.to_string(),
            table: None,
            signature: None,
        }
    }

    #[test]
    fn tables_are_chosen_by_scope_and_by_name_and_too_many_are_refused() {
        let objects = vec![
            object(ObjectKind::Table, "shop.customers"),
            object(ObjectKind::View, "shop.vip_customers"),
            object(ObjectKind::Table, "shop.orders"),
            object(ObjectKind::Table, "audit.events"),
            object(ObjectKind::Table, "Audit_Notes"),
            object(ObjectKind::Index, "shop.customers.email_idx"),
        ];
        let names =
            |scope: Option<&str>, filter: Option<&str>| select(&objects, scope, filter).unwrap();
        // 只要表；按名字排序（不分大小写）
        assert_eq!(
            names(None, None),
            vec![
                "audit.events",
                "Audit_Notes",
                "shop.customers",
                "shop.orders"
            ]
        );
        assert_eq!(
            names(Some("shop"), None),
            vec!["shop.customers", "shop.orders"]
        );
        // 范围按整段比：`sho` 不是 `shop`
        assert_eq!(names(Some("sho"), None), Vec::<String>::new());
        // 筛选不分大小写
        assert_eq!(names(None, Some("NOTE")), vec!["Audit_Notes"]);
        assert_eq!(names(None, Some("  ")), names(None, None));

        let many: Vec<DbObject> = (0..=MAX_TABLES)
            .map(|index| object(ObjectKind::Table, &format!("t{index}")))
            .collect();
        let err = select(&many, None, None).unwrap_err();
        assert_eq!(err.code, ErrorCode::Validation);
        assert!(
            err.message.contains(&format!("{} 张表", MAX_TABLES + 1)),
            "{}",
            err.message
        );
        // 筛选之后不超上限就行（t1、t10–t19、t100–t199）
        assert_eq!(select(&many, None, Some("t1")).unwrap().len(), 111);
        // 恰好到上限是可以画的
        let full: Vec<DbObject> = many[..MAX_TABLES].to_vec();
        assert_eq!(select(&full, None, None).unwrap().len(), MAX_TABLES);
    }

    #[test]
    fn scopes_come_from_table_names_only_where_the_database_has_them() {
        let objects: Vec<DbObject> = ["shop.customers", "auth.users", "shop.orders", "local.db"]
            .into_iter()
            .map(|name| object(ObjectKind::Table, name))
            .collect();
        assert_eq!(
            scopes_of(&objects, true),
            vec!["auth".to_string(), "local".to_string(), "shop".to_string()]
        );
        // SQLite 的表名里可以有点：没有库 / 模式这一层的数据库不划范围
        assert!(scopes_of(&objects, false).is_empty());
    }

    #[test]
    fn the_wire_format_matches_the_frontend_types() {
        let json = serde_json::to_value(built()).unwrap();
        let table = &json["tables"][2];
        assert_eq!(table["name"], "public.orders");
        for key in [
            "name",
            "label",
            "x",
            "y",
            "width",
            "height",
            "columns",
            "hiddenColumns",
        ] {
            assert!(table.get(key).is_some(), "表上缺 {key}");
        }
        let column = &table["columns"][0];
        for key in ["name", "declaredType", "primaryKey", "nullable", "y"] {
            assert!(column.get(key).is_some(), "列上缺 {key}");
        }
        let edge = &json["edges"][0];
        for key in ["fromTable", "fromColumn", "toTable", "toColumn"] {
            assert!(edge.get(key).is_some(), "关系线上缺 {key}");
        }
        for key in [
            "scope",
            "scopes",
            "tables",
            "edges",
            "width",
            "height",
            "boxWidth",
            "headerHeight",
            "rowHeight",
            "notes",
        ] {
            assert!(json.get(key).is_some(), "图上缺 {key}");
        }
        // 没有筛选时不发这个字段（与前端的可选字段一致）
        assert!(json.get("filter").is_none());
        // 没有指向图外的外键时，列上没有 references
        assert!(column.get("references").is_none());
    }

    #[test]
    fn a_filter_is_echoed_back_and_the_dangling_reference_travels_with_its_column() {
        let tables = vec![
            ("a".to_string(), table(&["id"], &[])),
            (
                "b".to_string(),
                table(&["id", "a_id"], &[key("a_id", "nowhere.a", Some("id"))]),
            ),
        ];
        let diagram = build(None, Some("b".to_string()), Vec::new(), tables);
        let json = serde_json::to_value(&diagram).unwrap();
        assert_eq!(json["filter"], "b");
        assert_eq!(json["tables"][1]["columns"][1]["references"], "nowhere.a");
    }

    // ---- 对着真实数据库 -------------------------------------------------------

    use super::diagram as draw;
    use crate::drivers::{
        endpoint::SslMode,
        fixture::DbFixture,
        mssql::MssqlDriver,
        mysql::MysqlDriver,
        postgres::PostgresDriver,
        sqlite::{OpenMode, SqliteDriver},
    };
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    static ER_SEQ: AtomicUsize = AtomicUsize::new(0);

    /// 每次运行、每个引擎各不相同的标记：夹具的库是大家共用的。
    fn er_tag() -> String {
        format!(
            "er{}_{}",
            std::process::id(),
            ER_SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// 宽表里主键和外键之间的 18 列。
    fn wide_columns() -> String {
        (1..=18)
            .map(|index| format!("c{index} INT"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn projection(full: crate::drivers::TableStructure) -> DiagramTable {
        DiagramTable {
            columns: full
                .columns
                .into_iter()
                .map(|col| DiagramColumn {
                    name: col.name,
                    declared_type: col.declared_type,
                    primary_key: col.primary_key,
                    nullable: col.nullable,
                })
                .collect(),
            foreign_keys: full.foreign_keys,
        }
    }

    /// 本地夹具中对比完整的 ER 图生成过程，不含前端绘制。耗时只记录，不作 CI 门槛。
    #[tokio::test]
    #[ignore = "需要 PostgreSQL 夹具，按需运行性能对照"]
    async fn benchmark_postgres_er_100_tables() {
        use std::time::Instant;
        let fixture = DbFixture::postgres().expect("需要 PostgreSQL 夹具");
        let fixture = &fixture;
        let connect = |read_only| async move {
            PostgresDriver::connect_for_test(
                &fixture.target(SslMode::Disabled),
                &fixture.secrets(),
                read_only,
                Duration::from_secs(30),
            )
            .await
            .unwrap()
        };
        let setup = connect(false).await;
        let schema = format!("bench_er_{}", er_tag());
        let mut sql = format!("CREATE SCHEMA {schema};");
        for i in 0..100 {
            let fk = if i == 0 {
                String::new()
            } else {
                format!(" REFERENCES {schema}.t{}(id)", (i - 1) / 4)
            };
            sql.push_str(&format!(
                "CREATE TABLE {schema}.t{i} (id INT PRIMARY KEY, label TEXT, parent_id INT{fk});"
            ));
        }
        setup.raw_sql(&sql).await.unwrap();
        let reader = connect(true).await;
        let mut serial = Vec::new();
        let mut batch = Vec::new();
        for _ in 0..3 {
            let start = Instant::now();
            let objects = reader.list_objects().await.unwrap();
            let scopes = scopes_of(&objects, true);
            let names = select(&objects, Some(&schema), None).unwrap();
            let mut tables = Vec::new();
            for name in names {
                let full = reader.table_structure(&name).await.unwrap();
                tables.push((name, projection(full)));
            }
            let before = build(Some(schema.clone()), None, scopes, tables);
            serial.push(start.elapsed());
            let start = Instant::now();
            let after = draw(&reader, Some(&schema), None).await.unwrap();
            batch.push(start.elapsed());
            assert_eq!(before, after);
            assert_eq!((after.tables.len(), after.edges.len()), (100, 99));
        }
        setup
            .raw_sql(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
        eprintln!("逐表读取 {serial:?}，批量读取 {batch:?}");
    }

    /// 用结构页的完整内省作为对照，校验批量读取的列顺序、类型、主键、复合外键及方向。
    async fn check_batch(driver: &dyn DbDriver, names: &[String]) {
        let mut batch = driver.diagram_tables(names).await.unwrap();
        for name in names {
            let full = driver.table_structure(name).await.unwrap();
            let expected = projection(full);
            assert_eq!(batch.remove(name), Some(expected), "{name}");
        }
        assert!(batch.is_empty());
    }

    #[tokio::test]
    async fn sql_server_batch_preserves_composite_keys_and_column_types() {
        let Some(fixture) = DbFixture::mssql() else {
            return;
        };
        let target = fixture.target(SslMode::Disabled);
        let setup = MssqlDriver::connect(&target, &fixture.secrets(), false)
            .await
            .unwrap();
        let prefix = format!("er_{}", er_tag());
        let parent = format!("dbo.{prefix}_parent");
        let child = format!("dbo.{prefix}_child");
        setup
            .raw_sql(&format!(
                "CREATE TABLE {parent} (a INT NOT NULL, b INT NOT NULL, PRIMARY KEY (b,a));
             CREATE TABLE {child} (x INT, y INT, title NVARCHAR(50), amount DECIMAL(12,3),
                 FOREIGN KEY (x,y) REFERENCES {parent}(b,a));"
            ))
            .await
            .unwrap();
        let reader = MssqlDriver::connect(&target, &fixture.secrets(), true)
            .await
            .unwrap();
        check_batch(&reader, &[parent.clone(), child.clone()]).await;
        let graph = draw(&reader, Some("dbo"), Some(&prefix)).await.unwrap();
        setup
            .raw_sql(&format!("DROP TABLE {child}; DROP TABLE {parent}"))
            .await
            .unwrap();
        assert_eq!(graph.tables.len(), 2);
        assert_eq!(graph.edges.len(), 2);
    }

    /// 各引擎的结果都要满足的断言。`within` 是表名里都带着的一段（夹具的库是大家共用的，
    /// 前后比对结构时只看这些表）；`labels` 是图上应该有的短名字；
    /// `dangling` 是那处指向图外的外键（外键所在的列，被引用的表在对象树里的名字）。
    async fn assert_diagram(
        driver: &dyn DbDriver,
        scope: Option<&str>,
        filter: Option<&str>,
        within: &str,
        labels: &[String],
        dangling: Option<(&str, &str)>,
    ) -> ErDiagram {
        // 只读连接上画图：数据库自己会拒绝任何写入。画之前、之后各取一次结构，逐字相同。
        // 只看名字里带 `within` 的对象：夹具的库是大家共用的，别的测试同时在建表、删表
        let snapshot = || async {
            let objects: Vec<DbObject> = driver
                .list_objects()
                .await
                .unwrap()
                .into_iter()
                .filter(|object| object.name.contains(within))
                .collect();
            let mut text = serde_json::to_string(&objects).unwrap();
            for object in objects
                .iter()
                .filter(|object| object.kind == ObjectKind::Table)
            {
                text.push_str(
                    &serde_json::to_string(&driver.table_structure(&object.name).await.unwrap())
                        .unwrap(),
                );
            }
            text
        };
        let before = snapshot().await;
        let diagram = draw(driver, scope, filter).await.unwrap();
        assert_eq!(before, snapshot().await, "画图前后结构逐字相同");
        let names: Vec<_> = diagram
            .tables
            .iter()
            .map(|table| table.name.clone())
            .collect();
        check_batch(driver, &names).await;

        let mut drawn: Vec<String> = diagram
            .tables
            .iter()
            .map(|table| table.label.clone())
            .collect();
        drawn.sort();
        let mut expected = labels.to_vec();
        expected.sort();
        assert_eq!(drawn, expected, "图上的表");
        assert_apart(&diagram);
        for edge in &diagram.edges {
            let from = &diagram.tables[edge.from_table];
            let to = &diagram.tables[edge.to_table];
            assert!(edge.from_column < from.columns.len(), "{}", from.name);
            assert!(
                edge.to_column
                    .is_none_or(|column| column < to.columns.len()),
                "{} → {}",
                from.name,
                to.name
            );
            // 父表在子表的左边
            if edge.from_table != edge.to_table {
                assert!(to.x < from.x, "{} 应当在 {} 的左边", to.name, from.name);
            }
        }
        let table_of = |label: &str| {
            diagram
                .tables
                .iter()
                .find(|table| table.label.ends_with(label))
                .unwrap_or_else(|| panic!("图里没有 {label}"))
        };
        let edge_between = |from: &str, to: &str| {
            diagram
                .edges
                .iter()
                .find(|edge| {
                    diagram.tables[edge.from_table].label.ends_with(from)
                        && diagram.tables[edge.to_table].label.ends_with(to)
                })
                .unwrap_or_else(|| panic!("没有 {from} → {to} 的关系线"))
        };
        let orders = edge_between("orders", "customers");
        assert_eq!(
            diagram.tables[orders.from_table].columns[orders.from_column].name,
            "customer_id"
        );
        assert_eq!(
            diagram.tables[orders.to_table].columns[orders.to_column.unwrap()].name,
            "id"
        );
        edge_between("audit", "orders");
        // 宽表：只列 16 列，第 20 列的外键列一定在
        let wide = edge_between("wide", "customers");
        let wide_table = table_of("wide");
        assert_eq!(wide_table.columns.len(), MAX_COLUMNS);
        assert_eq!(wide_table.hidden_columns, 4);
        assert_eq!(
            wide_table.columns[wide.from_column].name, "customer_id",
            "外键列超出了上限也列出来"
        );
        // 指向图外的外键：不画线，列上写着被引用的表，提醒里说一声
        match dangling {
            Some((column, referenced)) => {
                assert!(
                    diagram.edges.iter().all(|edge| {
                        diagram.tables[edge.from_table].columns[edge.from_column].name != column
                    }),
                    "指向图外的外键不画线"
                );
                let orphans = table_of("orphans");
                assert_eq!(orphans.columns[1].name, *column, "外键所在的列照常列出来");
                assert_eq!(orphans.columns[1].references.as_deref(), Some(referenced));
                assert_eq!(diagram.notes.len(), 1, "{:?}", diagram.notes);
                assert!(diagram.notes[0].contains(column), "{}", diagram.notes[0]);
                assert!(
                    diagram.notes[0].contains("没有画出关系线"),
                    "{}",
                    diagram.notes[0]
                );
            }
            None => assert!(diagram.notes.is_empty(), "不该有提醒：{:?}", diagram.notes),
        }
        diagram
    }

    /// 三种数据库上各画一遍：图来自只读连接，范围、筛选、列上限和指向图外的外键都按说的做。
    /// 没有夹具时 MySQL / PostgreSQL 那两段说明原因后跳过（CI 上缺夹具算失败）。
    #[tokio::test]
    async fn an_er_diagram_is_read_through_a_read_only_connection_on_every_engine() {
        let tag = er_tag();
        let wide = wide_columns();

        // ---- SQLite：临时文件；指向不存在的表的外键也建得出来，表名不分大小写 ----
        {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("er.db");
            crate::drivers::sqlite::create_file(&path).unwrap();
            let t = format!("er_{tag}");
            rusqlite::Connection::open(&path)
                .unwrap()
                .execute_batch(&format!(
                    "CREATE TABLE {t}_customers (id INTEGER PRIMARY KEY, name TEXT);
                     CREATE TABLE {t}_orders (id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES {t}_customers(id), note TEXT);
                     CREATE TABLE {t}_audit (id INTEGER PRIMARY KEY, order_id INTEGER REFERENCES {t}_orders, what TEXT);
                     CREATE TABLE {t}_mixed (id INTEGER PRIMARY KEY, CUSTOMER_ID INTEGER REFERENCES {t}_CUSTOMERS(ID));
                     CREATE TABLE {t}_tags (id INTEGER PRIMARY KEY, label TEXT);
                     CREATE TABLE {t}_orphans (id INTEGER PRIMARY KEY, ghost_id INTEGER REFERENCES NO_SUCH_TABLE(id));
                     CREATE TABLE {t}_wide (id INTEGER PRIMARY KEY, {wide}, customer_id INTEGER REFERENCES {t}_customers(id));
                     CREATE VIEW {t}_v AS SELECT id FROM {t}_orders;
                     INSERT INTO {t}_customers VALUES (1, 'a');"
                ))
                .unwrap();
            let driver = SqliteDriver::open(path, OpenMode::ReadOnly).await.unwrap();
            let labels: Vec<String> = [
                "audit",
                "customers",
                "mixed",
                "orphans",
                "orders",
                "tags",
                "wide",
            ]
            .iter()
            .map(|name| format!("{t}_{name}"))
            .collect();
            let drawn = assert_diagram(
                &driver,
                None,
                None,
                &t,
                &labels,
                Some(("ghost_id", "NO_SUCH_TABLE")),
            )
            .await;
            assert!(drawn.scope.is_none());
            assert!(drawn.scopes.is_empty());
            // 外键里写的大小写与建表时不同（t_CUSTOMERS(ID)、CUSTOMER_ID）：照样对得上
            let mixed = drawn
                .tables
                .iter()
                .position(|table| table.label == format!("{t}_mixed"))
                .unwrap();
            let edge = drawn
                .edges
                .iter()
                .find(|edge| edge.from_table == mixed)
                .expect("大小写不同的外键也是一条关系线");
            let from = &drawn.tables[edge.from_table];
            let to = &drawn.tables[edge.to_table];
            assert_eq!(from.columns[edge.from_column].name, "CUSTOMER_ID");
            assert_eq!(to.label, format!("{t}_customers"));
            assert_eq!(to.columns[edge.to_column.unwrap()].name, "id");
            // 筛选不分大小写；视图本来就不画
            let filtered = draw(&driver, None, Some("ORDERS")).await.unwrap();
            assert_eq!(filtered.tables.len(), 1);
            assert_eq!(filtered.filter.as_deref(), Some("ORDERS"));
            let all = draw(&driver, None, Some("")).await.unwrap();
            assert_eq!(all.tables.len(), labels.len(), "空的筛选等于不筛");
            // SQLite 没有库 / 模式这一层：指定范围是输入错误，说清楚是"没有这一层"而不是"没有叫这个名字的"
            let err = draw(&driver, Some("main"), None).await.unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);
            assert_eq!(err.message, "这个数据库没有库 / 模式这一层，不能指定范围");
            let err = draw(&driver, None, Some(&"x".repeat(MAX_FILTER + 1)))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);
            // 筛选文字恰好到上限是可以的
            let longest = draw(&driver, None, Some(&"x".repeat(MAX_FILTER)))
                .await
                .unwrap();
            assert!(longest.tables.is_empty());
        }

        // ---- MySQL / MariaDB：库是范围；夹具的库是大家共用的，用筛选只留这次建的表 ----
        for fixture in [DbFixture::mysql(), DbFixture::mariadb()]
            .into_iter()
            .flatten()
        {
            let probe = MysqlDriver::connect_for_test(
                &fixture.target(SslMode::Disabled),
                &fixture.secrets(),
                false,
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            let db = fixture.database.clone();
            let t = format!("er_{tag}");
            probe
                .raw_sql(&format!(
                    "CREATE TABLE `{db}`.`{t}_customers` (id INT PRIMARY KEY, name VARCHAR(50)) ENGINE=InnoDB;
                     CREATE TABLE `{db}`.`{t}_orders` (id INT PRIMARY KEY, customer_id INT, note VARCHAR(50),
                        CONSTRAINT `{t}_fk1` FOREIGN KEY (customer_id) REFERENCES `{db}`.`{t}_customers` (id)) ENGINE=InnoDB;
                     CREATE TABLE `{db}`.`{t}_audit` (id INT PRIMARY KEY, order_id INT, what VARCHAR(50),
                        CONSTRAINT `{t}_fk2` FOREIGN KEY (order_id) REFERENCES `{db}`.`{t}_orders` (id)) ENGINE=InnoDB;
                     CREATE TABLE `{db}`.`{t}_tags` (id INT PRIMARY KEY, label VARCHAR(50)) ENGINE=InnoDB;
                     CREATE TABLE `{db}`.`{t}_wide` (id INT PRIMARY KEY, {wide}, customer_id INT,
                        CONSTRAINT `{t}_fk3` FOREIGN KEY (customer_id) REFERENCES `{db}`.`{t}_customers` (id)) ENGINE=InnoDB;
                     CREATE VIEW `{db}`.`{t}_v` AS SELECT id FROM `{db}`.`{t}_orders`"
                ))
                .await
                .unwrap();
            let driver = MysqlDriver::connect_for_test(
                &fixture.target(SslMode::Disabled),
                &fixture.secrets(),
                true,
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            let labels: Vec<String> = ["audit", "customers", "orders", "tags", "wide"]
                .iter()
                .map(|name| format!("{t}_{name}"))
                .collect();
            let filtered = assert_diagram(&driver, Some(&db), Some(&t), &t, &labels, None).await;
            assert_eq!(filtered.scope.as_deref(), Some(db.as_str()));
            assert!(filtered.scopes.contains(&db));
            // 不带范围时由数据库自己报的当前库决定范围
            let default = draw(&driver, None, Some(&t)).await.unwrap();
            assert_eq!(default.scope.as_deref(), Some(db.as_str()));
            // 指定一个不在清单里的库：报输入错误，不给一张空图
            let err = draw(&driver, Some(&format!("{db}_nope")), Some(&t))
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);
            assert!(
                err.message.contains(&format!("{db}_nope")),
                "{}",
                err.message
            );
            let _ = probe
                .raw_sql(&format!("DROP VIEW IF EXISTS `{db}`.`{t}_v`"))
                .await;
            for name in ["wide", "audit", "orders", "tags", "customers"] {
                let _ = probe
                    .raw_sql(&format!("DROP TABLE IF EXISTS `{db}`.`{t}_{name}`"))
                    .await;
            }
        }

        // ---- PostgreSQL：模式是范围；另一个模式里的表被引用时算指向图外 ----
        if let Some(fixture) = DbFixture::postgres() {
            let probe = PostgresDriver::connect_for_test(
                &fixture.target(SslMode::Disabled),
                &fixture.secrets(),
                false,
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            let s = format!("er_{tag}");
            let other = format!("{s}_o");
            probe
                .raw_sql(&format!(
                    "CREATE SCHEMA {other};
                     CREATE TABLE {other}.no_such (id INT PRIMARY KEY);
                     CREATE SCHEMA {s};
                     CREATE TABLE {s}.customers (id INT PRIMARY KEY, name TEXT);
                     CREATE TABLE {s}.orders (id INT PRIMARY KEY, customer_id INT REFERENCES {s}.customers (id), note TEXT);
                     CREATE TABLE {s}.audit (id INT PRIMARY KEY, order_id INT REFERENCES {s}.orders, what TEXT);
                     CREATE TABLE {s}.tags (id INT PRIMARY KEY, label TEXT);
                     CREATE TABLE {s}.orphans (id INT PRIMARY KEY, ghost_id INT REFERENCES {other}.no_such (id));
                     CREATE TABLE {s}.wide (id INT PRIMARY KEY, {wide}, customer_id INT REFERENCES {s}.customers (id));
                     CREATE VIEW {s}.v AS SELECT id FROM {s}.orders"
                ))
                .await
                .unwrap();
            let driver = PostgresDriver::connect_for_test(
                &fixture.target(SslMode::Disabled),
                &fixture.secrets(),
                true,
                Duration::from_secs(30),
            )
            .await
            .unwrap();
            let labels: Vec<String> = ["audit", "customers", "orders", "orphans", "tags", "wide"]
                .iter()
                .map(|name| name.to_string())
                .collect();
            let referenced = format!("{other}.no_such");
            let drawn = assert_diagram(
                &driver,
                Some(&s),
                None,
                &format!("{s}."),
                &labels,
                Some(("ghost_id", referenced.as_str())),
            )
            .await;
            assert_eq!(drawn.scope.as_deref(), Some(s.as_str()));
            assert!(drawn.scopes.contains(&s));
            // 表名是对象树里的名字：带着模式
            assert!(drawn
                .tables
                .iter()
                .all(|table| table.name.starts_with(&format!("{s}."))));
            // 指定一个不在清单里的模式：报输入错误，不给一张空图
            let err = draw(&driver, Some(&format!("{s}_nope")), None)
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Validation);
            assert!(
                err.message.contains(&format!("{s}_nope")),
                "{}",
                err.message
            );
            // 没有写出被引用列的外键（REFERENCES {s}.orders）：指向对方的主键
            let audit = drawn
                .tables
                .iter()
                .position(|table| table.label == "audit")
                .unwrap();
            let edge = drawn
                .edges
                .iter()
                .find(|edge| edge.from_table == audit)
                .unwrap();
            assert_eq!(edge.to_column, Some(0));
            let _ = probe.raw_sql(&format!("DROP SCHEMA {s} CASCADE")).await;
            let _ = probe.raw_sql(&format!("DROP SCHEMA {other} CASCADE")).await;
        }
    }
}
