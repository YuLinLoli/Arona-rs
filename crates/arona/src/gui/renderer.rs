use std::sync::Arc;

/// wgpu 尝试变体：从高到低排，正常情况下第一个就够，后面几个是给环境刁钻的机器兜底的
///
/// 两个维度各有一档降级：着色器编译器先降（随包 DXC → 系统 FXC），后端范围再降
/// （DX12/Vulkan → 含 GL 的全部后端）。
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum WgpuFlavor {
    /// DX12/Vulkan + 随程序附带的 DXC（最优：显卡渲染 + 最快最新的着色器编译器）
    Dxc,
    /// 所有后端（含 GL）+ 随程序附带的 DXC
    AllBackendsDxc,
    /// DX12/Vulkan + 系统自带的 FXC（d3dcompiler_47.dll，Win10+ 与服务器都有）
    Fxc,
    /// 所有后端 + 系统自带的 FXC：最后一搏，让 Vulkan/GL 也参与枚举
    AllBackendsFxc,
}

impl WgpuFlavor {
    /// 这一档用不用随包附带的 DXC
    fn uses_dxc(self) -> bool {
        matches!(self, Self::Dxc | Self::AllBackendsDxc)
    }

    /// 这一档要不要放开全部后端（含 GL）
    fn all_backends(self) -> bool {
        matches!(self, Self::AllBackendsDxc | Self::AllBackendsFxc)
    }
}

/// 每个面板进程只接收一个后端。核心和面板使用同一份定义。
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum Backend {
    Glow,
    Mesa,
    Wgpu(WgpuFlavor),
}

impl Backend {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Glow => "glow(OpenGL)",
            Self::Mesa => "glow(软件 OpenGL llvmpipe)",
            Self::Wgpu(WgpuFlavor::Dxc) => "wgpu(DX12/Vulkan+DXC)",
            Self::Wgpu(WgpuFlavor::AllBackendsDxc) => "wgpu(全部后端+DXC)",
            Self::Wgpu(WgpuFlavor::Fxc) => "wgpu(DX12/Vulkan+FXC)",
            Self::Wgpu(WgpuFlavor::AllBackendsFxc) => "wgpu(全部后端+FXC)",
        }
    }
}

/// 系统是否装了真实的 OpenGL 驱动（ICD）。
///
/// Windows 的 OpenGL 分两层：`opengl32.dll` 只是转发层，真正的实现由注册表
/// `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\OpenGLDrivers` 下登记的 ICD 提供。
/// 该键下没有子键时，`wgl` 只能拿到 GDI 自带的 OpenGL 1.1，egui 必然起不来；
/// 某些驱动还会让面板直接闪退，所以先探测一下，能跳过 glow 就跳过。
fn has_hardware_opengl() -> bool {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as isize;
        const KEY_READ: u32 = 0x2_0019;
        const ERROR_SUCCESS: i32 = 0;

        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegOpenKeyExW(
                hkey: isize,
                sub_key: *const u16,
                options: u32,
                sam: u32,
                result: *mut isize,
            ) -> i32;
            fn RegEnumKeyExW(
                hkey: isize,
                index: u32,
                name: *mut u16,
                name_len: *mut u32,
                reserved: *mut u32,
                class: *mut u16,
                class_len: *mut u32,
                last_write: *mut u64,
            ) -> i32;
            fn RegCloseKey(hkey: isize) -> i32;
        }

        let sub_key: Vec<u16> =
            OsStr::new(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\OpenGLDrivers")
                .encode_wide()
                .chain(Some(0))
                .collect();

        let mut key: isize = 0;
        let status =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub_key.as_ptr(), 0, KEY_READ, &mut key) };
        if status != ERROR_SUCCESS {
            // 读不到注册表就别拦着，交给正常的尝试流程去判断
            return true;
        }
        let mut name = [0u16; 512];
        let mut name_len = name.len() as u32;
        let first = unsafe {
            RegEnumKeyExW(
                key,
                0,
                name.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        unsafe { RegCloseKey(key) };
        first == ERROR_SUCCESS
    }
    #[cfg(not(windows))]
    {
        true
    }
}
/// 渲染后端候选顺序：**从高到低**降级 —— 能用显卡就用显卡（且优先用随包的 DXC 编译
/// 着色器），实在不行才退到 CPU 软件 OpenGL(llvmpipe)，最后才是纯命令行模式。
///
/// 为什么不把软渲染排到 wgpu 前面：没有 OpenGL ICD 的机器未必没有显卡（实测装了
/// RX 6700 XT 的机器注册表里同样查不到 ICD 子键，但 wgpu 用 DX12 一秒就能起来），
/// 一上来就走 CPU 软渲染等于白白丢掉显卡。
/// 而 wgpu 在部分 Windows Server 上**会静默卡死**（一个适配器都枚举不到、不报错、
/// 也没有日志，用户看到的就是「双击没反应」），所以每次尝试都挂看门狗，卡死就换后端，
/// 看门狗与后端切换逻辑见 [`super::startup`]。
///
/// 用 `--renderer=glow|wgpu|softgl` 或 `ARONA_RENDERER` 指定后端，硬件失败仍保留 Mesa 兜底。
pub(super) fn renderer_candidates(args: &[String]) -> Vec<Backend> {
    let requested =
        crate::find_arg(args, "--renderer=").or_else(|| std::env::var("ARONA_RENDERER").ok());
    let force_cpu = crate::runtime::softgl::requested(args);
    candidates_for(
        if force_cpu {
            None
        } else {
            requested.as_deref()
        },
        has_hardware_opengl(),
        crate::runtime::softgl::dir().is_some(),
        force_cpu,
        bundled_dxc_ready(),
    )
}

