//! NexusMCP 桌面控制台设计系统（Design System）：
//! 高对比度暗色色板（所有暗底文字均满足 WCAG AA/AAA 对比度，杜绝蓝底蓝字/灰底暗字混色）、
//! 高 DPI 友好字号阶梯、首选系统 CJK 字体、三级按钮体系、居中带遮罩模态弹窗、
//! 右下角悬浮不跳动 Toast 及可拖选只读文本组件。

use eframe::egui::{
    self, Align2, Area, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Frame, Id, Margin, Order, RichText, Sense, Stroke, TextStyle, Ui, Vec2,
};
use std::sync::Arc;
use tracing::info;

// ---- 统一暗色表面色板（Slate / Zinc 层次清晰） ----
pub const BG_BASE: Color32 = Color32::from_rgb(13, 17, 24);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(17, 22, 32);
pub const BG_CARD: Color32 = Color32::from_rgb(23, 29, 42);
pub const BG_MODAL: Color32 = Color32::from_rgb(27, 34, 49);
pub const BG_INPUT: Color32 = Color32::from_rgb(12, 16, 24);
pub const BG_ELEVATED: Color32 = Color32::from_rgb(34, 42, 58);
pub const BG_HOVER: Color32 = Color32::from_rgb(44, 54, 74);
pub const BG_ACTIVE: Color32 = Color32::from_rgb(53, 66, 90);

pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(46, 56, 76);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(72, 86, 114);

// ---- 暗底高对比度文字色板（在 BG_CARD / BG_SIDEBAR / BG_INPUT 上均清晰可读） ----
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 252);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(184, 197, 218);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(144, 158, 182);

// ---- 语义色板：严格区分「按钮/边框实色」与「暗底专用高亮文字色」 ----
/// 主按钮实心底色（Tailwind Blue-600，配纯白字对比度 > 5.2:1）
pub const ACCENT_BTN: Color32 = Color32::from_rgb(37, 99, 235);
/// 强调边框/指示线
pub const ACCENT: Color32 = Color32::from_rgb(59, 130, 246);
/// 选中态深蓝底色
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(30, 58, 108);
/// 暗底专用亮蓝文字/胶囊色（在暗底与 ACCENT_SOFT 上均高对比可读）
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(125, 185, 255);

/// 暗底专用亮绿（Success）
pub const SUCCESS: Color32 = Color32::from_rgb(74, 222, 128);
/// 暗底专用亮琥珀（Warning）
pub const WARNING: Color32 = Color32::from_rgb(252, 211, 77);
/// 暗底专用亮红（Error / Danger 文字与徽标）
pub const DANGER: Color32 = Color32::from_rgb(248, 113, 113);
pub const DANGER_BG: Color32 = Color32::from_rgb(74, 28, 36);
pub const DANGER_BORDER: Color32 = Color32::from_rgb(165, 56, 68);
pub const DANGER_TEXT: Color32 = Color32::from_rgb(254, 202, 202);
/// 暗底专用亮紫（外部 MCP 聚合指标色）
pub const PURPLE_TEXT: Color32 = Color32::from_rgb(165, 180, 252);

/// 配置跨平台系统中文字体，并将其置于 `Proportional` **首位**，
/// 彻底消除 `Ubuntu-Light` 与中文字体混排时的粗细割裂与基线错位。
pub fn configure_fonts(ctx: &egui::Context) {
    let candidates: &[&str] = {
        #[cfg(windows)]
        {
            &[
                r"C:\Windows\Fonts\msyh.ttc",
                r"C:\Windows\Fonts\msyh.ttf",
                r"C:\Windows\Fonts\Deng.ttf",
                r"C:\Windows\Fonts\simhei.ttf",
            ]
        }
        #[cfg(target_os = "macos")]
        {
            &[
                "/System/Library/Fonts/PingFang.ttc",
                "/System/Library/Fonts/Hiragino Sans GB.ttc",
                "/System/Library/Fonts/STHeiti Medium.ttc",
                "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            ]
        }
        #[cfg(target_os = "linux")]
        {
            &[
                "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
                "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
            ]
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            &[]
        }
    };

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = FontDefinitions::default();
            fonts.font_data.insert(
                "system_cjk".to_owned(),
                Arc::new(FontData::from_owned(bytes)),
            );
            // Proportional 首位：中英文统一由系统无衬线字体渲染，字重与基线完全一致
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "system_cjk".to_owned());
            // Monospace 保持内置等宽英文字体在前、CJK 作为中文回退
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("system_cjk".to_owned());
            ctx.set_fonts(fonts);
            info!(font = %path, "已加载首选系统中文字体");
            return;
        }
    }
}

