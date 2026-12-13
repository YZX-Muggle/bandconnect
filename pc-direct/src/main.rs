// 手环 PC 直连器：GUI 入口
// 界面只使用 egui 0.29 的核心能力（无额外渲染后端、无新增依赖），
// 以便在 Windows 7 这类老系统上尽量少的依赖（OpenGL 3.3 + 系统自带字体）。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod bg;
mod human;
mod model;

use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, Frame, FontId, Layout, Margin, RichText, Rounding, ScrollArea, Sense,
    Stroke, TextStyle, Vec2,
};
use eframe::egui::style::WidgetVisuals;
use model::*;

// ---------------- 色板 / 尺寸 ----------------

const BG: Color32 = Color32::from_rgb(14, 17, 22);
const CARD: Color32 = Color32::from_rgb(22, 26, 33);
const CARD_HI: Color32 = Color32::from_rgb(30, 36, 46);
const BORDER: Color32 = Color32::from_rgb(38, 45, 56);
const TEXT: Color32 = Color32::from_rgb(232, 236, 242);
const MUTED: Color32 = Color32::from_rgb(138, 148, 166);
const ACCENT: Color32 = Color32::from_rgb(76, 141, 255);
const OK: Color32 = Color32::from_rgb(61, 214, 140);
const WARN: Color32 = Color32::from_rgb(255, 176, 58);
const DANGER: Color32 = Color32::from_rgb(255, 91, 82);

/// 超过这个宽度切换为左右双栏（响应式断点）
const WIDE_BREAKPOINT: f32 = 600.0;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("bluest=debug,pc_direct=debug,corelib=debug")
        .with_target(false)
        .try_init()
        .ok();

    // 命令行安装模式：连上手环后自动把最新 rpk 装进去，然后退出。
    if std::env::args().any(|a| a == "--install") {
        return install_cli();
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([520.0, 760.0])
            .with_min_inner_size([400.0, 560.0])
            .with_title("手环 PC 直连器"),
        ..Default::default()
    };
    let result = eframe::run_native(
        "手环 PC 直连器",
        options,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(MyApp::new()))
        }),
    );
    if let Err(err) = &result {
        // Windows 7 上常见原因：显卡驱动只支持 OpenGL 2.x/3.0。
        show_startup_error(&format!(
            "界面初始化失败：{err}\n\n\
             如果这台电脑是 Windows 7，请确认显卡驱动已正确安装，\n\
             且支持 OpenGL 3.3（可在显卡控制面板中查看）。"
        ));
    }
    result
}

