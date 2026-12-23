//! 窗口、事件循环、播放调度和 D3D 状态机。
//! 媒体获取/在线离线回退/海报墙组帧在 `media.rs`，这里只负责何时取下一张。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HANDLE;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::windows::WindowExtWindows;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Fullscreen, Window, WindowId};

use crate::cache::Cache;
use crate::cli::SettingsOverrides;
use crate::config::{Config, DisplayLayout, MotionMode, MultiMonitor};
use crate::gpu::{Gpu, GpuError, PresentStatus, Textures};
use crate::idle::{self, Idle};
use crate::logging::{log_error, log_info, log_warn, Throttle};
use crate::platform::Platform;
use crate::plex::{Client, Section};
use crate::render::{self, SlideDirection, TransitionKind, DIRECTIONS};
use crate::status::{self, Shared};

use crate::media::{Slide, Source, TaskGate, TaskGuard};

/// 统一画面阶段：旧画面 → 转场（淡化或方向滑入）→ 停留/缩放。
enum Phase {
    Idle,
    Transition {
        old: Textures,
        old_uv: [f32; 4],
        start: Instant,
        kind: TransitionKind,
    },
    Motion {
        start: Instant,
    },
}

/// 窗口尺寸连续变化时的稳定等待；拖动预览窗口时别反复重建交换链和预取线程。
const RESIZE_SETTLE: Duration = Duration::from_millis(250);
/// 空闲到点时刚显示的那一小段：别被残留的鼠标抖动立刻关掉。
const IDLE_GRACE: Duration = Duration::from_millis(700);
/// 手动拉起（热键 / 再启动）留得久一点：按下和松开热键本身都算输入。
const MANUAL_GRACE: Duration = Duration::from_millis(1200);
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

const WALL_CLEAR_COLOR: [f32; 4] = [
    render::WALL_BACKGROUND[0] as f32 / 255.0,
    render::WALL_BACKGROUND[1] as f32 / 255.0,
    render::WALL_BACKGROUND[2] as f32 / 255.0,
    1.0,
];

fn window_hwnd(window: &Window) -> Option<windows::Win32::Foundation::HWND> {
    match window.window_handle().map(|h| h.as_raw()) {
        Ok(RawWindowHandle::Win32(h)) => Some(windows::Win32::Foundation::HWND(
            h.hwnd.get() as *mut core::ffi::c_void
        )),
        _ => None,
    }
}

fn is_primary_monitor(
    monitor: &winit::monitor::MonitorHandle,
    primary: Option<&winit::monitor::MonitorHandle>,
) -> bool {
    match primary {
        Some(p) => p == monitor,
        None => monitor.position() == winit::dpi::PhysicalPosition::new(0, 0),
    }
}

/// 副屏窗口与渲染状态。副屏只跟随主屏切换节奏或显示纯黑遮罩，不独立拉取媒体。
struct SecondaryScreen {
    window: Arc<Window>,
    size: (u32, u32),
    minimized: bool,
    gpu: Option<Gpu>,
    current: Option<Textures>,
    old: Option<Textures>,
    needs_redraw: bool,
    needs_present: bool,
    pointer_start: Option<(f64, f64)>,
}

impl SecondaryScreen {
    fn ensure_gpu(&mut self) -> bool {
        if self.gpu.is_some() {
            return true;
        }
        if self.minimized {
            return false;
        }
        let Some(hwnd) = window_hwnd(&self.window) else {
            return false;
        };
        match Gpu::new(hwnd, self.size.0, self.size.1) {
            Ok(gpu) => {
                self.gpu = Some(gpu);
                true
            }
            Err(err) => {
                log_warn!("副屏初始化 GPU 失败: {err}");
                false
            }
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            self.minimized = true;
            return;
        }
        self.minimized = false;
        let size = (width.max(1), height.max(1));
        if size != self.size {
            self.size = size;
            if let Some(gpu) = &mut self.gpu {
                if let Err(err) = gpu.resize(size.0, size.1) {
                    log_warn!("副屏调整交换链尺寸失败: {err}");
                    self.gpu = None;
                    self.current = None;
                    self.old = None;
                }
            }
        }
        self.needs_redraw = true;
    }

    fn clear_black(&mut self) {
        if !self.needs_redraw || self.minimized {
            return;
        }
        if !self.ensure_gpu() {
            return;
        }
        let Some(gpu) = &self.gpu else {
            return;
        };
        gpu.clear([0.0, 0.0, 0.0, 1.0]);
        match gpu.present() {
            Ok(_) => self.needs_redraw = false,
            Err(err) if err.device_lost() => {
                log_warn!("副屏黑屏设备丢失: {err}");
                self.gpu = None;
            }
            Err(err) => log_warn!("副屏黑屏 Present 失败: {err}"),
        }
    }

    fn upload(&mut self, frame: &render::Frame, keep_old: bool) {
        if self.minimized || !self.ensure_gpu() {
            return;
        }
        let uploaded = match &self.gpu {
            Some(gpu) => gpu.upload(frame),
            None => return,
        };
        match uploaded {
            Ok(tex) => {
                if keep_old {
                    self.old = self.current.take();
                } else {
                    self.old = None;
                }
                self.current = Some(tex);
                self.needs_redraw = true;
            }
            Err(err) => {
                log_warn!("副屏上传纹理失败: {err}");
                if err.device_lost() {
                    self.gpu = None;
                    self.current = None;
                    self.old = None;
                }
            }
        }
    }

    fn drop_gpu(&mut self) {
        self.gpu = None;
        self.current = None;
        self.old = None;
        self.needs_redraw = true;
        self.needs_present = false;
    }

    fn present_if_needed(&mut self) {
        if !self.needs_present {
            return;
        }
        self.needs_present = false;
        let Some(gpu) = &self.gpu else {
            return;
        };
        if let Err(err) = gpu.present() {
            if err.device_lost() {
                log_warn!("副屏 Present 设备丢失: {err}");
                self.drop_gpu();
            } else {
                log_warn!("副屏 Present 失败: {err}");
            }
        }
    }
}

fn window_icon() -> Option<winit::window::Icon> {
    let rgba = image::load_from_memory(WINDOW_ICON_PNG).ok()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    winit::window::Icon::from_rgba(rgba.into_raw(), width, height).ok()
}

/// 事件循环的自定义事件：托盘、系统会话/电源通知和再启动都会走这里。
pub enum UserEvent {
    StartNow,
    PauseFor(Duration),
    ResumeAuto,
    Restart,
    Quit,
    SessionLocked,
    SessionUnlocked,
    PowerSuspend,
    PowerResume,
    DisplayOff,
    DisplayOn,
}

/// 事件循环结束后的去向：正常退出或由托盘/设置保存触发重启。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Exit,
    Restart,
}

/// 暂停自动触发的各种原因。手动暂停是有期限的，系统原因由通知开关。
#[derive(Default)]
struct PauseState {
    manual_until: Option<Instant>,
    locked: bool,
    suspended: bool,
    display_off: bool,
    dnd: bool,
}

impl PauseState {
    fn is_paused(&self, now: Instant) -> bool {
        self.manual_until.is_some_and(|until| now < until)
            || self.locked
            || self.suspended
            || self.display_off
            || self.dnd
    }

    fn system_paused(&self) -> bool {
        self.locked || self.suspended || self.display_off
    }

    fn reason(&self, now: Instant) -> String {
        if let Some(until) = self.manual_until.filter(|until| now < *until) {
            // 向上取整：剩 30 秒也显示「剩余 1 分钟」，而不是 0。
            let minutes = until
                .saturating_duration_since(now)
                .as_secs()
                .div_ceil(60)
                .max(1);
            return format!("手动暂停（剩余 {minutes} 分钟）");
        }
        if self.locked {
            "锁屏".to_string()
        } else if self.suspended {
            "休眠".to_string()
        } else if self.display_off {
            "显示器关闭".to_string()
        } else if self.dnd {
            "全屏应用/演示".to_string()
        } else {
            String::new()
        }
    }

    fn clear_expired(&mut self, now: Instant) {
        if self.manual_until.is_some_and(|until| now >= until) {
            self.manual_until = None;
            log_info!("手动暂停到期，恢复自动触发");
        }
    }
}

/// 尺寸事件只记录最新目标；稳定时间到后由事件循环统一应用。
///
/// 把“记录”和“应用”拆开，系统暂停或常驻隐藏时就不会因为尺寸通知去动
/// 交换链、GPU 或预取线程；暂停期间连续 resize 也只保留最后一个值。
#[derive(Default)]
struct SizeSchedule {
    pending: Option<(Instant, (u32, u32))>,
}

impl SizeSchedule {
    fn record(&mut self, size: (u32, u32), now: Instant, settle: Duration) -> Instant {
        let size = (size.0.max(1), size.1.max(1));
        let due = now + settle;
        self.pending = Some((due, size));
        due
    }

