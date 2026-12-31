// 系统托盘：Windows 通知区域 / macOS 菜单栏（Accessory 策略，不显示 Dock 图标）
// 菜单：状态、挂起/恢复代理、打开日志目录、打开配置目录、退出
use crate::proxy::ProxyHandle;

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub fn run(handle: ProxyHandle, rt: tokio::runtime::Handle) -> ! {
    imp::run(handle, rt)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn run(mut handle: ProxyHandle, rt: tokio::runtime::Handle) -> ! {
    use crate::logger;
    use crate::proxy::Command;
    logger::warn("当前平台不支持托盘，以前台 serve 模式运行");
    let tx = handle.ctrl_tx.clone();
    let mut task = match handle.task.take() {
        Some(t) => t,
        None => std::process::exit(0),
    };
    rt.block_on(async {
        tokio::select! {
            _ = &mut task => {}
            _ = crate::wait_for_signal() => {
                let _ = tx.send(Command::Shutdown);
                let _ = task.await;
            }
        }
    });
    std::process::exit(0);
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod imp {
    use crate::logger::{info, warn};
    use crate::proxy::{Command as ProxyCommand, ProxyHandle};
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use tao::event::{Event, StartCause};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIconBuilder};

    pub fn run(handle: ProxyHandle, rt: tokio::runtime::Handle) -> ! {
        #[cfg(target_os = "windows")]
        unsafe {
            // 托盘模式脱离控制台窗口（双击启动时不保留黑窗口）
            #[link(name = "kernel32")]
            extern "system" {
                fn FreeConsole() -> i32;
            }
            FreeConsole();
        }

        #[allow(unused_mut)]
        let mut event_loop = EventLoopBuilder::<MenuEvent>::with_user_event().build();
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
            event_loop.set_activation_policy(ActivationPolicy::Accessory);
        }
        run_loop(event_loop, handle, rt);
    }

    fn run_loop(
        event_loop: tao::event_loop::EventLoop<MenuEvent>,
        handle: ProxyHandle,
        rt: tokio::runtime::Handle,
    ) -> ! {
        let proxy = event_loop.create_proxy();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let _ = proxy.send_event(event);
        }));

        let status_item = MenuItem::with_id("status", "状态: 运行中", false, None);
        let toggle_item = MenuItem::with_id("toggle", "挂起代理", true, None);
        let logs_item = MenuItem::with_id("logs", "打开日志目录", true, None);
        let config_item = MenuItem::with_id("config", "打开配置目录", true, None);
        let quit_item = MenuItem::with_id("quit", "退出", true, None);
        let menu = Menu::new();
        if let Err(e) = menu.append_items(&[
            &status_item,
            &PredefinedMenuItem::separator(),
            &toggle_item,
            &PredefinedMenuItem::separator(),
            &logs_item,
            &config_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ]) {
            warn(format!("创建托盘菜单失败: {}", e));
            fallback_headless(handle, rt);
        }

        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(format!("qing-proxy 127.0.0.1:{}", handle.port));
        if let Some(icon) = make_icon() {
            builder = builder.with_icon(icon);
        }
        let tray = match builder.build() {
            Ok(t) => t,
            Err(e) => {
                warn(format!("创建托盘图标失败: {}", e));
                fallback_headless(handle, rt);
            }
        };

        event_loop.run(move |event, _elwt, control_flow| {
            *control_flow = ControlFlow::Wait;
            match event {
                Event::NewEvents(StartCause::Init) => {
                    info(format!("托盘已就绪: 127.0.0.1:{}", handle.port));
                }
                Event::UserEvent(menu_event) => match menu_event.id.0.as_str() {
                    "toggle" => {
                        let want_suspended = !handle.shared.suspended.load(Ordering::SeqCst);
                        let result = rt.block_on(handle.set_suspended(want_suspended));
                        match result {
                            Ok(()) => {
                                if want_suspended {
                                    toggle_item.set_text("恢复代理");
                                    status_item.set_text("状态: 已挂起");
                                    let _ = tray.set_tooltip(Some("qing-proxy 已挂起"));
                                    info("托盘: 已挂起代理");
                                } else {
                                    toggle_item.set_text("挂起代理");
                                    status_item.set_text("状态: 运行中");
                                    let _ = tray.set_tooltip(Some("qing-proxy 运行中"));
                                    info("托盘: 已恢复代理");
                                }
                            }
                            Err(e) => {
                                warn(format!("托盘切换挂起状态失败: {}", e));
                                status_item.set_text(format!("状态: 错误 {}", e));
                            }
                        }
                    }
                    "logs" => {
                        let dir = handle.shared.log_dir.clone();
                        let _ = std::fs::create_dir_all(&dir);
                        open_path(&dir);
                    }
                    "config" => {
                        let dir = handle
                            .shared
                            .config_path
                            .parent()
                            .map(|p| p.to_path_buf())
                            .unwrap_or_default();
                        let _ = std::fs::create_dir_all(&dir);
                        open_path(&dir);
                    }
                    "quit" => {
                        handle.shutdown();
                        info("托盘: 退出");
                        *control_flow = ControlFlow::Exit;
                    }
                    _ => {}
                },
                _ => {}
            }
        });
    }

    fn fallback_headless(mut handle: ProxyHandle, rt: tokio::runtime::Handle) -> ! {
        let tx = handle.ctrl_tx.clone();
        let mut task = match handle.task.take() {
            Some(t) => t,
            None => std::process::exit(0),
        };
        rt.block_on(async {
            tokio::select! {
                _ = &mut task => {}
                _ = crate::wait_for_signal() => {
                    let _ = tx.send(ProxyCommand::Shutdown);
                    let _ = task.await;
                }
            }
        });
        std::process::exit(0);
    }

    fn open_path(path: &Path) {
        #[cfg(target_os = "windows")]
        let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
        #[cfg(target_os = "macos")]
        let _ = std::process::Command::new("open").arg(path).spawn();
    }

    /// 程序生成 32x32 RGBA 托盘图标：青蓝渐变圆底 + 白色 Q 环与尾巴
    fn make_icon() -> Option<Icon> {
        let size = 32u32;
        let mut rgba = vec![0u8; (size * size * 4) as usize];
        let c = (size as f32 - 1.0) / 2.0;
        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 - c;
                let dy = y as f32 - c;
                let r = (dx * dx + dy * dy).sqrt();
                if r > 14.0 {
                    continue;
                }
                let idx = ((y * size + x) * 4) as usize;
                let t = (dy / 28.0 + 0.5).clamp(0.0, 1.0);
                rgba[idx] = (31.0 + (37.0 - 31.0) * t) as u8;
                rgba[idx + 1] = (157.0 + (99.0 - 157.0) * t) as u8;
                rgba[idx + 2] = (139.0 + (235.0 - 139.0) * t) as u8;
                rgba[idx + 3] = 255;
                if (6.0..=9.0).contains(&r) {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                }
                let px = dx - 4.5;
                let py = dy - 4.5;
                let along = (px + py) / std::f32::consts::SQRT_2;
                let perp = (px - py).abs() / std::f32::consts::SQRT_2;
                if (0.0..=7.0).contains(&along) && perp <= 1.5 {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                }
            }
        }
        Icon::from_rgba(rgba, size, size).ok()
    }
}
