//! DBHarbor 后端入口。
//!
//! 分层约定：command 层只做参数校验和转发，业务逻辑放在服务层（`vault` / `drivers` / `sql` /
//! `safety` / `ai`）。写数据只有一条路：`commands::safety` → `safety::SafetyService`——AI 对话
//! （`commands::chat`）也只能向闸门要提议，执行仍然只有 `safety_confirm`。
//! `drivers` 上不再有不经过闸门的写入方法。

mod ai;
mod alter;
mod backup;
mod commands;
mod copy;
mod drivers;
mod editor;
mod er;
mod error;
mod file_paths;
mod generate;
mod import;
mod jobs;
#[cfg(target_os = "macos")]
mod menu;
mod metadata;
mod objects;
mod safety;
mod schema;
mod sql;
mod state;
mod updates;
mod vault;

pub fn run() {
    use tauri::Manager;

    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = {
        use std::{
            sync::Mutex,
            time::{Duration, Instant},
        };
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

        let last_reload = Mutex::new(None::<Instant>);
        builder.on_web_content_process_terminate(move |webview| {
            if let Some(state) = webview.try_state::<state::AppState>() {
                state.chat().interrupt_for_reload();
            }
            // 注册回调后由应用负责重载。短时间内再次退出时交给用户决定，避免循环。
            let repeated = last_reload
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .replace(Instant::now())
                .is_some_and(|last| last.elapsed() < Duration::from_secs(60));
            let view = webview.clone();
            let reload = move || {
                if view.reload().is_err() {
                    view.dialog()
                        .message("窗口恢复失败，请重新打开 DBHarbor。")
                        .show(|_| {});
                }
            };
            if repeated {
                webview
                    .dialog()
                    .message("窗口内容进程连续退出。请检查系统可用内存，再重新加载窗口。")
                    .buttons(MessageDialogButtons::OkCancelCustom(
                        "重新加载".into(),
                        "取消".into(),
                    ))
                    .show(move |retry| {
                        if retry {
                            reload();
                        }
                    });
            } else {
                reload();
            }
        })
    };
    builder
        // 普通刷新也会丢失旧页面的 Channel，不能留下无人能确认的写提议。
        .on_page_load(|webview, payload| {
            if webview.label() == "main"
                && matches!(payload.event(), tauri::webview::PageLoadEvent::Started)
            {
                if let Some(state) = webview.try_state::<state::AppState>() {
                    state.chat().interrupt_for_reload();
                }
            }
        })
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(updates::PendingUpdate::default())
        .setup(|app| {
            #[cfg(target_os = "macos")]
            // 默认菜单里的"关闭窗口"占着 ⌘W，而 ⌘W 在这里是"关闭当前标签"，所以换成自己的菜单
            app.set_menu(menu::build(app)?)?;

            // 数据目录：正式构建只由系统按应用的标识决定；调试构建里可以由环境变量指定（给自动化冒烟用）
            let data_dir = state::resolve_data_dir(
                app.path().app_data_dir(),
                std::env::var_os(state::DATA_DIR_ENV),
            )?;
            let state = state::AppState::new(data_dir);
            app.manage(state.clone());
            // 启动时清理过了保留期的历史与快照。清不掉不影响使用：设置页里可以手动再来一次
            let housekeeping = state;
            tauri::async_runtime::spawn_blocking(move || {
                let _ = housekeeping.safety().prune();
                // 查询历史按同一个保留期清理，删掉的连接名下的历史与收藏一并清掉
                if let (Ok(store), Ok(days), Ok(connections)) = (
                    housekeeping.editor(),
                    housekeeping
                        .settings()
                        .thresholds()
                        .map(|thresholds| thresholds.retention_days),
                    housekeeping.connections().list(),
                ) {
                    let ids: Vec<String> = connections
                        .into_iter()
                        .map(|connection| connection.id)
                        .collect();
                    let _ = store.prune(days, &ids);
                    // 对话历史同理：连接已经删掉的，它名下的对话一并清掉
                    let _ = housekeeping.chat().forget_connections(&ids);
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::app::app_info,
            updates::check_update,
            updates::install_update,
            updates::open_releases,
            commands::jobs::job_progress,
            commands::jobs::job_cancel,
            commands::ai::provider_list,
            commands::ai::provider_save,
            commands::ai::provider_duplicate,
            commands::ai::provider_delete,
            commands::ai::provider_set_default,
            commands::ai::provider_test,
            commands::ai::provider_models,
            commands::ai::provider_stream,
            commands::ai::provider_usage,
            commands::chat::chat_send,
            commands::chat::chat_take_interrupted,
            commands::chat::chat_decide,
            commands::chat::chat_cancel,
            commands::chat::chat_conversations,
            commands::chat::chat_search,
            commands::chat::chat_messages,
            commands::chat::chat_delete_conversation,
            commands::chat::chat_schema_options,
            commands::chat::chat_row_limit,
            commands::chat::chat_preferences,
            commands::chat::chat_set_sample_data,
            commands::connections::list_connections,
            commands::connections::save_connection,
            commands::connections::duplicate_connection,
            commands::connections::delete_connection,
            commands::connections::test_connection,
            commands::connections::connect_database,
            commands::connections::disconnect_database,
            commands::database::metadata_cache,
            commands::database::metadata_forget,
            commands::database::metadata_preview,
            commands::database::list_objects,
            commands::database::table_structure,
            commands::alter::alter_preview,
            commands::alter::alter_propose,
            commands::backup::backup_inspect,
            commands::backup::backup_preview,
            commands::backup::backup_run,
            commands::copy::copy_preview_create,
            commands::copy::copy_propose_create,
            commands::copy::copy_preview_existing,
            commands::copy::copy_propose_data,
            commands::database::schema_diff,
            commands::database::er_diagram,
            commands::database::object_ddl,
            commands::database::query_rows,
            commands::editor::editor_split,
            commands::editor::editor_schema,
            commands::editor::editor_default_schema,
            commands::editor::editor_history_add,
            commands::editor::editor_history,
            commands::editor::editor_history_clear,
            commands::editor::editor_drafts,
            commands::editor::editor_save_drafts,
            commands::editor::editor_favorites,
            commands::editor::editor_save_favorite,
            commands::editor::editor_delete_favorite,
            commands::editor::editor_snippets,
            commands::editor::editor_save_snippet,
            commands::editor::editor_delete_snippet,
            commands::editor::editor_export,
            commands::editor::bulk_export,
            commands::editor::join_preview,
            commands::editor::table_export,
            commands::files::pick_existing_sqlite,
            commands::files::pick_new_sqlite,
            commands::files::pick_certificate_file,
            commands::files::pick_private_key_file,
            commands::files::pick_export_file,
            commands::files::pick_backup_file,
            commands::files::pick_backup_binary,
            commands::files::create_sqlite_file,
            commands::import::pick_import_file,
            commands::import::import_preview,
            commands::import::import_propose,
            commands::generate::generate_preview,
            commands::generate::generate_propose,
            commands::objects::object_template,
            commands::objects::object_edit_draft,
            commands::objects::object_propose_create,
            commands::objects::object_propose_replace,
            commands::objects::object_propose_drop,
            commands::redis::redis_overview,
            commands::redis::redis_select_db,
            commands::redis::redis_scan,
            commands::redis::redis_get_key,
            commands::redis::redis_propose_mutation,
            commands::redis::redis_console_run,
            commands::mongo::mongo_overview,
            commands::mongo::mongo_list_collections,
            commands::mongo::mongo_find,
            commands::mongo::mongo_collection_indexes,
            commands::mongo::mongo_propose_mutation,
            commands::mongo::mongo_run_aggregate,
            commands::safety::safety_get_thresholds,
            commands::safety::safety_save_thresholds,
            commands::safety::safety_get_connection_thresholds,
            commands::safety::safety_save_connection_thresholds,
            commands::safety::safety_propose_grid,
            commands::safety::safety_run_sql,
            commands::safety::safety_propose_schema,
            commands::safety::safety_propose_restore,
            commands::safety::safety_confirm,
            commands::safety::safety_discard,
            commands::safety::safety_undo,
            commands::safety::safety_last_undoable,
            commands::safety::safety_reverse_script,
            commands::safety::safety_recycle,
            commands::safety::safety_recycle_restore,
            commands::safety::safety_snapshots,
            commands::safety::safety_snapshot_header,
            commands::safety::safety_delete_snapshot,
            commands::safety::safety_history,
            commands::safety::safety_ai_events,
            commands::safety::safety_change_detail,
            commands::safety::safety_usage,
            commands::safety::safety_prune,
        ])
        .run(tauri::generate_context!())
        .expect("DBHarbor 启动失败");
}
