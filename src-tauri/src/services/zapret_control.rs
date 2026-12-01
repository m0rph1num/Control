use crate::domain::strategy::GameFilterMode;
use crate::errors::AppError;
use crate::services::elevation::{ElevationPlan, ElevationReport};
use crate::services::operations::{
    OperationError, OperationHandle, OperationManager, OperationStatus,
};
use crate::services::process_scan;
use crate::services::zapret::{
    parse_strategy_file, ProtectionSnapshot, ProtectionState, ZapretService,
};
use crate::services::zapret_service;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::process::{Child, Command};

const WATCHDOG_MAX_ATTEMPTS: u32 = 3;
const WATCHDOG_RESTART_DELAY: Duration = Duration::from_secs(2);
const START_PROBE_DELAY: Duration = Duration::from_millis(1500);
const SUPERVISOR_INTERVAL: Duration = Duration::from_millis(500);
const KILL_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_WAIT: Duration = Duration::from_secs(6);
const SERVICE_TIMEOUT: Duration = Duration::from_secs(90);

fn error_snapshot(e: AppError) -> ProtectionSnapshot {
    ProtectionSnapshot {
        state: ProtectionState::Error,
        pid: None,
        detail: e.user_message,
        revision: 0,
    }
}

#[derive(Default)]
struct ChildState {
    child: Option<Child>,
    pid: Option<u32>,
    watchdog_attempts: u32,
    stopping_manually: bool,
}

#[derive(Clone)]
struct LaunchSpec {
    strategy_value: String,
    strategy_path: PathBuf,
    version_dir: PathBuf,
    game_mode: GameFilterMode,
}

pub struct ZapretControl {
    operations: Arc<OperationManager>,
    status: Arc<ZapretService>,
    child: tokio::sync::Mutex<ChildState>,
    last_launch: tokio::sync::Mutex<Option<LaunchSpec>>,

    desired_active: AtomicBool,
    reconfigure_scheduled: AtomicBool,
}

impl ZapretControl {
    pub fn new(operations: Arc<OperationManager>, status: Arc<ZapretService>) -> Self {
        Self {
            operations,
            status,
            child: tokio::sync::Mutex::new(ChildState::default()),
            last_launch: tokio::sync::Mutex::new(None),
            desired_active: AtomicBool::new(false),
            reconfigure_scheduled: AtomicBool::new(false),
        }
    }

