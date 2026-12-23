use std::sync::Arc;

use crate::engine::AppState;

pub const TRANSLATION_LOG_FILE: &str = "translation.log";

#[derive(Clone, Debug, Default)]
pub struct TranslationLogContext {
    pub trigger: &'static str,
    pub room_id: Option<u64>,
    pub anchor: Option<String>,
}

pub fn translation_log(state: &Arc<AppState>, ctx: &TranslationLogContext, message: &str) {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let trigger = if ctx.trigger.is_empty() { "翻译" } else { ctx.trigger };
    let mut line = format!("{now} [{trigger}]");
    if let Some(room_id) = ctx.room_id {
        line.push_str(&format!(" room_id={room_id}"));
    }
    if let Some(anchor) = ctx.anchor.as_deref().filter(|a| !a.trim().is_empty()) {
        line.push_str(&format!(" anchor={anchor}"));
    }
    line.push(' ');
    line.push_str(message);
    let line: String = line.replace(['\r', '\n'], " ");
    crate::log_utils::append_line(
        &state.paths.logs_dir.join(TRANSLATION_LOG_FILE),
        &line,
        crate::log_utils::DEFAULT_LOG_ROTATE_BYTES,
        crate::log_utils::DEFAULT_LOG_KEEP_FILES,
    );
}