/// 启动失败时用系统原生弹窗提示，避免窗口一闪而过看不到原因。
fn show_startup_error(msg: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(msg),
            &HSTRING::from("手环 PC 直连器"),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// 无人值守安装：自动连接已配对手环 → 安装 band-app 最新 rpk → 断开退出。
fn install_cli() -> eframe::Result<()> {
    let (cmd_tx, ev_rx) = bg::start();
    let _ = cmd_tx.blocking_send(BgCommand::UpdateSettings(load_config()));

    // 先确认系统蓝牙可用，避免在没有适配器的机器上空等 40 秒扫描超时。
    println!("[安装] 正在检测蓝牙适配器…");
    let _ = cmd_tx.blocking_send(BgCommand::CheckAdapter);
    let check_deadline = Instant::now() + Duration::from_secs(12);
    let mut adapter_ok = false;
    while Instant::now() < check_deadline {
        match ev_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(BgEvent::Adapter(r)) => {
                adapter_ok = r.available;
                println!("[安装] {}", r.summary);
                if !r.available {
                    println!("{}", r.diagnostics);
                    return Ok(());
                }
                break;
            }
            Ok(BgEvent::Log(m)) => println!("{m}"),
            Ok(BgEvent::Error(e)) => println!("[错误] {e}"),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if !adapter_ok {
        println!("[安装] 蓝牙适配器检测失败，未安装。");
        return Ok(());
    }

    // 先扫描再选中手环：原来写死的 Windows DeviceId 只在本机有效，
    // 换电脑/换蓝牙适配器后必然连接失败。
    println!("[安装] 正在扫描附近的手环…");
    let _ = cmd_tx.blocking_send(BgCommand::Scan);
    let mut target: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline {
        match ev_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(BgEvent::Devices(list)) if !list.is_empty() => {
                let picked = list
                    .iter()
                    .find(|d| d.likely_band)
                    .or_else(|| {
                        list.iter().find(|d| {
                            let n = d.name.to_ascii_lowercase();
                            n.contains("手环") || n.contains("band") || n.contains("mi ")
                        })
                    })
                    .or_else(|| list.first())
                    .map(|d| (d.addr.clone(), d.name.clone()));
                if let Some((addr, name)) = picked {
                    println!("[安装] 选中设备：{name} ({addr})");
                    target = Some(addr);
                    break;
                }
            }
            Ok(BgEvent::Log(m)) => println!("{m}"),
            Ok(BgEvent::Error(e)) => println!("[错误] {e}"),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let Some(target) = target else {
        println!("[安装] 没有扫描到手环，未安装。请确认手环已断开手机蓝牙、在电脑附近。");
        return Ok(());
    };

    println!("[安装] 正在连接手环…");
    let _ = cmd_tx.blocking_send(BgCommand::Connect(target));

    let mut connected = false;
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        match ev_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(BgEvent::Phase(Phase::Connected)) => {
                connected = true;
                break;
            }
            Ok(BgEvent::Log(m)) => println!("{m}"),
            Ok(BgEvent::Error(e)) => println!("[错误] {e}"),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if !connected {
        println!("[安装] 连接超时，未安装。");
        return Ok(());
    }

    println!("[安装] 已连接，开始安装最新 rpk…");
    let _ = cmd_tx.blocking_send(BgCommand::InstallApp(String::new()));

    let deadline = Instant::now() + Duration::from_secs(300);
    while Instant::now() < deadline {
        match ev_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(BgEvent::Log(m)) => {
                println!("{m}");
                if m.contains("安装完成") {
                    break;
                }
            }
            Ok(BgEvent::Error(e)) => {
                println!("[错误] {e}");
                if e.contains("安装失败") {
                    break;
                }
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = cmd_tx.blocking_send(BgCommand::Disconnect);
    std::thread::sleep(Duration::from_millis(800));
    Ok(())
}

/// egui 内置字体不含中文字形（中文会显示成方块），
/// 载入系统自带中文字体并放到字体回退链最前面。
/// 兼容 Windows 7：雅黑（Vista+）、宋体（Win7 自带）、黑体、等线。
fn setup_fonts(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",    // 微软雅黑
        r"C:\Windows\Fonts\msyhbd.ttc",  // 微软雅黑 Bold
        r"C:\Windows\Fonts\simhei.ttf",  // 黑体
        r"C:\Windows\Fonts\simsun.ttc",  // 宋体（Win7 一定有）
        r"C:\Windows\Fonts\Deng.ttf",    // 等线
    ];
    let font_path = candidates.iter().find(|p| std::path::Path::new(p).exists());
    let Some(path) = font_path else { return };
    let Ok(data) = std::fs::read(path) else { return };

    let mut fonts = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert("cjk".to_owned(), egui::FontData::from_owned(data));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().insert(0, "cjk".to_owned());
    }
    ctx.set_fonts(fonts);
}

/// 统一深色主题：色板、圆角、间距、字号层级。
fn apply_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();

    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.faint_bg_color = CARD;
    v.extreme_bg_color = Color32::from_rgb(10, 12, 16);
    v.window_rounding = Rounding::same(12.0);
    v.menu_rounding = Rounding::same(8.0);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT.gamma_multiply(0.45);
    v.selection.stroke = Stroke::new(1.0, ACCENT);

    v.widgets.noninteractive = WidgetVisuals {
        bg_fill: CARD,
        weak_bg_fill: CARD,
        bg_stroke: Stroke::new(1.0, BORDER),
        rounding: Rounding::same(10.0),
        fg_stroke: Stroke::new(1.0, MUTED),
        expansion: 0.0,
    };
    v.widgets.inactive = WidgetVisuals {
        bg_fill: CARD_HI,
        weak_bg_fill: CARD_HI,
        bg_stroke: Stroke::new(1.0, BORDER),
        rounding: Rounding::same(10.0),
        fg_stroke: Stroke::new(1.0, TEXT),
        expansion: 0.0,
    };
    v.widgets.hovered = WidgetVisuals {
        bg_fill: Color32::from_rgb(38, 46, 58),
        weak_bg_fill: Color32::from_rgb(38, 46, 58),
        bg_stroke: Stroke::new(1.0, ACCENT),
        rounding: Rounding::same(10.0),
        fg_stroke: Stroke::new(1.0, Color32::WHITE),
        expansion: 0.0,
    };
    v.widgets.active = WidgetVisuals {
        bg_fill: ACCENT.gamma_multiply(0.35),
        weak_bg_fill: ACCENT.gamma_multiply(0.35),
        bg_stroke: Stroke::new(1.0, ACCENT),
        rounding: Rounding::same(10.0),
        fg_stroke: Stroke::new(1.0, Color32::WHITE),
        expansion: 0.0,
    };
    v.widgets.open = v.widgets.inactive;

    style.visuals = v;
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.text_styles.insert(TextStyle::Heading, FontId::proportional(19.0));
    style.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
    style.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
    style.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
    style.text_styles.insert(TextStyle::Monospace, FontId::monospace(12.0));
    ctx.set_style(style);
}

// ---------------- 小部件 ----------------

#[derive(Clone, Copy, PartialEq)]
enum Btn {
    Primary,
    Subtle,
    Danger,
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    Frame::none()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .rounding(Rounding::same(12.0))
        .inner_margin(Margin::same(14.0))
        .show(ui, add)
        .inner
}

fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(MUTED));
    ui.add_space(2.0);
}

