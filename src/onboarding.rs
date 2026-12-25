//! Persisted first-run guide state.
//!
//! A missing state file means the guide has never been completed on this App data
//! directory, so both fresh installs and upgrades from pre-guide versions start at
//! step 1. Only successful directory confirmation unlocks later steps and skipping.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::remote::store::write_json_atomic;

pub const GUIDE_VERSION: u32 = 1;
pub const FIRST_STEP: u8 = 1;
pub const LAST_STEP: u8 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct State {
    schema: u32,
    guide_version: u32,
    /// pending | completed
    status: String,
    current_step: u8,
    directory_confirmed: bool,
    directory_path: String,
    directory_custom: bool,
    /// Empty until finished: completed | skipped
    decision: String,
    skipped_at_step: u8,
    started_at: i64,
    updated_at: i64,
    completed_at: i64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            schema: 1,
            guide_version: GUIDE_VERSION,
            status: "pending".into(),
            current_step: FIRST_STEP,
            directory_confirmed: false,
            directory_path: String::new(),
            directory_custom: false,
            decision: String::new(),
            skipped_at_step: 0,
            started_at: 0,
            updated_at: 0,
            completed_at: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct OnboardingView {
    pub status: String,
    pub current_step: u8,
    pub directory_confirmed: bool,
    pub directory_path: String,
    pub directory_custom: bool,
    pub decision: String,
    pub skipped_at_step: u8,
    pub started_at: i64,
    pub updated_at: i64,
    pub completed_at: i64,
    pub guide_version: u32,
    /// True when the backend data file already exists. Missing file => first-run guide.
    pub state_file_present: bool,
}

#[derive(Clone, Debug)]
pub enum OnboardingError {
    DirectoryRequired(String),
    InvalidStep(String),
    Completed(String),
    InvalidState(String),
    Io(String),
}

impl OnboardingError {
    pub fn code(&self) -> &'static str {
        match self {
            OnboardingError::DirectoryRequired(_) => "directory_required",
            OnboardingError::InvalidStep(_) => "invalid_step",
            OnboardingError::Completed(_) => "onboarding_completed",
            OnboardingError::InvalidState(_) => "invalid_onboarding_state",
            OnboardingError::Io(_) => "onboarding_storage_error",
        }
    }
    pub fn message(&self) -> &str {
        match self {
            OnboardingError::DirectoryRequired(m)
            | OnboardingError::InvalidStep(m)
            | OnboardingError::Completed(m)
            | OnboardingError::InvalidState(m)
            | OnboardingError::Io(m) => m,
        }
    }
}

pub struct OnboardingService {
    file: PathBuf,
    inner: StdMutex<State>,
}