    fn due(&self) -> Option<Instant> {
        self.pending.map(|(due, _)| due)
    }

    fn pending_size(&self) -> Option<(u32, u32)> {
        self.pending.map(|(_, size)| size)
    }

    fn take_ready(&mut self, now: Instant) -> Option<(u32, u32)> {
        let (due, size) = self.pending?;
        if now < due {
            return None;
        }
        self.pending = None;
        Some(size)
    }

    fn clear(&mut self) {
        self.pending = None;
    }
}

/// 所有资源创建入口的公共前置条件：系统未暂停且窗口未最小化。
fn resources_allowed(system_paused: bool, minimized: bool) -> bool {
    !system_paused && !minimized
}

/// 尺寸资源应用的前置条件：不在系统暂停、窗口可见、且未最小化。
fn can_apply_size(system_paused: bool, active: bool, minimized: bool) -> bool {
    active && resources_allowed(system_paused, minimized)
}

/// 只有动画模式 + 单张布局 + Ken Burns 才需要按 `motion_fps` 持续重绘。
///
/// 静止模式优先级最高：即使配置里 `ken_burns=true`，也只画一次然后按间隔换内容。
fn continuous_motion_mode(motion: MotionMode, ken_burns: bool, layout: DisplayLayout) -> bool {
    motion == MotionMode::Animated && ken_burns && layout == DisplayLayout::Single
}

/// 停留帧是否需要重绘：逐帧动效每帧都画，静止帧只在还没画过时画一次。
fn hold_redraw_needed(continuous: bool, frame_shown: bool) -> bool {
    continuous || !frame_shown
}

/// 暂停时先决定等待方式，避免最小化窗口继续使用过期的 GPU 重试/帧截止时间。
fn render_pause_control_flow(
    system_paused: bool,
    minimized: bool,
    now: Instant,
) -> Option<ControlFlow> {
    if system_paused {
        Some(ControlFlow::WaitUntil(now + Duration::from_secs(1)))
    } else if minimized {
        // 恢复窗口、退出、输入和系统通知仍会唤醒事件循环。
        Some(ControlFlow::Wait)
    } else {
        None
    }
}

/// GPU 故障日志最多每 30 秒汇总一次。
const GPU_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// 设备创建、Present、resize 失败后的统一恢复调度。
///
/// 失败次数不会在“设备创建成功”时清零：只有新设备确实成功呈现过一次才算恢复，
/// 否则会退化成“创建成功 → Present 失败 → 立即重建”的忙循环。
#[derive(Default)]
struct GpuRecovery {
    failures: u32,
    retry_at: Option<Instant>,
    recovering: bool,
    log: Throttle,
}

/// 1、2、4、8、16、32、60 秒，上限 60 秒。
fn gpu_backoff(failures: u32) -> Duration {
    match failures {
        0 | 1 => Duration::from_secs(1),
        2 => Duration::from_secs(2),
        3 => Duration::from_secs(4),
        4 => Duration::from_secs(8),
        5 => Duration::from_secs(16),
        6 => Duration::from_secs(32),
        _ => Duration::from_secs(60),
    }
}

impl GpuRecovery {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    fn retry_in(&self, now: Instant) -> Duration {
        self.retry_at
            .map(|at| at.saturating_duration_since(now))
            .unwrap_or(Duration::ZERO)
    }

    fn can_attempt(&self, now: Instant) -> bool {
        self.retry_at.map(|at| now >= at).unwrap_or(true)
    }

    /// 记录一次失败并推进退避；`Some(n)` 表示本次应写日志，`n` 是被抑制的次数。
    fn record_failure(&mut self, now: Instant) -> Option<u32> {
        self.failures = self.failures.saturating_add(1);
        self.recovering = true;
        self.retry_at = Some(now + gpu_backoff(self.failures));
        self.log.record(now, GPU_LOG_INTERVAL)
    }

    /// 一次成功呈现后恢复；返回此前是否处于故障恢复中。
    fn record_success(&mut self) -> bool {
        let recovering = self.recovering;
        self.reset();
        recovering
    }
}

/// 常驻等待状态：窗口先藏着，空闲到点才全屏。
struct Watch {
    threshold: Duration,
    idle: Idle,
    showing: bool,
    /// 是不是热键/再启动这类「手动」拉起的（触发的那个动作本身就是输入）
    manual: bool,
    next_poll: Instant,
    /// 显示那一刻的系统输入时间戳；变了说明有人动了鼠标/键盘。
    /// 检测失败时为 `None`，恢复后重新取基准，不拿「不知道」当「有人回来」。
    dismiss_tick: Option<u32>,
    /// 上一轮空闲检测是否失败；用来只告警一次。
    idle_failed: bool,
    /// 已经空闲到点但还没有内容可显示；别把 idle 重置掉，等有内容后立刻触发。
    waiting_content: bool,
}

pub struct App {
    cfg: Config,
    preview: bool,
    watch: Option<Watch>,
    client: Client,
    cache: Cache,
    sections: Vec<Section>,
    wanted: Vec<String>,
    settings_overrides: SettingsOverrides,
    rx: Option<Receiver<Slide>>,
    /// 常驻隐藏时先从通道里取出来的一张，避免空闲到点却还没内容可显示。
    pending_slide: Option<Slide>,
    /// 当前预取线程的取消标志；重建/关闭时置位，失败重试路径也要能退出。
    worker_cancel: Option<Arc<AtomicBool>>,
    /// 预取任务代次；每次停止/启动都会推进，提交与取消共用同一闸门。
    worker_gate: Arc<TaskGate>,
    /// 预取线程是否允许联网：屏保未激活时为 `false`，只从本地缓存预热。
    network_allowed: Arc<AtomicBool>,

    status: Shared,
    config_path: Option<PathBuf>,
    platform: Option<Platform>,
    restart_requested: bool,
    pause: PauseState,
    next_dnd_check: Instant,

    size: (u32, u32),
    /// 最小化时窗口尺寸为 0；此时只记录，不应用尺寸/重建资源。
    minimized: bool,
    window: Option<Arc<Window>>,
    secondaries: Vec<SecondaryScreen>,
    gpu: Option<Gpu>,
    gpu_recovery: GpuRecovery,
    /// 非设备类 Present 错误的日志限流，避免瞬时错误刷屏。
    transient_log: Throttle,

    current: Option<Textures>,
    phase: Phase,
    slide_index: usize,
    progress: f32,
    uv: [f32; 4],
    /// 当前停留帧是否已经画过；静止模式据此跳过重复重绘。
    frame_shown: bool,
    /// 上一次方向滑入用的方向，用于随机方向避免连续重复。
    last_direction: Option<SlideDirection>,
    /// 随机方向的种子；每换一张推进一次，方向在整段动画内保持不变。
    seed: u64,

