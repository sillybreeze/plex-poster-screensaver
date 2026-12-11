//! 媒体获取与预取：按媒体库轮询、在线/离线回退、海报墙组帧。
//!
//! 这里不接触窗口、事件循环和 D3D 状态；`App` 只通过 `Source::next`
//! 和后台线程通道拿已经组合好的 `Slide`。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use image::RgbImage;

use crate::cache::Cache;
use crate::config::DisplayLayout;
use crate::layout::WALL_POSTERS;
use crate::logging::{log_info, log_warn};
use crate::plex::{Client, MediaItem, Section};
use crate::render::{self, Frame};
use crate::status::{self, Shared};

pub struct Slide {
    /// 单张布局 1 张；海报墙最多 6 张（少于 6 张时按可用数量组帧）。
    pub items: Vec<MediaItem>,
    pub frame: Frame,
}

impl Slide {
    pub fn size(&self) -> (u32, u32) {
        self.frame.size()
    }

    /// 托盘/日志里显示的标题；海报墙只列第一张并标明总数。
    pub fn title(&self) -> String {
        match self.items.as_slice() {
            [] => String::new(),
            [only] => only.title.clone(),
            [first, ..] => format!("{} 等 {} 张", first.title, self.items.len()),
        }
    }
}

const TASK_CANCELLED: &str = "预取任务已取消";

/// 海报墙取图方式：在线可下载补齐，离线只读缓存。
#[derive(Clone, Copy, PartialEq, Eq)]
enum WallLoadMode {
    Online,
    Cached,
}

/// 取消与提交共用的闸门。
///
/// 提交必须在锁内检查代次并执行；取消/换代也要拿同一把锁。这样“检查通过后、
/// 真正写缓存前”被取消的窗口就消失了：要么提交先完成（取消等它），要么取消先
/// 完成（提交看到代次已变，直接放弃）。
#[derive(Default)]
pub(crate) struct TaskGate {
    current: AtomicU64,
    commit: Mutex<()>,
}

