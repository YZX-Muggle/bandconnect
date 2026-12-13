// 后台：BLE 扫描/连接 + corelib 桥接 + interconnect 消息处理
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use bluest::{Adapter, Characteristic, Device as BleDevice};
use futures_util::StreamExt;
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use corelib::device::xiaomi::components::install::InstallSystem;
use corelib::device::xiaomi::components::resource::ResourceSystem;
use corelib::device::xiaomi::components::thirdparty_app::{AppInfo, ThirdpartyAppSystem};
use corelib::device::xiaomi::packet::mass::MassDataType;
use corelib::device::xiaomi::r#type::ConnectType;
use corelib::device::xiaomi::{SendError, XiaomiDevice};
use corelib::device::{DeviceKind, create_device};
use pb::xiaomi::protocol as xp;
use prost::Message as _;
use corelib::ecs::with_rt_mut;
use corelib::events::{CoreEvent, subscribe as subscribe_events};

use crate::actions;
use crate::human;
use crate::model::*;

const SCAN_SECONDS: u64 = 15;
const XIAOMI_SERVICE_MARK: &str = "fe95";
const CHAR_WRITE_MARK: &str = "005f";
const CHAR_NOTIFY_MARK: &str = "005e";

/// 链路意外断开后的自动重连次数（退避 1s / 2.5s / 5s）
const RECONNECT_MAX: u32 = 3;
const RECONNECT_BACKOFF_MS: [u64; RECONNECT_MAX as usize] = [1000, 2500, 5000];
/// 系统时钟比单调时钟多走超过该值时，判定刚经历过睡眠/休眠
const WAKE_JUMP: Duration = Duration::from_secs(5);
/// 蓝牙适配器等待可用的上限，避免适配器掉了以后无限挂起
const ADAPTER_WAIT: Duration = Duration::from_secs(5);

/// 连接任务向事件循环上报的内部链路事件（不进 UI 队列）
enum LinkEvent {
    /// 已经连上之后链路意外中断，携带地址与自然语言原因
    Lost { addr: String, reason: String },
}

/// 我们的手环快应用包名与 rpk 签名证书指纹（sign/certificate.pem 的 SHA-1，
/// 已与手环实际上报的 BasicInfo 指纹逐字节核对一致）。
const PC_CONTROL_PKG: &str = "com.band.pccontrol";
const PC_CONTROL_FP_HEX: &str = "0b82938b9c7ddeb2758323ca30f11a8f678095c5";

/// 手环连接成功后认领时用的指纹（优先取手环应用列表上报值）。
static APP_FP: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

static OBSERVER_ONCE: std::sync::Once = std::sync::Once::new();

/// 手环要求同步「可被共享/控制的设备」列表（type=23 id=2）时，
/// 观察器把设备 ID 投递给事件循环，由事件循环构造并回送应答。
static SHARE_REQ_TX: std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>> =
    std::sync::Mutex::new(None);

/// 注册 L2 包观察器（一次性）：记录每个成功解密/解析的收包，
/// 用于诊断手环消息是否到达协议栈。
fn register_packet_observer() {
    OBSERVER_ONCE.call_once(|| {
        corelib::device::xiaomi::packet::dispatcher::register_observer(std::sync::Arc::new(
            |ev| {
                let pb_type = ev.protobuf_type_id.unwrap_or(u32::MAX);
                let pb_id = ev.protobuf_packet_id.unwrap_or(0);
                // 20=THIRDPARTY_APP, 23=INTERCONNECTION：打印完整载荷，便于解读
                // 手环询问包（如 id=6 REQUEST_PHONE_APP_STATUS）里究竟携带了什么。
                if pb_type == 20 || pb_type == 23 {
                    tracing::info!(
                        ch = ev.channel_id,
                        op = ev.opcode_id,
                        pb_type,
                        pb_id,
                        len = ev.payload.len(),
                        hex = %hex_of(&ev.payload),
                        "L2RX packet (detail)"
                    );
                } else {
                    tracing::info!(
                        ch = ev.channel_id,
                        op = ev.opcode_id,
                        pb_type,
                        pb_id,
                        len = ev.payload.len(),
                        "L2RX packet"
                    );
                }

                // 手环请求共享设备列表：真实手机端会回 SYNC_SHARE_DEVICES，
                // 让手环把手机登记为可控制设备。我们照做，把自己登记成 WINDOWS_PC，
                // 观察手环侧（getReadyState / 快应用发送）行为是否随之改变。
                if pb_type == 23 && pb_id == 2 {
                    if let Some(tx) = SHARE_REQ_TX.lock().unwrap().as_ref() {
                        let _ = tx.send(ev.device_id.clone());
                    }
                }
            },
        ));
    });
}

fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
}

/// 连接期间派生的辅助任务（额外通知订阅、链路探针）。
/// 这些任务各自持有 BLE 设备/特征对象，而 Windows 只有在所有引用释放后
/// 才会真正断开链路；不中止它们会让旧 GATT 会话一直占着手环，
/// 重连时服务/特征发现失败（表现为“不是小米手环”）。
#[derive(Clone, Default)]
struct AuxTasks(std::sync::Arc<std::sync::Mutex<Vec<AbortHandle>>>);

impl AuxTasks {
    fn track(&self, handle: AbortHandle) {
        self.0.lock().unwrap().push(handle);
    }

    fn abort_all(&self) {
        for handle in std::mem::take(&mut *self.0.lock().unwrap()) {
            handle.abort();
        }
    }
}

/// 当前连接持有的资源，供“断开连接”命令主动断开 BLE 链路。
struct ConnHandle {
    adapter: Adapter,
    device: BleDevice,
    aux: AuxTasks,
}

static CONN: std::sync::Mutex<Option<ConnHandle>> = std::sync::Mutex::new(None);

fn take_conn() -> Option<ConnHandle> {
    CONN.lock().unwrap().take()
}

/// 从 corelib 的 ECS 世界中移除设备实体。
/// 设备实体里保存着发送闭包，闭包持有的 BLE 设备句柄同样会维持旧 GATT 会话。
async fn release_core_device(addr: &str) {
    if !CORE_INIT.is_completed() {
        return;
    }
    let id = addr.to_string();
    let _ = with_rt_mut(move |rt| rt.remove_device(&id).is_some()).await;
}

/// corelib 的 ECS 运行线程只需初始化一次（重复调用会多起空闲线程）。
static CORE_INIT: std::sync::Once = std::sync::Once::new();

fn init_core() {
    CORE_INIT.call_once(corelib::init);
}

/// 兜底清理：连接任务被中止或提前返回时，主动断开 BLE。
/// （被 tokio abort 时 future 会走 Drop，因此能覆盖认证阶段的意外中止；
///  正常退出路径已在 connect_task 末尾自行清理，此处自动变成 no-op。）
struct ConnLease;
impl Drop for ConnLease {
    fn drop(&mut self) {
        if let Some(r) = take_conn() {
            // 附属任务持有的特征/设备引用必须先释放，否则链路永远不断开。
            // corelib 设备实体的清理放到下一次连接开始前做（见 connect_task），
            // 避免这里的异步清理误删新建连接对应的实体。
            r.aux.abort_all();
            tokio::spawn(async move {
                let _ = r.adapter.disconnect_device(&r.device).await;
            });
        }
    }
}