/// 应用高对比度暗色产品主题与透气间距体系
pub fn apply_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();

    style.text_styles = [
        (TextStyle::Heading, FontId::new(18.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(13.0, FontFamily::Proportional)),
        (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
    ]
    .into();

    style.spacing.item_spacing = Vec2::new(10.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.window_margin = Margin::same(16);
    style.spacing.interact_size.y = 28.0;
    style.spacing.scroll = egui::style::ScrollStyle::thin();

    let mut v = egui::Visuals::dark();
    v.panel_fill = BG_BASE;
    v.window_fill = BG_MODAL;
    v.extreme_bg_color = BG_INPUT;
    v.faint_bg_color = Color32::from_rgb(28, 35, 50);
    v.override_text_color = Some(TEXT_PRIMARY);
    v.hyperlink_color = ACCENT_TEXT;
    v.code_bg_color = Color32::from_rgb(30, 38, 56);
    v.warn_fg_color = WARNING;
    v.error_fg_color = DANGER_TEXT;
    v.text_cursor.stroke = Stroke::new(2.0_f32, Color32::from_rgb(240, 247, 255));
    v.interact_cursor = Some(egui::CursorIcon::PointingHand);

    v.window_corner_radius = CornerRadius::same(12);
    v.window_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    v.menu_corner_radius = CornerRadius::same(8);

    v.widgets.noninteractive.bg_fill = BG_CARD;
    v.widgets.noninteractive.weak_bg_fill = BG_CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    v.widgets.inactive.bg_fill = BG_ELEVATED;
    v.widgets.inactive.weak_bg_fill = BG_ELEVATED;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_STRONG);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.corner_radius = CornerRadius::same(6);

    v.widgets.hovered.bg_fill = BG_HOVER;
    v.widgets.hovered.weak_bg_fill = BG_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_TEXT);
    v.widgets.hovered.fg_stroke = Stroke::new(1.2_f32, Color32::WHITE);
    v.widgets.hovered.corner_radius = CornerRadius::same(6);

    v.widgets.active.bg_fill = BG_ACTIVE;
    v.widgets.active.weak_bg_fill = BG_ACTIVE;
    v.widgets.active.bg_stroke = Stroke::new(1.2_f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    v.widgets.active.corner_radius = CornerRadius::same(6);

    v.widgets.open.bg_fill = BG_HOVER;
    v.widgets.open.weak_bg_fill = BG_HOVER;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.open.fg_stroke = Stroke::new(1.2_f32, Color32::WHITE);
    v.widgets.open.corner_radius = CornerRadius::same(6);

    // 关键修复：egui 用 selection.stroke.color 绘制下拉框选中项文字、复选框对勾、光标与高亮前景，
    // 必须使用高亮度浅色（接近纯白），绝不能与深蓝 selection.bg_fill 混色！
    v.selection.bg_fill = ACCENT_BTN;
    v.selection.stroke = Stroke::new(1.2_f32, Color32::from_rgb(240, 247, 255));

    style.visuals = v;
    // 关键修复：egui 0.31 默认跟随系统浅色/深色主题（ThemePreference::System），
    // 若 Windows 处于浅色模式，启动首帧后会切到内置白底 light_style，导致输入框白底白字、普通文字黑字配暗卡混色！
    // 这里强制锁定暗色主题，并同时覆写 Dark/Light 两套 Style 作为双保险。
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
}

// ---- 通用组件 ----

pub fn card(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui)) {
    Frame::NONE
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add_contents(ui);
        });
}

pub fn section_title(ui: &mut Ui, title: &str, subtitle: Option<&str>) {
    ui.label(RichText::new(title).strong().size(15.0).color(TEXT_PRIMARY));
    if let Some(sub) = subtitle {
        ui.label(RichText::new(sub).small().color(TEXT_SECONDARY));
    }
    ui.add_space(4.0);
}

pub fn primary_button(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
    let (fill, border, fg) = if enabled {
        (ACCENT_BTN, ACCENT, Color32::WHITE)
    } else {
        (Color32::from_rgb(38, 56, 88), BORDER_STRONG, TEXT_SECONDARY)
    };
    let btn = egui::Button::new(RichText::new(text).strong().color(fg))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(6));
    ui.add_enabled(enabled, btn)
}

pub fn secondary_button(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
    let btn = egui::Button::new(
        RichText::new(text).color(if enabled { TEXT_PRIMARY } else { TEXT_SECONDARY }),
    )
    .fill(BG_ELEVATED)
    .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
    .corner_radius(CornerRadius::same(6));
    ui.add_enabled(enabled, btn)
}

pub fn danger_button(ui: &mut Ui, text: &str, enabled: bool) -> egui::Response {
    let btn = egui::Button::new(RichText::new(text).color(DANGER_TEXT))
        .fill(DANGER_BG)
        .stroke(Stroke::new(1.0_f32, DANGER_BORDER))
        .corner_radius(CornerRadius::same(6));
    ui.add_enabled(enabled, btn)
}

pub fn status_pill(ui: &mut Ui, text: &str, color: Color32) {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 30);
    let border = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 128);
    Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(99))
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(RichText::new("●").size(9.0).color(color));
                ui.label(RichText::new(text).small().strong().color(color));
            });
        });
}

/// 分段切换按钮（用于「临时域名 vs 绑定自有 Cloudflare 域名」等二选一主控切换）
pub fn segment_button(ui: &mut Ui, text: &str, selected: bool) -> egui::Response {
    let (fill, stroke, fg) = if selected {
        (ACCENT_BTN, Stroke::new(1.0_f32, ACCENT_TEXT), Color32::WHITE)
    } else {
        (
            BG_INPUT,
            Stroke::new(1.0_f32, BORDER_STRONG),
            TEXT_SECONDARY,
        )
    };
    ui.add(
        egui::Button::new(RichText::new(text).strong().color(fg))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(7)),
    )
}