impl TaskGate {
    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.commit
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// 使当前代次失效，并返回下一个可用代次。
    pub(crate) fn advance(&self) -> u64 {
        let _guard = self.lock();
        self.current.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn commit<T>(&self, generation: u64, f: impl FnOnce() -> T) -> Option<T> {
        let _guard = self.lock();
        if self.current.load(Ordering::Acquire) != generation {
            return None;
        }
        Some(f())
    }
}

/// 预取任务代次。只有当前代次且未被取消的任务才能提交缓存、状态和画面。
#[derive(Clone)]
pub(crate) struct TaskGuard {
    generation: u64,
    gate: Arc<TaskGate>,
    cancel: Arc<AtomicBool>,
}

impl TaskGuard {
    /// 工具命令/自检使用的常驻有效令牌。
    pub(crate) fn detached() -> Self {
        Self {
            generation: 0,
            gate: Arc::new(TaskGate::default()),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn new(generation: u64, gate: Arc<TaskGate>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            generation,
            gate,
            cancel,
        }
    }

    pub(crate) fn is_current(&self) -> bool {
        !self.cancel.load(Ordering::Relaxed)
            && self.gate.current.load(Ordering::Acquire) == self.generation
    }

    /// 在取消/换代锁内提交；取消发生后返回 None，闭包不会执行。
    fn commit<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        self.gate.commit(self.generation, f)
    }
}

/// 断网时每隔多久重试一次 Plex。
const RECONNECT_INTERVAL: Duration = Duration::from_secs(30);
/// 海报墙并发拉取与解码的最大工作线程数，避免冷缓存时串行等待多个 RTT。
const WALL_FETCH_WORKERS: usize = 4;

struct WallTask {
    index: usize,
    item: MediaItem,
    cached_path: Option<PathBuf>,
}

struct WallLoaded {
    index: usize,
    item: MediaItem,
    image: RgbImage,
    fetched_data: Option<Vec<u8>>,
    discard_path: Option<PathBuf>,
}

struct WallFailed {
    index: usize,
    item: MediaItem,
    error: String,
    discard_path: Option<PathBuf>,
}

fn download_and_decode(
    client: &Client,
    item: &MediaItem,
    size: (u32, u32),
    guard: &TaskGuard,
) -> Result<(RgbImage, Vec<u8>), String> {
    if !guard.is_current() {
        return Err(TASK_CANCELLED.to_string());
    }
    let data = client.fetch_cover(item, size.0, size.1)?;
    if !guard.is_current() {
        return Err(TASK_CANCELLED.to_string());
    }
    if data.is_empty() {
        return Err(format!("封面内容为空: {}", item.title));
    }
    let img = render::decode(&data)?;
    if !guard.is_current() {
        return Err(TASK_CANCELLED.to_string());
    }
    Ok((img, data))
}

fn execute_wall_task(
    task: WallTask,
    mode: WallLoadMode,
    client: &Client,
    size: (u32, u32),
    guard: &TaskGuard,
) -> Result<WallLoaded, Box<WallFailed>> {
    let fail = |index, item, error, discard_path| {
        Err(Box::new(WallFailed {
            index,
            item,
            error,
            discard_path,
        }))
    };
    let WallTask {
        index,
        item,
        cached_path,
    } = task;
    if !guard.is_current() {
        return fail(index, item, TASK_CANCELLED.to_string(), None);
    }

    let mut discard_path = None;
    if let Some(path) = cached_path {
        match render::decode_file(&path) {
            Ok(image) => {
                return Ok(WallLoaded {
                    index,
                    item,
                    image,
                    fetched_data: None,
                    discard_path: None,
                });
            }
            Err(err) => {
                if !guard.is_current() {
                    return fail(index, item, TASK_CANCELLED.to_string(), None);
                }
                if mode == WallLoadMode::Cached {
                    return fail(index, item, err, Some(path));
                }
                log_warn!("缓存损坏，删除后重新下载: {err}");
                discard_path = Some(path);
            }
        }
    } else if mode == WallLoadMode::Cached {
        let missing = format!("缓存文件不存在: {}", item.title);
        return fail(index, item, missing, None);
    }

    match download_and_decode(client, &item, size, guard) {
        Ok((image, data)) => Ok(WallLoaded {
            index,
            item,
            image,
            fetched_data: Some(data),
            discard_path,
        }),
        Err(error) => fail(index, item, error, discard_path),
    }
}

/// 按库轮询、分批补货，尽量不连续出现同一张；断网时退到本地索引播放。
pub struct Source {
    client: Client,
    cache: Cache,
    sections: Vec<Section>,
    size: (u32, u32),
    buffers: HashMap<String, VecDeque<MediaItem>>,
    recent: VecDeque<String>,
    rr: usize,
    batch: usize,
    offline: VecDeque<MediaItem>,
    online: bool,
    next_reconnect: Instant,
    /// 用户配置的媒体库筛选；重连时仍然要按它选，不能把没选的库也播出来。
    wanted: Vec<String>,
    /// 单张或海报墙；决定每次取一张图还是一组图。
    layout: DisplayLayout,
    status: Shared,
    guard: TaskGuard,
    /// 屏保未激活时为 `false`：禁止一切网络访问，只用本地缓存预热。
    network_allowed: Arc<AtomicBool>,
    /// 缓存优先策略下允许「探索」下载新封面的百分比（0–100），默认 10。
    explore_percent: u8,
    /// 轻量随机数状态（xorshift64），只用于探索比例，不追求可复现。
    rng: u64,
}

impl Source {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        client: Client,
        cache: Cache,
        sections: Vec<Section>,
        size: (u32, u32),
        wanted: Vec<String>,
        status: Shared,
        layout: DisplayLayout,
    ) -> Self {
        Self::with_guard(
            client,
            cache,
            sections,
            size,
            wanted,
            status,
            layout,
            TaskGuard::detached(),
            Arc::new(AtomicBool::new(true)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_guard(
        client: Client,
        cache: Cache,
        sections: Vec<Section>,
        size: (u32, u32),
        wanted: Vec<String>,
        status: Shared,
        layout: DisplayLayout,
        guard: TaskGuard,
        network_allowed: Arc<AtomicBool>,
    ) -> Self {
        let buffers = sections
            .iter()
            .map(|s| (s.key.clone(), VecDeque::new()))
            .collect();
        let online = !sections.is_empty();
        let now = Instant::now();
        let mut source = Self {
            client,
            cache,
            sections,
            size,
            buffers,
            recent: VecDeque::new(),
            rr: 0,
            batch: 40,
            offline: VecDeque::new(),
            online,
            // 启动时已经试过一次连接；离线就先放缓存，30 秒后再重连。
            next_reconnect: if online {
                now
            } else {
                now + RECONNECT_INTERVAL
            },
            wanted,
            layout,
            status,
            guard,
            network_allowed,
            explore_percent: 10,
            rng: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos() as u64)
                .unwrap_or(0x9e37_79b9_7f4a_7c15)
                | 1,
        };
        source.commit_status(|current| {
            current.online = online;
            if online {
                current.last_error.clear();
            }
        });
        source.reload_offline();
        source
    }

    fn ensure_current(&self) -> Result<(), String> {
        if self.guard.is_current() {
            Ok(())
        } else {
            Err(TASK_CANCELLED.to_string())
        }
    }

    fn commit_status(&self, f: impl FnOnce(&mut status::Status)) {
        self.guard.commit(|| status::update(&self.status, f));
    }

    /// 在取消/换代锁内提交缓存变更；过期任务不会执行闭包。
    fn commit_cache<T>(&mut self, f: impl FnOnce(&mut Cache) -> T) -> Option<T> {
        let guard = self.guard.clone();
        guard.commit(|| f(&mut self.cache))
    }

    fn refill(&mut self, section: &Section) -> Result<usize, String> {
        let items = self.client.random_items(section, self.batch)?;
        let count = items.len();
        if let Some(buf) = self.buffers.get_mut(&section.key) {
            buf.extend(items);
        }
        Ok(count)
    }

    /// 从磁盘索引重新装填离线队列，并打乱顺序，避免每次都是同样几张。
    fn reload_offline(&mut self) {
        let mut items = self.cache.offline_items(&self.wanted);
        shuffle(&mut items);
        self.offline = items.into();
    }

    fn go_offline(&mut self) {
        if !self.guard.is_current() {
            return;
        }
        if self.online {
            log_warn!("Plex 暂时取不到图，改用本地缓存离线播放");
        }
        self.online = false;
        self.next_reconnect = Instant::now() + RECONNECT_INTERVAL;
        self.commit_status(|current| {
            current.online = false;
            if current.last_error.is_empty() {
                current.last_error = "Plex 连接不可用，使用本地缓存".to_string();
            }
        });
        self.reload_offline();
    }

    fn try_reconnect(&mut self, now: Instant) {
        self.next_reconnect = now + RECONNECT_INTERVAL;
        let sections = match self.client.sections() {
            Ok(sections) => sections,
            Err(err) => {
                if self.guard.is_current() {
                    log_warn!("重连 Plex 失败: {err}");
                    self.commit_status(|current| {
                        current.last_error = format!("重连 Plex 失败: {err}");
                    });
                }
                return;
            }
        };
        // 网络请求期间可能已被取消：过期任务不得写索引或改状态。
        if !self.guard.is_current() {
            return;
        }
        if sections.is_empty() {
            return;
        }
        // 记下完整的库列表，离线时才能把 --library 的编号解析回库。
        // 与取消在同一闸门内提交，避免取消后旧任务仍写 sections。
        if self
            .commit_cache(|cache| cache.remember_sections(&sections))
            .is_none()
        {
            return;
        }
        // 重连后仍按 --library/config.libraries 过滤，不能把用户没选的库也播出来。
        let chosen = crate::plex::filter_sections(&sections, &self.wanted);
        if chosen.is_empty() {
            log_warn!("Plex 已恢复，但配置的媒体库一个都没匹配到");
            return;
        }
        log_info!("已重新连接 Plex：{} 个媒体库", chosen.len());
        self.sections = chosen;
        self.buffers = self
            .sections
            .iter()
            .map(|s| (s.key.clone(), VecDeque::new()))
            .collect();
        self.rr = 0;
        self.online = true;
        self.commit_status(|current| {
            current.online = true;
            current.last_error.clear();
        });
    }

    fn remember(&mut self, key: &str) {
        self.recent.push_back(key.to_string());
        if self.recent.len() > 12 {
            self.recent.pop_front();
        }
    }

    fn finish(&mut self, items: Vec<MediaItem>, frame: Frame) -> Slide {
        for item in &items {
            self.remember(&item.rating_key);
        }
        Slide { items, frame }
    }

    /// 在线取一张。只有连续多次取图失败才切离线，单个坏条目不至于让整个屏保定格。
    fn online_next(&mut self) -> Result<Option<Slide>, String> {
        self.ensure_current()?;
        if self.sections.is_empty() {
            self.go_offline();
            return Ok(None);
        }

        let mut errors = 0;
        let mut empty_rounds = 0;
        for attempt in 0..300 {
            self.ensure_current()?;
            let section = self.sections[self.rr % self.sections.len()].clone();
            self.rr = self.rr.wrapping_add(1);
            let key = section.key.clone();

            let empty = self.buffers.get(&key).map(|b| b.is_empty()).unwrap_or(true);
            if empty {
                match self.refill(&section) {
                    Ok(0) => {
                        // 这个库是空的；所有库都空就别再刷请求了。
                        empty_rounds += 1;
                        if empty_rounds >= self.sections.len() {
                            log_warn!("Plex 媒体库里没有条目，改用本地缓存");
                            self.go_offline();
                            return Ok(None);
                        }
                        continue;
                    }
                    Ok(_) => empty_rounds = 0,
                    Err(err) => {
                        if !self.guard.is_current() {
                            return Err(TASK_CANCELLED.to_string());
                        }
                        log_warn!("补充取图列表失败: {err}");
                        self.commit_status(|current| {
                            current.last_error = format!("补充取图列表失败: {err}");
                        });
                        self.go_offline();
                        return Ok(None);
                    }
                }
            }

            // 这一批里如果已经没有「最近没放过」的条目，就直接允许重复。
            // 小库否则会为了一张图反复请求随机列表。
            let has_fresh = self
                .buffers
                .get(&key)
                .map(|b| b.iter().any(|i| !self.recent.contains(&i.rating_key)))
                .unwrap_or(false);

            let Some(item) = self.buffers.get_mut(&key).and_then(|b| b.pop_front()) else {
                continue;
            };

            if has_fresh && self.recent.contains(&item.rating_key) && attempt < 60 {
                continue;
            }

            match self.single_frame_for(&item) {
                Ok(frame) => {
                    self.ensure_current()?;
                    return Ok(Some(self.finish(vec![item], frame)));
                }
                Err(err) => {
                    if !self.guard.is_current() {
                        return Err(TASK_CANCELLED.to_string());
                    }
                    log_warn!("取图失败 {}: {err}", item.title);
                    self.commit_status(|current| {
                        current.last_error = format!("取图失败: {err}");
                    });
                    errors += 1;
                    if errors >= 3 {
                        self.go_offline();
                        return Ok(None);
                    }
                }
            }
        }
        Ok(None)
    }

    /// 在线路径：缓存命中直接解码；命中坏缓存则删掉重下；没有缓存则下载。
    fn image_for(&mut self, item: &MediaItem) -> Result<RgbImage, String> {
        self.ensure_current()?;
        if let Some(path) = self.cache.get(item) {
            match render::decode_file(&path) {
                Ok(img) => {
                    self.ensure_current()?;
                    let _ = self.commit_cache(|cache| cache.remember(item));
                    return Ok(img);
                }
                Err(err) => {
                    if !self.guard.is_current() {
                        return Err(TASK_CANCELLED.to_string());
                    }
                    log_warn!("缓存损坏，删除后重新下载: {err}");
                    let _ = self.commit_cache(|cache| cache.discard(&path));
                }
            }
        }

        let data = self.client.fetch_cover(item, self.size.0, self.size.1)?;
        // 下载完先看任务是否还属于当前代次，过期任务不再解码/落盘。
        self.ensure_current()?;
        if data.is_empty() {
            return Err(format!("封面内容为空: {}", item.title));
        }
        // 先确认能解码再落盘，避免把坏内容存成 .jpg 后一直命中坏缓存。
        let img = render::decode(&data)?;
        // 解码后、提交缓存前再检查一次，避免旧任务把结果写进正式索引。
        self.ensure_current()?;
        if self
            .commit_cache(|cache| cache.store(item, &data))
            .is_none()
        {
            return Err(TASK_CANCELLED.to_string());
        }
        Ok(img)
    }

    /// 离线路径：只读缓存，绝不访问网络。
    fn cached_image(&mut self, item: &MediaItem) -> Result<RgbImage, String> {
        self.ensure_current()?;
        let path = self
            .cache
            .get(item)
            .ok_or_else(|| format!("缓存文件不存在: {}", item.title))?;
        match render::decode_file(&path) {
            Ok(img) => {
                self.ensure_current()?;
                let _ = self.commit_cache(|cache| cache.remember(item));
                Ok(img)
            }
            Err(err) => {
                if !self.guard.is_current() {
                    return Err(TASK_CANCELLED.to_string());
                }
                let _ = self.commit_cache(|cache| cache.discard(&path));
                Err(err)
            }
        }
    }

    fn single_frame_for(&mut self, item: &MediaItem) -> Result<Frame, String> {
        let img = self.image_for(item)?;
        Ok(Frame::Single(render::compose_single(
            img,
            self.size.0,
            self.size.1,
        )))
    }

    fn cached_single_frame(&mut self, item: &MediaItem) -> Result<Frame, String> {
        let img = self.cached_image(item)?;
        Ok(Frame::Single(render::compose_single(
            img,
            self.size.0,
            self.size.1,
        )))
    }

    fn offline_next(&mut self) -> Result<Slide, String> {
        self.ensure_current()?;
        if self.offline.is_empty() {
            self.reload_offline();
        }
        let count = self.offline.len();
        for _ in 0..count {
            self.ensure_current()?;
            let Some(item) = self.offline.pop_front() else {
                break;
            };
            match self.cached_single_frame(&item) {
                Ok(frame) => {
                    self.ensure_current()?;
                    return Ok(self.finish(vec![item], frame));
                }
                Err(err) => {
                    if !self.guard.is_current() {
                        return Err(TASK_CANCELLED.to_string());
                    }
                    log_warn!("离线缓存不可用 {}: {err}", item.title);
                }
            }
        }
        let message = "无法连接 Plex，本地缓存也没有可用封面".to_string();
        self.commit_status(|current| {
            current.last_error = message.clone();
        });
        Err(message)
    }

    /// 从在线缓冲区里凑一组不重复的条目；网络失败或库存不足时返回已凑到的部分。
    fn online_wall_items(&mut self) -> Vec<MediaItem> {
        if self.sections.is_empty() {
            return Vec::new();
        }
        let mut picked: Vec<MediaItem> = Vec::with_capacity(WALL_POSTERS);
        let mut empty_rounds = 0usize;
        let mut attempts = 0usize;
        while picked.len() < WALL_POSTERS && attempts < 300 {
            attempts += 1;
            if !self.guard.is_current() {
                break;
            }
            let section = self.sections[self.rr % self.sections.len()].clone();
            self.rr = self.rr.wrapping_add(1);
            let key = section.key.clone();

            let empty = self.buffers.get(&key).map(|b| b.is_empty()).unwrap_or(true);
            if empty {
                match self.refill(&section) {
                    Ok(0) => {
                        empty_rounds += 1;
                        if empty_rounds >= self.sections.len() {
                            log_warn!("Plex 媒体库里没有条目，改用本地缓存");
                            self.go_offline();
                            break;
                        }
                        continue;
                    }
                    Ok(_) => empty_rounds = 0,
                    Err(err) => {
                        if !self.guard.is_current() {
                            break;
                        }
                        log_warn!("补充取图列表失败: {err}");
                        self.commit_status(|current| {
                            current.last_error = format!("补充取图列表失败: {err}");
                        });
                        self.go_offline();
                        break;
                    }
                }
            }

            let Some(item) = self.buffers.get_mut(&key).and_then(|b| b.pop_front()) else {
                continue;
            };
            // 同一面墙里不出现重复海报。
            if picked
                .iter()
                .any(|picked| picked.rating_key == item.rating_key)
            {
                continue;
            }
            // 优先避开最近放过的条目；小库或试得够多时允许重复，保证墙面有内容。
            if self.recent.contains(&item.rating_key) && attempts < 120 {
                continue;
            }
            picked.push(item);
        }
        picked
    }

    /// 取离线缓存候选，最多 `want` 张，跳过已加载的条目。
    ///
    /// 在线取图中途失败或数量不足时用它在不重复的前提下补齐墙面。
    pub(crate) fn take_offline_items(&mut self, want: usize, exclude: &[String]) -> Vec<MediaItem> {
        if want == 0 {
            return Vec::new();
        }
        if self.offline.is_empty() {
            self.reload_offline();
        }
        let mut picked: Vec<MediaItem> = Vec::with_capacity(want);
        let available = self.offline.len();
        for _ in 0..available {
            if picked.len() >= want {
                break;
            }
            let Some(item) = self.offline.pop_front() else {
                break;
            };
            if exclude.iter().any(|key| key == &item.rating_key) {
                continue;
            }
            if picked
                .iter()
                .any(|picked| picked.rating_key == item.rating_key)
            {
                continue;
            }
            picked.push(item);
        }
        picked
    }

    /// 并发拉取/解码一组海报；单张失败只记录并跳过，保留已经成功缓存/下载的海报。
    ///
    /// 本地缓存查找与结果提交仍在调用线程通过 `TaskGate` 串行执行，避免多线程写索引竞争；
    /// 磁盘解码与 HTTP 下载放在有界工作池里并发完成。
    fn load_wall_images(
        &mut self,
        items: Vec<MediaItem>,
        mode: WallLoadMode,
        loaded: &mut Vec<(MediaItem, RgbImage)>,
    ) -> usize {
        if loaded.len() >= WALL_POSTERS || !self.guard.is_current() {
            return 0;
        }
        let capacity = WALL_POSTERS - loaded.len();
        let mut tasks = Vec::with_capacity(capacity);
        let mut queued_keys: Vec<String> = Vec::with_capacity(capacity);
        for item in items {
            if tasks.len() >= capacity || !self.guard.is_current() {
                break;
            }
            if loaded
                .iter()
                .any(|(picked, _)| picked.rating_key == item.rating_key)
                || queued_keys.iter().any(|key| key == &item.rating_key)
            {
                continue;
            }
            let cached_path = self.cache.get(&item);
            queued_keys.push(item.rating_key.clone());
            tasks.push(WallTask {
                index: tasks.len(),
                item,
                cached_path,
            });
        }
        if tasks.is_empty() || !self.guard.is_current() {
            return 0;
        }

        let client = &self.client;
        let size = self.size;
        let guard = &self.guard;
        let mut outcomes: Vec<Result<WallLoaded, Box<WallFailed>>> = if tasks.len() == 1 {
            let task = tasks.pop().unwrap();
            vec![execute_wall_task(task, mode, client, size, guard)]
        } else {
            let worker_count = tasks.len().min(WALL_FETCH_WORKERS);
            let queue = Mutex::new(VecDeque::from(tasks));
            let results = Mutex::new(Vec::with_capacity(capacity));
            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    scope.spawn(|| loop {
                        let next = {
                            let mut q = queue.lock().unwrap_or_else(|p| p.into_inner());
                            q.pop_front()
                        };
                        let Some(task) = next else {
                            break;
                        };
                        let outcome = execute_wall_task(task, mode, client, size, guard);
                        results
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push(outcome);
                    });
                }
            });
            results.into_inner().unwrap_or_else(|p| p.into_inner())
        };