fn button(ui: &mut egui::Ui, text: &str, kind: Btn, width: f32, enabled: bool) -> bool {
    let (fill, fg, stroke) = match kind {
        Btn::Primary => (ACCENT, Color32::WHITE, Stroke::NONE),
        Btn::Subtle => (CARD_HI, TEXT, Stroke::new(1.0, BORDER)),
        Btn::Danger => (
            Color32::from_rgb(58, 22, 24),
            DANGER,
            Stroke::new(1.0, DANGER.gamma_multiply(0.5)),
        ),
    };
    let rich = RichText::new(text).size(14.0).color(fg);
    ui.add_enabled(
        enabled,
        egui::Button::new(rich)
            .fill(fill)
            .stroke(stroke)
            .rounding(Rounding::same(9.0))
            .min_size(Vec2::new(width, 34.0)),
    )
    .clicked()
}

/// 把扫描阶段的广播 RSSI 映射成“近 / 中 / 远”粗粒度分档。
/// 注意：只有扫描时才有这个值；Windows 连接后不提供 RSSI，
/// 所以它只能用来帮用户挑对设备，不能当作连续测距。
fn rssi_label(rssi: Option<i16>) -> (String, Color32) {
    match rssi {
        None => ("信号未知".to_string(), MUTED),
        Some(v) if v >= -60 => (format!("近 {v} dBm"), OK),
        Some(v) if v >= -75 => (format!("中 {v} dBm"), WARN),
        Some(v) => (format!("远 {v} dBm"), DANGER),
    }
}