/// [`renderer_candidates`] 的纯函数版本：环境探测结果由参数传入，方便单测覆盖各种机器
pub(super) fn candidates_for(
    requested: Option<&str>,
    has_hardware_gl: bool,
    softgl_available: bool,
    softgl_requested: bool,
    dxc_available: bool,
) -> Vec<Backend> {
    let mut attempts = match requested {
        Some("wgpu") => wgpu_candidates(dxc_available),
        Some("glow") if !has_hardware_gl && softgl_available => vec![Backend::Mesa],
        Some("glow") => vec![Backend::Glow],
        Some("softgl") => vec![Backend::Mesa],
        Some(other) => {
            crate::runtime::console::eprint_safe(&format!(
                "[Arona] 未知渲染后端 {other}（可用 glow / wgpu / softgl），改用自动选择"
            ));
            auto_candidates(
                has_hardware_gl,
                softgl_available,
                softgl_requested,
                dxc_available,
            )
        }
        None => auto_candidates(
            has_hardware_gl,
            softgl_available,
            softgl_requested,
            dxc_available,
        ),
    };
    if softgl_available && !attempts.contains(&Backend::Mesa) {
        attempts.push(Backend::Mesa);
    }
    attempts
}

/// wgpu 的几种配置，按「从高到低」排：显卡 + 随包 DXC → 显卡 + 系统 FXC → 放开全部后端。
///
/// 没随包 DXC（未运行 scripts/fetch-dxc.ps1，或用户解压时漏了 dll）时直接跳过 DXC 档：
/// 那种机器上它只会白白多花一次实例创建的时间。
fn wgpu_candidates(dxc_available: bool) -> Vec<Backend> {
    let mut attempts = Vec::new();
    if dxc_available {
        attempts.push(Backend::Wgpu(WgpuFlavor::Dxc));
        attempts.push(Backend::Wgpu(WgpuFlavor::AllBackendsDxc));
    }
    attempts.push(Backend::Wgpu(WgpuFlavor::Fxc));
    attempts.push(Backend::Wgpu(WgpuFlavor::AllBackendsFxc));
    attempts
}