        if !self.guard.is_current() {
            return 0;
        }
        outcomes.sort_by_key(|res| match res {
            Ok(ok) => ok.index,
            Err(err) => err.index,
        });

        let mut errors = 0usize;
        for outcome in outcomes {
            if !self.guard.is_current() {
                return errors;
            }
            match outcome {
                Ok(entry) => {
                    if let Some(path) = entry.discard_path {
                        let _ = self.commit_cache(|cache| cache.discard(&path));
                    }
                    if loaded.len() >= WALL_POSTERS {
                        continue;
                    }
                    if let Some(data) = entry.fetched_data {
                        if self
                            .commit_cache(|cache| cache.store(&entry.item, &data))
                            .is_none()
                        {
                            return errors;
                        }
                    } else {
                        let _ = self.commit_cache(|cache| cache.remember(&entry.item));
                    }
                    loaded.push((entry.item, entry.image));
                }
                Err(failed) => {
                    if let Some(path) = failed.discard_path {
                        let _ = self.commit_cache(|cache| cache.discard(&path));
                    }
                    if !self.guard.is_current() {
                        return errors;
                    }
                    log_warn!("海报墙取图失败 {}: {}", failed.item.title, failed.error);
                    errors += 1;
                }
            }
        }
        errors
    }

    /// 用已加载的一组海报组帧；1 张时退回单张布局，0 张由调用方报错。
    fn compose_wall_slide(&mut self, loaded: Vec<(MediaItem, RgbImage)>) -> Result<Slide, String> {
        let items: Vec<MediaItem> = loaded.iter().map(|(item, _)| item.clone()).collect();
        let images: Vec<RgbImage> = loaded.into_iter().map(|(_, img)| img).collect();
        self.ensure_current()?;
        let frame = render::compose_wall_frame(images, self.size.0, self.size.1)?;
        if let Frame::Wall(wall) = &frame {
            log_info!("海报墙组帧完成：{} 张海报", wall.cards);
        }
        self.ensure_current()?;
        Ok(self.finish(items, frame))
    }

    fn wall_next(&mut self, network: bool) -> Result<Slide, String> {
        let mut loaded: Vec<(MediaItem, RgbImage)> = Vec::with_capacity(WALL_POSTERS);
        let mut errors = 0usize;

        // 缓存优先：屏保未激活或这一轮抽到缓存优先时，不碰网络，先用本地缓存拼墙。
        let want_online = self.online && !self.prefer_cache(network);
        if want_online {
            let candidates = self.online_wall_items();
            // 取列表过程中可能已经切到离线：已选中的条目仍然保留，
            // 但不再为未缓存的封面等待网络超时；能命中缓存的继续组帧。
            let mode = if self.online {
                WallLoadMode::Online
            } else {
                WallLoadMode::Cached
            };
            errors += self.load_wall_images(candidates, mode, &mut loaded);
            // 取消时不要再消费离线队列。
            self.ensure_current()?;
        }

        // 在线候选不足或部分取图失败时，用离线缓存补齐，
        // 避免“刚选中的条目尚未缓存”导致整组组帧失败。
        if loaded.len() < WALL_POSTERS {
            let exclude: Vec<String> = loaded
                .iter()
                .map(|(item, _)| item.rating_key.clone())
                .collect();
            let offline = self.take_offline_items(WALL_POSTERS - loaded.len(), &exclude);
            errors += self.load_wall_images(offline, WallLoadMode::Cached, &mut loaded);
        }

        // 本地凑不出墙面（新装/刚清空缓存），或激活后探索模式下墙面不足 2 张时，退回在线补一组。
        let need_fallback =
            loaded.is_empty() || (network && self.explore_percent > 0 && loaded.len() < 2);
        if need_fallback && self.online && !want_online {
            let candidates = self.online_wall_items();
            let mode = if self.online {
                WallLoadMode::Online
            } else {
                WallLoadMode::Cached
            };
            errors += self.load_wall_images(candidates, mode, &mut loaded);
            self.ensure_current()?;
        }

        self.ensure_current()?;
        if loaded.is_empty() {
            let message = if self.online {
                "Plex 暂时没有可用的海报，本地也没有可用缓存".to_string()
            } else {
                "无法连接 Plex，本地缓存也没有可用封面".to_string()
            };
            self.commit_status(|current| {
                current.last_error = message.clone();
            });
            return Err(message);
        }
        if errors > 0 {
            log_warn!(
                "海报墙有 {errors} 张取图失败，用剩余 {} 张继续组帧",
                loaded.len()
            );
        }

        let slide = self.compose_wall_slide(loaded)?;
        let online = self.online;
        self.commit_status(|current| {
            current.online = online;
            current.last_error.clear();
        });
        Ok(slide)
    }

    /// 轻量随机数（xorshift64）；只用于「探索」比例，不需要可复现。
    fn next_rand(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    /// 本地缓存里是否还有可用条目（池空时按索引重载一次）。
    fn has_cached_items(&mut self) -> bool {
        if self.offline.is_empty() {
            self.reload_offline();
        }
        !self.offline.is_empty()
    }

    /// 这一张是否只读缓存（`true` 表示不发任何网络请求）。
    ///
    /// - 缓存为空时必须允许在线取图，避免常驻模式下出现「没图就不显示、不显示就不联网」的死锁。
    /// - 屏保未激活或探索比例为 0：有缓存时一律只读缓存，绝不触网。
    /// - 激活后：留出 `explore_percent` 的比例去下载新封面，其余直接用缓存。
    fn prefer_cache(&mut self, network: bool) -> bool {
        if !self.has_cached_items() {
            return false;
        }
        if !network || self.explore_percent == 0 {
            return true;
        }
        if self.explore_percent >= 100 {
            return false;
        }
        (self.next_rand() % 100) >= u64::from(self.explore_percent)
    }

    fn take_cached_slide(&mut self, skip_recent: bool) -> Result<Option<Slide>, String> {
        let count = self.offline.len();
        for _ in 0..count {
            self.ensure_current()?;
            let Some(item) = self.offline.pop_front() else {
                break;
            };
            // 同一次会话里优先避开最近放过的；整池都刚放过时允许重复。
            if skip_recent && self.recent.contains(&item.rating_key) {
                self.offline.push_back(item);
                continue;
            }
            match self.cached_single_frame(&item) {
                Ok(frame) => {
                    self.ensure_current()?;
                    return Ok(Some(self.finish(vec![item], frame)));
                }
                Err(err) => {
                    if !self.guard.is_current() {
                        return Err(TASK_CANCELLED.to_string());
                    }
                    log_warn!("缓存不可用 {}: {err}", item.title);
                }
            }
        }
        Ok(None)
    }

    /// 缓存优先路径：只从本地缓存出图，绝不访问网络。
    ///
    /// 队列尾端全是最近放过的条目时先重载一次队列再试；如果整池都刚放过（例如小缓存），
    /// 则放宽去重直接允许重复，避免穿透到在线下载。返回 `None` 仅表示本地没有可用内容。
    fn cached_next(&mut self) -> Result<Option<Slide>, String> {
        self.ensure_current()?;
        let mut reloaded = false;
        if self.offline.is_empty() {
            self.reload_offline();
            reloaded = true;
        }
        loop {
            if let Some(slide) = self.take_cached_slide(true)? {
                return Ok(Some(slide));
            }
            if reloaded {
                break;
            }
            self.reload_offline();
            reloaded = true;
        }
        self.take_cached_slide(false)
    }

    /// 结束前把缓存索引落盘（自检/快照这类一次性命令退出时用）。
    pub fn flush_cache(&self) {
        self.cache.flush_index();
    }

    pub fn next(&mut self) -> Result<Slide, String> {
        self.ensure_current()?;
        let now = Instant::now();
        self.cache.maintain_if_due();
        // 索引改动按间隔落盘，避免每张新封面都整体重写 index.json。
        self.cache.flush_index_if_due();
        let network = self.network_allowed.load(Ordering::Relaxed);
        let needs_bootstrap = !self.has_cached_items();
        // 屏保未激活且已有缓存时保持零网络；缓存为空时必须允许重连以便首图预热。
        if !self.online && (network || needs_bootstrap) && now >= self.next_reconnect {
            self.try_reconnect(now);
        }
        if self.layout == DisplayLayout::Wall {
            return self.wall_next(network);
        }
        // 缓存优先：屏保未激活时零网络，激活后也只按比例探索新封面。
        if self.online && self.prefer_cache(network) {
            if let Some(slide) = self.cached_next()? {
                self.commit_status(|current| {
                    current.online = true;
                    current.last_error.clear();
                });
                return Ok(slide);
            }
        }
        // 只有允许联网、或本地已无任何可用缓存（首图预热 / 缓存全损）时才走在线取图。
        let allow_online = network || !self.has_cached_items();
        if self.online && allow_online {
            match self.online_next() {
                Ok(Some(slide)) => {
                    self.commit_status(|current| {
                        current.online = true;
                        current.last_error.clear();
                    });
                    return Ok(slide);
                }
                Ok(None) => {}
                Err(err) => {
                    if !self.guard.is_current() {
                        return Err(TASK_CANCELLED.to_string());
                    }
                    log_warn!("在线取图失败: {err}");
                    self.commit_status(|current| {
                        current.last_error = err.clone();
                    });
                    self.go_offline();
                }
            }
        }
        self.offline_next()
    }
}