pub fn start() -> (tokio::sync::mpsc::Sender<BgCommand>, std::sync::mpsc::Receiver<BgEvent>) {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel::<BgCommand>(16);
    let (ev_tx, ev_rx) = std::sync::mpsc::channel();
    // 自动重连需要从后台任务里再给自己发一条 Connect，这里留一个内部句柄。
    let self_tx = cmd_tx.clone();

    std::thread::Builder::new()
        .name("pc-direct-bg".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("无法启动后台运行时");
            rt.block_on(async move {
                run(cmd_rx, ev_tx, self_tx).await;
            });
        })
        .expect("无法启动后台线程");

    (cmd_tx, ev_rx)
}

type ScanCache = HashMap<String, BleDevice>;

async fn run(
    mut cmd_rx: tokio::sync::mpsc::Receiver<BgCommand>,
    ev_tx: Sender<BgEvent>,
    self_tx: tokio::sync::mpsc::Sender<BgCommand>,
) {
    let cache = std::sync::Arc::new(tokio::sync::Mutex::new(ScanCache::new()));
    // 共享设置：连接期间在界面保存的新配置可立即对下一条命令生效，无需断开重连
    let settings = std::sync::Arc::new(std::sync::RwLock::new(Settings::default()));
    let mut current: Option<AbortHandle> = None;
    let mut phase = Phase::Idle;

    // 阶段状态通道：任务（scan/connect）通过它上报阶段变化，
    // run 循环统一更新内部 phase 并转发给 UI，避免 UI 已显示 Idle
    // 而内部 phase 仍卡在 Connecting，导致扫描/重连按钮点不动。
    let (phase_tx, mut phase_rx) = tokio::sync::mpsc::unbounded_channel::<Phase>();
    // 链路事件（意外断开）通道：由 connect_task 上报，run 负责自动重连
    let (link_tx, mut link_rx) = tokio::sync::mpsc::unbounded_channel::<LinkEvent>();

    // 自动重连状态
    let mut retries: u32 = 0;
    // 链路代次：用户手动连接/断开时自增，用于作废还在等待中的自动重连
    let link_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));

    loop {
        tokio::select! {
            Some(cmd) = cmd_rx.recv() => {
            let manual_connect = matches!(cmd, BgCommand::Connect(_));
            match cmd {
            BgCommand::UpdateSettings(s) => {
                if let Ok(mut w) = settings.write() {
                    *w = s.clone();
                }
                // 已连接时立刻把新的运行菜单推给手环，无需断开重连
                let addr = CONN
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|c| c.device.id().to_string());
                if let Some(addr) = addr {
                    let fp = APP_FP
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| hex_decode(PC_CONTROL_FP_HEX));
                    let menu = run_menu_frame(&s);
                    let ev2 = ev_tx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = send_to_band(&addr, PC_CONTROL_PKG, fp, menu).await {
                            let _ = ev2.send(BgEvent::Log(format!("下发运行菜单失败：{e}")));
                        }
                    });
                }
            }
            BgCommand::CheckAdapter => {
                let ev2 = ev_tx.clone();
                tokio::spawn(async move {
                    let available = match Adapter::default().await {
                        Some(a) => a.wait_available().await.is_ok(),
                        None => false,
                    };
                    let sys = if available {
                        human::BtSysInfo::default()
                    } else {
                        tokio::task::spawn_blocking(human::probe_bt_system)
                            .await
                            .unwrap_or_default()
                    };
                    let report = human::adapter_report(available, &sys);
                    if !report.available {
                        tracing::info!("{}", report.diagnostics);
                    }
                    let _ = ev2.send(BgEvent::Adapter(report));
                });
            }
            BgCommand::Scan => {
                if phase != Phase::Idle {
                    continue;
                }
                // 用户开始主动扫描：作废排队中的自动重连
                link_epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                retries = 0;
                if let Some(h) = current.take() {
                    h.abort();
                }
                let h = tokio::spawn(scan_task(cache.clone(), ev_tx.clone(), phase_tx.clone()));
                current = Some(h.abort_handle());
                phase = Phase::Scanning;
            }
            BgCommand::Connect(addr) | BgCommand::Reconnect(addr) => {
                if phase == Phase::Connected || phase == Phase::Connecting {
                    continue;
                }
                if let Some(h) = current.take() {
                    h.abort();
                }
                // 用户手动连接清零重试预算；自动重连沿用剩余次数
                if manual_connect {
                    retries = 0;
                    // 作废排队中的自动重连，避免它把用户新选的设备顶掉
                    link_epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let h = tokio::spawn(connect_task(
                    addr,
                    cache.clone(),
                    settings.clone(),
                    ev_tx.clone(),
                    phase_tx.clone(),
                    link_tx.clone(),
                ));
                current = Some(h.abort_handle());
                phase = Phase::Connecting;
            }
            BgCommand::Disconnect => {
                // 用户主动断开：清掉重连预算并作废排队中的自动重连
                retries = 0;
                link_epoch.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // 先取走连接资源，再中止连接任务（Drop 兜底不会重复断开）
                let res = take_conn();
                if let Some(h) = current.take() {
                    h.abort();
                }
                if let Some(r) = res {
                    // Windows 上 disconnect_device 是空操作：只有所有设备引用
                    // 都释放，系统才会真正断开并清理 GATT 会话。
                    // 引用来源：本模块 ConnHandle、扫描缓存、附属任务（额外通知订阅
                    // / 探针）、corelib 设备实体里的发送闭包——全部要清。
                    r.aux.abort_all();
                    let addr = r.device.id().to_string();
                    cache.lock().await.remove(&addr);
                    drop(r);
                    release_core_device(&addr).await;
                    // 留一点时间让系统完成断开，避免重连撞上尚未释放的旧会话
                    tokio::time::sleep(Duration::from_millis(800)).await;
                }
                phase = Phase::Idle;
                let _ = ev_tx.send(BgEvent::Phase(Phase::Idle));
            }
            BgCommand::LaunchApp => {
                // 手动拉起手环上的遥控应用（自动引导失败时的补救入口）
                let addr = CONN
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|c| c.device.id().to_string());
                match addr {
                    Some(addr) => {
                        let ev2 = ev_tx.clone();
                        tokio::spawn(async move {
                            match launch_pc_control(&addr).await {
                                Ok(()) => {
                                    let _ = ev2.send(BgEvent::Log(
                                        "已请求拉起手环上的遥控应用…".to_string(),
                                    ));
                                }
                                Err(e) => {
                                    let _ =
                                        ev2.send(BgEvent::Log(format!("拉起手环应用失败：{e}")));
                                }
                            }
                        });
                    }
                    None => {
                        let _ = ev_tx.send(BgEvent::Error(
                            "还没有连接手环，无法拉起应用。".to_string(),
                        ));
                    }
                }
            }
            BgCommand::InstallApp(path) => {
                let addr = CONN
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|c| c.device.id().to_string());
                let Some(addr) = addr else {
                    let _ = ev_tx.send(BgEvent::Error(
                        "还没有连接手环，无法安装应用。".to_string(),
                    ));
                    continue;
                };
                let rpk = if path.trim().is_empty() {
                    match newest_rpk() {
                        Some(p) => p,
                        None => {
                            let _ = ev_tx.send(BgEvent::Error(
                                "没找到 rpk 文件，请先构建手环应用。".to_string(),
                            ));
                            continue;
                        }
                    }
                } else {
                    std::path::PathBuf::from(path.trim())
                };
                let name = rpk
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let _ = ev_tx.send(BgEvent::Log(format!(
                    "开始安装 {name} …（保持手环亮屏，不要走开）"
                )));
                match install_rpk(&addr, &rpk).await {
                    Ok(msg) => {
                        let _ = ev_tx.send(BgEvent::Log(msg));
                    }
                    Err(e) => {
                        let _ = ev_tx.send(BgEvent::Error(format!("安装失败：{e}")));
                    }
                }
            }
            }
            },
            Some(p) = phase_rx.recv() => {
                phase = p.clone();
                if p == Phase::Connected {
                    // 连接成功即重置重试预算，供下一次掉线使用
                    retries = 0;
                }
                let _ = ev_tx.send(BgEvent::Phase(p));
            }
            Some(lost) = link_rx.recv() => {
                let LinkEvent::Lost { addr, reason } = lost;
                // 掉线自动恢复：优先原地重连同一只手环，用户不必手动重来
                if phase == Phase::Connected || phase == Phase::Connecting {
                    if retries < RECONNECT_MAX {
                        let delay = RECONNECT_BACKOFF_MS
                            .get(retries as usize)
                            .copied()
                            .unwrap_or(5000);
                        retries += 1;
                        tracing::info!(attempt = retries, delay_ms = delay, %reason, "链路中断，安排自动重连");
                        let _ = ev_tx.send(BgEvent::Reconnecting {
                            attempt: retries,
                            max: RECONNECT_MAX,
                            reason: reason.clone(),
                        });
                        let tx = self_tx.clone();
                        let epoch = link_epoch.clone();
                        let my_epoch = epoch.load(std::sync::atomic::Ordering::Relaxed);
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                            // 等待期间用户手动连接/断开过，就放弃这次自动重连
                            if epoch.load(std::sync::atomic::Ordering::Relaxed) == my_epoch {
                                let _ = tx.send(BgCommand::Reconnect(addr)).await;
                            }
                        });
                        phase = Phase::Idle;
                        let _ = ev_tx.send(BgEvent::Phase(Phase::Idle));
                    } else {
                        let _ = ev_tx.send(BgEvent::Error(format!(
                            "{reason}已连续自动重连 {RECONNECT_MAX} 次仍未恢复，请确认手环有电、在电脑附近后点“连接”。"
                        )));
                        let _ = ev_tx.send(BgEvent::Phase(Phase::Idle));
                    }
                }
            }
            else => break,
        }
    }
}