/// 自动顺序：能用显卡就用显卡，之后才是 CPU 软渲染兜底。
///
/// 注意这里**不**把软件 OpenGL 排在 wgpu 前面：没有 OpenGL ICD 的机器未必没有显卡
/// （实测有 RX 6700 XT 的机器注册表里同样没有 ICD 子键，但 wgpu 用 DX12 只要 1 秒就能
/// 起来），一上来就用 CPU 软渲染等于白白丢掉显卡。
/// 核心会在 wgpu 首帧超时后跳过余下的 wgpu 配置，直接试软件 OpenGL。
fn auto_candidates(
    has_hardware_gl: bool,
    softgl_available: bool,
    softgl_requested: bool,
    dxc_available: bool,
) -> Vec<Backend> {
    let mut attempts = Vec::new();
    if softgl_requested {
        attempts.push(Backend::Mesa);
    } else if has_hardware_gl {
        attempts.push(Backend::Glow);
    } else if softgl_available {
        crate::runtime::log::info(
            "系统未安装 OpenGL 驱动(ICD)，跳过 glow 硬件后端；先用 wgpu(DX12/WARP)，卡死或失败时自动转用随程序附带的软件 OpenGL(llvmpipe)",
        );
    } else {
        crate::runtime::log::warning(
            "系统未安装 OpenGL 驱动(ICD)，跳过 glow 硬件后端；无显卡驱动/无 DX12 的机器可运行 scripts/fetch-softgl.ps1 获取软件 OpenGL",
        );
    }
    attempts.extend(wgpu_candidates(dxc_available));
    attempts
}

/// wgpu 后端配置：允许 DX12/Vulkan（含 WARP 软件适配器），用于无显卡驱动 / 服务器环境
pub(super) fn wgpu_options(flavor: WgpuFlavor) -> eframe::egui_wgpu::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup};

    let mut config = WgpuConfiguration::default();
    if let WgpuSetup::CreateNew(setup) = &mut config.wgpu_setup {
        setup.instance_descriptor.backends = if flavor.all_backends() {
            eframe::wgpu::Backends::all()
        } else {
            eframe::wgpu::Backends::PRIMARY
        };
        // 着色器编译器：绝不能用 `StaticDxc`——那要求 wgpu 打开 static-dxc 特性，而它链接的
        // 预编译 dxcompiler 静态库引用 ATL 符号(需要 atls.lib，见根 Cargo.toml 的说明)；
        // 特性没开时 wgpu-hal 会直接 panic，把整个兜底链打断。
        // 高优先档用**随包分发**的 DXC（安装包与便携 zip 都把 dxcompiler.dll/dxil.dll 放在
        // exe 同级，所以不需要装任何依赖）；这两档起不来时才降到系统自带的 FXC
        // (d3dcompiler_47.dll，Win10+ 与服务器上都有)。
        setup
            .instance_descriptor
            .backend_options
            .dx12
            .shader_compiler = if flavor.uses_dxc() {
            eframe::wgpu::Dx12Compiler::DynamicDxc {
                dxc_path: bundled_dxc_dll("dxcompiler.dll"),
                dxil_path: bundled_dxc_dll("dxil.dll"),
            }
        } else {
            eframe::wgpu::Dx12Compiler::Fxc
        };
        setup.native_adapter_selector = Some(Arc::new(select_adapter));
        setup.device_descriptor = Arc::new(chip_friendly_device);
    }
    config
}

/// 交给 wgpu 的设备描述：与 egui 的默认值只差 `memory_hints` 一项。
///
/// 为什么必须改这一项：egui 每帧往顶点/索引/统一缓冲里写数据，而 `wgpu-core` 会给每个
/// 非 `mapped_at_creation` 的缓冲补上 `COPY_DST`（`device/resource.rs`），到 D3D12 侧就被判成
/// "CPU 可写"，落进 gpu_allocator 的 `CpuToGpu` 内存类型。该类型的**首块**大小由
/// `MemoryHints` 决定，默认的 `Performance` 给的是 device 256 MiB + host 64 MiB，并且是
/// **分配第一笔就整块建出来**（`gpu_allocator::d3d12` 的 `MemoryType::allocate`），不管
/// 实际只用了其中几 MB。面板画的是一个 2D 界面，这几百 MiB 全程空着白占：
/// 实测同一份界面，wgpu(DX12) 私有内存 709 MiB，走 glow 只有 91 MiB。
///
/// `MemoryUsage` 档对应 8 MiB / 4 MiB 的块。分配块大小不参与任何渲染状态——着色器、管线、
/// 纹理、顶点数据都还是同一份字节，只是被装进更小的块里，所以画面逐像素不变。
/// 想再调可以换成 `Manual { suballocated_device_memory_block_size: .. }`。
///
/// 其余字段照抄 egui `WgpuSetupCreateNew::default()` 的闭包：GL 后端拿 WebGL2 的降级
/// limits，`max_texture_dimension_2d` 抬到 8192 以便 4K 屏下建出够大的面纹理——
/// 这两条与内存无关，动它会改掉既有后端的行为。那份默认闭包是**拷过来**的，egui 升级时
/// 若改了它，`the_panel_device_descriptor_only_relaxes_memory_hints` 会先报出来。
fn chip_friendly_device(
    adapter: &eframe::wgpu::Adapter,
) -> eframe::wgpu::DeviceDescriptor<'static> {
    panel_device_descriptor(adapter.get_info().backend)
}