/// 无 rand 依赖的 Fisher-Yates；只用于打乱本地缓存播放顺序。
fn shuffle(items: &mut [MediaItem]) {
    let mut state = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    for i in (1..items.len()).rev() {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let j = ((state >> 33) as usize) % (i + 1);
        items.swap(i, j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::thread;

    use crate::config::Config;

    #[test]
    fn task_guard_rejects_stale_generation() {
        let gate = Arc::new(TaskGate::default());
        let cancel = Arc::new(AtomicBool::new(false));

        let generation = gate.advance();
        let guard = TaskGuard::new(generation, gate.clone(), cancel.clone());
        assert!(guard.is_current());

        let next_generation = gate.advance();
        assert!(!guard.is_current(), "旧代次必须失效");

        let current_guard = TaskGuard::new(next_generation, gate.clone(), cancel.clone());
        assert!(current_guard.is_current());
        cancel.store(true, Ordering::Relaxed);
        assert!(!current_guard.is_current(), "取消标志也必须生效");

        assert!(TaskGuard::detached().is_current());
    }

    #[test]
    fn task_gate_serializes_cancel_with_inflight_commit() {
        let gate = Arc::new(TaskGate::default());
        let generation = gate.advance();
        let cancel = Arc::new(AtomicBool::new(false));
        let guard = TaskGuard::new(generation, gate.clone(), cancel);

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let committed = Arc::new(AtomicBool::new(false));

        let worker = {
            let guard = guard.clone();
            let committed = committed.clone();
            thread::spawn(move || {
                let result = guard.commit(|| {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    committed.store(true, Ordering::SeqCst);
                });
                assert!(result.is_some(), "在取消前开始的提交应完成");
            })
        };

        started_rx.recv().unwrap();
        let gate_for_cancel = gate.clone();
        let canceller = thread::spawn(move || {
            gate_for_cancel.advance();
        });

        // 提交闭包仍持有闸门锁，取消必须等它完成。
        thread::sleep(Duration::from_millis(50));
        assert!(!committed.load(Ordering::SeqCst));

        release_tx.send(()).unwrap();
        worker.join().unwrap();
        canceller.join().unwrap();
        assert!(committed.load(Ordering::SeqCst));

        assert!(
            guard.commit(|| ()).is_none(),
            "取消完成后旧任务不能再提交缓存/状态"
        );
    }

    fn media(key: &str, title: &str) -> MediaItem {
        MediaItem {
            rating_key: key.to_string(),
            title: title.to_string(),
            thumb: String::new(),
            section_key: String::new(),
            section_title: String::new(),
        }
    }

    fn wall_frame(cards: usize) -> Frame {
        Frame::Wall(crate::render::WallComposition {
            canvas: vec![0; 4],
            width: 2,
            height: 2,
            cards,
        })
    }

    #[test]
    fn slide_title_summarizes_wall_content() {
        let single = Slide {
            items: vec![media("1", "阿凡达")],
            frame: wall_frame(1),
        };
        assert_eq!(single.title(), "阿凡达");

        let wall = Slide {
            items: vec![
                media("1", "阿凡达"),
                media("2", "盗梦空间"),
                media("3", "星际穿越"),
            ],
            frame: wall_frame(3),
        };
        assert_eq!(wall.title(), "阿凡达 等 3 张");

        let empty = Slide {
            items: Vec::new(),
            frame: wall_frame(0),
        };
        assert_eq!(empty.title(), "");
    }

    fn wall_scratch_dir(tag: &str) -> PathBuf {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("wall-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 生成一张可解码的小 PNG，返回字节；临时源文件不留在缓存目录里。
    fn png_bytes(dir: &std::path::Path, tag: &str, rgb: [u8; 3]) -> Vec<u8> {
        let path = dir.join(format!("{tag}.png"));
        let img = RgbImage::from_pixel(40, 60, image::Rgb(rgb));
        image::save_buffer(&path, img.as_raw(), 40, 60, image::ColorType::Rgb8).unwrap();
        let data = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        data
    }

    fn wall_source(cache: Cache, size: (u32, u32)) -> Source {
        Source::new(
            Client::new(&Config::default()),
            cache,
            Vec::new(),
            size,
            Vec::new(),
            status::new(),
            DisplayLayout::Wall,
        )
    }

    fn seed_wall_cache(dir: &std::path::Path, colors: &[[u8; 3]]) -> Cache {
        let mut cache = Cache::open(dir, 30, crate::config::Naming::Title).unwrap();
        for (index, rgb) in colors.iter().enumerate() {
            let item = media(&format!("W{index}"), &format!("Wall {index}"));
            let data = png_bytes(dir, &format!("src{index}"), *rgb);
            cache.store(&item, &data).unwrap();
        }
        cache
    }

    #[test]
    fn wall_falls_back_to_offline_cache_when_plex_is_gone() {
        let dir = wall_scratch_dir("offline");
        let cache = seed_wall_cache(&dir, &[[200, 40, 40], [40, 200, 40], [40, 40, 200]]);
        let mut source = wall_source(cache, (320, 180));

        let slide = source.next().expect("离线缓存应能组帧");
        assert_eq!(slide.items.len(), 3, "应使用全部 3 张离线缓存");
        match &slide.frame {
            Frame::Wall(wall) => {
                assert_eq!(wall.cards, 3);
                assert_eq!((wall.width, wall.height), (320, 180));
            }
            Frame::Single(_) => panic!("3 张应走海报墙"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wall_skips_corrupt_cache_and_keeps_remaining_posters() {
        let dir = wall_scratch_dir("corrupt");
        let mut cache = seed_wall_cache(&dir, &[[200, 40, 40], [40, 200, 40]]);
        // 损坏文件仍然在索引里，但解码失败时应被跳过，而不是拖垮整组。
        cache
            .store(&media("W2", "Broken"), b"not a real image")
            .unwrap();
        let mut source = wall_source(cache, (320, 180));

        let slide = source.next().expect("坏缓存不应阻断整面墙");
        assert_eq!(slide.items.len(), 2);
        assert!(slide.items.iter().all(|item| item.rating_key != "W2"));
        match &slide.frame {
            Frame::Wall(wall) => assert_eq!(wall.cards, 2),
            Frame::Single(_) => panic!("2 张应走海报墙"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_backfill_skips_items_already_loaded() {
        let dir = wall_scratch_dir("exclude");
        let cache = seed_wall_cache(
            &dir,
            &[[200, 40, 40], [40, 200, 40], [40, 40, 200], [200, 200, 40]],
        );
        let mut source = wall_source(cache, (320, 180));

        let picked = source.take_offline_items(3, &["W0".to_string()]);
        assert_eq!(picked.len(), 3);
        assert!(
            picked.iter().all(|item| item.rating_key != "W0"),
            "已加载的条目不能重复补进海报墙"
        );
        let mut keys: Vec<_> = picked.iter().map(|item| item.rating_key.clone()).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), 3, "补位候选不能有重复");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 构造一个本地 HTTP 桩服务器，验证海报墙确实并发下载，且单张失败不拖垮整面墙。
    fn spawn_mock_plex(
        png: Vec<u8>,
        fail_key: Option<&'static str>,
        delay: Duration,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
        // 累计收到的 HTTP 请求数，用来断言「没有联网」
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));

        let active_srv = active.clone();
        let peak_srv = peak.clone();
        let stop_srv = stop.clone();
        let requests_srv = requests.clone();
        let handle = thread::spawn(move || {
            let mut handlers = Vec::new();
            while !stop_srv.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        requests_srv.fetch_add(1, Ordering::SeqCst);
                        let png = png.clone();
                        let active = active_srv.clone();
                        let peak = peak_srv.clone();
                        handlers.push(thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let mut buf = [0u8; 2048];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let line = req.lines().next().unwrap_or("");
                            let path = line.split_whitespace().nth(1).unwrap_or("");
                            if path.contains("/library/sections/") {
                                let xml = r#"<MediaContainer size="4">
                                    <Video ratingKey="M1" title="One" thumb="/thumb/M1"/>
                                    <Video ratingKey="M2" title="Two" thumb="/thumb/M2"/>
                                    <Video ratingKey="M3" title="Three" thumb="/thumb/M3"/>
                                    <Video ratingKey="M4" title="Four" thumb="/thumb/M4"/>
                                </MediaContainer>"#;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    xml.len(),
                                    xml
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            } else if path.contains("/thumb/") {
                                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                                peak.fetch_max(now, Ordering::SeqCst);
                                thread::sleep(delay);
                                active.fetch_sub(1, Ordering::SeqCst);
                                if fail_key.is_some_and(|k| path.contains(k)) {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                } else {
                                    let hdr = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        png.len()
                                    );
                                    let _ = stream.write_all(hdr.as_bytes());
                                    let _ = stream.write_all(&png);
                                }
                            } else {
                                let _ = stream.write_all(
                                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });
        (format!("http://{addr}"), peak, stop, handle, requests)
    }

    #[test]
    fn wall_fetches_uncached_posters_concurrently_and_survives_partial_error() {
        let dir = wall_scratch_dir("concurrent");
        let png = png_bytes(&dir, "sample", [120, 160, 210]);
        let (url, peak, stop, srv, _requests) =
            spawn_mock_plex(png, Some("M3"), Duration::from_millis(80));

        let cfg = Config {
            url,
            token: "tok".to_string(),
            transcode: false,
            timeout: 5,
            ..Config::default()
        };
        let cache = Cache::open(&dir, 30, crate::config::Naming::Title).unwrap();
        let sections = vec![Section {
            key: "1".to_string(),
            title: "Movies".to_string(),
            kind: "movie".to_string(),
        }];
        let mut source = Source::new(
            Client::new(&cfg),
            cache.clone(),
            sections,
            (320, 180),
            Vec::new(),
            status::new(),
            DisplayLayout::Wall,
        );

        let slide = source.next().expect("部分下载失败仍应组成 3 张海报墙");
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert_eq!(slide.items.len(), 3);
        assert!(slide.items.iter().all(|item| item.rating_key != "M3"));
        assert!(
            peak.load(Ordering::SeqCst) >= 2,
            "海报墙应并发下载，峰值并发={}",
            peak.load(Ordering::SeqCst)
        );
        // 成功的 3 张应写入缓存。
        assert_eq!(cache.stats().0, 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn single_source(cache: Cache, url: String) -> Source {
        let cfg = Config {
            url,
            token: "tok".to_string(),
            transcode: false,
            timeout: 5,
            ..Config::default()
        };
        Source::new(
            Client::new(&cfg),
            cache,
            vec![Section {
                key: "1".to_string(),
                title: "Movies".to_string(),
                kind: "movie".to_string(),
            }],
            (320, 180),
            Vec::new(),
            status::new(),
            DisplayLayout::Single,
        )
    }

    /// 屏保未激活（network_allowed=false）时必须只用本地缓存，一条请求都不发。
    #[test]
    fn hidden_prefetch_never_touches_network() {
        let dir = wall_scratch_dir("hidden-no-net");
        let png = png_bytes(&dir, "sample", [120, 160, 210]);
        let (url, _peak, stop, srv, requests) = spawn_mock_plex(png, None, Duration::ZERO);
        let cache = seed_wall_cache(&dir, &[[200, 40, 40], [40, 200, 40]]);

        let mut source = single_source(cache, url);
        source.network_allowed.store(false, Ordering::Relaxed);

        let slide = source.next().expect("隐藏状态下应能用本地缓存预热出一张");
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert!(
            slide.items[0].rating_key.starts_with('W'),
            "应来自本地缓存，实际={}",
            slide.items[0].rating_key
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0, "隐藏状态下不得联网");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缓存优先：探索比例为 0 时，即使允许联网也不下载。
    #[test]
    fn cache_first_avoids_downloads_when_exploring_disabled() {
        let dir = wall_scratch_dir("cache-first");
        let png = png_bytes(&dir, "sample", [120, 160, 210]);
        let (url, _peak, stop, srv, requests) = spawn_mock_plex(png, None, Duration::ZERO);
        let cache = seed_wall_cache(&dir, &[[200, 40, 40], [40, 200, 40]]);

        let mut source = single_source(cache, url);
        source.explore_percent = 0;

        let slide = source.next().expect("缓存优先应能直接出图");
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert!(slide.items[0].rating_key.starts_with('W'));
        assert_eq!(requests.load(Ordering::SeqCst), 0, "缓存优先不得联网");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 探索比例 100% 时回到「在线取新图」的老行为，确保缓存策略不是死锁。
    #[test]
    fn full_explore_downloads_from_plex() {
        let dir = wall_scratch_dir("explore-100");
        let png = png_bytes(&dir, "sample", [120, 160, 210]);
        let (url, _peak, stop, srv, requests) = spawn_mock_plex(png, None, Duration::ZERO);
        let cache = seed_wall_cache(&dir, &[[200, 40, 40]]);

        let mut source = single_source(cache, url);
        source.explore_percent = 100;

        let slide = source.next().expect("探索模式应能在线取到图");
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert!(
            slide.items[0].rating_key.starts_with('M'),
            "应来自在线列表，实际={}",
            slide.items[0].rating_key
        );
        assert!(
            requests.load(Ordering::SeqCst) > 0,
            "探索模式必须真的请求 Plex"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 常驻隐藏且缓存为空时允许下载首图避免死锁，一旦有缓存后必须恢复零网络。
    #[test]
    fn hidden_empty_cache_bootstraps_once_then_stops_network() {
        let dir = wall_scratch_dir("hidden-bootstrap-single");
        let png = png_bytes(&dir, "sample", [120, 160, 210]);
        let (url, _peak, stop, srv, requests) = spawn_mock_plex(png, None, Duration::ZERO);
        let cache = Cache::open(&dir, 30, crate::config::Naming::Title).unwrap();

        let mut source = single_source(cache, url);
        source.network_allowed.store(false, Ordering::Relaxed);

        let first = source.next().expect("空缓存常驻模式应允许在线预热首图");
        assert!(first.items[0].rating_key.starts_with('M'));
        let after_first = requests.load(Ordering::SeqCst);
        assert!(after_first > 0, "首图预热必须真的请求 Plex");

        let second = source.next().expect("已有缓存后应继续出图");
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert!(second.items[0].rating_key.starts_with('M'));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            after_first,
            "已有本地缓存后隐藏状态不得再联网"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 海报墙在常驻隐藏且缓存为空时也必须能在线补足首组，之后回归零网络。
    #[test]
    fn hidden_wall_empty_cache_bootstraps_once_then_stops_network() {
        let dir = wall_scratch_dir("hidden-bootstrap-wall");
        let png = png_bytes(&dir, "sample", [120, 160, 210]);
        let (url, _peak, stop, srv, requests) = spawn_mock_plex(png, None, Duration::ZERO);
        let cache = Cache::open(&dir, 30, crate::config::Naming::Title).unwrap();
        let cfg = Config {
            url,
            token: "tok".to_string(),
            transcode: false,
            timeout: 5,
            ..Config::default()
        };
        let mut source = Source::new(
            Client::new(&cfg),
            cache,
            vec![Section {
                key: "1".to_string(),
                title: "Movies".to_string(),
                kind: "movie".to_string(),
            }],
            (320, 180),
            Vec::new(),
            status::new(),
            DisplayLayout::Wall,
        );
        source.network_allowed.store(false, Ordering::Relaxed);

        let first = source.next().expect("海报墙空缓存应允许在线预热首组");
        assert_eq!(first.items.len(), 4);
        let after_first = requests.load(Ordering::SeqCst);
        assert!(after_first > 0);

        let second = source.next().expect("已有缓存后海报墙应从本地出图");
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert_eq!(second.items.len(), 4);
        assert_eq!(
            requests.load(Ordering::SeqCst),
            after_first,
            "已有本地缓存后隐藏状态海报墙不得再联网"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缓存总数 <= 12 张时，recent 很快会覆盖整池；explore_percent=0 时仍应循环复用本地缓存，不得穿透联网。
    #[test]
    fn cache_first_small_cache_repeats_without_network() {
        let dir = wall_scratch_dir("small-cache-repeat");
        let png = png_bytes(&dir, "sample", [120, 160, 210]);
        let (url, _peak, stop, srv, requests) = spawn_mock_plex(png, None, Duration::ZERO);
        let cache = seed_wall_cache(&dir, &[[200, 40, 40], [40, 200, 40]]);

        let mut source = single_source(cache, url);
        source.explore_percent = 0;

        for round in 0..5 {
            let slide = source
                .next()
                .unwrap_or_else(|e| panic!("第 {round} 轮不应失败: {e}"));
            assert!(
                slide.items[0].rating_key.starts_with('W'),
                "第 {round} 轮应来自本地缓存，实际={}",
                slide.items[0].rating_key
            );
        }
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert_eq!(requests.load(Ordering::SeqCst), 0, "小缓存循环不得穿透联网");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// offline 队尾残留条目全部在 recent 中时，必须触发 reload_offline 而不是卡死或联网。
    #[test]
    fn cache_first_reloads_when_offline_tail_is_all_recent() {
        let dir = wall_scratch_dir("tail-reload");
        let png = png_bytes(&dir, "sample", [120, 160, 210]);
        let (url, _peak, stop, srv, requests) = spawn_mock_plex(png, None, Duration::ZERO);
        let cache = seed_wall_cache(
            &dir,
            &[[200, 40, 40], [40, 200, 40], [40, 40, 200], [200, 200, 40]],
        );

        let mut source = single_source(cache, url);
        source.explore_percent = 0;
        // 模拟队尾只剩 W0，且 W0 刚刚播放过。
        source.offline.retain(|item| item.rating_key == "W0");
        assert_eq!(source.offline.len(), 1);
        source.remember("W0");

        let slide = source.next().expect("应能重载离线队列并挑出未放过的图");
        stop.store(true, Ordering::Relaxed);
        let _ = srv.join();

        assert_ne!(
            slide.items[0].rating_key, "W0",
            "重载后应优先避开刚放过的 W0"
        );
        assert!(slide.items[0].rating_key.starts_with('W'));
        assert_eq!(requests.load(Ordering::SeqCst), 0, "重载期间不得联网");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