// ---------------- 扫描 ----------------

/// 适配器不可用时，补采系统层信息并生成分层诊断。
async fn adapter_failure_report() -> crate::model::AdapterReport {
    let sys = tokio::task::spawn_blocking(human::probe_bt_system)
        .await
        .unwrap_or_default();
    human::adapter_report(false, &sys)
}

async fn scan_task(
    cache: std::sync::Arc<tokio::sync::Mutex<ScanCache>>,
    ev: Sender<BgEvent>,
    phase_tx: tokio::sync::mpsc::UnboundedSender<Phase>,
) {
    // Phase 事件走 phase_tx 由 run 循环统一处理（同步内部 state + 转发 UI），
    // 其余事件直接发给 UI。
    let emit = |e: BgEvent| match e {
        BgEvent::Phase(p) => {
            let _ = phase_tx.send(p);
            true
        }
        other => ev.send(other).is_ok(),
    };

    emit(BgEvent::Phase(Phase::Scanning));

    let Some(adapter) = Adapter::default().await else {
        let report = adapter_failure_report().await;
        tracing::error!("BLE adapter unavailable: Adapter::default returned None");
        emit(BgEvent::Adapter(report));
        emit(BgEvent::Phase(Phase::Idle));
        return;
    };
    if let Err(error) = adapter.wait_available().await {
        let report = adapter_failure_report().await;
        tracing::error!(?error, "BLE adapter is not available");
        emit(BgEvent::Adapter(report));
        emit(BgEvent::Phase(Phase::Idle));
        return;
    }
    tracing::info!("BLE adapter available; starting advertisement scan");

    let mut scan = match adapter.scan(&[]).await {
        Ok(s) => s,
        Err(e) => {
            emit(BgEvent::Error(human::ble(e)));
            emit(BgEvent::Phase(Phase::Idle));
            return;
        }
    };

    let deadline = Instant::now() + Duration::from_secs(SCAN_SECONDS);
    let mut ordered: Vec<DeviceItem> = Vec::new();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    loop {
        if Instant::now() >= deadline {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            item = scan.next() => {
                let Some(item) = item else {
                    tracing::warn!("BLE advertisement stream ended before scan deadline");
                    break;
                };
                let addr = item.device.id().to_string();
                let rssi = item.rssi;
                // 小米 fe95 服务（0000fe95-…）出现在广播里就基本能确定是小米设备
                let likely_band = item
                    .adv_data
                    .services
                    .iter()
                    .chain(item.adv_data.service_data.keys())
                    .any(|u| uuid_compact(*u).starts_with("0000fe95"));
                if addr.is_empty() {
                    continue;
                }

                let existing = ordered.iter().position(|d| d.addr == addr);
                let changed = match existing {
                    Some(i) => {
                        // 同一设备反复广播：保留最强值，读数更稳
                        match (ordered[i].rssi, rssi) {
                            (Some(old), Some(new)) if new > old => {
                                ordered[i].rssi = Some(new);
                                true
                            }
                            (None, Some(new)) => {
                                ordered[i].rssi = Some(new);
                                true
                            }
                            _ => false,
                        }
                    }
                    None => {
                        let mut name = item.adv_data.local_name.clone();
                        if name.is_none() {
                            name = item.device.name_async().await.ok();
                        }
                        let name = name.unwrap_or_else(|| "(未命名设备)".to_string());
                        cache.lock().await.insert(addr.clone(), item.device.clone());
                        ordered.push(DeviceItem {
                            addr,
                            name,
                            rssi,
                            likely_band,
                        });
                        true
                    }
                };

                if changed && last_emit.elapsed() > Duration::from_millis(600) {
                    emit(BgEvent::Devices(ordered.clone()));
                    last_emit = Instant::now();
                }
            }
        }
    }

    emit(BgEvent::Devices(ordered.clone()));
    if ordered.is_empty() {
        emit(BgEvent::Log("扫描结束，没有发现设备".to_string()));
    }
    emit(BgEvent::Phase(Phase::Idle));
}

// ---------------- 连接 ----------------