pub fn kpi_card(ui: &mut Ui, label: &str, value: &str, sub: &str, accent: Color32) {
    Frame::NONE
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new(label).small().color(TEXT_SECONDARY));
            ui.add_space(2.0);
            ui.label(RichText::new(value).strong().size(18.0).color(accent));
            ui.label(RichText::new(sub).small().color(TEXT_MUTED));
        });
}

/// 可鼠标拖选与 Ctrl+C 复制的只读单行框（不发灰、保持清晰可读且不可被改写）
pub fn selectable_readonly_line(ui: &mut Ui, text: &str, width: f32) {
    let mut copy = text.to_string();
    ui.add(
        egui::TextEdit::singleline(&mut copy)
            .font(TextStyle::Monospace)
            .background_color(BG_INPUT)
            .text_color(TEXT_PRIMARY)
            .desired_width(width.max(120.0)),
    );
}

/// 可拖选复制的只读多行代码块
pub fn selectable_readonly_code(ui: &mut Ui, text: &str, rows: usize) {
    let mut copy = text.to_string();
    ui.add(
        egui::TextEdit::multiline(&mut copy)
            .font(TextStyle::Monospace)
            .background_color(BG_INPUT)
            .text_color(TEXT_PRIMARY)
            .desired_rows(rows)
            .desired_width(f32::INFINITY),
    );
}

/// 居中带半透明暗色背景遮罩（Backdrop）的模态弹窗，防止弹窗期间误点底层界面，
/// 且自动约束最大宽高以适配各种 DPI 与小屏设备。
pub fn modal_window(
    ctx: &egui::Context,
    id: &str,
    title: &str,
    max_width: f32,
    content: impl FnOnce(&mut Ui),
) {
    let screen = ctx.screen_rect();
    // 1. 全屏半透明遮罩层（吸收底层点击事件）
    Area::new(Id::new(format!("{id}_backdrop")))
        .order(Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_black_alpha(165));
        });

    // 2. 居中模态卡片窗口
    let w = max_width.min((screen.width() - 48.0).max(320.0));
    let max_h = (screen.height() - 64.0).max(260.0);
    egui::Window::new(RichText::new(title).strong().size(15.0).color(TEXT_PRIMARY))
        .id(Id::new(id))
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .collapsible(false)
        .resizable(false)
        .default_width(w)
        .max_width(w)
        .max_height(max_h)
        .show(ctx, |ui| {
            ui.set_min_width((w - 32.0).max(260.0));
            egui::ScrollArea::vertical()
                .max_height(max_h - 48.0)
                .show(ui, |ui| {
                    content(ui);
                });
        });
}

/// 右下角悬浮 Toast 通知（不占布局流，绝不会导致页面跳动）
pub fn floating_toast(ctx: &egui::Context, message: &str, ok: bool) {
    let color = if ok { SUCCESS } else { DANGER };
    Area::new(Id::new("nexus_floating_toast"))
        .order(Order::Tooltip)
        .anchor(Align2::RIGHT_BOTTOM, Vec2::new(-18.0, -18.0))
        .show(ctx, |ui| {
            Frame::NONE
                .fill(BG_MODAL)
                .stroke(Stroke::new(1.2_f32, color))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(14, 10))
                .shadow(egui::epaint::Shadow {
                    offset: [0, 4],
                    blur: 14,
                    spread: 0,
                    color: Color32::from_black_alpha(140),
                })
                .show(ui, |ui| {
                    ui.set_max_width(420.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(if ok { "●" } else { "▲" }).color(color));
                        ui.label(RichText::new(message).color(TEXT_PRIMARY));
                    });
                });
        });
}

/// 人类可读文件体积格式化（512 B / 18.4 KB / 2.35 MB / 1.12 GB）
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 截断长文本并附带完整内容 hover 提示（防止撑爆表格与窄屏卡片）
pub fn truncated_label(ui: &mut Ui, text: &str, max_chars: usize, color: Color32) {
    let count = text.chars().count();
    if count <= max_chars {
        ui.label(RichText::new(text).color(color));
    } else {
        let head: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        ui.label(RichText::new(format!("{head}…")).color(color))
            .on_hover_text(text);
    }
}

/// 中间省略的长路径展示（保留盘符/根与文件名，hover 显示完整路径）
pub fn truncated_path_label(ui: &mut Ui, path: &str, max_chars: usize) {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= max_chars {
        ui.label(RichText::new(path).color(TEXT_PRIMARY));
    } else {
        let keep_head = (max_chars / 3).max(8);
        let keep_tail = max_chars.saturating_sub(keep_head + 1).max(12);
        let head: String = chars[..keep_head].iter().collect();
        let tail: String = chars[chars.len() - keep_tail..].iter().collect();
        ui.label(RichText::new(format!("{head}…{tail}")).color(TEXT_PRIMARY))
            .on_hover_text(path);
    }
}
