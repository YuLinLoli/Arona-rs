use eframe::egui;
use std::sync::Arc;

/// 加载窗口（标题栏左上角/任务栏）图标：与 exe 图标同源，来自本 crate 的 `assets/arona.png`
/// （放在 crate 内而不是仓库根，是因为 `arona-rs` 要发到 crates.io——包外的文件不进 tarball，
/// 从 crates.io 拉依赖的人会在 `include_bytes!` 处直接编不过。）
pub(super) fn load_window_icon() -> Option<egui::IconData> {
    const PNG: &[u8] = include_bytes!("../../assets/arona.png");
    let rgba = image::load_from_memory(PNG).ok()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

/// 安装中文字体（优先系统黑体/雅黑）
pub(super) fn install_fonts(ctx: &egui::Context) {
    let Some(bytes) = load_cjk_font() else {
        crate::runtime::console::eprint_safe("[Arona] 未找到中文字体，GUI 中文可能显示为方块");
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("cjk".to_owned(), Arc::new(bytes));
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "cjk".to_owned());
    fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .push("cjk".to_owned());
    ctx.set_fonts(fonts);
}

/// 面板的中文字体。
///
/// 只加载面板需要的常规字重，面板退出时一并释放。
fn load_cjk_font() -> Option<egui::FontData> {
    let owned = |path: &std::path::Path| std::fs::read(path).ok().map(egui::FontData::from_owned);
    const WINDOWS: [&str; 8] = [
        "simhei.ttf",
        "msyh.ttc",
        "msyhbd.ttc",
        "msyhl.ttc",
        "simsun.ttc",
        "Deng.ttf",
        "Dengb.ttf",
        "simsunb.ttf",
    ];
    let fonts =
        std::path::PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:/Windows".into()))
            .join("Fonts");
    for name in WINDOWS {
        if let Some(font) = owned(&fonts.join(name)) {
            return Some(font);
        }
    }
    if let Some((regular, _)) = crate::runtime::assets::cjk_font()
        && let Some(font) = owned(&regular)
    {
        return Some(font);
    }
    const OTHERS: [&str; 5] = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
    ];
    for path in OTHERS {
        let path = std::path::PathBuf::from(path);
        if let Some(font) = owned(&path) {
            return Some(font);
        }
    }
    None
}