async fn connect_task(
    addr: String,
    cache: std::sync::Arc<tokio::sync::Mutex<ScanCache>>,
    settings: std::sync::Arc<std::sync::RwLock<Settings>>,
    ev: Sender<BgEvent>,
    phase_tx: tokio::sync::mpsc::UnboundedSender<Phase>,
    link_tx: tokio::sync::mpsc::UnboundedSender<LinkEvent>,
) {
    // Phase 事件走 phase_tx 由 run 循环统一处理（同步内部 state + 转发 UI），
    // 其余事件直接发给 UI。
    let emit = |e: BgEvent| match e {
        BgEvent::Phase(p) => {
            let _ = phase_tx.send(p);
            true
        }
        other => ev.send(other).is_ok(),
    };
    // 连接各阶段的耗时（毫秒），用于评估连接路径是否变慢
    let t0 = Instant::now();
    let stage = |name: &str| {
        tracing::info!(stage = name, elapsed_ms = t0.elapsed().as_millis(), "connect stage");
    };

    emit(BgEvent::Phase(Phase::Connecting));

    // 本次连接派生的附属任务统一登记，断开时一并中止
    let aux = AuxTasks::default();

    // 先清掉上一轮可能残留在 corelib 里的设备实体：实体里的发送闭包持有
    // BLE 设备句柄，不释放的话 Windows 会继续维持旧 GATT 会话，
    // 导致本次服务/特征发现失败（表现为“不是小米手环”）。
    // 放在连接开始、取得新设备对象之前做，能避免误删本次连接新建的实体。
    init_core();
    release_core_device(&addr).await;

    // Authkey 只在建立连接时读取一次（握手必须使用当次配置）
    let authkey = settings
        .read()
        .map(|s| Settings::clone(&s))
        .unwrap_or_default()
        .authkey
        .trim()
        .to_string();
    if authkey.is_empty() {
        emit(BgEvent::Error(
            "还没有填写 Authkey。请先在设置里填入这只手环的 Authkey。".to_string(),
        ));
        emit(BgEvent::Phase(Phase::Idle));
        return;
    }

    let Some(adapter) = Adapter::default().await else {
        emit(BgEvent::Error(human::no_adapter()));
        emit(BgEvent::Phase(Phase::Idle));
        return;
    };
    // 适配器等待加超时：适配器被拔掉/驱动异常时不会无限挂在这里
    if tokio::time::timeout(ADAPTER_WAIT, adapter.wait_available())
        .await
        .is_err()
    {
        emit(BgEvent::Error(
            "蓝牙适配器一直不可用。请确认蓝牙开关已打开、适配器没有被其他程序独占后重试。"
                .to_string(),
        ));
        emit(BgEvent::Phase(Phase::Idle));
        return;
    }
    stage("adapter");

    // 优先按已缓存的 Windows DeviceId 直连（创建全新设备对象，避免复用陈旧 GATT 会话）
    let device = match open_device_by_id(&adapter, &addr).await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("open_device_by_id failed: {e}");
            emit(BgEvent::Log(format!("缓存直连失败（{e}），改为扫描…")));
            // 回退：扫描缓存或重新扫描
            let cached = { cache.lock().await.get(&addr).cloned() };
            match cached {
                Some(d) => d,
                None => match find_device_by_addr(&adapter, &addr).await {
                    Ok(d) => d,
                    Err(msg) => {
                        emit(BgEvent::Error(msg));
                        emit(BgEvent::Phase(Phase::Idle));
                        return;
                    }
                },
            }
        }
    };

    // 如果设备仍处于连接状态（上一次断开未完全释放），等待其断开后再重连
    if device.is_connected().await {
        emit(BgEvent::Log("等待上一次连接释放…".to_string()));
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            async {
                while device.is_connected().await {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
        )
        .await;
    }

    if let Err(e) = adapter.connect_device(&device).await {
        emit(BgEvent::Error(human::ble(e)));
        emit(BgEvent::Phase(Phase::Idle));
        return;
    }
    stage("connect");

    // Windows 平台：连接由系统在首次 GATT 操作时自动建立，
    // 这里不做 is_connected 空等，直接进入服务发现以触发真实连接。
    // 注意：不做系统配对——小米 fe95 通道由协议层 AuthKey 加密（与 AstroBox 一致），
    // 主动配对反而会导致手环拒绝并挂起后续 GATT 操作。

    emit(BgEvent::Log("开始 GATT 服务发现…".to_string()));
    let services = match tokio::time::timeout(
        Duration::from_secs(20),
        device.discover_services(),
    )
    .await
    {
        Ok(Ok(s)) => {
            emit(BgEvent::Log(format!("服务发现完成，共 {} 个服务。", s.len())));
            s
        }
        Ok(Err(e)) => {
            emit(BgEvent::Error(human::ble(e)));
            emit(BgEvent::Phase(Phase::Idle));
            return;
        }
        Err(_) => {
            emit(BgEvent::Error(
                "GATT 服务发现超时（20 秒）。手环可能已离开范围或拒绝了连接。".to_string(),
            ));
            emit(BgEvent::Phase(Phase::Idle));
            return;
        }
    };

    let mut write_chara: Option<Characteristic> = None;
    let mut notify_chara: Option<Characteristic> = None;

    // 只发现 fe95 服务的特征：其余服务对遥控无用，逐个发现特征每个要 ~150ms。
    for svc in &services {
        let svc_compact = uuid_compact(svc.uuid());
        if !svc_compact.contains(XIAOMI_SERVICE_MARK) {
            continue;
        }
        tracing::info!(svc = %svc_compact, "GATT service");
        let chars = match svc.discover_characteristics().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(svc = %svc_compact, err = %e, "特征发现失败");
                emit(BgEvent::Log(format!(
                    "服务 {svc_compact} 的特征发现失败：{e}"
                )));
                continue;
            }
        };
        for c in chars {
            let compact = uuid_compact(c.uuid());
            tracing::info!(svc = %svc_compact, chr = %compact, "GATT characteristic");
            if compact.contains(CHAR_NOTIFY_MARK) {
                notify_chara = Some(c);
            } else if compact.contains(CHAR_WRITE_MARK) {
                write_chara = Some(c);
            }
        }
    }

    let (Some(write_chara), Some(notify_chara)) = (write_chara, notify_chara) else {
        emit(BgEvent::Error(
            "连接上了，但没找到小米手环的通信通道（fe95 服务或 005e/005f 特征）。\
             如果刚断开过，请等几秒再点连接；一直失败的话，请重启手环后再试。"
                .to_string(),
        ));
        emit(BgEvent::Phase(Phase::Idle));
        return;
    };
    stage("services");

    emit(BgEvent::Log("已找到小米 BLE 通道，开始读取设备特征…".to_string()));

    // 注意：不做 0050 特征读取——它会触发手环的链路加密请求，导致 Windows 等待
    // 配对确认弹窗而无限挂起；AuthKey 握手流程（与 AstroBox/Gadgetbridge 一致）不需要它。

    emit(BgEvent::Log("订阅通知通道…".to_string()));
    let mut notifications = match tokio::time::timeout(
        Duration::from_secs(15),
        notify_chara.notify(),
    )
    .await
    {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            emit(BgEvent::Error(human::ble(e)));
            emit(BgEvent::Phase(Phase::Idle));
            return;
        }
        Err(_) => {
            emit(BgEvent::Error(
                "订阅通知通道超时（15 秒），链路未就绪。".to_string(),
            ));
            emit(BgEvent::Phase(Phase::Idle));
            return;
        }
    };
    emit(BgEvent::Log("通知通道已建立。".to_string()));
    stage("notify");

    // 登记连接资源，供“断开连接”命令主动断开 BLE；
    // Drop 兜底（ConnLease）覆盖任务被中止/提前返回的场景。
    // 必须在派生附属任务之前登记，保证这些任务都能被统一中止。
    {
        let mut slot = CONN.lock().unwrap();
        slot.replace(ConnHandle {
            adapter: adapter.clone(),
            device: device.clone(),
            aux: aux.clone(),
        });
    }
    let _lease = ConnLease;

    let (share_tx, mut share_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    *SHARE_REQ_TX.lock().unwrap() = Some(share_tx);

    register_packet_observer();
    let handle = Handle::current();

    // corelib ECS + 建设备（内部自动完成 authkey 认证）。
    // 注意：create_device 内部会 await 认证应答，而应答只能由 on_packet 消费
    // BLE 通知送达；因此不能直接 .await 它，要先并发泵通知流（历史死锁根因）。
    let name = device.name_async().await.unwrap_or_else(|_| "小米手环".to_string());
    let sender_device = device.clone();
    let sender_chara = write_chara.clone();
    let created = create_device(
        handle.clone(),
        DeviceKind::Xiaomi,
        name,
        addr.clone(),
        authkey.clone(),
        2,
        ConnectType::BLE,
        None,
        None,
        None,
        false,
        move |chunks: Vec<Vec<u8>>| {
            let d = sender_device.clone();
            let c = sender_chara.clone();
            async move {
                if !d.is_connected().await {
                    return Err(SendError::Disconnected);
                }
                for chunk in chunks {
                    c.write_without_response(&chunk)
                        .await
                        .map_err(|e| SendError::Io(e.to_string()))?;
                }
                Ok(())
            }
        },
    );
    tokio::pin!(created);

    // 认证阶段：通知流与 create_device 并发推进，认证应答经 on_packet 送达协议栈
    let created = loop {
        tokio::select! {
            biased;
            n = notifications.next() => {
                match n {
                    Some(Ok(bytes)) => {
                        corelib::device::xiaomi::packet::dispatcher::on_packet(
                            handle.clone(),
                            addr.clone(),
                            bytes,
                        );
                    }
                    Some(Err(e)) => {
                        emit(BgEvent::Error(format!("蓝牙通知通道出错：{e}")));
                        return;
                    }
                    None => {
                        emit(BgEvent::Error(
                            "手环没有完成认证应答（蓝牙通知通道已关闭）。请确认手环在身边、没有连着手机，然后重试。"
                                .to_string(),
                        ));
                        return;
                    }
                }
            }
            done = &mut created => {
                break done;
            }
        }
    };

    if let Err(e) = created {
        emit(BgEvent::Error(human::create_device(&e)));
        emit(BgEvent::Phase(Phase::Idle));
        return;
    }

    emit(BgEvent::Log("身份认证成功，手环已就绪".to_string()));
    emit(BgEvent::Phase(Phase::Connected));
    stage("auth");

    // 直连引导：向手环要已安装快应用列表（验证 ThirdpartyApp 双向通路），
    // 主动认领 com.band.pccontrol，随后自动拉起手环上的快应用。
    // 手环熄屏会暂停快应用，拉起动作让应用回到前台，避免消息被桥接层滞留。
    {
        let addr_boot = addr.clone();
        let ev_boot = ev.clone();
        let settings_boot = settings.clone();
        tokio::spawn(async move {
            bootstrap_after_auth(addr_boot, ev_boot, settings_boot).await;
        });
    }

    // 链路存活探针：每 2 秒检查一次 Windows 侧的 BLE 连接状态。
    // 电脑休眠唤醒后 Windows 会静默断开链路，但通知流不会结束，
    // 界面会一直停留在“已连接”；所以探针发现断链时必须主动上报，
    // 由 run 循环触发自动重连，而不是让用户手动重来。
    // 另外用「系统时钟跳变」识别睡眠唤醒：唤醒后 is_connected 可能仍是缓存值，
    // 必须做一次真实的 GATT 往返（discover_services 走 Uncached）才能确认链路。
    // 探针同样持有设备引用，句柄必须登记，断开时中止，否则链路永远不断开。
    let (link_lost_tx, mut link_lost_rx) = tokio::sync::mpsc::channel::<String>(1);
    let probe_device = device.clone();
    let probe = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let mut last: Option<bool> = None;
        let mut sys_last = std::time::SystemTime::now();
        let mut inst_last = Instant::now();
        loop {
            tick.tick().await;
            let sys_delta = std::time::SystemTime::now()
                .duration_since(sys_last)
                .unwrap_or_default();
            let inst_delta = inst_last.elapsed();
            sys_last = std::time::SystemTime::now();
            inst_last = Instant::now();
            let woke = sys_delta > inst_delta + WAKE_JUMP;

            let connected = probe_device.is_connected().await;
            if last != Some(connected) {
                tracing::info!(connected, woke, "链路存活探针：状态变化");
                last = Some(connected);
            }
            if !connected {
                let _ = link_lost_tx
                    .send("与手环的蓝牙链路已断开".to_string())
                    .await;
                break;
            }
            if woke {
                // 刚睡醒：系统可能还没把“已断开”反映到 is_connected 上，
                // 用一次真实 GATT 操作验证，避免界面假在线。
                tracing::info!("检测到系统睡眠唤醒，正在确认链路…");
                let ok = matches!(
                    tokio::time::timeout(Duration::from_secs(12), probe_device.discover_services())
                        .await,
                    Ok(Ok(_))
                );
                if !ok {
                    let _ = link_lost_tx
                        .send("电脑睡眠唤醒后与手环的链路已断开".to_string())
                        .await;
                    break;
                }
                tracing::info!("唤醒后链路确认正常");
            }
        }
    });
    aux.track(probe.abort_handle());

    // 事件循环：BLE 数据 -> 协议栈；协议栈事件 -> 命令执行
    let mut core_rx = subscribe_events();
    let mut link_watch_alive = true;
    // 长时间没有手环数据是正常现象（快应用退到后台/熄屏会暂停发送），
    // 不能据此判超时；只在长时间静默后主动写一帧确认链路是否还活着。
    let mut silence_tick = tokio::time::interval(Duration::from_secs(60));
    silence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = Instant::now();
    let mut lost_reason: Option<String> = None;

    loop {
        tokio::select! {
            maybe_lost = link_lost_rx.recv(), if link_watch_alive => {
                match maybe_lost {
                    Some(reason) => {
                        lost_reason = Some(reason);
                        break;
                    }
                    // 探针被中止（正常断开流程），无需再监听
                    None => link_watch_alive = false,
                }
            }
            n = notifications.next() => {
                match n {
                    Some(Ok(bytes)) => {
                        last_rx = Instant::now();
                        corelib::device::xiaomi::packet::dispatcher::on_packet(
                            handle.clone(),
                            addr.clone(),
                            bytes,
                        );
                    }
                    Some(Err(e)) => {
                        lost_reason = Some(format!("与手环的蓝牙连接出错（{e}）"));
                        break;
                    }
                    None => {
                        lost_reason = Some("手环结束了对电脑的数据推送".to_string());
                        break;
                    }
                }
            }
            core_ev = core_rx.recv() => {
                match core_ev {
                    Ok(CoreEvent::InterconnectMessage(im)) => {
                        last_rx = Instant::now();
                        handle_interconnect(im, &addr, settings.clone(), &ev).await;
                    }
                    Ok(CoreEvent::DeviceStateChanged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            maybe_share = share_rx.recv() => {
                let Some(dev_id) = maybe_share else { continue };
                match reply_share_devices(&dev_id).await {
                    Ok(()) => tracing::info!("已向手环回送共享设备列表（登记为 WINDOWS_PC）"),
                    Err(e) => tracing::warn!(err = %e, "回送共享设备列表失败"),
                }
            }
            _ = silence_tick.tick() => {
                if last_rx.elapsed() > Duration::from_secs(90) {
                    // 发送失败且明确是“已断开”才当作掉线；其他错误只记日志，
                    // 避免手环快应用在后台时被误判成断链。
                    match link_write_probe(&addr).await {
                        Ok(()) => {
                            last_rx = Instant::now();
                        }
                        Err(e) if e.contains("断开") => {
                            lost_reason = Some("与手环的蓝牙链路已断开".to_string());
                            break;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }

    // 自然退出：释放连接资源与 corelib 里的设备实体，
    // 让 Windows 真正断开链路，保证下次能重连（Idle 之后再允许重连）。
    if let Some(r) = take_conn() {
        r.aux.abort_all();
        let addr_cleanup = r.device.id().to_string();
        drop(r);
        release_core_device(&addr_cleanup).await;
    }
    emit(BgEvent::Log("与手环的连接已断开".to_string()));
    match lost_reason {
        // 意外掉线：上报给事件循环自动重连（不再直接弹错误让用户手动点）
        Some(reason) => {
            tracing::info!(%reason, "链路中断，交给事件循环处理");
            let _ = link_tx.send(LinkEvent::Lost { addr, reason });
        }
        None => {
            emit(BgEvent::Phase(Phase::Idle));
        }
    }
}

// ---------------- interconnect 消息 ----------------

async fn handle_interconnect(
    im: corelib::events::InterconnectMessage,
    addr: &str,
    settings: std::sync::Arc<std::sync::RwLock<Settings>>,
    ev: &Sender<BgEvent>,
) {
    // 每条命令都取当前设置快照：连接期间保存的新密钥/音量步长立即生效
    let settings = settings
        .read()
        .map(|s| Settings::clone(&s))
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&im.payload);
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return,
    };

    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "hello" => {
            let provided = value.get("secret").and_then(|v| v.as_str()).unwrap_or("");
            if !settings.secret.is_empty() && provided != settings.secret {
                // 密钥不一致时手环仍会继续发按键帧，但每条都会被拒绝；
                // 这里用错误横幅提示，避免用户只看到“电脑无响应”而摸不着原因。
                let _ = ev.send(BgEvent::Error(
                    "手环与电脑端的访问密钥不一致：请核对两侧 secret 后重新同步手环配置。"
                        .to_string(),
                ));
            } else {
                let _ = ev.send(BgEvent::Log("手环握手成功，等待指令".to_string()));
                // 握手成功即下发运行菜单，手环端据此刷新二级菜单项
                let menu = run_menu_frame(&settings);
                if let Err(e) = send_to_band(addr, &im.pkg_name, im.fingerprint, menu).await {
                    let _ = ev.send(BgEvent::Log(format!("下发运行菜单失败：{e}")));
                }
                // 手环快应用已起来：把之前可能被丢弃的认领补一次，
                // 这样即使电脑端没等到应用启动就发了 SYNC，也不会漏掉。
                let fp = APP_FP
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| hex_decode(PC_CONTROL_FP_HEX));
                if let Err(e) = claim_app(addr, PC_CONTROL_PKG, fp).await {
                    tracing::warn!(err = %e, "hello 后补发认领失败");
                }
            }
        }
        // 新版手环只上报"按了哪个键"（type=key + key 字段），
        // 旧版手环仍发 type=cmd + cmd 字段；两者都按按键 id 处理，
        // 命令含义、音量步长等全部在 PC 端 actions::execute 里计算。
        "cmd" | "key" => {
            let id = value.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let cmd = value
                .get("key")
                .or_else(|| value.get("cmd"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let provided = value.get("secret").and_then(|v| v.as_str()).unwrap_or("");

            if !settings.secret.is_empty() && provided != settings.secret {
                let frame = serde_json::json!({
                    "v": 1, "type": "result", "id": id,
                    "ok": false, "message": "访问密钥不匹配，请重新生成并同步手环配置"
                });
                let _ = send_to_band(addr, &im.pkg_name, im.fingerprint, frame.to_string()).await;
                return;
            }

            let st = settings.clone();
            let cmd_for_exec = cmd.clone();
            let join = tokio::task::spawn_blocking(move || actions::execute(&cmd_for_exec, &st)).await;

            let (ok, message) = match join {
                Ok(Ok(msg)) => (true, msg),
                Ok(Err(msg)) => (false, msg),
                Err(e) => (false, format!("后台执行出错：{e}")),
            };
            let _ = ev.send(BgEvent::Log(format!("{cmd}：{message}")));

            let frame = serde_json::json!({
                "v": 1, "type": "result", "id": id,
                "ok": ok, "message": message
            });
            if let Err(e) = send_to_band(addr, &im.pkg_name, im.fingerprint, frame.to_string()).await
            {
                let _ = ev.send(BgEvent::Error(e));
            }
        }
        _ => {}
    }
}

/// 生成运行菜单帧：菜单项数量与名称由 PC 端「名称-命令」配置决定；
/// id 为过滤后列表的序号，手环点击回传 run:<序号> 由 PC 执行对应命令。
fn run_menu_frame(settings: &Settings) -> String {
    let items: Vec<serde_json::Value> = settings
        .run_items
        .iter()
        .filter(|i| !i.command.trim().is_empty())
        .enumerate()
        .map(|(idx, i)| {
            let name = if i.name.trim().is_empty() {
                i.command.trim()
            } else {
                i.name.trim()
            };
            serde_json::json!({"id": idx.to_string(), "name": name})
        })
        .collect();
    serde_json::json!({"type": "menu", "items": items}).to_string()
}

/// 链路静默期（快应用在后台/熄屏时手环不发数据）的轻量写探测。
/// 只用于确认链路还能写，不产生用户可见错误；显式“已断开”才当作掉线。
async fn link_write_probe(addr: &str) -> Result<(), String> {
    let fp = APP_FP
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| hex_decode(PC_CONTROL_FP_HEX));
    let probe = serde_json::json!({"type":"hello","from":"pc","ts":0}).to_string();
    send_to_band(addr, PC_CONTROL_PKG, fp, probe).await
}

async fn send_to_band(
    addr: &str,
    pkg_name: &str,
    fingerprint: Vec<u8>,
    text: String,
) -> Result<(), String> {
    let app = AppInfo {
        package_name: pkg_name.to_string(),
        fingerprint,
    };
    let device_id = addr.to_string();
    let out: anyhow::Result<()> = with_rt_mut(move |rt| {
        rt.with_device_mut(&device_id, move |world, entity| {
            let Some(mut sys) = world.get_mut::<ThirdpartyAppSystem>(entity) else {
                return Err(anyhow::anyhow!("设备尚未就绪，请稍等几秒后重试"));
            };
            sys.send_phone_message(&app, text.into_bytes())
        })
        .unwrap_or_else(|| Err(anyhow::anyhow!("设备已断开")))
    })
    .await;
    out.map_err(|e| format!("向手环回传结果失败：{e}"))
}

/// 应答手环的「请求共享设备」：把自己（Windows PC）登记为一个可控制设备。
/// Interconnection 报文 corelib 未实现，因此这里直接向协议栈投递原始 WearPacket。
async fn reply_share_devices(addr: &str) -> Result<(), String> {
    let share = xp::ShareDevice {
        r#type: xp::DeviceType::WindowsPc as i32,
        id: format!("pc-{addr}"),
        name: "我的电脑".to_string(),
        info: Some(xp::share_device::Info::AudioInfo(xp::AudioInfo {
            state: 1,
            data: None,
            output_id: "default".to_string(),
        })),
    };

    let packet = xp::WearPacket {
        r#type: xp::wear_packet::Type::Interconnection as i32,
        id: xp::interconnection::InterconnectionId::SyncShareDevices as u32,
        payload: Some(xp::wear_packet::Payload::Interconnection(xp::Interconnection {
            payload: Some(xp::interconnection::Payload::ShareDevices(
                xp::share_device::List { list: vec![share] },
            )),
        })),
    };

    log_pb_tx("share_devices", &packet);
    enqueue_pb(addr, packet).await
}

// ---------------- 直连引导：认领 + 拉起 ----------------

/// 认证成功后的引导序列（提速版：去掉固定长等待）
/// 1) 立刻 LAUNCH_APP 拉起手环快应用，紧跟一次认领（部分固件此时会丢弃，靠后面补）；
/// 2) 短等 400ms 让应用冷启动，再补认领 + 探测，激活双向通路；
/// 3) 立刻下发运行菜单，不再等应用列表；
/// 4) 最后才在后台核对应用列表（最长 15s，超时只记日志），不影响已可用功能。
async fn bootstrap_after_auth(
    addr: String,
    ev: Sender<BgEvent>,
    settings: std::sync::Arc<std::sync::RwLock<Settings>>,
) {
    let emit = |e: BgEvent| ev.send(e).is_ok();
    let t0 = Instant::now();

    let mut fingerprint = hex_decode(PC_CONTROL_FP_HEX);
    *APP_FP.lock().unwrap() = Some(fingerprint.clone());

    // 拉起手环应用，让桥接层激活后再认领+发探测。
    // 部分手环固件在应用未启动时收到的 SYNC 会被丢弃，靠后面的补发和 hello 兜底。
    match launch_pc_control(&addr).await {
        Ok(()) => {
            emit(BgEvent::Log("已请求拉起手环上的遥控应用…".to_string()));
        }
        Err(e) => {
            emit(BgEvent::Log(format!("拉起手环应用失败：{e}")));
        }
    }
    let _ = claim_app(&addr, PC_CONTROL_PKG, fingerprint.clone()).await;

    // 只等应用冷启动的 400ms（原来固定等 1200ms），随后补认领并激活转发通路
    tokio::time::sleep(Duration::from_millis(400)).await;
    let _ = claim_app(&addr, PC_CONTROL_PKG, fingerprint.clone()).await;
    let probe = serde_json::json!({"type":"hello","from":"pc","ts":0}).to_string();
    match send_to_band(&addr, PC_CONTROL_PKG, fingerprint.clone(), probe).await {
        Ok(()) => {
            tracing::info!(elapsed_ms = t0.elapsed().as_millis(), "探测消息已发送");
        }
        Err(e) => {
            emit(BgEvent::Log(format!("发送探测消息失败：{e}")));
        }
    }

    // 菜单先发：应用列表最长 15s，会拖慢用户真正能操作的时间点
    let menu = settings
        .read()
        .map(|s| run_menu_frame(&s))
        .unwrap_or_default();
    match send_to_band(&addr, PC_CONTROL_PKG, fingerprint.clone(), menu).await {
        Ok(()) => {
            tracing::info!(elapsed_ms = t0.elapsed().as_millis(), "引导完成：菜单已下发");
            emit(BgEvent::Log(format!(
                "手环已就绪，运行菜单已下发（耗时 {} 毫秒）。",
                t0.elapsed().as_millis()
            )));
        }
        Err(e) => {
            emit(BgEvent::Log(format!("下发运行菜单失败：{e}")));
        }
    }

    // 链路已建立后再核对安装信息，纯诊断用途，失败不影响使用
    match fetch_quick_apps(&addr).await {
        Ok(apps) => {
            tracing::info!(count = apps.len(), "手环已安装快应用列表");
            for app in &apps {
                tracing::info!(
                    pkg = %app.package_name,
                    ver = app.version_code,
                    fp = %hex_of(&app.fingerprint),
                    name = %app.app_name,
                    "installed quick app"
                );
            }
            if let Some(mine) = apps.iter().find(|a| a.package_name == PC_CONTROL_PKG) {
                emit(BgEvent::Log(format!(
                    "手环上已安装 PC 遥控应用（版本 {}），指纹核对一致。",
                    mine.version_code
                )));
                fingerprint = mine.fingerprint.clone();
                *APP_FP.lock().unwrap() = Some(fingerprint.clone());
                tracing::info!(fp = %hex_of(&fingerprint), "已按手环上报的指纹更新");
            } else {
                emit(BgEvent::Log(
                    "手环应用列表里没有找到 PC 遥控应用，请确认 rpk 已安装。".to_string(),
                ));
            }
        }
        Err(e) => {
            tracing::warn!(err = %e, "获取手环应用列表失败");
            emit(BgEvent::Log(format!(
                "获取手环应用列表失败（{e}），已按已知指纹直连。"
            )));
        }
    }

    // 通道确认激活后再补发一次运行菜单已被移除：菜单已在上方下发，
    // 手环发来的 hello 也会再触发一次（见 handle_interconnect），无需固定等待补发。
    tracing::info!(total_ms = t0.elapsed().as_millis(), "bootstrap finished");
}

/// 从手环读取已安装第三方快应用列表（含签名指纹）。
async fn fetch_quick_apps(addr: &str) -> Result<Vec<xp::AppItem>, String> {
    let device_id = addr.to_string();
    let rx: anyhow::Result<tokio::sync::oneshot::Receiver<anyhow::Result<Vec<xp::AppItem>>>> =
        with_rt_mut(move |rt| {
            rt.with_device_mut(&device_id, move |world, entity| {
                let Some(mut sys) = world.get_mut::<ResourceSystem>(entity) else {
                    return Err(anyhow::anyhow!("设备尚未就绪"));
                };
                Ok(sys.request_quick_app_list())
            })
            .unwrap_or_else(|| Err(anyhow::anyhow!("设备已断开")))
        })
        .await;
    let rx = rx.map_err(|e| format!("请求应用列表失败：{e}"))?;
    // 实测手环应用列表应答常在 6~12 秒才返回，5 秒会把正常应答误判为超时。
    match tokio::time::timeout(Duration::from_secs(15), rx).await {
        Ok(Ok(Ok(apps))) => Ok(apps),
        Ok(Ok(Err(e))) => Err(format!("手环返回错误：{e}")),
        Ok(Err(_)) => Err("应答通道已关闭".to_string()),
        Err(_) => Err("等待手环应答超时（15 秒）".to_string()),
    }
}

/// 主动向手环认领配套应用：SYNC_PHONE_APP_STATUS(status=CONNECTED)。
async fn claim_app(addr: &str, pkg: &str, fingerprint: Vec<u8>) -> Result<(), String> {
    let packet = xp::WearPacket {
        r#type: xp::wear_packet::Type::ThirdpartyApp as i32,
        id: xp::thirdparty_app::ThirdpartyAppId::SyncPhoneAppStatus as u32,
        payload: Some(xp::wear_packet::Payload::ThirdpartyApp(xp::ThirdpartyApp {
            payload: Some(xp::thirdparty_app::Payload::AppStatus(xp::PhoneAppStatus {
                basic_info: xp::BasicInfo {
                    package_name: pkg.to_string(),
                    fingerprint,
                },
                status: xp::phone_app_status::Status::Connected as i32,
            })),
        })),
    };
    log_pb_tx("claim_app", &packet);
    enqueue_pb(addr, packet).await
}

/// 拉起手环上的 PC 遥控快应用（LAUNCH_APP，fire-and-forget）。
async fn launch_pc_control(addr: &str) -> Result<(), String> {
    let fingerprint = APP_FP
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| hex_decode(PC_CONTROL_FP_HEX));
    let packet = xp::WearPacket {
        r#type: xp::wear_packet::Type::ThirdpartyApp as i32,
        id: xp::thirdparty_app::ThirdpartyAppId::LaunchApp as u32,
        payload: Some(xp::wear_packet::Payload::ThirdpartyApp(xp::ThirdpartyApp {
            payload: Some(xp::thirdparty_app::Payload::LaunchInfo(xp::LaunchInfo {
                basic_info: xp::BasicInfo {
                    package_name: PC_CONTROL_PKG.to_string(),
                    fingerprint,
                },
                uri: String::new(),
            })),
        })),
    };
    log_pb_tx("launch_app", &packet);
    enqueue_pb(addr, packet).await
}

/// 通过 BLE 把手环快应用 rpk 直接安装到手表。
/// 走 corelib 的 InstallSystem：发 PREPARE_INSTALL_APP → 等手环 Ready →
/// MASS 分片传文件 → 等 INSTALL_RESULT。签名相同，安装后指纹不变。
async fn install_rpk(addr: &str, path: &std::path::Path) -> Result<String, String> {
    let data = std::fs::read(path).map_err(|e| format!("读取 rpk 失败：{e}"))?;
    let size = data.len();
    let pkg = PC_CONTROL_PKG.to_string();
    let device_id = addr.to_string();

    type BoxFuture = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>;
    let fut: anyhow::Result<BoxFuture> = with_rt_mut(move |rt| {
        rt.with_device_mut(&device_id, move |world, entity| {
            let Some(mut sys) = world.get_mut::<InstallSystem>(entity) else {
                return Err(anyhow::anyhow!("设备尚未就绪"));
            };
            let f = sys.send_install_request(
                MassDataType::ThirdPartyApp,
                data,
                Some(pkg.as_str()),
            )?;
            Ok(Box::pin(f) as BoxFuture)
        })
        .unwrap_or_else(|| Err(anyhow::anyhow!("设备已断开")))
    })
    .await;

    let fut = fut.map_err(|e| format!("准备安装失败：{e}"))?;
    fut.await
        .map_err(|e| format!("手环安装失败：{e}"))?;
    Ok(format!("安装完成（{size} 字节）"))
}

/// 找 rpk：优先 exe 同目录（便于把 rpk 和 exe 放一起分发），
/// 其次 exe 附近的 band-app/dist，最后回退到开发机工作区路径。
fn newest_rpk() -> Option<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
            dirs.push(dir.join("band-app").join("dist"));
            dirs.push(dir.join("dist"));
            if let Some(up) = dir.parent() {
                dirs.push(up.join("band-app").join("dist"));
            }
        }
    }
    dirs.push(std::path::PathBuf::from(
        r"d:\project\20260918手环连接器\band-app\dist",
    ));
    dirs.push(std::path::PathBuf::from(
        r"d:\project\20260918手环连接器\.temp_band-app\dist",
    ));

    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("rpk")) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let Ok(t) = meta.modified() else { continue };
            if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                best = Some((t, p));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// 记录发出的 protobuf 明文，便于和手环侧行为逐字节对照。