fn now_ts() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl OnboardingService {
    /// Reads `onboarding/state.json` under the App data directory. An absent file is
    /// deliberately not created here: it is the marker that triggers the first-run guide.
    pub fn load_or_create(data_dir: &Path) -> Result<Arc<Self>, String> {
        let dir = data_dir.join("onboarding");
        fs::create_dir_all(&dir).map_err(|e| format!("创建新手引导数据目录失败：{e}"))?;
        let file = dir.join("state.json");
        let state = match fs::read_to_string(&file) {
            Ok(raw) => match serde_json::from_str::<State>(&raw) {
                Ok(mut s) if s.schema == 1 => {
                    if !(FIRST_STEP..=LAST_STEP).contains(&s.current_step) { s.current_step = FIRST_STEP; s.directory_confirmed = false; }
                    if s.status != "completed" { s.status = "pending".into(); s.completed_at = 0; s.decision.clear(); s.skipped_at_step = 0; }
                    s.guide_version = GUIDE_VERSION;
                    s
                }
                Ok(_) | Err(_) => {
                    tracing::warn!(path = %file.display(), "新手引导状态文件无效，按未完成重新开始");
                    State::default()
                }
            },
            Err(_) => State::default(),
        };
        Ok(Arc::new(Self { file, inner: StdMutex::new(state) }))
    }

    fn view_locked(&self, s: &State) -> OnboardingView {
        OnboardingView {
            status: s.status.clone(),
            current_step: s.current_step,
            directory_confirmed: s.directory_confirmed,
            directory_path: s.directory_path.clone(),
            directory_custom: s.directory_custom,
            decision: s.decision.clone(),
            skipped_at_step: s.skipped_at_step,
            started_at: s.started_at,
            updated_at: s.updated_at,
            completed_at: s.completed_at,
            guide_version: s.guide_version,
            state_file_present: self.file.exists(),
        }
    }

    pub fn view(&self) -> OnboardingView {
        let s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.view_locked(&s)
    }

    fn save_locked(&self, s: &State) -> Result<OnboardingView, OnboardingError> {
        if let Some(parent) = self.file.parent() {
            fs::create_dir_all(parent).map_err(|e| OnboardingError::Io(format!("创建新手引导目录失败：{e}")))?;
        }
        write_json_atomic(&self.file, s).map_err(|e| OnboardingError::Io(format!("保存新手引导状态失败：{e}")))?;
        Ok(self.view_locked(s))
    }

    /// Called only after the backend has verified the active recording directory is usable.
    pub fn confirm_directory(&self, path: &str, is_custom: bool) -> Result<OnboardingView, OnboardingError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if s.status == "completed" {
            return Err(OnboardingError::Completed("新手引导已完成；如需重新设置，请先在关于页重新查看新手引导。".into()));
        }
        let path = path.trim();
        if path.is_empty() {
            return Err(OnboardingError::DirectoryRequired("未能读取当前录像目录，请重试。".into()));
        }
        let now = now_ts();
        if s.started_at <= 0 { s.started_at = now; }
        s.current_step = FIRST_STEP;
        s.directory_confirmed = true;
        s.directory_path = path.to_string();
        s.directory_custom = is_custom;
        s.updated_at = now;
        self.save_locked(&s)
    }

    pub fn go_to(&self, target: u8) -> Result<OnboardingView, OnboardingError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if s.status == "completed" {
            return Err(OnboardingError::Completed("新手引导已完成。".into()));
        }
        if !(FIRST_STEP..=LAST_STEP).contains(&target) {
            return Err(OnboardingError::InvalidStep("引导步骤不存在。".into()));
        }
        if target == s.current_step {
            return Ok(self.view_locked(&s));
        }
        if target > s.current_step {
            if s.current_step == FIRST_STEP && !s.directory_confirmed {
                return Err(OnboardingError::DirectoryRequired("请先完成录像保存目录设置并确认，才能进入下一步。".into()));
            }
            if target != s.current_step.saturating_add(1) {
                return Err(OnboardingError::InvalidStep("请按顺序完成引导步骤，不能直接跳到后面的步骤。".into()));
            }
        } else if target == FIRST_STEP && s.directory_confirmed {
            // Going back to step 1 is allowed, and the confirmed directory remains confirmed.
        }
        let now = now_ts();
        if s.started_at <= 0 { s.started_at = now; }
        s.current_step = target;
        s.updated_at = now;
        self.save_locked(&s)
    }

    pub fn skip(&self) -> Result<OnboardingView, OnboardingError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if s.status == "completed" {
            return Err(OnboardingError::Completed("新手引导已完成。".into()));
        }
        if s.current_step <= FIRST_STEP || !s.directory_confirmed {
            return Err(OnboardingError::DirectoryRequired("第一步设置录像保存目录不可跳过，请先完成目录设置并确认。".into()));
        }
        let now = now_ts();
        let step = s.current_step;
        s.status = "completed".into();
        s.decision = "skipped".into();
        s.skipped_at_step = step;
        s.completed_at = now;
        s.updated_at = now;
        self.save_locked(&s)
    }

    pub fn complete(&self) -> Result<OnboardingView, OnboardingError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if s.status == "completed" {
            return Err(OnboardingError::Completed("新手引导已完成。".into()));
        }
        if !s.directory_confirmed {
            return Err(OnboardingError::DirectoryRequired("请先完成录像保存目录设置并确认。".into()));
        }
        if s.current_step != LAST_STEP {
            return Err(OnboardingError::InvalidStep("请先浏览完前面的引导步骤，再完成引导。".into()));
        }
        let now = now_ts();
        s.status = "completed".into();
        s.decision = "completed".into();
        s.skipped_at_step = 0;
        s.completed_at = now;
        s.updated_at = now;
        self.save_locked(&s)
    }

    /// "重新查看新手引导": only resets guide progress; never changes recordings, rooms or settings.
    pub fn restart(&self) -> Result<OnboardingView, OnboardingError> {
        let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = now_ts();
        *s = State { started_at: now, updated_at: now, ..Default::default() };
        self.save_locked(&s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(name: &str) -> (Arc<OnboardingService>, PathBuf) {
        let root = std::env::temp_dir().join(format!("lr-onboarding-{name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&root).unwrap();
        (OnboardingService::load_or_create(&root).unwrap(), root)
    }

    #[test]
    fn missing_state_starts_pending_and_is_not_created_by_read() {
        let (svc, root) = service("missing");
        let v = svc.view();
        assert_eq!(v.status, "pending");
        assert_eq!(v.current_step, 1);
        assert!(!v.directory_confirmed);
        assert!(!v.state_file_present);
        assert!(!root.join("onboarding").join("state.json").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn first_step_cannot_be_advanced_or_skipped_before_directory_confirmation() {
        let (svc, root) = service("lock");
        assert_eq!(svc.go_to(2).unwrap_err().code(), "directory_required");
        assert_eq!(svc.go_to(3).unwrap_err().code(), "directory_required");
        assert_eq!(svc.skip().unwrap_err().code(), "directory_required");
        assert_eq!(svc.complete().unwrap_err().code(), "directory_required");
        assert!(!root.join("onboarding").join("state.json").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn confirm_persists_directory_and_survives_restart() {
        let (svc, root) = service("confirm");
        let v = svc.confirm_directory("/vol1/1000/LiveVod", false).unwrap();
        assert!(v.directory_confirmed);
        assert_eq!(v.directory_path, "/vol1/1000/LiveVod");
        assert!(v.state_file_present);
        let reloaded = OnboardingService::load_or_create(&root).unwrap();
        let r = reloaded.view();
        assert_eq!(r.current_step, 1);
        assert!(r.directory_confirmed);
        assert_eq!(r.directory_path, "/vol1/1000/LiveVod");
        // Directory already confirmed: going back to step 1 keeps it confirmed and Next usable.
        reloaded.go_to(2).unwrap();
        let back = reloaded.go_to(1).unwrap();
        assert!(back.directory_confirmed);
        assert_eq!(back.current_step, 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sequential_steps_complete_and_persist() {
        let (svc, root) = service("complete");
        svc.confirm_directory("/data", false).unwrap();
        assert_eq!(svc.go_to(3).unwrap_err().code(), "invalid_step");
        svc.go_to(2).unwrap();
        svc.go_to(3).unwrap();
        assert_eq!(svc.complete().unwrap_err().code(), "invalid_step");
        svc.go_to(4).unwrap();
        let done = svc.complete().unwrap();
        assert_eq!(done.status, "completed");
        assert_eq!(done.decision, "completed");
        assert!(done.completed_at > 0);
        let reloaded = OnboardingService::load_or_create(&root).unwrap();
        assert_eq!(reloaded.view().status, "completed");
        assert!(reloaded.go_to(2).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn skip_after_step_one_finishes_all_remaining_steps() {
        let (svc, root) = service("skip");
        svc.confirm_directory("/data", true).unwrap();
        svc.go_to(2).unwrap();
        let done = svc.skip().unwrap();
        assert_eq!(done.status, "completed");
        assert_eq!(done.decision, "skipped");
        assert_eq!(done.skipped_at_step, 2);
        let reloaded = OnboardingService::load_or_create(&root).unwrap();
        assert_eq!(reloaded.view().decision, "skipped");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn restart_resets_progress_without_touching_other_files() {
        let (svc, root) = service("restart");
        fs::write(root.join("rooms.json"), "keep-me").unwrap();
        svc.confirm_directory("/data", false).unwrap();
        svc.go_to(2).unwrap();
        svc.skip().unwrap();
        let v = svc.restart().unwrap();
        assert_eq!(v.status, "pending");
        assert_eq!(v.current_step, 1);
        assert!(!v.directory_confirmed);
        assert!(v.state_file_present);
        assert_eq!(fs::read_to_string(root.join("rooms.json")).unwrap(), "keep-me");
        assert_eq!(svc.skip().unwrap_err().code(), "directory_required");
        let _ = fs::remove_dir_all(root);
    }
}
