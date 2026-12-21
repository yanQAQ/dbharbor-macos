//! 只读任务。取消信号只作用于登记的这次调用，绝不能中断另一个标签的事务。
use crate::error::{AppError, ErrorCode};
use serde::Serialize;
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

#[derive(Clone, Copy, Serialize, Default, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Preparing,
    Connecting,
    Queued,
    Counting,
    Executing,
    Indexing,
    Joining,
    Writing,
    Verifying,
    Finalizing,
}

#[derive(Clone, Copy, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub phase: Phase,
    pub rows: u64,
    pub bytes: u64,
    pub parts: u64,
    pub left_rows: u64,
    pub right_rows: u64,
    pub input_bytes: u64,
    pub spilled: bool,
}

pub struct Job {
    stopped: watch::Sender<bool>,
    reader_failed: std::sync::atomic::AtomicBool,
    progress: Mutex<Progress>,
}

pub fn cancelled() -> AppError {
    AppError::new(ErrorCode::Cancelled, "任务已取消")
}

impl Job {
    fn new() -> Self {
        Self {
            stopped: watch::channel(false).0,
            reader_failed: Default::default(),
            progress: Mutex::default(),
        }
    }
    pub fn stopped(&self) -> bool {
        *self.stopped.borrow()
    }
    pub fn check(&self) -> Result<(), AppError> {
        if self.stopped() {
            Err(cancelled())
        } else {
            Ok(())
        }
    }
    pub fn update(&self, phase: Phase, rows: u64, bytes: u64, parts: u64) {
        let mut p = self.progress.lock().unwrap();
        p.phase = phase;
        p.rows = rows;
        p.bytes = bytes;
        p.parts = parts;
    }
    pub fn inputs(&self, right: bool, rows: usize, bytes: usize, spilled: bool) {
        let mut p = self.progress.lock().unwrap();
        if right {
            p.right_rows += rows as u64;
            p.phase = Phase::Indexing;
        } else {
            p.left_rows += rows as u64;
            if !matches!(p.phase, Phase::Writing | Phase::Verifying) {
                p.phase = Phase::Joining;
            }
        }
        p.input_bytes += bytes as u64;
        p.spilled |= spilled;
    }
    // 写端失败时中断 SQLite 阻塞线程，保留实际的文件错误。
    pub fn abort_reader(&self) {
        self.reader_failed
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    fn stop(&self) -> bool {
        let progress = self.progress.lock().unwrap();
        if progress.phase == Phase::Finalizing {
            return false;
        }
        self.stopped.send_replace(true);
        true
    }
    // 文件发布与接受取消请求互斥。进入发布阶段后必须返回实际结果。
    pub fn finalize(&self) -> Result<(), AppError> {
        let mut progress = self.progress.lock().unwrap();
        self.check()?;
        progress.phase = Phase::Finalizing;
        Ok(())
    }
}

tokio::task_local! { static ACTIVE: Arc<Job>; }
pub fn current() -> Option<Arc<Job>> {
    ACTIVE.try_with(Arc::clone).ok()
}
pub fn stopped() -> bool {
    ACTIVE
        .try_with(|j| j.stopped() || j.reader_failed.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false)
}
pub fn phase(phase: Phase) {
    let _ = ACTIVE.try_with(|job| job.progress.lock().unwrap().phase = phase);
}
pub fn blocking<T>(job: Option<Arc<Job>>, f: impl FnOnce() -> T) -> T {
    match job {
        Some(job) => ACTIVE.sync_scope(job, f),
        None => f(),
    }
}

/// 仅在能丢弃未读完的物理连接或还没进入连接时使用。
pub async fn interruptible<T>(work: impl Future<Output = T>) -> Result<T, AppError> {
    let Some(job) = current() else {
        return Ok(work.await);
    };
    let mut stop = job.stopped.subscribe();
    job.check()?;
    tokio::select! {
        biased;
        _ = stop.changed() => Err(cancelled()),
        output = work => Ok(output),
    }
}

#[derive(Default)]
pub struct Jobs(Mutex<HashMap<String, Arc<Job>>>);
struct Registration<'a>(&'a Jobs, String);
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.0 .0.lock().unwrap().remove(&self.1);
    }
}
impl Jobs {
    pub fn is_busy(&self) -> bool {
        !self.0.lock().unwrap().is_empty()
    }

    pub async fn run<T>(
        &self,
        id: Option<String>,
        work: impl Future<Output = Result<T, AppError>>,
    ) -> Result<T, AppError> {
        let Some(id) = id else { return work.await };
        let job = Arc::new(Job::new());
        {
            let mut jobs = self.0.lock().unwrap();
            if id.is_empty() || id.len() > 128 || jobs.contains_key(&id) {
                return Err(AppError::new(ErrorCode::Validation, "任务编号无效或重复"));
            }
            jobs.insert(id.clone(), job.clone());
        }
        let _guard = Registration(self, id);
        let result = ACTIVE.scope(job.clone(), work).await;
        job.finalize()?;
        result
    }
    pub fn progress(&self, id: &str) -> Option<Progress> {
        self.0
            .lock()
            .unwrap()
            .get(id)
            .map(|job| *job.progress.lock().unwrap())
    }
    pub fn cancel(&self, id: &str) -> bool {
        self.0.lock().unwrap().get(id).is_some_and(|job| job.stop())
    }
}