    next_frame_at: Instant,
    grace_until: Instant,
    pointer_start: Option<(f64, f64)>,
    /// 窗口连续变化时只记录目标，等稳定后再统一重建交换链和预取线程。
    sizes: SizeSchedule,
    frames: u64,
    last_report: Instant,
    tick_us: f64,
    present_us: f64,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: Config,
        preview: bool,
        client: Client,
        cache: Cache,
        sections: Vec<Section>,
        wanted: Vec<String>,
        status: Shared,
        config_path: Option<PathBuf>,
        settings_overrides: SettingsOverrides,
    ) -> Self {
        let now = Instant::now();
        let watch = if cfg.watch && !preview {
            Some(Watch {
                threshold: Duration::try_from_secs_f64(cfg.idle_seconds)
                    .unwrap_or(Duration::from_secs(300)),
                idle: Idle::new(cfg.mouse_only, now),
                showing: false,
                manual: false,
                next_poll: now,
                dismiss_tick: None,
                idle_failed: false,
                waiting_content: false,
            })
        } else {
            None
        };
        // 常驻模式启动时窗口是隐藏的，预取线程只允许读缓存；非常驻模式一启动就全屏。
        let watch_is_immediate = watch.is_none();
        Self {
            cfg,
            preview,
            watch,
            client,
            cache,
            sections,
            wanted,
            settings_overrides,
            rx: None,
            pending_slide: None,
            worker_cancel: None,
            worker_gate: Arc::new(TaskGate::default()),
            // 非常驻模式一启动就全屏，可以直接联网；常驻模式要等真正全屏后才允许。
            network_allowed: Arc::new(AtomicBool::new(watch_is_immediate)),
            status,
            config_path,
            platform: None,
            restart_requested: false,
            pause: PauseState::default(),
            next_dnd_check: now,
            size: (1920, 1080),
            minimized: false,
            window: None,
            secondaries: Vec::new(),
            gpu: None,
            gpu_recovery: GpuRecovery::default(),
            transient_log: Throttle::default(),
            current: None,
            phase: Phase::Idle,
            slide_index: 0,
            progress: 0.0,
            uv: [0.0, 0.0, 1.0, 1.0],
            frame_shown: false,
            last_direction: None,
            seed: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9e37_79b9_7f4a_7c15),
            next_frame_at: now,
            grace_until: now + Duration::from_millis(1500),
            pointer_start: None,
            sizes: SizeSchedule::default(),
            frames: 0,
            last_report: now,
            tick_us: 0.0,
            present_us: 0.0,
        }
    }

    pub fn run(mut self, trigger: Option<HANDLE>) -> Result<RunOutcome, String> {
        log_info!(
            "显示设置：布局={}（{}） 转场={}（{}，{:.1} 秒） 动效={}（{}） KenBurns={} 多显示器={}（{}）",
            self.cfg.display_layout.as_str(),
            self.cfg.display_layout.label(),
            self.cfg.transition.as_str(),
            self.cfg.transition.label(),
            self.cfg.transition_seconds,
            self.cfg.motion_mode.as_str(),
            self.cfg.motion_mode.label(),
            if self.cfg.ken_burns { "开" } else { "关" },
            self.cfg.multi_monitor.as_str(),
            self.cfg.multi_monitor.label()
        );
        if let Some(w) = &self.watch {
            log_info!(
                "常驻等待：空闲 {:.0} 秒后自动全屏，动鼠标/按键就收起",
                w.threshold.as_secs_f64()
            );
            match self.cfg.hotkey {
                Some(h) => log_info!("立刻开始：再启动一次 exe，或按 {}", h.label()),
                None => log_info!("立刻开始：再启动一次 exe"),
            }
        }
        let event_loop = EventLoop::<UserEvent>::with_user_event()
            .build()
            .map_err(|e| format!("创建事件循环失败: {e}"))?;

        if let Some(event) = trigger {
            let proxy = event_loop.create_proxy();
            crate::trigger::listen(event, move || {
                let _ = proxy.send_event(UserEvent::StartNow);
            });
        }

        // 热键只在常驻模式有意义：--now / 普通模式本来就在全屏
        if self.watch.is_some() {
            if let Some(hotkey) = self.cfg.hotkey {
                let proxy = event_loop.create_proxy();
                crate::trigger::listen_hotkey(hotkey, move || {
                    let _ = proxy.send_event(UserEvent::StartNow);
                });
            }
        }

        let tray_proxy = event_loop.create_proxy();
        let settings_path = crate::config_file::display_settings_path(self.config_path.as_deref());
        match crate::platform::start(
            tray_proxy,
            self.status.clone(),
            self.config_path.clone(),
            settings_path,
            self.cache.clone(),
            self.settings_overrides.clone(),
            self.cfg.cache_dir.clone(),
            crate::logging::log_dir(),
        ) {
            Ok(platform) => self.platform = Some(platform),
            Err(err) => log_warn!("托盘初始化失败，继续无托盘运行: {err}"),
        }

        let result = event_loop
            .run_app(&mut self)
            .map_err(|e| format!("事件循环异常: {e}"));
        self.platform = None;
        // 先停预取线程，确保在途提交在 TaskGate 内结束后再做最后一次刷盘。
        self.stop_worker();
        self.cache.flush_index();
        result?;
        Ok(if self.restart_requested {
            RunOutcome::Restart
        } else {
            RunOutcome::Exit
        })
    }

    /// 惰性创建 D3D11：常驻模式下第一次触发才建，平时不占显存。
    ///
    /// 失败时进入统一退避，不在这里立即重试；隐藏或系统暂停期间也不创建。
    fn ensure_gpu(&mut self) -> bool {
        if self.gpu.is_some() {
            return true;
        }
        if self.pause.system_paused() || self.minimized {
            return false;
        }
        let now = Instant::now();
        if !self.gpu_recovery.can_attempt(now) {
            return false;
        }
        let Some(window) = self.window.clone() else {
            return false;
        };
        let Some(hwnd) = window_hwnd(&window) else {
            log_error!("无法获取窗口句柄");
            return false;
        };
        match Gpu::new(hwnd, self.size.0, self.size.1) {
            Ok(gpu) => {
                self.gpu = Some(gpu);
                true
            }
            Err(err) => {
                self.note_gpu_failure(now, &err);
                false
            }
        }
    }

    /// 记录一次 GPU 故障，按退避安排下次尝试并限制日志频率。
    fn note_gpu_failure(&mut self, now: Instant, err: &GpuError) {
        let Some(suppressed) = self.gpu_recovery.record_failure(now) else {
            return;
        };
        let retry = self.gpu_recovery.retry_in(now).as_secs().max(1);
        if suppressed == 0 {
            log_error!("{err}；{retry} 秒后重试");
        } else {
            log_error!("{err}；已抑制 {suppressed} 条同类日志；{retry} 秒后重试");
        }
    }

    fn clear_secondaries(&mut self) {
        self.secondaries.clear();
    }

    fn sync_secondaries(&mut self, event_loop: &ActiveEventLoop) {
        self.clear_secondaries();
        if self.preview || self.cfg.multi_monitor == MultiMonitor::Primary {
            return;
        }
        let primary = event_loop.primary_monitor();
        let icon = window_icon();
        for monitor in event_loop.available_monitors() {
            if is_primary_monitor(&monitor, primary.as_ref()) {
                continue;
            }
            let size = monitor.size();
            let attrs = Window::default_attributes()
                .with_title("Plex 海报屏保")
                .with_decorations(false)
                .with_fullscreen(Some(Fullscreen::Borderless(Some(monitor))));
            match event_loop.create_window(attrs) {
                Ok(w) => {
                    let window = Arc::new(w);
                    if let Some(icon) = &icon {
                        window.set_window_icon(Some(icon.clone()));
                        window.set_taskbar_icon(Some(icon.clone()));
                    }
                    let mut sec = SecondaryScreen {
                        window,
                        size: (size.width.max(1), size.height.max(1)),
                        minimized: false,
                        gpu: None,
                        current: None,
                        old: None,
                        needs_redraw: true,
                        needs_present: false,
                        pointer_start: None,
                    };
                    if self.cfg.multi_monitor == MultiMonitor::Black {
                        sec.clear_black();
                    } else {
                        sec.ensure_gpu();
                    }
                    self.secondaries.push(sec);
                }
                Err(err) => log_warn!("创建副屏窗口失败: {err}"),
            }
        }
        if let Some(window) = &self.window {
            window.focus_window();
        }
    }

    /// 外部要求立刻开始（又启动了一次 exe）。只有常驻模式需要响应。
    fn start_now(&mut self, event_loop: &ActiveEventLoop) {
        match self.watch.as_ref().map(|w| w.showing) {
            None => return,       // --now 或普通模式，本来就在全屏
            Some(true) => return, // 已经在放了
            Some(false) => {}
        }
        if self.pause.system_paused() {
            log_warn!("系统锁屏/休眠/显示器关闭中，忽略立即播放");
            return;
        }
        log_info!("收到启动请求，立刻开始");
        self.show_screensaver(event_loop, Instant::now(), true);
    }

    /// 空闲到点 / 手动要求：把隐藏的窗口全屏显示出来。
    ///
    /// `manual` 表示这次是热键或再启动拉起的 —— 按热键的那个动作本身就会更新系统的
    /// 「最后输入时间」，所以宽限期里要一直是刷新基准，否则松开按键就会被当成「有人回来了」。
    fn show_screensaver(&mut self, event_loop: &ActiveEventLoop, now: Instant, manual: bool) {
        let Some(window) = self.window.clone() else {
            return;
        };

        if !manual && self.pause.is_paused(now) {
            log_info!("自动触发被暂停（{}），忽略本次", self.pause.reason(now));
            return;
        }

        // 断网、缓存为空时先留在后台等 Plex，别全屏挂一块黑屏。
        self.poll_pending();
        if self.watch.is_some() && !self.has_content() {
            if let Some(w) = &mut self.watch {
                if !w.waiting_content {
                    w.waiting_content = true;
                    log_warn!("暂无可播放的海报，等待 Plex 恢复后再触发");
                }
                w.next_poll = now + Duration::from_secs(5);
            }
            return;
        }

        let monitor_size = event_loop.primary_monitor().map(|monitor| {
            let size = monitor.size();
            (size.width.max(1), size.height.max(1))
        });

        window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        window.set_visible(true);
        window.focus_window();
        self.minimized = false;

        // 触发时才读主屏尺寸：如果和常驻启动时不同，交换链、合成尺寸、
        // 预取线程都要一起换掉，不能只更新 self.size 就继续用旧画面。
        // 这是可见状态的显式入口，直接落到统一下发阶段。
        self.sizes.clear();
        if let Some(size) = monitor_size {
            self.apply_size(size, now);
        }

        if !self.ensure_gpu() {
            // 建不出渲染器就别干挂着黑屏，一分钟后再试
            window.set_fullscreen(None);
            window.set_visible(false);
            if let Some(w) = &mut self.watch {
                w.idle.reset(now);
                w.next_poll = now + Duration::from_secs(60);
            }
            return;
        }

        // 渲染器就绪、确认进入全屏显示后才允许预取线程联网补充新封面（整体仍是缓存优先）。
        self.network_allowed.store(true, Ordering::Relaxed);

        self.current = None;
        self.phase = Phase::Idle;
        self.progress = 0.0;
        self.uv = [0.0, 0.0, 1.0, 1.0];
        self.frame_shown = false;
        self.last_direction = None;
        self.pointer_start = None;
        self.next_frame_at = now;
        self.grace_until = now + if manual { MANUAL_GRACE } else { IDLE_GRACE };

        self.sync_secondaries(event_loop);

        if let Some(w) = &mut self.watch {
            w.showing = true;
            w.manual = manual;
            w.waiting_content = false;
            w.dismiss_tick = idle::last_input_tick();
        }
    }

    /// 有人动了：收起屏保，回到常驻等待。
    fn hide_screensaver(&mut self, now: Instant) {
        log_info!("收起屏保");
        // 收起后预取线程不再联网，只用本地缓存预热；顺手把活跃期间攒下的索引改动落盘。
        self.network_allowed.store(false, Ordering::Relaxed);
        self.cache.flush_index();
        self.clear_secondaries();
        if let Some(window) = &self.window {
            window.set_fullscreen(None);
            window.set_visible(false);
        }
        if let Some(w) = &mut self.watch {
            w.showing = false;
            w.waiting_content = false;
            w.idle.reset(now);
            w.next_poll = now + Duration::from_millis(500);
        }
        self.current = None;
        self.phase = Phase::Idle;
        self.progress = 0.0;
        self.frame_shown = false;
        self.last_direction = None;
        self.pointer_start = None;
        self.next_frame_at = now;
        // 常驻模式收起后窗口尺寸不再有意义；下次显示会按当前显示器重新计算，
        // 所以这里直接丢弃待应用尺寸，避免隐藏期间按旧尺寸做资源工作。
        self.sizes.clear();
    }

    /// 窗口收到输入。常驻模式收起，普通模式直接退出。
    fn user_activity(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if now < self.grace_until {
            return;
        }
        let showing = self.watch.as_ref().map(|w| w.showing).unwrap_or(false);
        if self.watch.is_some() {
            if showing {
                self.hide_screensaver(now);
            }
            return;
        }
        event_loop.exit();
    }

    /// 当前是否处于可见播放状态（常驻模式藏着的时候不算）。
    fn active(&self) -> bool {
        match &self.watch {
            Some(w) => w.showing,
            None => self.window.is_some(),
        }
    }

    /// 从预取通道里预读一张，隐藏等待时也就能知道「现在有没有内容可显示」。
    fn poll_pending(&mut self) {
        if self.pending_slide.is_some() {
            return;
        }
        let Some(rx) = &self.rx else {
            return;
        };
        if let Ok(slide) = rx.try_recv() {
            if slide.size() == self.size {
                self.pending_slide = Some(slide);
            }
        }
    }

    fn has_content(&self) -> bool {
        self.pending_slide.is_some() || self.current.is_some()
    }

    /// 停掉当前预取线程：作废旧代次、置取消位、断开接收端，并丢弃待处理画面。
    ///
    /// 只靠 `send()` 失败发现接收端关闭是不够的：取图一直失败时线程永远走不到
    /// `send()`，反复重建尺寸会积累后台线程和重连请求。代次在停止时立即失效，
    /// 旧线程即使在网络/解码中也无法再提交缓存和状态。
    fn stop_worker(&mut self) {
        // 推进代次时持有提交锁：在途提交先完成，之后旧任务再也提交不了。
        let _ = self.worker_gate.advance();
        if let Some(cancel) = self.worker_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.rx = None;
        self.pending_slide = None;
        // 停预取是一个自然检查点：把节流中的索引改动落盘，避免退出/收起时丢改动。
        self.cache.flush_index();
    }

    /// 启动/重启预取线程。
    fn start_worker(&mut self) {
        self.stop_worker();
        let generation = self.worker_gate.advance();
        let size = self.size;
        let (tx, rx): (SyncSender<Slide>, Receiver<Slide>) = sync_channel(1);
        self.rx = Some(rx);
        let cancel = Arc::new(AtomicBool::new(false));
        self.worker_cancel = Some(cancel.clone());
        let guard = TaskGuard::new(generation, self.worker_gate.clone(), cancel.clone());

        let client = self.client.clone();
        // 缓存索引由所有任务共享（内部有锁），不再需要每个线程读一份旧快照。
        let cache = self.cache.clone();
        let sections = self.sections.clone();
        let wanted = self.wanted.clone();
        let status = self.status.clone();
        let layout = self.cfg.display_layout;
        let network_allowed = self.network_allowed.clone();

        thread::spawn(move || {
            let mut source = Source::with_guard(
                client,
                cache,
                sections,
                size,
                wanted,
                status,
                layout,
                guard.clone(),
                network_allowed,
            );
            loop {
                if !guard.is_current() {
                    break;
                }
                match source.next() {
                    Ok(slide) => {
                        if !guard.is_current() || tx.send(slide).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        if !guard.is_current() {
                            break;
                        }
                        log_warn!("取图失败: {err}");
                        // 3 秒分片睡眠，收到取消/换代信号时立刻退出，不再无限重试。
                        for _ in 0..30 {
                            if !guard.is_current() {
                                return;
                            }
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            }
        });
    }

    /// 记录最新目标尺寸；实际资源调整统一放在 `apply_pending_resize`。
    fn update_size(&mut self, size: (u32, u32), now: Instant) {
        let due = self.sizes.record(size, now, RESIZE_SETTLE);
        if std::env::var_os("PPS_DEBUG").is_some() {
            let target = self.sizes.pending_size().unwrap_or(size);
            log_info!(
                "尺寸待应用: {}x{} -> {}x{}（稳定期限 {} ms）",
                self.size.0,
                self.size.1,
                target.0,
                target.1,
                RESIZE_SETTLE.as_millis()
            );
        }
        if self.next_frame_at > due {
            self.next_frame_at = due;
        }
    }

    /// 到达稳定时间后统一应用尺寸。系统暂停、隐藏或最小化时不执行资源工作。
    fn apply_pending_resize(&mut self, now: Instant) {
        if !can_apply_size(self.pause.system_paused(), self.active(), self.minimized) {
            return;
        }
        let Some(target) = self.sizes.take_ready(now) else {
            if let Some(due) = self.sizes.due() {
                if self.next_frame_at > due {
                    self.next_frame_at = due;
                }
            }
            return;
        };
        self.apply_size(target, now);
    }

    /// 把目标尺寸落到交换链、合成缓冲和预取线程。调用方负责暂停/可见性检查。
    fn apply_size(&mut self, target: (u32, u32), now: Instant) {
        if self.pause.system_paused() || self.minimized {
            return;
        }
        let target = (target.0.max(1), target.1.max(1));
        if target == self.size {
            // 同尺寸也可能只是暂停后恢复，需要把预取线程补回来，并重画一帧：
            // 静止模式不逐帧重绘，最小化/恢复后必须显式标记需要重画。
            self.ensure_worker();
            self.frame_shown = false;
            self.next_frame_at = now;
            return;
        }

        if std::env::var_os("PPS_DEBUG").is_some() {
            log_info!(
                "应用尺寸: {}x{} -> {}x{}",
                self.size.0,
                self.size.1,
                target.0,
                target.1
            );
        }
        self.size = target;

        // 旧纹理是按旧尺寸合成的，留着只会被拉伸；丢掉，等新尺寸的预取画面。
        self.current = None;
        self.phase = Phase::Idle;
        self.progress = 0.0;
        self.uv = [0.0, 0.0, 1.0, 1.0];
        self.frame_shown = false;

        let mut resize_error = None;
        if let Some(gpu) = &mut self.gpu {
            if gpu.size() != target {
                if let Err(err) = gpu.resize(target.0, target.1) {
                    resize_error = Some(err);
                }
            }
        }
        if let Some(err) = resize_error {
            // resize 失败同样走统一退避；不在事件处理里同步重建。
            self.gpu = None;
            self.current = None;
            self.phase = Phase::Idle;
            self.frame_shown = false;
            self.note_gpu_failure(now, &err);
        }

        // 预取队列里是旧尺寸的画面，立即作废；只保留一套新的预取线程。
        self.stop_worker();
        self.ensure_worker();
        self.next_frame_at = now;
    }

    /// 在暂停/隐藏/最小化检查通过后启动预取线程；重复调用不会叠加线程。
    fn ensure_worker(&mut self) {
        if !resources_allowed(self.pause.system_paused(), self.minimized)
            || self.window.is_none()
            || self.rx.is_some()
        {
            return;
        }
        if self
            .sizes
            .pending_size()
            .is_some_and(|size| size != self.size)
        {
            // 尺寸还没下发，先别按旧尺寸启动预取；等 apply_pending_resize 完成后启动。
            return;
        }
        self.start_worker();
    }

    fn direction(&self) -> (f32, f32) {
        DIRECTIONS[self.slide_index % DIRECTIONS.len()]
    }

    fn take_next(&mut self, now: Instant) -> bool {
        let slide = if let Some(slide) = self.pending_slide.take() {
            slide
        } else {
            let Some(rx) = &self.rx else {
                return false;
            };
            match rx.try_recv() {
                Ok(slide) => slide,
                Err(_) => return false,
            }
        };

        if slide.size() != self.size {
            log_warn!(
                "丢弃尺寸不匹配的预取画面: {}x{}（当前 {}x{}）",
                slide.size().0,
                slide.size().1,
                self.size.0,
                self.size.1
            );
            return false;
        }

        let title = slide.title();
        log_info!("显示: {title}");
        status::update(&self.status, |current| {
            current.current = title;
        });
        self.slide_index += 1;
        self.frame_shown = false;

        let uploaded = match &self.gpu {
            Some(gpu) => gpu.upload(&slide.frame),
            None => return false,
        };
        let new_tex = match uploaded {
            Ok(tex) => tex,
            Err(err) => {
                if err.device_lost() {
                    // 静止模式可能长时间不 Present；上传时发现设备失效也要走统一恢复。
                    self.gpu = None;
                    self.current = None;
                    self.phase = Phase::Idle;
                    self.frame_shown = false;
                    self.note_gpu_failure(now, &err);
                    self.next_frame_at = now;
                } else {
                    log_error!("上传纹理失败: {err}");
                }
                return false;
            }
        };

        self.seed = self
            .seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // 随机方向只在这里选一次；整段转场都用同一个 kind。
        let kind = render::choose_transition(
            self.cfg.transition,
            self.cfg.motion_mode,
            self.cfg.transition_seconds,
            self.current.is_some(),
            self.last_direction,
            self.seed,
        );

        let keep_old = kind.is_some();
        if self.cfg.multi_monitor == MultiMonitor::Sync && !self.secondaries.is_empty() {
            for sec in &mut self.secondaries {
                sec.upload(&slide.frame, keep_old);
            }
        }

        match (self.current.take(), kind) {
            (Some(old), Some(kind)) => {
                if let TransitionKind::Slide(direction) = kind {
                    self.last_direction = Some(direction);
                }
                self.current = Some(new_tex);
                self.progress = 0.0;
                self.phase = Phase::Transition {
                    old,
                    old_uv: self.uv,
                    start: now,
                    kind,
                };
            }
            (old, _) => {
                // 首帧、静止模式或关闭转场：旧纹理直接释放，新帧立即就位。
                drop(old);
                self.current = Some(new_tex);
                self.phase = Phase::Motion { start: now };
                self.progress = 0.0;
                self.uv = [0.0, 0.0, 1.0, 1.0];
            }
        }
        self.next_frame_at = now;
        true
    }

    /// 推进一帧；返回是否真的画了内容（静止停留时不必重复 Present）。
    fn tick(&mut self, now: Instant) -> bool {
        let phase = std::mem::replace(&mut self.phase, Phase::Idle);
        match phase {
            Phase::Idle => {
                if self.take_next(now) {
                    return false;
                }
                self.next_frame_at = now + Duration::from_millis(120);
                false
            }
            Phase::Transition {
                old,
                old_uv,
                start,
                kind,
            } => {
                let duration = self.cfg.transition_seconds.max(0.001);
                let elapsed = (now - start).as_secs_f64();
                if elapsed >= duration {
                    self.begin_motion(now);
                    false
                } else {
                    let progress = render::transition_progress(elapsed, duration);
                    let (rect, wall) = self.current_geometry();
                    let shift = render::transition_layers(kind, progress, rect, self.size, wall);
                    if let (Some(gpu), Some(current)) = (&self.gpu, &self.current) {
                        // 旧画面不透明打底，新画面按进度叠加/滑入。
                        gpu.draw(&old, old_uv, 1.0, 1.0, (0.0, 0.0));
                        gpu.draw(
                            current,
                            [0.0, 0.0, 1.0, 1.0],
                            shift.bg_alpha,
                            shift.poster_alpha,
                            shift.offset,
                        );
                    }
                    if self.cfg.multi_monitor == MultiMonitor::Sync {
                        for sec in &mut self.secondaries {
                            if sec.minimized {
                                continue;
                            }
                            let (Some(gpu), Some(current)) = (&sec.gpu, &sec.current) else {
                                continue;
                            };
                            if current.is_wall() {
                                gpu.clear(WALL_CLEAR_COLOR);
                            }
                            if let Some(sec_old) = &sec.old {
                                gpu.draw(sec_old, old_uv, 1.0, 1.0, (0.0, 0.0));
                            }
                            let sec_shift = render::transition_layers(
                                kind,
                                progress,
                                current.rect(),
                                sec.size,
                                current.is_wall(),
                            );
                            gpu.draw(
                                current,
                                [0.0, 0.0, 1.0, 1.0],
                                sec_shift.bg_alpha,
                                sec_shift.poster_alpha,
                                sec_shift.offset,
                            );
                            sec.needs_redraw = false;
                            sec.needs_present = true;
                        }
                    }
                    self.phase = Phase::Transition {
                        old,
                        old_uv,
                        start,
                        kind,
                    };
                    // 转场期间沿用现有动效帧率，不新增独立配置。
                    let fps = self.cfg.motion_fps.max(1);
                    self.next_frame_at = now + Duration::from_millis(1000 / fps as u64);
                    true
                }
            }
            Phase::Motion { start } => {
                self.phase = Phase::Motion { start };
                self.render_motion(now, start)
            }
        }
    }

    fn begin_motion(&mut self, now: Instant) {
        self.phase = Phase::Motion { start: now };
        self.progress = 0.0;
        self.frame_shown = false;
        self.next_frame_at = now;
        for sec in &mut self.secondaries {
            sec.old = None;
            sec.needs_redraw = true;
        }
    }

    /// 当前帧的海报矩形（未偏移）以及是否为整屏画布。
    fn current_geometry(&self) -> ([f32; 4], bool) {
        match &self.current {
            Some(tex) => (tex.rect(), tex.is_wall()),
            None => (
                [0.0, 0.0, self.size.0 as f32, self.size.1 as f32],
                self.cfg.display_layout == DisplayLayout::Wall,
            ),
        }
    }

    /// 是否需要在停留期间持续重绘：只有动画模式 + 单张布局 + Ken Burns。
    fn continuous_motion(&self) -> bool {
        continuous_motion_mode(
            self.cfg.motion_mode,
            self.cfg.ken_burns,
            self.cfg.display_layout,
        )
    }

    fn uv_at(&self, progress: f32) -> [f32; 4] {
        match &self.current {
            // 海报墙只做整屏切换，不缩放（Ken Burns 仅用于单张布局）。
            Some(tex) if tex.is_wall() => [0.0, 0.0, 1.0, 1.0],
            Some(tex) => {
                let rect = tex.rect();
                render::ken_burns_uv(rect[2], rect[3], progress, self.direction())
            }
            None => [0.0, 0.0, 1.0, 1.0],
        }
    }

    fn render_motion(&mut self, now: Instant, start: Instant) -> bool {
        let display = Duration::try_from_secs_f64(self.cfg.display_seconds.max(0.1))
            .unwrap_or(Duration::from_secs(10));
        let elapsed = (now - start).as_secs_f64();
        let continuous = self.continuous_motion();
        // 切张只看 elapsed；Ken Burns 进度只负责动效。静止模式下 progress 恒 0，
        // 但停留时间到了仍然要换下一张/下一组。
        let progress = if continuous {
            (elapsed / display.as_secs_f64()).min(1.0) as f32
        } else {
            0.0
        };
        self.progress = progress;
        self.uv = self.uv_at(progress);

        // 静止帧画过一次就不再重画：静止模式、ken_burns=false 与海报墙都走这里。
        let mut drew = false;
        if hold_redraw_needed(continuous, self.frame_shown) {
            if let (Some(gpu), Some(current)) = (&self.gpu, &self.current) {
                gpu.draw(current, self.uv, 1.0, 1.0, (0.0, 0.0));
                self.frame_shown = true;
                drew = true;
            }
        }
        if self.cfg.multi_monitor == MultiMonitor::Sync {
            let dir = self.direction();
            for sec in &mut self.secondaries {
                if sec.minimized || !(continuous || sec.needs_redraw) {
                    continue;
                }
                let (Some(gpu), Some(current)) = (&sec.gpu, &sec.current) else {
                    continue;
                };
                if current.is_wall() {
                    gpu.clear(WALL_CLEAR_COLOR);
                }
                let sec_uv = if current.is_wall() {
                    [0.0, 0.0, 1.0, 1.0]
                } else {
                    let rect = current.rect();
                    render::ken_burns_uv(rect[2], rect[3], progress, dir)
                };
                gpu.draw(current, sec_uv, 1.0, 1.0, (0.0, 0.0));
                sec.needs_redraw = false;
                sec.needs_present = true;
            }
        }

        if elapsed >= display.as_secs_f64() {
            if self.take_next(now) {
                return drew;
            }
            self.next_frame_at = now + Duration::from_millis(120);
        } else if continuous {
            let fps = self.cfg.motion_fps.max(1);
            self.next_frame_at = now + Duration::from_millis(1000 / fps as u64);
        } else {
            // 没有逐帧动效就不按 motion_fps 唤醒，只等到该换张/该检查输入的时刻。
            // 常驻模式还要每 500ms 醒一次检查输入（尤其宽限期结束时），
            // 不能只靠窗口事件 —— 焦点万一不在自己身上就收不起来。
            let end = start.checked_add(display).unwrap_or(now);
            let mut next = end;
            if self.watch.is_some() {
                next = next.min(now + Duration::from_millis(500));
                if now < self.grace_until {
                    next = next.min(self.grace_until);
                }
            }
            self.next_frame_at = next;
        }
        drew
    }

    fn present(&mut self, primary_drew: bool) {
        if primary_drew {
            if let Some(result) = self.gpu.as_ref().map(|gpu| gpu.present()) {
                let now = Instant::now();
                match result {
                    Ok(PresentStatus::Presented) | Ok(PresentStatus::Occluded) => {
                        if self.gpu_recovery.record_success() {
                            log_info!("GPU 已恢复，继续渲染");
                        }
                    }
                    Err(err) if err.device_lost() => {
                        self.gpu = None;
                        self.current = None;
                        self.phase = Phase::Idle;
                        self.frame_shown = false;
                        self.note_gpu_failure(now, &err);
                        self.next_frame_at = now;
                    }
                    Err(err) => {
                        // 非设备级错误不销毁设备，避免一次瞬时错误升级成完整重建。
                        if let Some(suppressed) = self.transient_log.record(now, GPU_LOG_INTERVAL) {
                            if suppressed == 0 {
                                log_warn!("Present 暂时失败，保留当前设备重试: {err}");
                            } else {
                                log_warn!(
                                    "Present 持续失败，保留当前设备: {err}；已抑制 {suppressed} 条"
                                );
                            }
                        }
                        self.next_frame_at = now + Duration::from_secs(1);
                    }
                }
            }
        }
        for sec in &mut self.secondaries {
            sec.present_if_needed();
        }
    }

    fn sync_status(&self, now: Instant) {
        let paused = self.pause.is_paused(now);
        let reason = self.pause.reason(now);
        status::update(&self.status, |current| {
            if current.paused != paused || current.pause_reason != reason {
                current.paused = paused;
                current.pause_reason = reason;
            }
        });
    }

    /// 只在常驻隐藏时轮询免打扰状态，避免把正在播放的屏保自己判成“全屏应用”。
    fn check_dnd(&mut self, now: Instant) {
        let hidden_watch = self.watch.as_ref().is_some_and(|watch| !watch.showing);
        if !hidden_watch || now < self.next_dnd_check {
            return;
        }
        self.next_dnd_check = now + Duration::from_secs(1);
        let reason = crate::platform::busy_reason();
        let busy = reason.is_some();
        if busy == self.pause.dnd {
            return;
        }
        self.pause.dnd = busy;
        if let Some(reason) = reason {
            log_info!("检测到全屏应用/演示（{reason}），暂停自动触发");
        } else {
            log_info!("全屏应用/演示结束，恢复自动触发");
            if let Some(watch) = &mut self.watch {
                watch.idle.reset(now);
                watch.next_poll = now + Duration::from_millis(500);
            }
        }
        self.sync_status(now);
    }

    fn on_system_pause(&mut self, now: Instant) {
        if self.watch.as_ref().is_some_and(|watch| watch.showing) {
            self.hide_screensaver(now);
        }
        self.stop_worker();
        self.gpu = None;
        for sec in &mut self.secondaries {
            sec.drop_gpu();
        }
        self.gpu_recovery.reset();
        self.transient_log.reset();
        self.current = None;
        self.phase = Phase::Idle;
        self.frame_shown = false;
        self.next_frame_at = now;
        self.sync_status(now);
    }

    fn on_system_resume(&mut self, now: Instant) {
        // 休眠/锁屏后设备可能已失效，下一次按需重建交换链。
        self.gpu = None;
        self.gpu_recovery.reset();
        self.transient_log.reset();
        self.current = None;
        self.phase = Phase::Idle;
        self.frame_shown = false;
        if let Some(watch) = &mut self.watch {
            watch.idle.reset(now);
            watch.next_poll = now;
        }
        self.grace_until = now + Duration::from_millis(1500);
        self.next_frame_at = now;
        self.next_dnd_check = now;
        self.sync_status(now);
    }

    fn report(&mut self, now: Instant) {
        if std::env::var_os("PPS_DEBUG").is_none() {
            return;
        }
        let elapsed = now.duration_since(self.last_report).as_secs_f64();
        if elapsed < 1.0 {
            return;
        }
        let n = self.frames as f64;
        log_info!(
            "fps {:.1} | tick {:.2} ms | present {:.2} ms | progress {:.2}",
            n / elapsed,
            self.tick_us / n,
            self.present_us / n,
            self.progress
        );
        self.frames = 0;
        self.tick_us = 0.0;
        self.present_us = 0.0;
        self.last_report = now;
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        let now = Instant::now();
        match event {
            UserEvent::StartNow => self.start_now(event_loop),
            UserEvent::PauseFor(duration) => {
                self.pause.manual_until = Some(now + duration);
                log_info!("手动暂停自动触发 {:.0} 分钟", duration.as_secs_f64() / 60.0);
                self.sync_status(now);
            }
            UserEvent::ResumeAuto => {
                self.pause.manual_until = None;
                log_info!("手动恢复自动触发");
                self.sync_status(now);
            }
            UserEvent::Restart => {
                log_info!("请求重启程序");
                self.restart_requested = true;
                event_loop.exit();
            }
            UserEvent::Quit => event_loop.exit(),
            UserEvent::SessionLocked => {
                self.pause.locked = true;
                log_info!("锁屏，暂停自动触发");
                self.on_system_pause(now);
            }
            UserEvent::SessionUnlocked => {
                self.pause.locked = false;
                log_info!("解除锁屏，恢复检测");
                self.on_system_resume(now);
            }
            UserEvent::PowerSuspend => {
                self.pause.suspended = true;
                log_info!("系统休眠，暂停自动触发");
                self.on_system_pause(now);
            }
            UserEvent::PowerResume => {
                self.pause.suspended = false;
                log_info!("系统唤醒，重建渲染器");
                self.on_system_resume(now);
            }
            UserEvent::DisplayOff => {
                self.pause.display_off = true;
                log_info!("显示器关闭，暂停自动触发");
                self.on_system_pause(now);
            }
            UserEvent::DisplayOn => {
                self.pause.display_off = false;
                log_info!("显示器恢复，恢复检测");
                self.on_system_resume(now);
            }
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let watching = self.watch.is_some();
        let mut attrs = Window::default_attributes().with_title("Plex 海报屏保");
        if self.preview {
            attrs = attrs.with_inner_size(LogicalSize::new(1280.0, 720.0));
        } else if watching {
            // 常驻模式：先建一个隐藏窗口，空闲到点再全屏显示
            attrs = attrs.with_visible(false).with_decorations(false);
        } else {
            attrs = attrs
                .with_decorations(false)
                .with_fullscreen(Some(Fullscreen::Borderless(None)));
        }

        let window = match event_loop.create_window(attrs) {
            Ok(w) => {
                let window = Arc::new(w);
                if let Some(icon) = window_icon() {
                    window.set_window_icon(Some(icon.clone()));
                    window.set_taskbar_icon(Some(icon));
                }
                window
            }
            Err(err) => {
                log_error!("创建窗口失败: {err}");
                event_loop.exit();
                return;
            }
        };

        // 隐藏窗口的尺寸没意义，直接按主屏来 —— 工作线程要按目标分辨率合成海报
        let size = if watching {
            event_loop
                .primary_monitor()
                .map(|m| m.size())
                .unwrap_or_else(|| window.inner_size())
        } else {
            window.inner_size()
        };
        self.size = (size.width.max(1), size.height.max(1));

        self.window = Some(window);
        self.minimized = false;

        if !watching {
            // 首次创建失败不退出：按统一退避在事件循环里重试，避免驱动瞬时故障直接结束进程。
            self.ensure_gpu();
            self.sync_secondaries(event_loop);
        }

        self.ensure_worker();
        let now = Instant::now();
        self.grace_until = now + Duration::from_millis(1500);
        self.next_frame_at = now;
        if let Some(w) = &mut self.watch {
            w.next_poll = now;
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let sec_idx = self
            .secondaries
            .iter()
            .position(|sec| sec.window.id() == id);
        let is_primary = self.window.as_ref().is_some_and(|w| w.id() == id);
        if !is_primary && sec_idx.is_none() {
            return;
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(idx) = sec_idx {
                    self.secondaries[idx].resize(size.width, size.height);
                    if self.cfg.multi_monitor == MultiMonitor::Black {
                        self.secondaries[idx].clear_black();
                    } else {
                        self.next_frame_at = Instant::now();
                    }
                    return;
                }
                // 常驻模式收起/隐藏过程中的窗口尺寸没有意义，等下次触发再按主屏重建。
                if self.watch.as_ref().is_some_and(|w| !w.showing) {
                    return;
                }
                // 窗口尺寸变化会让当前后缓冲失效；静止模式也要重画一帧。
                self.frame_shown = false;
                if size.width == 0 || size.height == 0 {
                    // 最小化：保留待应用尺寸，等恢复后的非零尺寸再统一处理。
                    self.minimized = true;
                    return;
                }
                self.minimized = false;
                self.update_size((size.width, size.height), Instant::now());
            }
            WindowEvent::RedrawRequested => {
                if let Some(idx) = sec_idx {
                    self.secondaries[idx].needs_redraw = true;
                    if self.cfg.multi_monitor == MultiMonitor::Black {
                        self.secondaries[idx].clear_black();
                    } else {
                        self.next_frame_at = Instant::now();
                    }
                } else {
                    self.frame_shown = false;
                    self.next_frame_at = Instant::now();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state == ElementState::Pressed {
                    self.user_activity(event_loop);
                }
            }
            WindowEvent::MouseInput { state, .. } => {
                if state == ElementState::Pressed {
                    self.user_activity(event_loop);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let now = Instant::now();
                let slot = match sec_idx {
                    Some(idx) => &mut self.secondaries[idx].pointer_start,
                    None => &mut self.pointer_start,
                };
                if now < self.grace_until {
                    *slot = Some((position.x, position.y));
                } else if self.watch.is_some() {
                    // 常驻模式：鼠标一动就收起（藏着的窗口不该收到这个事件，防一手）
                    if self.watch.as_ref().is_some_and(|w| w.showing) {
                        self.hide_screensaver(now);
                    }
                } else if !self.preview {
                    let start = *slot.get_or_insert((position.x, position.y));
                    let dx = position.x - start.0;
                    let dy = position.y - start.1;
                    if dx * dx + dy * dy > 1600.0 {
                        event_loop.exit();
                    }
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();

        self.pause.clear_expired(now);
        // 只有非暂停且可见时才把待应用尺寸落到资源；暂停期间保留最新目标。
        self.apply_pending_resize(now);
        self.check_dnd(now);
        // 隐藏等待时也预读一张，空闲到点就能判断有没有内容可显示。
        self.poll_pending();
        let content = self.pending_slide.is_some() || self.current.is_some();
        let paused = self.pause.is_paused(now);

        // 常驻模式：藏着的时候数空闲，显示的时候盯输入
        let mut start = false;
        let mut stop = false;
        if let Some(w) = self.watch.as_mut() {
            if w.showing {
                if now < self.grace_until {
                    // 手动拉起时，宽限期里的输入（松开热键）要并进基准，
                    // 否则松开的那一下就会被当成「有人回来了」，下一秒就收起。
                    if w.manual {
                        w.dismiss_tick = idle::last_input_tick();
                    }
                } else {
                    // 检测失败时不知道有没有输入：不收起，也不拿失败值当基准。
                    match (idle::last_input_tick(), w.dismiss_tick) {
                        (Some(tick), Some(base)) if tick != base => stop = true,
                        (Some(tick), None) => w.dismiss_tick = Some(tick),
                        _ => {}
                    }
                }
            } else if now >= w.next_poll {
                w.next_poll = now + Duration::from_millis(500);
                match w.idle.poll(now) {
                    Some(idle) => {
                        w.idle_failed = false;
                        if std::env::var_os("PPS_DEBUG").is_some() {
                            log_info!(
                                "[watch] 已空闲 {:.1}s / 阈值 {:.0}s",
                                idle.as_secs_f64(),
                                w.threshold.as_secs_f64()
                            );
                        }
                        if idle >= w.threshold {
                            if paused {
                                // 暂停期间保持空闲计时；恢复后不需要再等一个完整阈值。
                                w.next_poll = now + Duration::from_secs(5);
                                w.waiting_content = false;
                            } else if content {
                                log_info!("空闲 {:.0} 秒，开始屏保", idle.as_secs_f64());
                                start = true;
                            } else {
                                // 已经空闲到点但 Plex/缓存还没内容：保留 idle 计时，
                                // 内容一到就能触发，而不是再等一个完整阈值。
                                if !w.waiting_content {
                                    w.waiting_content = true;
                                    log_warn!("已空闲但暂无可播放的海报，等待 Plex 恢复");
                                }
                                w.next_poll = now + Duration::from_secs(5);
                            }
                        } else {
                            w.waiting_content = false;
                        }
                    }
                    None => {
                        // 拿不到「最后输入时间」时暂停自动触发，避免把开机时长
                        // 误当成空闲时间；热键/再启动仍然可以手动拉起。
                        if !w.idle_failed {
                            w.idle_failed = true;
                            log_warn!(
                                "空闲检测不可用（GetLastInputInfo 失败），暂停自动触发；仍可用热键拉起"
                            );
                        }
                    }
                }
            }
        }
        if start {
            self.show_screensaver(event_loop, now, false);
        }
        if stop {
            self.hide_screensaver(now);
        }
        self.sync_status(now);
        if let Some(next_poll) = self
            .watch
            .as_ref()
            .filter(|w| !w.showing)
            .map(|w| w.next_poll)
        {
            // 常驻隐藏时仍保留预取，空闲到点才有内容可显示；暂停时不启动。
            self.ensure_worker();
            event_loop.set_control_flow(ControlFlow::WaitUntil(next_poll));
            return;
        }

        // 系统暂停或最小化时跳过渲染与恢复调度；最小化只等窗口/系统事件，
        // 不复用可能已经过期的 GPU 重试时间，也不清除已有退避状态。
        if let Some(flow) =
            render_pause_control_flow(self.pause.system_paused(), self.minimized, now)
        {
            event_loop.set_control_flow(flow);
            return;
        }

        // 恢复后只启动一套预取；尺寸变化走上面的统一下发。
        self.ensure_worker();

        if self.window.is_some() && self.active() && self.gpu.is_none() && self.ensure_gpu() {
            self.next_frame_at = now;
        }

        if self.cfg.multi_monitor == MultiMonitor::Black {
            for sec in &mut self.secondaries {
                sec.clear_black();
            }
        }

        if self.window.is_some() && self.gpu.is_some() && now >= self.next_frame_at {
            let t0 = Instant::now();
            let drew = self.tick(now);
            let t1 = Instant::now();
            let any_sec_present = self.secondaries.iter().any(|sec| sec.needs_present);
            // 静止停留期间不重画，也就不必重复 Present。
            if drew || any_sec_present {
                self.present(drew);
            }
            let t2 = Instant::now();
            if drew {
                self.frames += 1;
            }
            self.tick_us += (t1 - t0).as_secs_f64() * 1000.0;
            if drew {
                self.present_us += (t2 - t1).as_secs_f64() * 1000.0;
            }
            self.report(t2);
        }

        // 设备退避期间不要按帧空转：把唤醒时间推到下次允许尝试的时刻。
        // 事件（退出、输入、系统通知）仍会正常唤醒事件循环。
        let wake = if self.gpu.is_none() {
            self.gpu_recovery
                .retry_at()
                .unwrap_or_else(|| now + Duration::from_secs(1))
        } else {
            self.next_frame_at
        };
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_backoff_follows_schedule_and_caps() {
        let expected = [1u64, 2, 4, 8, 16, 32, 60, 60];
        for (index, secs) in expected.iter().enumerate() {
            assert_eq!(gpu_backoff(index as u32 + 1), Duration::from_secs(*secs));
        }
    }

    #[test]
    fn gpu_recovery_keeps_backoff_until_present_succeeds() {
        let now = Instant::now();
        let mut recovery = GpuRecovery::default();
        assert!(recovery.can_attempt(now));

        assert_eq!(recovery.record_failure(now), Some(0), "首次故障立即记录");
        assert!(!recovery.can_attempt(now));
        assert!(recovery.can_attempt(now + Duration::from_secs(1)));
        assert_eq!(recovery.retry_in(now), Duration::from_secs(1));

        // 1 秒内的再次失败只累计，不再写日志，退避继续增长。
        assert_eq!(recovery.record_failure(now + Duration::from_secs(1)), None);
        assert_eq!(
            recovery.retry_in(now + Duration::from_secs(1)),
            Duration::from_secs(2)
        );

        // “设备创建成功”不会调用 record_success；下一次 Present 失败仍继续退避。
        assert_eq!(recovery.record_failure(now + Duration::from_secs(3)), None);
        assert_eq!(
            recovery.retry_in(now + Duration::from_secs(3)),
            Duration::from_secs(4)
        );

        assert!(recovery.record_success(), "成功呈现后应报告恢复");
        assert!(!recovery.record_success(), "正常状态不应重复报告");
        assert!(recovery.can_attempt(now + Duration::from_secs(3)));
    }

    #[test]
    fn gpu_recovery_logs_summary_after_interval() {
        let now = Instant::now();
        let mut recovery = GpuRecovery::default();
        assert_eq!(recovery.record_failure(now), Some(0));
        for step in 1..=3 {
            assert_eq!(
                recovery.record_failure(now + Duration::from_millis(step * 100)),
                None
            );
        }
        assert_eq!(
            recovery.record_failure(now + GPU_LOG_INTERVAL),
            Some(3),
            "30 秒窗口到期后应输出汇总"
        );
    }

    #[test]
    fn two_minute_failure_simulation_follows_backoff() {
        let start = Instant::now();
        let mut now = start;
        let mut recovery = GpuRecovery::default();
        let mut attempts = Vec::new();
        let mut logs = 0;

        // 以 100ms 为事件循环步长模拟连续失败 2 分钟。
        while now.duration_since(start) < Duration::from_secs(120) {
            if recovery.can_attempt(now) {
                attempts.push(now.duration_since(start).as_secs());
                if recovery.record_failure(now).is_some() {
                    logs += 1;
                }
            }
            now += Duration::from_millis(100);
        }

        assert_eq!(attempts, vec![0, 1, 3, 7, 15, 31, 63]);
        assert!(logs <= 5, "2 分钟内日志应受限，实际写了 {logs} 条");
    }

    #[test]
    fn size_schedule_keeps_latest_target_after_settle() {
        let start = Instant::now();
        let settle = Duration::from_millis(250);
        let mut sizes = SizeSchedule::default();

        sizes.record((800, 600), start, settle);
        sizes.record((1024, 768), start + Duration::from_millis(100), settle);

        assert_eq!(sizes.pending_size(), Some((1024, 768)));
        assert_eq!(
            sizes.take_ready(start + Duration::from_millis(300)),
            None,
            "新的尺寸事件会重新计算稳定时间"
        );
        assert_eq!(
            sizes.take_ready(start + Duration::from_millis(350)),
            Some((1024, 768)),
            "稳定后只应用最后一个尺寸"
        );
        assert_eq!(sizes.pending_size(), None);
        assert_eq!(sizes.take_ready(start + Duration::from_secs(10)), None);
    }

    #[test]
    fn size_schedule_normalizes_zero_sizes() {
        let now = Instant::now();
        let mut sizes = SizeSchedule::default();
        sizes.record((0, 0), now, Duration::ZERO);
        assert_eq!(sizes.take_ready(now), Some((1, 1)));
    }

    #[test]
    fn rapid_resize_only_applies_last_size_after_settle() {
        let start = Instant::now();
        let settle = Duration::from_millis(250);
        let mut sizes = SizeSchedule::default();

        // 连续 5 个事件间隔 50ms，全部在稳定期内。
        for step in 0..5u64 {
            sizes.record(
                (800 + step as u32, 600 + step as u32),
                start + Duration::from_millis(step * 50),
                settle,
            );
        }
        assert_eq!(
            sizes.take_ready(start + Duration::from_millis(400)),
            None,
            "最后一个事件在 200ms，稳定期到 450ms"
        );
        assert_eq!(
            sizes.take_ready(start + Duration::from_millis(450)),
            Some((804, 604))
        );
        assert_eq!(sizes.pending_size(), None);
    }

    #[test]
    fn size_application_requires_visible_unminimized() {
        assert!(can_apply_size(false, true, false));
        assert!(!can_apply_size(true, true, false), "系统暂停时不能应用");
        assert!(!can_apply_size(false, false, false), "隐藏时不能应用");
        assert!(!can_apply_size(false, true, true), "最小化时不能应用");
    }

    #[test]
    fn system_pause_requires_all_reasons_cleared() {
        let now = Instant::now();
        let mut pause = PauseState::default();
        assert!(!pause.system_paused());

        pause.locked = true;
        pause.display_off = true;
        assert!(pause.system_paused());
        pause.locked = false;
        assert!(pause.system_paused(), "只解除一个原因不能提前恢复");
        pause.display_off = false;
        assert!(!pause.system_paused());

        // 手动暂停和免打扰不属于“系统暂停”，不阻止尺寸资源工作。
        pause.manual_until = Some(now + Duration::from_secs(60));
        pause.dnd = true;
        assert!(pause.is_paused(now));
        assert!(!pause.system_paused());
    }

    #[test]
    fn minimized_blocks_all_resource_entry_points() {
        assert!(resources_allowed(false, false));
        assert!(!resources_allowed(true, false), "系统暂停必须阻止资源");
        assert!(!resources_allowed(false, true), "最小化必须阻止资源");
        assert!(!can_apply_size(false, true, true));
    }

    #[test]
    fn minimized_waits_for_events_after_gpu_retry_expires() {
        let start = Instant::now();
        let mut recovery = GpuRecovery::default();
        recovery.record_failure(start);
        let now = start + Duration::from_secs(2);
        assert!(recovery.retry_at().unwrap() < now);

        // 即使重试期限已经过去，多次调度仍只等事件，不进入 WaitUntil(过去时间)。
        for seconds in [0, 1, 60, 120] {
            assert_eq!(
                render_pause_control_flow(false, true, now + Duration::from_secs(seconds)),
                Some(ControlFlow::Wait)
            );
        }

        // 非零尺寸恢复后放行正常调度，原来的故障次数与到期重试仍然有效。
        assert_eq!(render_pause_control_flow(false, false, now), None);
        assert!(recovery.can_attempt(now));
        assert_eq!(recovery.failures, 1);
    }

    #[test]
    fn minimizing_preserves_pending_gpu_backoff_and_system_pause_polling() {
        let now = Instant::now();
        let mut recovery = GpuRecovery::default();
        recovery.record_failure(now);
        let retry_at = recovery.retry_at();

        assert_eq!(
            render_pause_control_flow(false, true, now),
            Some(ControlFlow::Wait)
        );
        assert_eq!(render_pause_control_flow(false, false, now), None);
        assert_eq!(recovery.retry_at(), retry_at);
        assert!(!recovery.can_attempt(now));
        assert_eq!(
            render_pause_control_flow(true, true, now),
            Some(ControlFlow::WaitUntil(now + Duration::from_secs(1)))
        );
    }

    #[test]
    fn continuous_motion_requires_animated_kenburns_single() {
        assert!(continuous_motion_mode(
            MotionMode::Animated,
            true,
            DisplayLayout::Single
        ));
        assert!(
            !continuous_motion_mode(MotionMode::Animated, true, DisplayLayout::Wall),
            "海报墙停留期间不缩放，也不按 motion_fps 重绘"
        );
        assert!(!continuous_motion_mode(
            MotionMode::Animated,
            false,
            DisplayLayout::Single
        ));
        for layout in [DisplayLayout::Single, DisplayLayout::Wall] {
            for ken_burns in [true, false] {
                assert!(
                    !continuous_motion_mode(MotionMode::Static, ken_burns, layout),
                    "静止模式优先级最高"
                );
            }
        }
    }

    #[test]
    fn static_hold_draws_once_and_never_redraws() {
        // 静止帧已经画过：不重画（也就不会再按 motion_fps 唤醒）。
        assert!(!hold_redraw_needed(false, true));
        // 刚切到新帧还没画：画一次。
        assert!(hold_redraw_needed(false, false));
        // 逐帧动效每帧都要画。
        assert!(hold_redraw_needed(true, true));
        assert!(hold_redraw_needed(true, false));
    }
}