/// [`chip_friendly_device`] 的纯函数版：后端由参数传入，单测因此不必先有一块显卡
fn panel_device_descriptor(
    backend: eframe::wgpu::Backend,
) -> eframe::wgpu::DeviceDescriptor<'static> {
    let base_limits = if backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    eframe::wgpu::DeviceDescriptor {
        label: Some("egui wgpu device"),
        required_features: eframe::wgpu::Features::default(),
        required_limits: eframe::wgpu::Limits {
            // 与 egui 默认闭包同一个理由：面纹理要盖得住 4K 屏
            max_texture_dimension_2d: 8192,
            ..base_limits
        },
        // 唯一与本函数其它部分不同的一项：别再按 Performance 预占几百 MiB
        memory_hints: eframe::wgpu::MemoryHints::MemoryUsage,
    }
}

/// exe 同级的某个文件（渲染运行库都平铺放在那里）
fn exe_sibling(file_name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::current_exe().ok()?.parent()?.join(file_name);
    path.is_file().then_some(path)
}

/// 随包附带的 DXC 是否就位（dxcompiler.dll 与 dxil.dll 都在 exe 同级）
fn bundled_dxc_ready() -> bool {
    ["dxcompiler.dll", "dxil.dll"]
        .iter()
        .all(|name| exe_sibling(name).is_some())
}

/// 随程序附带的 dll 路径：exe 同级有同名文件时用绝对路径，否则交回裸文件名
/// （让系统按 DLL 搜索顺序去找，找不到就是找不到，绝不影响后面的 FXC 候选）
fn bundled_dxc_dll(file_name: &str) -> String {
    match exe_sibling(file_name) {
        Some(file) => file.to_string_lossy().into_owned(),
        None => file_name.to_string(),
    }
}