fn log_pb_tx(tag: &str, packet: &xp::WearPacket) {
    tracing::info!(
        tag,
        pb_type = packet.r#type,
        pb_id = packet.id,
        hex = %hex_of(&packet.encode_to_vec()),
        "PBTX packet"
    );
}

fn hex_decode(s: &str) -> Vec<u8> {
    // 按字节两两切分，奇数字符或非 ASCII 输入不会越界/切到 UTF-8 边界而 panic
    s.as_bytes()
        .chunks_exact(2)
        .filter_map(|pair| std::str::from_utf8(pair).ok())
        .filter_map(|pair| u8::from_str_radix(pair, 16).ok())
        .collect()
}

/// 绕过具体组件，直接往协议栈塞一个 WearPacket。
async fn enqueue_pb(addr: &str, packet: xp::WearPacket) -> Result<(), String> {
    let device_id = addr.to_string();
    let out: anyhow::Result<()> = with_rt_mut(move |rt| {
        rt.with_device_mut(&device_id, move |world, entity| {
            let Some(mut dev) = world.get_mut::<XiaomiDevice>(entity) else {
                return Err(anyhow::anyhow!("设备尚未就绪"));
            };
            corelib::device::xiaomi::packet::cipher::enqueue_pb_packet(
                &mut dev,
                packet,
                "pc-direct::interconnect",
            );
            Ok(())
        })
        .unwrap_or_else(|| Err(anyhow::anyhow!("设备已断开")))
    })
    .await;
    out.map_err(|e| format!("发送 interconnect 应答失败：{e}"))
}