    pub fn spawn_supervisor(self: &Arc<Self>) {
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(SUPERVISOR_INTERVAL).await;
                if let Some(pid) = this.poll_child_exit().await {
                    this.clone().on_child_exit(pid).await;
                }
            }
        });
    }

    async fn poll_child_exit(&self) -> Option<u32> {
        let mut st = self.child.lock().await;
        let child = st.child.as_mut()?;
        let exited = child.try_wait().ok().flatten().is_some();
        if exited {
            let pid = st.pid.take();
            st.child = None;
            pid
        } else {
            None
        }
    }

    pub async fn start(
        self: &Arc<Self>,
        strategy_value: String,
        strategy_path: PathBuf,
        version_dir: PathBuf,
        game_mode: GameFilterMode,
    ) -> Result<ProtectionSnapshot, AppError> {
        let handle = self
            .operations
            .begin("protection_start", Some("winws"), false)
            .await?;
        let spec = LaunchSpec {
            strategy_value,
            strategy_path,
            version_dir,
            game_mode,
        };
        self.run_start(handle, spec).await
    }

    async fn run_start(
        self: &Arc<Self>,
        handle: OperationHandle,
        spec: LaunchSpec,
    ) -> Result<ProtectionSnapshot, AppError> {
        let final_snapshot = handle.snapshot.borrow().clone();
        self.status.set_transition(true, "Запуск защиты…").await;

        match self.launch(&spec).await {
            Ok(pid) => {
                self.status.set_own_pid(pid).await;
                self.desired_active.store(true, Ordering::SeqCst);
                {
                    let mut st = self.child.lock().await;
                    st.watchdog_attempts = 0;
                    st.stopping_manually = false;
                }
                *self.last_launch.lock().await = Some(spec);
                self.status.service_status().invalidate();
                let snap = self.status.refresh().await.unwrap_or_else(error_snapshot);
                if snap.state != ProtectionState::Active {
                    let err = AppError::new(
                        "START_NOT_CONFIRMED",
                        format!("Запуск не подтвердился: {}", snap.detail),
                    );
                    return Err(self.fail_start(final_snapshot, err).await);
                }
                let mut snapshot = final_snapshot;
                snapshot.revision += 1;
                snapshot.status = OperationStatus::Succeeded;
                snapshot.message = snap.detail.clone();
                self.status.notify(
                    "Защита запущена",
                    "Zapret работает: трафик обходит DPI-блокировки.",
                );
                self.operations.finish(snapshot, Some("winws")).await;
                Ok(snap)
            }
            Err(err) => Err(self.fail_start(final_snapshot, err).await),
        }
    }

    async fn fail_start(
        self: &Arc<Self>,
        mut snapshot: crate::services::operations::OperationSnapshot,
        err: AppError,
    ) -> AppError {
        self.desired_active.store(false, Ordering::SeqCst);
        snapshot.revision += 1;
        snapshot.status = OperationStatus::Failed;
        snapshot.message = err.user_message.clone();
        snapshot.error = Some(err.clone().into());
        let _ = self.status.refresh().await;
        self.status
            .notify("Защита не запустилась", &err.user_message);
        self.operations.finish(snapshot, Some("winws")).await;
        err
    }

    async fn launch(&self, spec: &LaunchSpec) -> Result<Option<u32>, AppError> {
        let parsed = parse_strategy_file(&spec.strategy_path, &spec.version_dir, spec.game_mode)?;
        if let Some(missing) = missing_strategy_file(&parsed.args) {
            return Err(AppError::new(
                "STRATEGY_FILE_MISSING",
                format!("В стратегии не хватает файла: {missing}. Переустановите версию zapret"),
            ));
        }

        let svc = self.status.service_status().get().await.unwrap_or_default();
        if svc.installed {
            let plan =
                zapret_service::service_install_plan_for(&spec.version_dir, &spec.strategy_value)?;
            run_service_plan(plan).await?;
            return Ok(None);
        }
        self.try_spawn(spec).await.map(Some)
    }

    pub fn request_reconfigure(self: &Arc<Self>) {
        if self.reconfigure_scheduled.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            this.reconfigure_scheduled.store(false, Ordering::SeqCst);
            if let Err(e) = this.reconfigure_now().await {
                tracing::warn!(
                    error = %e.user_message,
                    "live-apply: не удалось применить настройки"
                );
            }
        });
    }

    pub async fn reconfigure_with(
        self: &Arc<Self>,
        strategy_value: String,
        strategy_path: PathBuf,
        version_dir: PathBuf,
        game_mode: GameFilterMode,
    ) -> Result<bool, AppError> {
        let spec = LaunchSpec {
            strategy_value,
            strategy_path,
            version_dir,
            game_mode,
        };
        let active = self
            .status
            .refresh()
            .await
            .map(|snap| snap.state == ProtectionState::Active)
            .unwrap_or(false);
        *self.last_launch.lock().await = Some(spec);
        if !active {
            return Ok(false);
        }
        self.reconfigure_now().await?;
        Ok(true)
    }

    pub async fn reconfigure_now(self: &Arc<Self>) -> Result<(), AppError> {
        let current = self.status.refresh().await.unwrap_or_else(error_snapshot);
        if current.state != ProtectionState::Active {
            return Ok(());
        }
        let Some(spec) = self.last_launch.lock().await.clone() else {
            return Ok(());
        };

        let handle = self
            .operations
            .begin("protection_reconfigure", Some("winws"), false)
            .await?;
        let mut snapshot = handle.snapshot.borrow().clone();
        snapshot.status = OperationStatus::Running;
        snapshot.message = "Применяю настройки…".to_string();
        self.operations.update(snapshot.clone()).await;
        self.status
            .set_transition(true, "Применяю настройки…")
            .await;
        self.desired_active.store(true, Ordering::SeqCst);

        let svc = self.status.service_status().get().await.unwrap_or_default();
        self.kill_child().await;
        let result = if svc.installed {
            match zapret_service::service_install_plan_for(&spec.version_dir, &spec.strategy_value)
            {
                Ok(plan) => run_service_plan(plan).await.map(|_| None),
                Err(err) => Err(err),
            }
        } else {
            wait_winws_gone(EXIT_WAIT).await;
            tokio::time::sleep(Duration::from_millis(180)).await;
            self.try_spawn(&spec).await.map(Some)
        };

        snapshot.revision += 1;
        {
            let mut st = self.child.lock().await;
            st.stopping_manually = false;
        }
        self.status.service_status().invalidate();
        match result {
            Ok(pid) => {
                self.status.set_own_pid(pid).await;
                {
                    let mut st = self.child.lock().await;
                    st.watchdog_attempts = 0;
                }
                *self.last_launch.lock().await = Some(spec);
                let snap = self.status.refresh().await.unwrap_or_else(error_snapshot);
                snapshot.status = OperationStatus::Succeeded;
                snapshot.message = format!("Настройки применены. {}", snap.detail);
                self.operations.finish(snapshot, Some("winws")).await;
                Ok(())
            }
            Err(err) => {
                self.desired_active.store(false, Ordering::SeqCst);
                snapshot.status = OperationStatus::Failed;
                snapshot.message = err.user_message.clone();
                snapshot.error = Some(err.clone().into());
                let _ = self.status.refresh().await;
                self.operations.finish(snapshot, Some("winws")).await;
                Err(err)
            }
        }
    }

    async fn try_spawn(&self, spec: &LaunchSpec) -> Result<u32, AppError> {
        let snap = self.status.refresh().await?;
        if snap.state == ProtectionState::ExternalInstance {
            return Err(AppError::new(
                "EXTERNAL_INSTANCE",
                "Запущен внешний экземпляр Zapret. Остановите его или выберите его папку в настройках",
            ));
        }
        if snap.state == ProtectionState::Active {
            return Err(AppError::new(
                "ALREADY_ACTIVE",
                "Защита уже запущена. Остановите её перед повторным запуском",
            ));
        }

        let parsed = parse_strategy_file(&spec.strategy_path, &spec.version_dir, spec.game_mode)?;
        if !parsed.bin_path.is_file() {
            return Err(AppError::new(
                "WINWS_MISSING",
                "winws.exe не найден в выбранной версии. Переустановите версию",
            ));
        }

        let mut cmd = Command::new(&parsed.bin_path);
        let work_dir = parsed
            .bin_path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| spec.version_dir.clone());
        cmd.args(&parsed.args)
            .current_dir(work_dir)
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd.spawn().map_err(|e| {
            AppError::new("PROCESS_SPAWN_FAILED", "Не удалось запустить winws.exe")
                .with_details(serde_json::json!({ "error": e.to_string() }))
        })?;

        let pid = child.id().expect("spawned child always has a pid");
        {
            let mut st = self.child.lock().await;
            st.child = Some(child);
            st.pid = Some(pid);
        }

        tokio::time::sleep(START_PROBE_DELAY).await;
        let still_alive = {
            let mut st = self.child.lock().await;
            match st.child.as_mut() {
                Some(c) => c.try_wait().map(|s| s.is_none()).unwrap_or(false),
                None => false,
            }
        };
        if !still_alive {
            let output = self.drain_output().await;
            let wd = crate::services::zapret::windivert_status()
                .await
                .unwrap_or_default();
            let hint = if wd.installed {
                ""
            } else {
                " Драйвер WinDivert не установлен. Проверьте диагностику."
            };
            let reason = first_line(&output);
            let message = if reason.is_empty() {
                format!("winws.exe завершился сразу после запуска.{hint}")
            } else {
                format!("winws.exe завершился сразу после запуска: {reason}.{hint}")
            };
            return Err(
                AppError::new("START_FAILED", message).with_details(serde_json::json!({
                    "output": output,
                    "windivertInstalled": wd.installed,
                })),
            );
        }
        Ok(pid)
    }

    async fn drain_output(&self) -> String {
        let mut child = {
            let mut st = self.child.lock().await;
            st.pid = None;
            match st.child.take() {
                Some(child) => child,
                None => return String::new(),
            }
        };

        let mut stderr_text = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            use tokio::io::AsyncReadExt;
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                pipe.read_to_string(&mut stderr_text),
            )
            .await;
        }
        let mut stdout_text = String::new();
        if stderr_text.trim().is_empty() {
            if let Some(mut pipe) = child.stdout.take() {
                use tokio::io::AsyncReadExt;
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    pipe.read_to_string(&mut stdout_text),
                )
                .await;
            }
        }

        let text = if stderr_text.trim().is_empty() {
            stdout_text
        } else {
            stderr_text
        };
        crate::services::process_runner::decode_output(text.as_bytes())
            .chars()
            .take(400)
            .collect()
    }

    async fn kill_child(&self) {
        let pid = {
            let mut st = self.child.lock().await;
            st.stopping_manually = true;
            let pid = st.pid.take();
            st.child = None;
            pid
        };
        if let Some(pid) = pid {
            kill_process(pid).await;
        }
        self.status.set_own_pid(None).await;
    }

    async fn on_child_exit(self: Arc<Self>, pid: u32) {
        let was_manual = self.child.lock().await.stopping_manually;
        self.status.set_own_pid(None).await;
        let snap = self.status.refresh().await.unwrap_or_else(error_snapshot);
        let attempts = self.child.lock().await.watchdog_attempts;

        let should_watchdog = !was_manual
            && self.desired_active.load(Ordering::SeqCst)
            && snap.state != ProtectionState::ExternalInstance
            && attempts < WATCHDOG_MAX_ATTEMPTS;

        if should_watchdog {
            self.child.lock().await.watchdog_attempts += 1;
            let spec = self.last_launch.lock().await.clone();
            if let Some(spec) = spec {
                let this = self.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(WATCHDOG_RESTART_DELAY).await;
                    if !this.desired_active.load(Ordering::SeqCst) {
                        return;
                    }
                    tracing::warn!(pid, "watchdog: перезапуск winws после неожиданного выхода");
                    if let Ok(handle) = this
                        .operations
                        .begin("protection_watchdog_restart", Some("winws"), false)
                        .await
                    {
                        let _ = this.run_start(handle, spec).await;
                    }
                });
            }
        } else {
            self.child.lock().await.watchdog_attempts = 0;
        }
    }

    pub async fn stop(self: &Arc<Self>) -> Result<ProtectionSnapshot, AppError> {
        let handle = self
            .operations
            .begin("protection_stop", Some("winws"), false)
            .await?;
        self.desired_active.store(false, Ordering::SeqCst);
        let mut final_snapshot = handle.snapshot.borrow().clone();
        self.status.set_transition(false, "Остановка защиты…").await;

        let current = self.status.refresh().await.unwrap_or_else(error_snapshot);
        if current.state == ProtectionState::ExternalInstance {
            final_snapshot.revision += 1;
            final_snapshot.status = OperationStatus::Succeeded;
            final_snapshot.message = current.detail.clone();
            self.operations.finish(final_snapshot, Some("winws")).await;
            return Ok(current);
        }

        self.kill_child().await;

        self.status.service_status().invalidate();
        let svc = self.status.service_status().get().await.unwrap_or_default();
        let mut service_error = None;
        if svc.running {
            if let Err(err) = run_service_plan(zapret_service::service_stop_plan()).await {
                service_error = Some(err);
            }
        }
        self.status.service_status().invalidate();
        wait_winws_gone(EXIT_WAIT).await;
        {
            let mut st = self.child.lock().await;
            st.stopping_manually = false;
        }

        let snap = self.status.refresh().await.unwrap_or_else(error_snapshot);
        final_snapshot.revision += 1;

        if snap.state == ProtectionState::Stopped {
            final_snapshot.status = OperationStatus::Succeeded;
            final_snapshot.message = snap.detail.clone();
            self.operations.finish(final_snapshot, Some("winws")).await;
            self.status.notify(
                "Защита остановлена",
                "Zapret больше не перехватывает трафик.",
            );
            return Ok(snap);
        }

        let err = service_error.unwrap_or_else(|| {
            AppError::new(
                "STOP_FAILED",
                format!("Защита не остановлена: {}", snap.detail),
            )
        });
        final_snapshot.status = OperationStatus::Failed;
        final_snapshot.message = err.user_message.clone();
        final_snapshot.error = Some(OperationError::from(err.clone()));
        self.operations.finish(final_snapshot, Some("winws")).await;
        self.status
            .notify("Защита не остановлена", &err.user_message);
        Err(err)
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

fn missing_strategy_file(args: &[String]) -> Option<String> {
    const FILE_OPTIONS: [&str; 4] = [
        "--hostlist",
        "--hostlist-exclude",
        "--ipset",
        "--ipset-exclude",
    ];
    for arg in args {
        let Some((key, value)) = arg.split_once('=') else {
            continue;
        };
        if !FILE_OPTIONS.contains(&key) || value.is_empty() {
            continue;
        }
        let absolute = value.starts_with("\\\\")
            || (value.len() > 2 && value.as_bytes()[1] == b':' && value.as_bytes()[2] == b'\\');
        if !absolute {
            continue;
        }
        if !std::path::Path::new(value).is_file() {
            return Some(value.to_string());
        }
    }
    None
}

async fn kill_process(pid: u32) {
    let result = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();

    match tokio::time::timeout(KILL_TIMEOUT, result).await {
        Ok(Ok(status)) if !status.success() => {
            tracing::warn!(pid, code = ?status.code(), "taskkill не завершил процесс");
        }
        Ok(Err(error)) => tracing::warn!(pid, error = %error, "не удалось запустить taskkill"),
        Err(_) => tracing::warn!(pid, "taskkill не уложился в таймаут"),
        _ => {}
    }
}

async fn wait_winws_gone(timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !process_scan::running("winws") {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

async fn run_service_plan(plan: ElevationPlan) -> Result<(), AppError> {
    let description = plan.description.clone();
    let report = tokio::task::spawn_blocking(move || {
        crate::services::elevation::run_elevated(&plan, SERVICE_TIMEOUT)
    })
    .await
    .map_err(|e| {
        AppError::new("INTERNAL", "Сбой задачи управления службой zapret")
            .with_details(serde_json::json!({ "error": e.to_string() }))
    })??;

    if report.ok {
        return Ok(());
    }
    Err(service_report_error(&description, &report))
}

fn service_report_error(description: &str, report: &ElevationReport) -> AppError {
    let reason = report
        .steps
        .iter()
        .find(|step| !step.ok && !step.ignored)
        .and_then(|step| step.output_tail.clone())
        .or_else(|| report.error.clone())
        .unwrap_or_else(|| "неизвестная ошибка".to_string());
    AppError::new(
        "SERVICE_OPERATION_FAILED",
        format!("{description} не выполнена: {reason}"),
    )
    .with_details(serde_json::json!({
        "report": serde_json::to_value(report).unwrap_or_default(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_line_skips_blank_lines() {
        assert_eq!(first_line("\r\n  error: boom \r\nmore"), "error: boom");
        assert_eq!(first_line("   \r\n"), "");
    }

    #[test]
    fn missing_strategy_file_flags_absolute_paths_only() {
        let missing = vec!["--hostlist=C:\\definitely\\missing-file.txt".to_string()];
        assert!(missing_strategy_file(&missing).is_some());
        let relative = vec!["--hostlist=list-general.txt".to_string()];
        assert!(missing_strategy_file(&relative).is_none());
        let other = vec!["--dpi-desync=fake".to_string(), "--wf-tcp=443".to_string()];
        assert!(missing_strategy_file(&other).is_none());
    }

    #[test]
    fn service_report_error_surfaces_failed_step() {
        let report = ElevationReport {
            ok: false,
            error: Some("STEP_FAILED".into()),
            steps: vec![crate::services::elevation::StepReport {
                action: "service_start".into(),
                ok: false,
                exit_code: Some(0),
                output_tail: Some("процесс службы завершился сразу после запуска".into()),
                reason: None,
                ignored: false,
            }],
        };
        let error = service_report_error("Установка службы", &report);
        assert_eq!(error.code, "SERVICE_OPERATION_FAILED");
        assert!(error
            .user_message
            .contains("завершился сразу после запуска"));
    }
}