/// 适配器选择：硬件优先（独显 > 集显 > 虚拟 GPU），没有可用硬件时退到 CPU 软件适配器
/// （DX12 下的 WARP / "Microsoft Basic Render Driver"）。
///
/// 注意：这里刻意**不**把「不支持当前窗口」的适配器直接丢掉——在没有显卡的服务器上，
/// 它往往是系统里唯一能用的适配器，宁可试一把也别让面板打不开。
fn select_adapter(
    adapters: &[eframe::wgpu::Adapter],
    surface: Option<&eframe::wgpu::Surface<'_>>,
) -> Result<eframe::wgpu::Adapter, String> {
    use eframe::wgpu::DeviceType;

    fn rank(device_type: DeviceType) -> u8 {
        match device_type {
            DeviceType::DiscreteGpu => 4,
            DeviceType::IntegratedGpu => 3,
            DeviceType::VirtualGpu | DeviceType::Other => 2,
            DeviceType::Cpu => 1,
        }
    }

    // Windows 上同级别时优先 DX12：只有 DX12 才有 WARP 软件回退
    fn backend_rank(backend: eframe::wgpu::Backend) -> u8 {
        match backend {
            eframe::wgpu::Backend::Dx12 => 3,
            eframe::wgpu::Backend::Vulkan | eframe::wgpu::Backend::Metal => 2,
            _ => 1,
        }
    }

    if adapters.is_empty() {
        // 走到这里说明 DX12/Vulkan 的 wgpu 实例一个都没建起来，具体原因
        // （例如 d3d12.dll 加载失败）由 wgpu 自己的 debug 日志给出，见 runtime::log::install_logger
        return Err(
            "wgpu 没有枚举到任何适配器（DX12/Vulkan 后端创建失败，原因见上方 wgpu 日志）"
                .to_string(),
        );
    }

    let mut best_supported: Option<(&eframe::wgpu::Adapter, u16)> = None;
    let mut best_any: Option<(&eframe::wgpu::Adapter, u16)> = None;
    for (index, adapter) in adapters.iter().enumerate() {
        let info = adapter.get_info();
        let surface_ok = match surface {
            Some(surface) => adapter.is_surface_supported(surface),
            None => true,
        };
        // 记下全部候选：服务器上可据此确认有没有 WARP（Microsoft Basic Render Driver）
        crate::runtime::log::info(format!(
            "wgpu 候选适配器[{index}]: {}（{:?}, {:?}）驱动 {} {} / 厂商 0x{:04X} 设备 0x{:04X} / 支持当前窗口: {}",
            info.name,
            info.device_type,
            info.backend,
            info.driver,
            info.driver_info,
            info.vendor,
            info.device,
            if surface_ok { "是" } else { "否" },
        ));
        let score = u16::from(rank(info.device_type)) * 10 + u16::from(backend_rank(info.backend));
        if best_any.is_none_or(|(_, best)| score > best) {
            best_any = Some((adapter, score));
        }
        if surface_ok && best_supported.is_none_or(|(_, best)| score > best) {
            best_supported = Some((adapter, score));
        }
    }

    let (adapter, fallback_warning) = match (best_supported, best_any) {
        (Some((adapter, _)), _) => (adapter, false),
        // 服务器/虚拟机常见：唯一可用的适配器报告不支持当前窗口，仍然用它试一把
        (None, Some((adapter, _))) => (adapter, true),
        (None, None) => {
            return Err("没有可用的 wgpu 适配器（已包含 WARP 软件回退）".to_string());
        }
    };
    if fallback_warning {
        crate::runtime::log::warning(
            "所有 wgpu 适配器都报告不支持当前窗口，仍尝试使用其中最优的一个",
        );
    }
    let info = adapter.get_info();
    // 记下实际用的适配器：服务器上能借此确认是否退到了 WARP 软件渲染
    crate::runtime::log::info(format!(
        "wgpu 适配器: {}（{:?}, {:?}）",
        info.name, info.device_type, info.backend
    ));
    Ok(adapter.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(attempts: &[Backend]) -> Vec<&'static str> {
        attempts.iter().map(|attempt| attempt.name()).collect()
    }

    /// 桌面上也要防止 ICD 存在但驱动不可用，保留最后一档软件渲染。
    #[test]
    fn auto_uses_hardware_opengl_first_on_desktop() {
        let attempts = candidates_for(None, true, true, false, true);
        assert_eq!(names(&attempts)[0], "glow(OpenGL)");
        assert_eq!(attempts.len(), 6);
        assert!(matches!(attempts.last(), Some(Backend::Mesa)));
    }

    /// 随包 DXC 就位：降级链**从高到低** —— 显卡+DXC 打头，系统 FXC 两档在后，
    /// CPU 软件渲染排在最后（只在前面全都起不来/卡死时才用）
    #[test]
    fn ladder_goes_high_to_low_with_bundled_dxc() {
        let attempts = candidates_for(None, false, true, false, true);
        assert_eq!(
            names(&attempts),
            vec![
                "wgpu(DX12/Vulkan+DXC)",
                "wgpu(全部后端+DXC)",
                "wgpu(DX12/Vulkan+FXC)",
                "wgpu(全部后端+FXC)",
                "glow(软件 OpenGL llvmpipe)",
            ]
        );
        assert!(
            matches!(attempts.last(), Some(Backend::Mesa)),
            "CPU 软渲染必须排在最后兜底"
        );
    }

    /// 没带 DXC（未运行 scripts/fetch-dxc.ps1，或解压时漏了 dll）：跳过 DXC 两档，
    /// 也别把 glow 硬件后端塞进去（没有 ICD 时它甚至可能直接把进程干掉）
    #[test]
    fn ladder_skips_dxc_tiers_when_not_bundled() {
        let attempts = candidates_for(None, false, false, false, false);
        assert_eq!(
            names(&attempts),
            vec!["wgpu(DX12/Vulkan+FXC)", "wgpu(全部后端+FXC)"]
        );
        assert!(!attempts.contains(&Backend::Mesa));
    }

    /// 显式指定（命令行 --renderer= 或 ARONA_RENDERER）时的候选
    #[test]
    fn requested_renderer_is_respected() {
        assert_eq!(
            names(&candidates_for(Some("wgpu"), true, true, false, true)).len(),
            5
        );
        assert_eq!(
            names(&candidates_for(Some("wgpu"), true, true, false, false)).len(),
            3
        );

        let softgl = candidates_for(Some("softgl"), true, false, false, true);
        assert_eq!(softgl.len(), 1);
        assert!(softgl[0] == Backend::Mesa);

        // --renderer=glow：没有 ICD 但带 softgl 时自动改用软渲染（否则必然失败）
        let glow = candidates_for(Some("glow"), false, true, false, true);
        assert_eq!(glow.len(), 1);
        assert!(glow[0] == Backend::Mesa);

        // 有硬件 OpenGL 时 --renderer=glow 就是硬件 glow
        let hardware = candidates_for(Some("glow"), true, true, false, true);
        assert!(hardware == [Backend::Glow, Backend::Mesa]);
    }

    /// 面板交给 wgpu 的设备描述只许在 `memory_hints` 上偏离 egui 的默认值。
    ///
    /// 这条管的是**拷贝**：`panel_device_descriptor` 把 egui `WgpuSetupCreateNew::default()`
    /// 那个闭包抄了一份，只换掉 `memory_hints`。egui 升级后若默认 limits 变了（比如哪天它把
    /// `max_texture_dimension_2d` 提到 16384），我们这份就悄悄落后——那时 4K 屏上的表现
    /// 会变成"别人好着、我们糊了"，而没有任何编译错误提示。所以把两档 limits 钉在这里。
    ///
    /// 反面也必须钉住：`memory_hints` 不能退回默认的 `Performance`，那是这一整轮内存优化的
    /// 全部内容（实测 709 MiB → 401 MiB），改回去界面照常、只是白占几百 MiB。
    #[test]
    fn the_panel_device_descriptor_only_relaxes_memory_hints() {
        use eframe::wgpu::{Backend, MemoryHints};

        for backend in [Backend::Dx12, Backend::Vulkan, Backend::Metal] {
            let described = panel_device_descriptor(backend);
            assert_eq!(
                described.required_limits,
                eframe::wgpu::Limits {
                    max_texture_dimension_2d: 8192,
                    ..eframe::wgpu::Limits::default()
                },
                "{backend:?} 的 limits 与 egui 默认值漂移了"
            );
            assert_eq!(
                described.required_features,
                eframe::wgpu::Features::default()
            );
            assert_eq!(described.label, Some("egui wgpu device"));
        }

        // GL 那档 egui 给的是 WebGL2 的降级 limits，只有面纹理这一项被抬到 8192
        assert_eq!(
            panel_device_descriptor(Backend::Gl).required_limits,
            eframe::wgpu::Limits {
                max_texture_dimension_2d: 8192,
                ..eframe::wgpu::Limits::downlevel_webgl2_defaults()
            }
        );

        // 内存那一档：不能是默认的 Performance（MemoryHints 没有 PartialEq，用 matches! 认）
        assert!(matches!(
            panel_device_descriptor(Backend::Dx12).memory_hints,
            MemoryHints::MemoryUsage
        ));
    }

    /// --softgl / ARONA_SOFTGL=1：无论有没有硬件 OpenGL，软渲染都排第一
    #[test]
    fn smoke_softgl_request_always_goes_first() {
        let attempts = candidates_for(None, true, true, true, true);
        assert_eq!(names(&attempts)[0], "glow(软件 OpenGL llvmpipe)");
        assert!(attempts[0] == Backend::Mesa);
        assert_eq!(attempts.len(), 5);
    }
}