// ---------------- 辅助 ----------------

// 通过 serde 反序列化构造 bluest 的 Windows DeviceId（其字段私有，无公开构造器），
// 然后让 Windows 按已缓存/已配对的设备记录直接创建 BluetoothLEDevice，无需实时广播。
async fn open_device_by_id(adapter: &Adapter, id: &str) -> Result<BleDevice, String> {
    let quoted = format!("{{\"Windows\":{:?}}}", id.as_bytes());
    let device_id: bluest::DeviceId = serde_json::from_str(&quoted).map_err(|e| e.to_string())?;
    adapter.open_device(&device_id).await.map_err(|e| human::ble(e))
}

async fn find_device_by_addr(adapter: &Adapter, addr: &str) -> Result<BleDevice, String> {
    let mut scan = adapter.scan(&[]).await.map_err(|e| human::ble(e))?;
    let deadline = Instant::now() + Duration::from_secs(SCAN_SECONDS);
    while Instant::now() < deadline {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            item = scan.next() => {
                if let Some(item) = item {
                    let id = item.device.id().to_string();
                    if id.eq_ignore_ascii_case(addr) {
                        return Ok(item.device);
                    }
                }
            }
        }
    }
    Err("没有再次找到这只手环，请先点“扫描设备”，并确认手环有电且未连着手机。".to_string())
}

fn uuid_compact(uuid: bluest::Uuid) -> String {
    uuid.to_string().replace('-', "").to_ascii_lowercase()
}
