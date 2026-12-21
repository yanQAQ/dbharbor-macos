//! 应用菜单。
//!
//! 结构基本照搬 Tauri 的默认菜单，只有一处刻意的不同：没有"关闭窗口"（⌘W）。
//! 在本项目里 ⌘W 是"关闭当前标签"；菜单里要是留着它，用户关标签时会把整个窗口关掉。
//! Edit 菜单必须保留——macOS 上输入框的撤销、剪切、拷贝、粘贴、全选都靠它。

use tauri::{
    menu::{AboutMetadata, Menu, PredefinedMenuItem, Submenu},
    App, Runtime,
};

pub fn build<R: Runtime>(app: &App<R>) -> tauri::Result<Menu<R>> {
    let product_name = app.package_info().name.clone();
    let about = AboutMetadata {
        name: Some(product_name.clone()),
        version: Some(app.package_info().version.to_string()),
        ..Default::default()
    };

    let app_menu = Submenu::with_items(
        app,
        product_name.clone(),
        true,
        &[
            &PredefinedMenuItem::about(app, Some(&format!("关于 {product_name}")), Some(about))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::services(app, Some("服务"))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, Some(&format!("隐藏 {product_name}")))?,
            &PredefinedMenuItem::hide_others(app, Some("隐藏其他"))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::quit(app, Some(&format!("退出 {product_name}")))?,
        ],
    )?;

    let edit_menu = Submenu::with_items(
        app,
        "编辑",
        true,
        &[
            &PredefinedMenuItem::undo(app, Some("撤销"))?,
            &PredefinedMenuItem::redo(app, Some("重做"))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, Some("剪切"))?,
            &PredefinedMenuItem::copy(app, Some("拷贝"))?,
            &PredefinedMenuItem::paste(app, Some("粘贴"))?,
            &PredefinedMenuItem::select_all(app, Some("全选"))?,
        ],
    )?;

    let window_menu = Submenu::with_items(
        app,
        "窗口",
        true,
        &[
            &PredefinedMenuItem::minimize(app, Some("最小化"))?,
            &PredefinedMenuItem::maximize(app, Some("缩放"))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::fullscreen(app, Some("进入全屏幕"))?,
        ],
    )?;

    Menu::with_items(app, &[&app_menu, &edit_menu, &window_menu])
}