fn fmt_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} 秒")
    } else if secs < 3600 {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("{} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    }
}

fn field(ui: &mut egui::Ui, label: &str, hint: &str, value: &mut String, password: bool) {    ui.label(RichText::new(label).size(12.0).color(MUTED));
    ui.add_sized(
        [ui.available_width(), 30.0],
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .password(password),
    );
}

// ---------------- 应用 ----------------

struct MyApp {
    cmd_tx: tokio::sync::mpsc::Sender<BgCommand>,
    ev_rx: std::sync::mpsc::Receiver<BgEvent>,
    phase: Phase,
    devices: Vec<DeviceItem>,
    selected: Option<String>,
    // 设置表单
    authkey: String,
    secret: String,
    ci_id: String,
    /// 手环运行菜单项：(显示名称, CMD 命令)
    run_items: Vec<(String, String)>,
    /// 旧版通知菜单项，仅用于兼容旧手环的 notify:<id> 命令
    legacy_notify_items: Vec<NotifyItem>,
    vol_step: String,
    show_authkey: bool,
    // 其他
    logs: Vec<String>,
    error_banner: Option<String>,
    error_at: Option<Instant>,
    /// 蓝牙适配器检测结果：None=检测中/未知，Some(false)=不可用
    adapter_ok: Option<bool>,
    /// 错误横幅附带的技术诊断文本（为空则不显示“复制诊断”）
    error_diag: String,
    /// 掉线自动重连进度：(第几次, 总次数)
    reconnect: Option<(u32, u32)>,
    /// 本次连上开始的时间，用于显示连接已保持多久
    connected_at: Option<Instant>,
    saved_at: Option<Instant>,
}

impl MyApp {
    fn new() -> Self {
        let (cmd_tx, ev_rx) = bg::start();
        let saved = load_config();

        // 旧配置兼容：已有运行项优先；否则把旧通知项迁移成 ClassIsland 命令
        let mut run_items: Vec<(String, String)> = saved
            .run_items
            .iter()
            .map(|i| (i.name.clone(), i.command.clone()))
            .collect();
        if run_items.is_empty() {
            for it in saved.notify_items.iter().filter(|i| !i.id.trim().is_empty()) {
                let name = if it.name.trim().is_empty() { "通知".to_string() } else { it.name.clone() };
                run_items.push((
                    name,
                    format!("classisland://app/api/automation/run/{}", it.id.trim()),
                ));
            }
            if run_items.is_empty() && !saved.ci_automation_id.trim().is_empty() {
                run_items.push((
                    "通知".to_string(),
                    format!(
                        "classisland://app/api/automation/run/{}",
                        saved.ci_automation_id.trim()
                    ),
                ));
            }
        }

        let app = Self {
            cmd_tx,
            ev_rx,
            phase: Phase::Idle,
            devices: Vec::new(),
            selected: None,
            authkey: saved.authkey.clone(),
            secret: saved.secret.clone(),
            ci_id: saved.ci_automation_id.clone(),
            run_items,
            legacy_notify_items: saved.notify_items.clone(),
            vol_step: format!("{:.2}", saved.volume_step),
            show_authkey: false,
            logs: vec!["正在检测蓝牙适配器…".to_string()],
            error_banner: None,
            error_at: None,
            adapter_ok: None,
            error_diag: String::new(),
            reconnect: None,
            connected_at: None,
            saved_at: None,
        };
        let settings = app.collect_settings();
        app.push_settings(&settings);
        // 启动先检测适配器：若无可用蓝牙，直接给出分层诊断，避免先扫一遍再报错。
        let _ = app.cmd_tx.blocking_send(BgCommand::CheckAdapter);
        app
    }

    fn push_log(&mut self, msg: String) {
        tracing::info!(target: "pc_direct", "{msg}");
        self.logs.push(msg);
        if self.logs.len() > 200 {
            let drop_n = self.logs.len() - 200;
            self.logs.drain(0..drop_n);
        }
    }

    fn pump(&mut self) {
        while let Ok(event) = self.ev_rx.try_recv() {
            match event {
                BgEvent::Log(m) => self.push_log(m),
                BgEvent::Phase(p) => {
                    if p == Phase::Idle && self.phase != Phase::Idle {
                        self.push_log("已回到空闲状态。".to_string());
                    }
                    if p == Phase::Connected {
                        self.reconnect = None;
                        if self.connected_at.is_none() {
                            self.connected_at = Some(Instant::now());
                        }
                    } else if p == Phase::Idle {
                        self.connected_at = None;
                    }
                    self.phase = p;
                }
                BgEvent::Devices(list) => {
                    // 扫描结果可能只到设备、没到 Phase(Scanning)，因此这里无条件刷新列表。
                    // 只预选第一台设备，不自动连接：附近可能有耳机/手机等其它 BLE 设备，
                    // 自动连错设备会白白走一遍认证并弹出误导性的 Authkey 错误。
                    self.devices = list;
                    if self.selected.is_none() {
                        if let Some(d) = self.devices.first() {
                            self.selected = Some(d.addr.clone());
                        }
                    }
                }
                BgEvent::Reconnecting { attempt, max, reason } => {
                    self.reconnect = Some((attempt, max));
                    self.push_log(format!(
                        "{reason}，正在自动重连（第 {attempt}/{max} 次）…"
                    ));
                }
                BgEvent::Error(m) => {
                    self.push_log(format!("错误：{m}"));
                    self.error_banner = Some(m);
                    self.error_at = Some(Instant::now());
                    self.error_diag.clear();
                    // 重连已经放弃（或出现别的硬错误），不再显示“重连中”
                    self.reconnect = None;
                }
                BgEvent::Adapter(report) => {
                    self.adapter_ok = Some(report.available);
                    if report.available {
                        if self.phase == Phase::Idle {
                            if !self.error_diag.is_empty() {
                                self.error_banner = None;
                                self.error_at = None;
                                self.error_diag.clear();
                                self.push_log("蓝牙适配器已恢复可用。".to_string());
                            }
                            self.push_log("蓝牙可用，正在扫描附近的设备…".to_string());
                            self.devices.clear();
                            self.selected = None;
                            self.send(BgCommand::Scan);
                        }
                    } else {
                        // 适配器类问题需要用户去处理，横幅不自动消失，并提供可复制的诊断。
                        self.push_log(format!("蓝牙检测：{}", report.summary));
                        self.error_banner = Some(report.summary);
                        self.error_at = None;
                        self.error_diag = report.diagnostics;
                    }
                }
            }
        }
    }

    fn collect_settings(&self) -> Settings {
        let step = self.vol_step.parse::<f32>().unwrap_or(0.08).clamp(0.01, 0.5);
        let run_items = self
            .run_items
            .iter()
            .map(|(name, command)| RunItem {
                name: name.trim().to_string(),
                command: command.trim().to_string(),
            })
            .filter(|i| !i.command.is_empty())
            .collect();
        Settings {
            authkey: self.authkey.trim().to_string(),
            secret: self.secret.trim().to_string(),
            ci_automation_id: self.ci_id.trim().to_string(),
            notify_items: self.legacy_notify_items.clone(),
            run_items,
            volume_step: step,
        }
    }

    fn push_settings(&self, s: &Settings) {
        let _ = self.cmd_tx.blocking_send(BgCommand::UpdateSettings(s.clone()));
    }

    fn save_and_sync(&self) {
        let s = self.collect_settings();
        self.push_settings(&s);
        save_config(&s);
    }

    fn send(&self, cmd: BgCommand) {
        let _ = self.cmd_tx.blocking_send(cmd);
    }

    // ---------------- 视图组件 ----------------

    fn phase_text(&self) -> (&'static str, Color32) {
        match self.phase {
            Phase::Idle => ("未连接", MUTED),
            Phase::Scanning => ("正在扫描…", WARN),
            Phase::Connecting => ("正在连接…", WARN),
            Phase::Connected => ("已连接", OK),
        }
    }

    fn status_dot(&self, ui: &mut egui::Ui) {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
        let (_, color) = self.phase_text();
        let t = ui.ctx().input(|i| i.time) as f32;
        let alpha = if self.phase == Phase::Connected {
            0.55 + 0.45 * ((t * 2.4).sin().abs())
        } else {
            1.0
        };
        let c = rect.center();
        ui.painter()
            .circle_filled(c, 6.0, color.gamma_multiply(alpha * 0.35));
        ui.painter().circle_filled(c, 4.0, color.gamma_multiply(alpha));
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let (text, _) = self.phase_text();
        let sub = match self.phase {
            Phase::Idle => {
                if let Some((attempt, max)) = self.reconnect {
                    format!("链路断开，正在自动重连（{attempt}/{max}）…")
                } else {
                    match self.adapter_ok {
                        Some(false) => "系统蓝牙不可用；处理后点“重新检测”".to_string(),
                        None => "正在检测蓝牙适配器…".to_string(),
                        Some(true) => "点“扫描设备”开始；手环需断开手机蓝牙".to_string(),
                    }
                }
            }
            Phase::Scanning => "正在查找附近的手环…".to_string(),
            Phase::Connecting => "正在进行 BLE 认证，请保持手环亮屏".to_string(),
            Phase::Connected => {
                let addr = self.selected.clone().unwrap_or_default();
                let kept = self
                    .connected_at
                    .map(|t| fmt_uptime(t.elapsed().as_secs()))
                    .unwrap_or_default();
                if addr.is_empty() {
                    format!("手环已连接 · 已保持 {kept}")
                } else {
                    format!("手环已连接 · {addr} · 已保持 {kept}")
                }
            }
        };
        card(ui, |ui| {
            ui.horizontal(|ui| {
                self.status_dot(ui);
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(text).size(17.0).strong().color(TEXT));
                    ui.label(RichText::new(sub).size(11.5).color(MUTED));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if self.phase == Phase::Connected {
                        if button(ui, "断开", Btn::Subtle, 62.0, true) {
                            self.send(BgCommand::Disconnect);
                        }
                    } else if self.phase == Phase::Idle {
                        if self.reconnect.is_some() {
                            // 自动重连期间不给“扫描”入口，避免打断恢复流程
                            let _ = button(ui, "重连中", Btn::Subtle, 70.0, false);
                        } else {
                            match self.adapter_ok {
                            // 没有可用适配器时不再提供“扫描”，改成一个明确的恢复入口
                            Some(false) => {
                                if button(ui, "重新检测", Btn::Primary, 82.0, true) {
                                    self.adapter_ok = None;
                                    self.error_banner = None;
                                    self.error_at = None;
                                    self.error_diag.clear();
                                    self.push_log("正在重新检测蓝牙适配器…".to_string());
                                    self.send(BgCommand::CheckAdapter);
                                }
                            }
                            Some(true) => {
                                if button(ui, "扫描", Btn::Primary, 70.0, true) {
                                    self.devices.clear();
                                    self.selected = None;
                                    self.save_and_sync();
                                    self.send(BgCommand::Scan);
                                }
                            }
                            None => {
                                let _ = button(ui, "检测中", Btn::Subtle, 70.0, false);
                            }
                            }
                        }
                    }
                });
            });
        });
    }

    fn error_banner(&mut self, ui: &mut egui::Ui) {
        let Some(msg) = self.error_banner.clone() else { return };
        let has_diag = !self.error_diag.is_empty();
        let mut close = false;
        let mut copy_diag = false;
        let mut log_diag = false;
        Frame::none()
            .fill(Color32::from_rgb(52, 20, 22))
            .stroke(Stroke::new(1.0, DANGER.gamma_multiply(0.45)))
            .rounding(Rounding::same(10.0))
            .inner_margin(Margin::same(10.0))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("!").size(14.0).strong().color(DANGER));
                    ui.label(RichText::new(msg).size(12.5).color(Color32::from_rgb(255, 190, 186)));
                    if has_diag {
                        if ui
                            .add(egui::Button::new(RichText::new("复制诊断").size(12.0).color(ACCENT)).fill(Color32::TRANSPARENT).stroke(Stroke::NONE))
                            .on_hover_text("把硬件/服务探测结果复制到剪贴板")
                            .clicked()
                        {
                            copy_diag = true;
                        }
                        if ui
                            .add(egui::Button::new(RichText::new("写入日志").size(12.0).color(ACCENT)).fill(Color32::TRANSPARENT).stroke(Stroke::NONE))
                            .on_hover_text("把完整诊断追加到下方日志面板")
                            .clicked()
                        {
                            log_diag = true;
                        }
                    }
                    if ui
                        .add(egui::Button::new(RichText::new("关闭").size(12.0).color(DANGER)).fill(Color32::TRANSPARENT).stroke(Stroke::NONE))
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        if copy_diag {
            ui.ctx().copy_text(self.error_diag.clone());
            self.push_log("诊断信息已复制到剪贴板。".to_string());
        }
        if log_diag {
            let diag = self.error_diag.clone();
            self.push_log(diag);
        }
        if close {
            self.error_banner = None;
            self.error_at = None;
            self.error_diag.clear();
        }
    }

    fn devices_card(&mut self, ui: &mut egui::Ui) {
        let mut clicked: Option<String> = None;
        card(ui, |ui| {
            section_title(ui, "设备");
            if self.devices.is_empty() {
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("还没有发现设备").size(13.0).color(MUTED));
                    ui.label(
                        RichText::new("请确认手环已断开手机、并保持在电脑附近")
                            .size(11.5)
                            .color(MUTED.gamma_multiply(0.8)),
                    );
                });
                ui.add_space(6.0);
            } else {
                ScrollArea::vertical()
                    .id_salt("devices")
                    .max_height(210.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for d in self.devices.clone() {
                            let addr = d.addr.clone();
                            let selected = self.selected.as_deref() == Some(addr.as_str());
                            let fill = if selected { ACCENT.gamma_multiply(0.18) } else { BG };
                            let stroke = if selected {
                                Stroke::new(1.0, ACCENT.gamma_multiply(0.7))
                            } else {
                                Stroke::new(1.0, BORDER)
                            };
                            let resp = Frame::none()
                                .fill(fill)
                                .stroke(stroke)
                                .rounding(Rounding::same(9.0))
                                .inner_margin(Margin::same(10.0))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&d.name).size(13.5).strong().color(TEXT),
                                        );
                                        if d.likely_band {
                                            ui.label(
                                                RichText::new("手环")
                                                    .size(10.0)
                                                    .color(OK)
                                                    .background_color(
                                                        OK.gamma_multiply(0.15),
                                                    ),
                                            )
                                            .on_hover_text(
                                                "广播里带小米蓝牙服务，隐藏名也可能是手环，优先选它",
                                            );
                                        }
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                let (label, color) = rssi_label(d.rssi);
                                                ui.label(
                                                    RichText::new(label)
                                                        .size(11.0)
                                                        .color(color),
                                                );
                                            },
                                        );
                                    });
                                    ui.label(
                                        RichText::new(&addr)
                                            .size(10.5)
                                            .monospace()
                                            .color(MUTED),
                                    );
                                })
                                .response;
                            let click = ui.interact(
                                resp.rect,
                                ui.id().with(("dev", addr.clone())),
                                Sense::click(),
                            );
                            if click.clicked() {
                                clicked = Some(addr);
                            }
                            ui.add_space(6.0);
                        }
                        ui.label(
                            RichText::new("信号强度只有扫描时才有；Windows 蓝牙连上后不提供实时 RSSI。")
                                .size(10.5)
                                .color(MUTED.gamma_multiply(0.75)),
                        );
                    });
            }
        });
        if let Some(addr) = clicked {
            self.selected = Some(addr);
        }
    }

    fn body(&mut self, ui: &mut egui::Ui) {
        self.devices_card(ui);
        ui.add_space(8.0);
        card(ui, |ui| {
            let can_connect = self.phase == Phase::Idle && self.selected.is_some();
            let w = ui.available_width();
            if button(ui, "连接选中的设备", Btn::Primary, w, can_connect) {
                let addr = self.selected.clone().unwrap_or_default();
                self.save_and_sync();
                self.send(BgCommand::Connect(addr));
            }
            if self.phase == Phase::Scanning {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("正在扫描…").size(12.0).color(MUTED));
                });
            }
        });
    }

    fn actions_card(&mut self, ui: &mut egui::Ui) {
        // 未连接时这些操作必然失败，直接置灰，避免点一下只换来一条错误横幅。
        card(ui, |ui| {
            section_title(ui, "操作");
            let connected = self.phase == Phase::Connected;
            let w = ui.available_width();
            if button(ui, "拉起手环应用", Btn::Primary, w, connected) {
                self.send(BgCommand::LaunchApp);
            }
            ui.add_space(6.0);
            if button(ui, "安装手环应用（最新 rpk）", Btn::Subtle, w, connected) {
                self.send(BgCommand::InstallApp(String::new()));
            }
            ui.add_space(6.0);
            if button(ui, "断开连接", Btn::Danger, w, connected) {
                self.send(BgCommand::Disconnect);
            }
        });
    }

    fn settings_card(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            section_title(ui, "设置");
            field(ui, "Authkey（本手环的认证密钥，hex）", "例如 0a1b2c3d…", &mut self.authkey, true);
            ui.horizontal(|ui| {
                let mut show = self.show_authkey;
                if ui.checkbox(&mut show, RichText::new("显示 Authkey").size(11.5).color(MUTED)).changed() {
                    self.show_authkey = show;
                }
            });
            if self.show_authkey {
                ui.label(
                    RichText::new(self.authkey.clone())
                        .size(10.5)
                        .monospace()
                        .color(MUTED),
                );
            }
            ui.add_space(4.0);
            field(
                ui,
                "访问密钥（须与手环 config.js 的 secret 一致）",
                "留空表示不校验",
                &mut self.secret,
                false,
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("运行菜单项（名称 - CMD 命令，手环上按顺序显示）")
                    .size(12.0)
                    .color(MUTED),
            );
            let row_w = ui.available_width();
            let mut remove_at: Option<usize> = None;
            for (i, (name, command)) in self.run_items.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    let pair_w = (row_w - 76.0).max(120.0);
                    ui.add_sized(
                        [pair_w * 0.38, 28.0],
                        egui::TextEdit::singleline(name).hint_text("显示名称"),
                    );
                    ui.add_sized(
                        [pair_w * 0.58, 28.0],
                        egui::TextEdit::singleline(command)
                            .hint_text("例如：shutdown /s /t 0"),
                    );
                    if ui.small_button("删除").clicked() {
                        remove_at = Some(i);
                    }
                });
            }
            if let Some(i) = remove_at {
                self.run_items.remove(i);
            }
            if self.run_items.len() < 8 && ui.small_button("+ 添加运行项").clicked() {
                self.run_items.push((String::new(), String::new()));
            }
            if self.run_items.is_empty() {
                ui.label(
                    RichText::new("还没有运行项，手环的运行菜单会是空的。")
                        .size(11.0)
                        .color(MUTED),
                );
            }
            ui.add_space(4.0);
            ui.label(RichText::new("音量单步（0.01 ~ 0.5，默认 0.08）").size(12.0).color(MUTED));
            ui.add_sized([90.0, 30.0], egui::TextEdit::singleline(&mut self.vol_step));

            ui.add_space(8.0);
            let w = ui.available_width();
            if button(ui, "保存设置", Btn::Primary, w, true) {
                self.save_and_sync();
                self.saved_at = Some(Instant::now());
            }
            if let Some(t) = self.saved_at {
                if t.elapsed() < Duration::from_secs(2) {
                    ui.label(RichText::new("已保存 ✓").size(11.5).color(OK));
                } else {
                    self.saved_at = None;
                }
            }
        });
    }

    fn logs_card(&mut self, ui: &mut egui::Ui) {
        Frame::none()
            .fill(CARD)
            .stroke(Stroke::new(1.0, BORDER))
            .rounding(Rounding::same(12.0))
            .inner_margin(Margin::same(12.0))
            .show(ui, |ui| {
                egui::CollapsingHeader::new(RichText::new("日志").size(12.5).color(TEXT))
                    .default_open(true)
                    .show(ui, |ui| {
                        egui::Frame::none()
                            .fill(Color32::from_rgb(10, 12, 16))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::same(8.0))
                            .show(ui, |ui| {
                                ScrollArea::vertical()
                                    .id_salt("logs")
                                    .max_height(210.0)
                                    .auto_shrink([false, true])
                                    .stick_to_bottom(true)
                                    .show(ui, |ui| {
                                        for line in &self.logs {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(line)
                                                        .size(11.0)
                                                        .monospace()
                                                        .color(MUTED),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    });
                            });
                    });
            });
    }

    fn hint_card(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            section_title(ui, "使用提示");
            ui.label(RichText::new("1. 手环先断开手机蓝牙").size(12.0).color(TEXT));
            ui.label(RichText::new("2. 点“扫描设备”，选中手环后连接").size(12.0).color(TEXT));
            ui.label(RichText::new("3. 连接后可拉起手环应用远程操作").size(12.0).color(TEXT));
            ui.add_space(4.0);
            ui.label(
                RichText::new("提示：手环侧边按键不会触发命令，请在手环屏幕上点按。")
                    .size(11.0)
                    .color(MUTED),
            );
        });
    }

    // ---------------- 响应式布局 ----------------

    fn narrow_layout(&mut self, ui: &mut egui::Ui) {
        ScrollArea::vertical()
            .id_salt("narrow")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.header(ui);
                self.error_banner(ui);
                ui.add_space(8.0);
                self.body(ui);
                ui.add_space(8.0);
                if self.phase == Phase::Connected {
                    self.actions_card(ui);
                    ui.add_space(8.0);
                } else {
                    self.hint_card(ui);
                    ui.add_space(8.0);
                }
                self.settings_card(ui);
                ui.add_space(8.0);
                self.logs_card(ui);
            });
    }

    fn wide_layout(&mut self, ui: &mut egui::Ui) {
        self.header(ui);
        self.error_banner(ui);
        ui.add_space(8.0);
        let full_h = ui.available_height();
        ui.columns(2, |cols| {
            ScrollArea::vertical()
                .id_salt("wide-left")
                .auto_shrink([false, false])
                .max_height(full_h)
                .show(&mut cols[0], |ui| {
                    self.body(ui);
                    ui.add_space(8.0);
                    self.logs_card(ui);
                });
            ScrollArea::vertical()
                .id_salt("wide-right")
                .auto_shrink([false, false])
                .max_height(full_h)
                .show(&mut cols[1], |ui| {
                    if self.phase == Phase::Connected {
                        self.actions_card(ui);
                    } else {
                        self.hint_card(ui);
                    }
                    ui.add_space(8.0);
                    self.settings_card(ui);
                });
        });
    }
}

