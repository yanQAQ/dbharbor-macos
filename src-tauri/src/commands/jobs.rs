use crate::{jobs::Progress, state::AppState};
use tauri::State;

#[tauri::command]
pub fn job_progress(state: State<'_, AppState>, id: String) -> Option<Progress> {
    state.jobs().progress(&id)
}

#[tauri::command]
pub fn job_cancel(state: State<'_, AppState>, id: String) -> bool {
    state.jobs().cancel(&id)
}