impl eframe::App for MyApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.pump();
        if let Some(t) = self.error_at {
            if t.elapsed() > Duration::from_secs(8) {
                self.error_banner = None;
                self.error_at = None;
            }
        }
        // 后台线程通过 mpsc 投递事件，而 egui 空闲时只在有输入事件时才重绘。
        // 必须持续请求重绘，否则扫描/连接/报错结果要等用户动一下鼠标才会显示。
        ctx.request_repaint_after(Duration::from_millis(200));

        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(BG)
                    .inner_margin(Margin::same(12.0)),
            )
            .show(ctx, |ui| {
                if ui.available_width() >= WIDE_BREAKPOINT {
                    self.wide_layout(ui);
                } else {
                    self.narrow_layout(ui);
                }
            });
    }
}

// ---------------- 配置持久化（exe 同目录，U盘友好） ----------------

fn config_path() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    Some(dir.join("pc-direct-config.json"))
}

fn load_config() -> Settings {
    let Some(path) = config_path() else {
        return Settings::default();
    };
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => Settings::default(),
    }
}

fn save_config(settings: &Settings) {
    if let Some(path) = config_path() {
        if let Ok(text) = serde_json::to_string_pretty(settings) {
            let _ = std::fs::write(path, text);
        }
    }
}
